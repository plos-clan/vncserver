use std::time::{Duration, Instant};

use super::draft::Part;
use super::{Capture, DamageQueue, Flow, FrameUpdate, FrameWriter, Path, Scene};
use crate::encoding::VideoCost;
use crate::rect::Rect;
use crate::server::areas::PageScope;
use crate::server::delivery::{Budget, SEND_INTERVAL};

pub(super) struct Limits {
    pub motion: usize,
    pub page: usize,
}

pub(super) struct Page {
    pub scope: PageScope,
    pub part: u32,
    started: Instant,
}

impl Page {
    pub const HEADER: usize = FrameUpdate::RECTANGLE_HEADER_BYTES + 9;

    pub fn start(parts: &[Part], capture: Capture) -> Option<Self> {
        let targets = parts
            .iter()
            .map(|part| part.tile.translated(part.source.rect));
        let region = targets.reduce(Rect::union)?;
        Some(Self {
            scope: PageScope { region, capture },
            part: 0,
            started: Instant::now(),
        })
    }
}

pub(super) struct Plan {
    pub viewport: Rect,
    pub requested: Option<Rect>,
    pub refresh: Option<Rect>,
    pub budget: Option<Budget>,
    pub path: Path,
    pub native: bool,
    pub feedback: Option<Rect>,
}

impl Plan {
    pub fn limits(&self, refresh: usize) -> Limits {
        let Some(link) = self.budget else {
            return Limits {
                motion: refresh,
                page: refresh,
            };
        };
        match self.path {
            Path::Ordered => Limits {
                motion: refresh,
                page: refresh.min(link.burst()),
            },
            Path::Media(channel) => Limits {
                motion: refresh.min(channel.key_bytes),
                page: refresh.min(channel.page_bytes),
            },
            Path::Limited(credit) => {
                let bytes = credit.min(refresh);
                Limits {
                    motion: bytes,
                    page: bytes,
                }
            }
        }
    }

    pub fn video_limit(&self, demand: VideoCost, page: usize) -> usize {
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

    pub fn completion(&self, bytes: usize, work: Duration) -> Duration {
        if let Path::Media(link) = self.path {
            return link.completion(bytes, work);
        }
        let Some(budget) = self.budget else {
            return work;
        };
        let frames = bytes as f64 / budget.bytes.max(1) as f64;
        work + SEND_INTERVAL.mul_f64(frames)
    }

    pub fn desktop_limit(&self, scene: &Scene, writer: &FrameWriter) -> usize {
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
        let opening = page.part == 0 && photo > scene.bounds.area() / 4;
        let limit = match page.scope.capture {
            Capture::Repair if matches!(self.path, Path::Media(_)) => {
                allowance.min(link.bytes.saturating_mul(2))
            }
            Capture::Update { .. } if opening => allowance.min(link.capacity),
            _ => allowance,
        };
        refresh.min(limit.max(writer.encoder.minimum_batch() + 4 + Page::HEADER))
    }

    pub fn resume(
        &self,
        scene: &Scene,
        writer: &FrameWriter,
        damage: &DamageQueue,
    ) -> Option<Capture> {
        let page = writer.page.as_ref()?;
        let PageScope { region, capture } = page.scope;
        if self.refresh.is_some() || self.viewport.intersect(region) != Some(region) {
            return None;
        }
        let since = match capture {
            Capture::Refresh => return Some(capture),
            Capture::Repair => {
                let idle = damage.pending(self.viewport).is_none();
                return idle.then_some(capture);
            }
            Capture::Update { since, .. } => since,
        };
        let Some(latest) = damage.newer(region, page.started) else {
            return Some(capture);
        };
        let progress = page.started.saturating_duration_since(since);
        let horizon = self.horizon();
        let quiet = latest.elapsed() >= SEND_INTERVAL;
        let grace = if quiet { horizon * 2 } else { horizon };
        if progress >= grace {
            return Some(capture);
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
            return Some(capture);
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
        (age + tail < replace).then_some(capture)
    }

    pub fn prioritize(&mut self, writer: &FrameWriter, queue: &DamageQueue, room: usize) {
        if !writer.encoder.planar_enabled() {
            return;
        }
        let bytes = self.budget.map_or(room, |b| b.bytes.min(room));
        if bytes < FrameUpdate::MIN_BYTES + 4 {
            return;
        }
        let scope = writer.page.as_ref().map(|p| p.scope);
        if let Some(rect) = queue.take_feedback(self.viewport, bytes, scope) {
            self.feedback = Some(rect);
            let budget = Budget {
                bytes,
                capacity: bytes,
            };
            self.budget = Some(budget);
        }
    }
}
