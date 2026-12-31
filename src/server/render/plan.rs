use std::time::Duration;

use super::writer::Page;
use super::{DamageQueue, FrameWriter, Scene, Update};
use crate::encoding::{FrameKind, Progress, VideoCost};
use crate::frame::Rect;
use crate::server::datagram;
use crate::server::delivery::{Budget, Grant, PAGE_BYTES, Permit, SEND_INTERVAL};
use crate::server::update::PageScope;

pub(super) enum Path {
    Direct(Option<Budget>),
    Ordered(Grant),
    Media(datagram::Plan),
}

impl Path {
    pub(super) fn budget(&self) -> Option<Budget> {
        match self {
            Self::Direct(budget) => *budget,
            Self::Ordered(grant) => Some(grant.budget),
            Self::Media(link) => Some(link.budget),
        }
    }
}

pub(super) struct Feedback {
    pub(super) rect: Rect,
    pub(super) limit: usize,
    pub(super) media: Option<datagram::Plan>,
}

pub(super) enum Job {
    Render(Plan),
    Feedback(Feedback),
}

impl Job {
    pub(super) fn uses_media(&self) -> bool {
        match self {
            Self::Render(plan) => matches!(plan.path, Path::Media(_)),
            Self::Feedback(response) => response.media.is_some(),
        }
    }
}

pub(super) struct Plan {
    pub(super) viewport: Rect,
    pub(super) requested: Option<Rect>,
    pub(super) refresh: Option<Rect>,
    pub(super) path: Path,
    pub(super) native: bool,
    pub(super) progress: Option<Progress>,
    pub(super) resume: Option<Update>,
}

impl Plan {
    pub(super) fn increment_limit(&self) -> usize {
        let raw = self.viewport.area().saturating_mul(4).saturating_add(4);
        let available = match &self.path {
            Path::Media(link) => {
                let tcp = link.ordered.as_ref().map_or(0, |tcp| tcp.limit);
                link.key_bytes.max(tcp)
            }
            Path::Ordered(grant) if grant.permit == Permit::Video => 0,
            Path::Ordered(grant) => grant.limit,
            Path::Direct(budget) => budget.map_or(raw, |link| link.burst()),
        };
        available.min(raw)
    }

    pub(super) fn video_limit(&self, demand: VideoCost) -> usize {
        let burst = self.path.budget().map_or(PAGE_BYTES, |link| link.burst());
        let reserve = demand.bytes.saturating_add(PAGE_BYTES.min(demand.bytes));
        let allowance = PAGE_BYTES.max(reserve).max(burst);
        let available = match &self.path {
            Path::Media(link) if demand.kind == FrameKind::Recovery => {
                link.ordered.as_ref().map_or(0, |tcp| tcp.limit)
            }
            Path::Ordered(grant) if grant.permit == Permit::Video => grant.limit,
            _ => self.increment_limit(),
        };
        allowance.min(available)
    }

    fn horizon(&self) -> Duration {
        let Some(budget) = self.path.budget() else {
            return SEND_INTERVAL;
        };
        let frames = budget.capacity as f64 / budget.bytes.max(1) as f64;
        SEND_INTERVAL.mul_f64(frames.clamp(1.0, 4.0))
    }

    pub(super) fn completion(&self, bytes: usize, work: Duration) -> Duration {
        if let Path::Media(link) = &self.path {
            return link.completion(bytes, work);
        }
        let Some(budget) = self.path.budget() else {
            return work;
        };
        let frames = bytes as f64 / budget.bytes.max(1) as f64;
        work + SEND_INTERVAL.mul_f64(frames)
    }

    pub(super) fn desktop_limit(&self, scene: &Scene, writer: &FrameWriter) -> usize {
        let Some(link) = self.path.budget() else {
            return PAGE_BYTES;
        };
        let allowance = match &self.path {
            Path::Direct(_) if self.refresh.is_none() => return PAGE_BYTES,
            Path::Media(channel) => channel.page_bytes,
            Path::Ordered(grant) if writer.encoder.pages => grant.limit,
            _ => link.capacity,
        };
        let allowance = allowance.min(PAGE_BYTES);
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
        limit.max(writer.encoder.minimum_batch() + 4 + Page::HEADER)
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
                let idle = !damage.pending(self.viewport);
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
                fresh = fresh.min(PAGE_BYTES);
            }
        }
        let replace = self.completion(fresh, encode);
        (age + tail < replace).then_some(kind)
    }
}
