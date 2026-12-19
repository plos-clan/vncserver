mod desktop;
mod schedule;

use bytes::BytesMut;
use std::io;
use std::time::Instant;

use super::areas::{Areas, Content, Impact, Merge};
use super::datagram::{self, Packetizer};
use super::delivery::{FRAME_BUDGET, Flow};
use super::delta::{Changes, Delta, Scan, Source};
use super::framebuffer::{Capture, DamageQueue};
use super::motion::{CONTINUITY, Motion};
use super::protocol::{ENCODING_DESKTOP_SIZE, FrameUpdate};
use crate::encoding::{ENCODING_H264, Encoder, Picture, VideoBudget};
use crate::rect::Rect;

use desktop::{Draft, Page, Region};
pub(super) use schedule::Rendering;
use schedule::UpdatePlan;

pub(super) struct Renderer {
    encoder: Encoder,
    delta: Delta,
    bounds: Rect,
    motion: Motion,
    pixels: Vec<u8>,
    regions: Vec<Rect>,
    changes: Changes,
    draft: Draft,
    page: Option<Page>,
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
            motion: Motion::default(),
            pixels: Vec::new(),
            regions: Vec::new(),
            changes: Changes::default(),
            draft: Draft::default(),
            page: None,
            generation: 0,
            output: BytesMut::new(),
            flow: Flow::Direct,
            packetizer: Packetizer::default(),
            transmission: None,
        };
        Box::new(renderer)
    }

    fn advance(&mut self, source: &Rendering) -> io::Result<()> {
        self.output.clear();
        self.flow = Flow::Direct;
        let expired = source.media.lock().unwrap().expire();
        if let Some(lost) = expired {
            self.recover(lost, &source.damage);
        }
        self.snapshot(source)?;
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
            if let Some(video) = &mut self.encoder.video {
                video.invalidate(region);
            }
            self.delta.forget(region);
            damage.add(region);
        }
    }

    fn resize(&mut self, bounds: Rect) {
        if let Some(video) = &mut self.encoder.video {
            video.restore(Instant::now(), self.bounds, |_| true);
        }
        self.bounds = bounds;
        self.page = None;
        self.draft.clear();
        self.motion = Motion::default();
        self.delta.invalidate();
        FrameUpdate::header(&mut self.output, 1);
        FrameUpdate::rectangle(&mut self.output, bounds, ENCODING_DESKTOP_SIZE);
    }

    fn capture(&mut self, damage: &DamageQueue, plan: &UpdatePlan) -> Capture {
        if self.flow == Flow::Feedback {
            return Capture::Feedback;
        }
        if let Some(page) = &self.page {
            if page.continues(plan, damage) {
                return Capture::Page;
            }
            self.cancel_page(damage);
        }
        if let Some(refresh) = plan.refresh {
            damage.add(refresh);
            self.delta.forget(refresh);
            if let Some(video) = &mut self.encoder.video {
                video.invalidate(refresh);
            }
        }
        self.restore_detail(plan.viewport, damage);
        damage.snapshot(plan.viewport, &mut self.regions)
    }

    fn restore_detail(&mut self, viewport: Rect, damage: &DamageQueue) {
        let Some(video) = &mut self.encoder.video else {
            return;
        };
        let cutoff = Instant::now() - CONTINUITY;
        video.restore(cutoff, viewport, |rect| {
            if damage.supersedes(rect) {
                return false;
            }
            if self.delta.restore_detail(rect) {
                damage.add(rect);
            }
            true
        });
    }

    fn prepare_frame(
        &mut self,
        plan: &UpdatePlan,
        capture: Capture,
        damage: &DamageQueue,
    ) -> io::Result<()> {
        self.delta.prepare(self.bounds);
        FrameUpdate::header(&mut self.output, 0);
        let mut impact = Impact::default();
        let count = self.encode(plan, capture, damage, &mut impact)?;
        if count == 0 {
            self.output.clear();
            return Ok(());
        }
        self.output[2..4].copy_from_slice(&count.to_be_bytes());
        let Some(channel) = plan.datagram else {
            return Ok(());
        };
        if channel.expired() {
            self.output.clear();
            self.recover(impact.changed, damage);
            return Ok(());
        }
        let frame = self
            .packetizer
            .split(channel, impact, &mut self.output, self.flow)?;
        self.transmission = Some(frame);
        Ok(())
    }

    fn encode(
        &mut self,
        plan: &UpdatePlan,
        capture: Capture,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> io::Result<u16> {
        if capture == Capture::Page {
            return self.desktop(plan, damage, impact);
        }
        let animation = self.compose(plan, capture)?;
        if !self.draft.copies.is_empty() {
            if let Some(count) = self.translate(plan, impact)? {
                return Ok(count);
            }
            self.draft.clear();
            if animation.is_none() {
                self.compose(plan, Capture::Pending)?;
            }
        }
        if let Some((source, bounds)) = animation {
            if self.video(plan, source, bounds, impact)? {
                return Ok(1);
            }
            self.tiles(source, self.desktop_limit(plan), false)?;
        }
        self.arrange(plan);
        self.desktop(plan, damage, impact)
    }

    fn compose(
        &mut self,
        plan: &UpdatePlan,
        capture: Capture,
    ) -> io::Result<Option<(Region, Rect)>> {
        let fresh = matches!(capture, Capture::Fresh | Capture::Scroll);
        let live = fresh && plan.refresh.is_none();
        let copy = live && self.encoder.copy_rect && self.encoder.independent();
        let limit = match capture {
            Capture::Feedback => self.encoder.refresh_limit(),
            _ => self.desktop_limit(plan),
        };
        let deadline = Instant::now() + FRAME_BUDGET / 8;
        let mut animation = None;
        let mut offset = 0;
        for i in 0..self.regions.len() {
            let rect = self.regions[i];
            let source = Region { rect, offset };
            offset += rect.area() * 4;
            let scan = Scan {
                delta: &self.delta,
                image: source.image(&self.pixels)?,
                region: rect,
            };
            let Some(bounds) = scan.detect(&mut self.changes, plan.refresh) else {
                continue;
            };
            let moving = live && self.motion.observe(bounds);
            let animate = moving || capture == Capture::Scroll;
            if self.regions.len() == 1 && animate && self.encoder.video.is_some() {
                animation = Some((source, bounds));
            }
            let translated = copy && scan.scroll(&mut self.changes, bounds, deadline);
            if !translated || animation.is_some() {
                scan.merge(&mut self.changes.original);
            }
            if translated || animation.is_none() {
                self.tiles(source, limit, translated)?;
            }
        }
        Ok(animation)
    }

    fn video(
        &mut self,
        plan: &UpdatePlan,
        source: Region,
        bounds: Rect,
        impact: &mut Impact,
    ) -> io::Result<bool> {
        let refresh = self.encoder.refresh_limit();
        let Some(video) = &mut self.encoder.video else {
            return Ok(false);
        };
        let Some(region) = video.region(bounds, source.rect) else {
            return Ok(false);
        };
        let rect = region.rect;
        let area = rect.area();
        let target = plan.budget.map_or(refresh, |link| link.bytes);
        let limit = plan
            .datagram
            .map_or(refresh, |link| link.key_bytes.min(refresh));
        let start = self.output.len();
        if self.delta.cost.fits(area, area / 8, target) || start + 20 >= limit {
            return Ok(false);
        }
        let image = source.image(&self.pixels)?;
        let crop = region.crop;
        let budget = VideoBudget { target, limit };
        FrameUpdate::rectangle(&mut self.output, rect, ENCODING_H264);
        let result = video.encode(region, image, budget, &mut self.output);
        let key = match result {
            Ok(Picture::Keyframe) => true,
            Ok(Picture::Predicted) => false,
            Ok(Picture::Oversize) => {
                self.output.truncate(start);
                return Ok(false);
            }
            Err(error) => {
                self.output.truncate(start);
                eprintln!("OpenH264 encoder stopped: {error}");
                self.encoder.video = None;
                self.delta.invalidate();
                self.delta.prepare(self.bounds);
                return Ok(false);
            }
        };
        self.delta.remember(rect, image.rows(crop), Source::Video);
        impact.changed.add(rect);
        impact.content = Content::Video { key };
        Ok(true)
    }
}
