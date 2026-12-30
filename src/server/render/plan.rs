use std::time::Duration;

use super::writer::Page;
use super::{DamageQueue, Flow, FrameUpdate, FrameWriter, Path, Scene, Update};
use crate::encoding::VideoCost;
use crate::frame::Rect;
use crate::server::delivery::{Budget, SEND_INTERVAL};
use crate::server::update::PageScope;

pub(super) struct Limits {
    pub(super) motion: usize,
    pub(super) page: usize,
}

pub(super) struct Plan {
    pub(super) viewport: Rect,
    pub(super) requested: Option<Rect>,
    pub(super) refresh: Option<Rect>,
    pub(super) budget: Option<Budget>,
    pub(super) path: Path,
    pub(super) native: bool,
    pub(super) feedback: Option<Rect>,
}

impl Plan {
    pub(super) fn limits(&self, refresh: usize) -> Limits {
        let (motion, page) = match (self.budget, self.path) {
            (None, _) => (refresh, refresh),
            (Some(link), Path::Ordered) => (refresh, link.burst()),
            (Some(_), Path::Media(channel)) => (channel.key_bytes, channel.page_bytes),
            (Some(_), Path::Limited(credit)) => (credit, credit),
        };
        Limits {
            motion: motion.min(refresh),
            page: page.min(refresh),
        }
    }

    pub(super) fn video_limit(&self, demand: VideoCost, page: usize) -> usize {
        let burst = self.budget.map_or(page, |link| link.burst());
        let reserve = demand.bytes.saturating_add(page.min(demand.bytes));
        let allowance = page.max(reserve).max(burst);
        match self.path {
            Path::Limited(credit) => credit.min(allowance),
            Path::Media(channel) if channel.ordered => allowance,
            Path::Media(channel) => channel.key_bytes.min(allowance),
            Path::Ordered => allowance,
        }
    }

    fn horizon(&self) -> Duration {
        let Some(budget) = self.budget else {
            return SEND_INTERVAL;
        };
        let frames = budget.capacity as f64 / budget.bytes.max(1) as f64;
        SEND_INTERVAL.mul_f64(frames.clamp(1.0, 4.0))
    }

    pub(super) fn completion(&self, bytes: usize, work: Duration) -> Duration {
        if let Path::Media(link) = self.path {
            return link.completion(bytes, work);
        }
        let Some(budget) = self.budget else {
            return work;
        };
        let frames = bytes as f64 / budget.bytes.max(1) as f64;
        work + SEND_INTERVAL.mul_f64(frames)
    }

    pub(super) fn desktop_limit(&self, scene: &Scene, writer: &FrameWriter) -> usize {
        let refresh = writer.encoder.tile_limit();
        let Some(link) = self.budget else {
            return refresh;
        };
        if writer.flow == Flow::Direct && self.refresh.is_none() {
            return refresh;
        }
        let allowance = match writer.flow {
            Flow::Feedback => return link.bytes.min(refresh),
            Flow::Stream if writer.encoder.pages => self.limits(refresh).page,
            _ => link.capacity,
        };
        let Some(page) = &writer.page else {
            return allowance;
        };
        let photo = scene.draft.remaining.photo;
        let opening = page.part == 0 && photo > scene.delta.bounds.area() / 4;
        let limit = match page.scope.kind {
            Update::Repair if matches!(self.path, Path::Media(_)) => {
                allowance.min(link.bytes.saturating_mul(2))
            }
            Update::Incremental { .. } if opening => allowance.min(link.capacity),
            _ => allowance,
        };
        refresh.min(limit.max(writer.encoder.minimum_batch() + 4 + Page::HEADER))
    }

    pub(super) fn resume(
        &self,
        scene: &Scene,
        writer: &FrameWriter,
        damage: &DamageQueue,
    ) -> Option<Update> {
        let page = writer.page.as_ref()?;
        let PageScope { region, kind } = page.scope;
        if self.refresh.is_some() || self.viewport.intersect(region) != Some(region) {
            return None;
        }
        let since = match kind {
            Update::Refresh => return Some(kind),
            Update::Repair => {
                let idle = damage.pending(self.viewport).is_none();
                return idle.then_some(kind);
            }
            Update::Incremental { since, .. } => since,
        };
        let Some(latest) = damage.newer(region, page.started) else {
            return Some(kind);
        };
        let progress = page.started.saturating_duration_since(since);
        let horizon = self.horizon();
        let quiet = latest.elapsed() >= SEND_INTERVAL;
        let grace = if quiet { horizon * 2 } else { horizon };
        if progress >= grace {
            return Some(kind);
        }
        let queue = scene.draft.remaining;
        let remaining = queue.pixels();
        let photo = queue.photo > remaining / 2;
        let cost = if photo {
            &scene.delta.photos
        } else {
            &scene.delta.cost
        };
        let (bytes, work) = cost.predict(remaining);
        let tail = self.completion(bytes, work);
        let limit = self.desktop_limit(scene, writer);
        if tail <= SEND_INTERVAL || bytes <= limit {
            return Some(kind);
        }
        let age = page.started.elapsed();
        if age >= horizon && quiet {
            return None;
        }
        let (mut fresh, mut encode) = cost.predict(region.area());
        if photo && let Some(video) = &writer.encoder.video {
            if let Some(cost) = video.demand(region) {
                fresh = cost.bytes;
                encode = cost.work;
            } else {
                fresh = fresh.min(writer.encoder.tile_limit());
            }
        }
        let replace = self.completion(fresh, encode);
        (age + tail < replace).then_some(kind)
    }

    pub(super) fn prioritize_feedback(
        &mut self,
        writer: &FrameWriter,
        damage: &DamageQueue,
        available: usize,
    ) {
        if !writer.encoder.planar_enabled() {
            return;
        }
        let bytes = self.budget.map_or(available, |b| b.bytes.min(available));
        if bytes < FrameUpdate::MIN_BYTES + 4 {
            return;
        }
        let scope = writer.page.as_ref().map(|p| p.scope);
        if let Some(rect) = damage.take_feedback(self.viewport, bytes, scope) {
            self.feedback = Some(rect);
            let budget = Budget {
                bytes,
                capacity: bytes,
            };
            self.budget = Some(budget);
        }
    }
}
