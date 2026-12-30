mod compose;
mod draft;
mod plan;
mod schedule;
mod writer;

use compose::Scene;
use plan::Plan;
use std::io::Result;
use std::sync::LazyLock;
use std::time::Instant;

use super::damage::DamageQueue;
use super::datagram::{self, Packetizer, Path};
use super::delivery::{Flow, SEND_INTERVAL};
use super::delta::Delta;
use super::protocol::{ENCODING_DESKTOP_SIZE, FrameUpdate};
use crate::encoding::{Fidelity, FrameKind};
use crate::frame::{Areas, Image, Rect, Rgba};
use crate::server::update::{Impact, Publication, Update};

pub(super) use schedule::Scheduler;
use schedule::Wait;
pub(super) use writer::FrameWriter;
use writer::Motion;

pub(super) static WORKERS: LazyLock<usize> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    cpus.saturating_sub(1).max(1)
});

pub(super) struct Renderer {
    scene: Scene,
    wait: Wait,
    feedback: Vec<Rgba>,
    packetizer: Packetizer,
    pub(super) writer: FrameWriter,
    pub(super) transmission: Option<datagram::Frame>,
}

impl Renderer {
    pub(super) fn new(bounds: Rect) -> Box<Self> {
        let scene = Scene::new(bounds);
        let renderer = Self {
            scene,
            wait: Wait::default(),
            feedback: Vec::new(),
            packetizer: Packetizer::default(),
            writer: FrameWriter::default(),
            transmission: None,
        };
        Box::new(renderer)
    }

    fn recover(&mut self, mut lost: Areas, damage: &DamageQueue) {
        self.cancel_page(damage);
        let bounds = self.scene.delta.bounds;
        lost.retain(|area| {
            let Some(region) = area.intersect(bounds) else {
                return false;
            };
            *area = region;
            self.writer.encoder.invalidate(region);
            self.scene.delta.forget(region);
            true
        });
        damage.restore(&lost);
    }

    fn reset(&mut self, bounds: Rect) {
        self.writer.encoder.invalidate(self.scene.delta.bounds);
        self.scene.pixels.reset();
        self.writer.page = None;
        self.scene.draft.clear();
        self.scene.delta = Delta::new(bounds);
        self.scene.regions.clear();
    }

    fn resize(&mut self, bounds: Rect) {
        self.reset(bounds);
        FrameUpdate::header(&mut self.writer.output, 1);
        FrameUpdate::rectangle(&mut self.writer.output, bounds, ENCODING_DESKTOP_SIZE);
    }

    fn cancel_page(&mut self, damage: &DamageQueue) -> Option<Instant> {
        let page = self.writer.page.take()?;
        self.scene.pixels.reset();
        self.writer.encoder.invalidate(page.scope.region);
        self.scene.draft.clear();
        if page.scope.kind != Update::Repair {
            damage.restore(&self.scene.regions);
        }
        match page.scope.kind {
            Update::Incremental { since, .. } => Some(since),
            _ => None,
        }
    }

    fn capture(&mut self, damage: &DamageQueue, plan: &Plan) -> Update {
        let since = self.cancel_page(damage);
        if let Some(refresh) = plan.refresh {
            damage.restore(&[refresh]);
            self.scene.delta.forget(refresh);
            self.writer.encoder.invalidate(refresh);
        }
        let active = damage.drain(plan.viewport, &mut self.scene.regions);
        if plan.refresh.is_some() {
            return Update::Refresh;
        }
        if self.scene.regions.is_empty() {
            let page = plan.desktop_limit(&self.scene, &self.writer);
            let room = plan.budget.map_or(page, |b| page.max(b.capacity));
            self.scene
                .delta
                .collect_due(plan.viewport, room, &mut self.scene.regions);
            return Update::Repair;
        }
        if let [rect] = self.scene.regions.as_mut_slice()
            && let Some(video) = &self.writer.encoder.video
            && let Some(stable) = video.stable(*rect)
            && stable.intersect(plan.viewport) == Some(stable)
        {
            *rect = rect.union(stable);
        }
        let since = since.unwrap_or_else(Instant::now);
        Update::Incremental { active, since }
    }

    fn render(&mut self, plan: &Plan, job: Update, damage: &DamageQueue) -> Result<()> {
        FrameUpdate::header(&mut self.writer.output, 0);
        let mut impact = Impact::default();
        let count = self.encode(plan, job, damage, &mut impact)?;
        if count == 0 {
            self.writer.output.clear();
            return Ok(());
        }
        self.writer.output[2..4].copy_from_slice(&count.to_be_bytes());
        let complete = self.writer.page.is_none();
        if complete {
            self.scene.draft.describe(&mut impact);
        }
        if !self.send(plan.path, impact, damage)? || !complete {
            return Ok(());
        }
        self.scene.commit(plan, &self.writer.encoder)
    }

    fn encode(
        &mut self,
        plan: &Plan,
        job: Update,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> Result<u16> {
        if self.writer.page.is_some() {
            return self.writer.desktop(&mut self.scene, plan, job, impact);
        }
        self.scene.compose(&mut self.writer.encoder, plan, job)?;
        let stream = self.writer.flow == Flow::Stream;
        let revisable = stream && matches!(job, Update::Incremental { .. });
        if revisable && damage.preempt(&self.scene.regions) {
            self.scene.draft.clear();
            damage.restore(&self.scene.regions);
            return Ok(0);
        }
        match self.writer.motion(&mut self.scene, plan, impact)? {
            Motion::Written(count) => Ok(count),
            Motion::Still => self.writer.desktop(&mut self.scene, plan, job, impact),
            Motion::Deferred => {
                damage.restore(&self.scene.regions);
                self.wait = Wait::Credit(Some(Instant::now() + SEND_INTERVAL));
                Ok(0)
            }
        }
    }

    fn respond(&mut self, rect: Rect, plan: &Plan, damage: &DamageQueue) -> Result<()> {
        let mut impact = Impact::default();
        let generation = self.writer.page.as_ref().map(|_| self.writer.generation);
        if let Some(id) = generation {
            impact.publication = Publication::Overlay(id);
        }
        FrameUpdate::header(&mut self.writer.output, 1);
        FrameUpdate::coordinates(&mut self.writer.output, rect);
        let image = Image::new(&self.feedback, rect.width, rect.height)?;
        self.writer
            .encoder
            .feedback(image, &mut self.writer.output, generation)?;
        if self.writer.output.len() > plan.desktop_limit(&self.scene, &self.writer) {
            self.writer.output.clear();
            damage.restore(&[rect]);
            return Ok(());
        }
        impact.changed.push(rect);
        if !self.send(plan.path, impact, damage)? {
            return Ok(());
        }
        let image = Image::new(&self.feedback, rect.width, rect.height)?;
        let tile = Rect::new(0, 0, rect.width, rect.height);
        self.scene
            .delta
            .remember(rect, image.rows(tile), Fidelity::Exact);
        let scope = self.writer.page.as_ref().map(|p| p.scope);
        if scope.is_some_and(|s| s.kind == Update::Repair) {
            self.scene.pixels.revise(rect, image, &self.scene.regions);
        }
        Ok(())
    }

    fn send(&mut self, path: Path, impact: Impact, queue: &DamageQueue) -> Result<bool> {
        let Path::Media(channel) = path else {
            return Ok(true);
        };
        if channel.ordered
            && let Some(cost) = self.scene.draft.video_cost()
            && cost.kind == FrameKind::Recovery
        {
            return Ok(true);
        }
        let Some(path) = channel.route(self.writer.output.len(), &impact) else {
            self.writer.output.clear();
            self.scene.draft.clear();
            self.recover(impact.changed, queue);
            return Ok(false);
        };
        if matches!(path, Path::Ordered) {
            return Ok(true);
        }
        let writer = &mut self.writer;
        let frame = self
            .packetizer
            .split(channel, impact, &mut writer.output, writer.flow)?;
        self.transmission = Some(frame);
        Ok(true)
    }
}
