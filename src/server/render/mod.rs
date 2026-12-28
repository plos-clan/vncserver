#[cfg(test)]
mod tests;

mod compose;
mod desktop;
mod draft;
mod feedback;
mod schedule;

use bytes::BytesMut;
use std::io::Result;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use super::areas::{Areas, Capture, Impact};
use super::datagram::{self, Packetizer, Path};
use super::delivery::{Flow, SEND_INTERVAL};
use super::delta::{Changes, Delta};
use super::framebuffer::{DamageQueue, Snapshot};
use super::protocol::{ENCODING_DESKTOP_SIZE, FrameUpdate};
use crate::encoding::{Encoder, FrameKind};
use crate::rect::Rect;

use compose::Motion;
use desktop::Page;
use draft::Draft;
pub(super) use schedule::Rendering;
use schedule::{Plan, Wait};

pub(super) static WORKERS: LazyLock<usize> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    cpus.saturating_sub(1).max(1)
});

pub(super) struct Renderer {
    encoder: Encoder,
    delta: Delta,
    bounds: Rect,
    pixels: Snapshot,
    feedback: Vec<u8>,
    regions: Vec<Rect>,
    changes: Changes,
    draft: Draft,
    page: Option<Page>,
    wait: Wait,
    generation: u32,
    pub output: BytesMut,
    pub flow: Flow,
    packetizer: Packetizer,
    pub transmission: Option<datagram::Frame>,
}

impl Renderer {
    pub fn new(bounds: Rect) -> Box<Self> {
        let renderer = Self {
            encoder: Encoder::default(),
            delta: Delta::default(),
            bounds,
            pixels: Snapshot::default(),
            feedback: Vec::new(),
            regions: Vec::new(),
            changes: Changes::default(),
            draft: Draft::default(),
            page: None,
            wait: Wait::default(),
            generation: 0,
            output: BytesMut::new(),
            flow: Flow::Direct,
            packetizer: Packetizer::default(),
            transmission: None,
        };
        Box::new(renderer)
    }

    fn advance(&mut self, source: &Rendering) -> Result<()> {
        self.output.clear();
        self.flow = Flow::Direct;
        let limit = self.encoder.tile_limit();
        let expired = source.media.lock().unwrap().expire(&mut self.output, limit);
        if let Some(lost) = expired {
            self.recover(lost, &source.damage);
        }
        if self.output.is_empty() {
            self.snapshot(source)?;
        } else {
            self.flow = Flow::Stream;
        }
        if !self.output.is_empty() {
            let lost = source.media.lock().unwrap().desktop();
            if let Some(lost) = lost {
                self.recover(lost, &source.damage);
            }
        }
        Ok(())
    }

    fn recover(&mut self, lost: Areas, damage: &DamageQueue) {
        self.cancel_page(damage);
        for region in lost.into_iter().filter_map(|r| r.intersect(self.bounds)) {
            self.encoder.invalidate(region);
            self.delta.forget(region);
            damage.add(region);
        }
    }

    fn resize(&mut self, bounds: Rect) {
        self.encoder.invalidate(self.bounds);
        self.bounds = bounds;
        self.pixels.shared = None;
        self.page = None;
        self.draft.clear();
        self.delta.invalidate();
        FrameUpdate::header(&mut self.output, 1);
        FrameUpdate::rectangle(&mut self.output, bounds, ENCODING_DESKTOP_SIZE);
    }

    fn capture(&mut self, damage: &DamageQueue, plan: &Plan) -> Capture {
        let since = self.page.as_ref().and_then(|p| match p.scope.capture {
            Capture::Update { since, .. } => Some(since),
            _ => None,
        });
        self.cancel_page(damage);
        if let Some(refresh) = plan.refresh {
            damage.add(refresh);
            self.delta.forget(refresh);
            self.encoder.invalidate(refresh);
        }
        let active = damage.drain(plan.viewport, &mut self.regions);
        if plan.refresh.is_some() {
            return Capture::Refresh;
        }
        if self.regions.is_empty() {
            let page = self.desktop_limit(plan);
            let room = plan.budget.map_or(page, |b| page.max(b.capacity));
            self.delta
                .collect_due(plan.viewport, room, &mut self.regions);
            return Capture::Repair;
        }
        if let [rect] = self.regions.as_mut_slice()
            && let Some(video) = &self.encoder.video
            && let Some(stable) = video.stable(*rect)
            && stable.intersect(plan.viewport) == Some(stable)
        {
            *rect = rect.union(stable);
        }
        let since = since.unwrap_or_else(Instant::now);
        Capture::Update { active, since }
    }

    fn render(&mut self, plan: &Plan, job: Capture, damage: &DamageQueue) -> Result<()> {
        self.delta.prepare(self.bounds);
        FrameUpdate::header(&mut self.output, 0);
        let mut impact = Impact::default();
        let count = self.encode(plan, job, damage, &mut impact)?;
        if count == 0 {
            self.output.clear();
            return Ok(());
        }
        self.output[2..4].copy_from_slice(&count.to_be_bytes());
        let complete = self.page.is_none();
        if complete {
            self.draft.describe(&mut impact);
        }
        if !self.send(plan.path, impact, damage)? || !complete {
            return Ok(());
        }
        let debt = self.draft.commit(&self.pixels, &mut self.delta)?;
        if !debt.is_empty() {
            let area = debt.iter().map(|r| r.area()).sum();
            let (bytes, encode) = self.delta.refinement.predict(area);
            let cost = plan.completion(bytes, encode);
            let cadence = self
                .encoder
                .video
                .as_ref()
                .map_or(Duration::ZERO, |video| video.quiet_period(&debt));
            let minimum = Duration::from_millis(80);
            let maximum = Duration::from_millis(400);
            let delay = cost.max(cadence * 2).clamp(minimum, maximum);
            self.delta.refine(debt, delay);
        }
        Ok(())
    }

    fn send(&mut self, path: Path, impact: Impact, queue: &DamageQueue) -> Result<bool> {
        let Path::Media(channel) = path else {
            return Ok(true);
        };
        if channel.ordered
            && let Some(cost) = self.draft.video_cost()
            && cost.kind == FrameKind::Recovery
        {
            return Ok(true);
        }
        let Some(path) = channel.dispatch(self.output.len(), &impact) else {
            self.output.clear();
            self.draft.clear();
            self.recover(impact.changed, queue);
            return Ok(false);
        };
        if matches!(path, Path::Ordered) {
            return Ok(true);
        }
        let frame = self
            .packetizer
            .split(channel, impact, &mut self.output, self.flow)?;
        self.transmission = Some(frame);
        Ok(true)
    }

    fn encode(
        &mut self,
        plan: &Plan,
        job: Capture,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> Result<u16> {
        if self.page.is_none() {
            self.compose(plan, job)?;
            let updating = matches!(job, Capture::Update { .. });
            if updating && self.flow == Flow::Stream && damage.preempt(&self.regions) {
                self.draft.clear();
                damage.restore(&self.regions);
                return Ok(0);
            }
            match self.motion(plan, impact)? {
                Motion::Written(count) => return Ok(count),
                Motion::Still => self.arrange(job),
                Motion::Deferred => {
                    damage.restore(&self.regions);
                    self.wait = Wait::Credit(Some(Instant::now() + SEND_INTERVAL));
                    return Ok(0);
                }
            }
        }
        self.desktop(plan, job, impact)
    }
}
