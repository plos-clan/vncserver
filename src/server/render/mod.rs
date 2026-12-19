mod desktop;
mod schedule;

use bytes::BytesMut;
use std::io;
use std::time::Instant;

use super::areas::{Impact, Merge, VideoReference};
use super::datagram::{self, Packetizer};
use super::delivery::Flow;
use super::delta::{Delta, Source};
use super::framebuffer::{Capture, DamageQueue};
use super::motion::{CONTINUITY, Motion};
use super::protocol::{ENCODING_DESKTOP_SIZE, FrameUpdate};
use crate::encoding::{ENCODING_H264, Encoder, Picture, Surface, VideoBudget};
use crate::rect::Rect;

use desktop::{Page, Part, Region};
pub(super) use schedule::Rendering;
use schedule::UpdatePlan;

pub(super) struct Renderer {
    encoder: Encoder,
    delta: Delta,
    bounds: Rect,
    motion: Motion,
    pixels: Vec<u8>,
    regions: Vec<Rect>,
    parts: Vec<Part>,
    page: Option<Page>,
    generation: u32,
    pub output: BytesMut,
    pub flow: Flow,
    pub end_updates: u64,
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
            parts: Vec::new(),
            page: None,
            generation: 0,
            output: BytesMut::new(),
            flow: Flow::Direct,
            end_updates: 0,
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

    fn recover(&mut self, lost: Impact, damage: &DamageQueue) {
        self.cancel_page(damage);
        if let Some(video) = &mut self.encoder.video {
            video.discard(lost.video.iter().map(|frame| frame.rect));
        }
        let affected = lost.changed.into_iter();
        for region in affected.filter_map(|r| r.intersect(self.bounds)) {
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
        self.parts.clear();
        self.motion = Motion::default();
        self.delta.invalidate();
        FrameUpdate::header(&mut self.output, 1);
        FrameUpdate::rectangle(&mut self.output, bounds, ENCODING_DESKTOP_SIZE);
    }

    fn capture(&mut self, damage: &DamageQueue, plan: &UpdatePlan) -> Capture {
        if self.flow == Flow::Feedback {
            self.cancel_page(damage);
            return Capture::Pending;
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
        if let Some(video) = &mut self.encoder.video {
            let cutoff = Instant::now() - CONTINUITY;
            video.restore(cutoff, plan.viewport, |rect| {
                if damage.supersedes(rect) {
                    return false;
                }
                self.delta.restore_video(rect);
                damage.add(rect);
                true
            });
        }
        damage.snapshot(plan.viewport, &mut self.regions)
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
        if Instant::now() >= channel.deadline {
            self.output.clear();
            self.recover(impact, damage);
            return Ok(());
        }
        self.transmission = self
            .packetizer
            .split(channel, impact, &mut self.output, self.flow)?;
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
        self.parts.clear();
        let live = matches!(capture, Capture::Fresh | Capture::Scroll) && plan.refresh.is_none();
        let copy = live && self.encoder.copy_rect && self.encoder.independent();
        let limit = self.desktop_limit(plan);
        let mut offset = 0;
        for i in 0..self.regions.len() {
            let rect = self.regions[i];
            let region = Region { rect, offset };
            offset += rect.area() * 4;
            let image = region.image(&self.pixels)?;
            let Some(bounds) = self.delta.scan(rect, image) else {
                continue;
            };
            let repeated = live && self.motion.observe(bounds);
            let moving = repeated || capture == Capture::Scroll;
            let first = self.parts.is_empty() && impact.video.is_empty();
            if copy
                && first
                && let Some(shift) = self.delta.scroll(rect, image, bounds)
            {
                if let Some(count) = self.scroll(plan, region, shift, impact)? {
                    damage.defer(self.regions[i + 1..].iter().copied());
                    return Ok(count);
                }
                self.delta.scan(rect, region.image(&self.pixels)?);
            }
            if !moving || !self.video(plan, region, bounds, impact)? {
                self.tiles(region, limit)?;
            }
        }
        self.arrange(plan, impact, limit);
        self.desktop(plan, damage, impact)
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
        let Some(rect) = video.region(bounds, source.rect) else {
            return Ok(false);
        };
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
        let crop = rect.relative_to(source.rect);
        let budget = VideoBudget {
            target,
            limit,
            surface: Surface::sample(image, crop),
            allow_key: !impact.has_keyframe(),
        };
        FrameUpdate::rectangle(&mut self.output, rect, ENCODING_H264);
        let result = video.encode(rect, image, crop, budget, &mut self.output);
        let key = match result {
            Ok(Picture::Keyframe) => true,
            Ok(Picture::Predicted) => false,
            Ok(Picture::Deferred | Picture::Oversize) => {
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
        impact.video.push(VideoReference { rect, key });
        Ok(true)
    }
}
