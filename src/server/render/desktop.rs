use bytes::{Buf, BufMut};
use std::io::{self, Result};
use std::time::Instant;

use super::draft::Workload;
use super::{Capture, DamageQueue, FrameUpdate, Impact, Plan, Renderer};
use crate::encoding::{BatchPlan, Effort, History, JpegMode, PAGE};
use crate::rect::Rect;
use crate::server::areas::{PageScope, Publication};
use crate::server::datagram::Path;
use crate::server::delivery::{Flow, SEND_INTERVAL};

pub(super) struct Page {
    pub scope: PageScope,
    part: u32,
    started: Instant,
}

impl Page {
    const HEADER: usize = FrameUpdate::RECTANGLE_HEADER_BYTES + 9;
}

impl Renderer {
    pub(super) fn keep(&self, page: &Page, plan: &Plan, damage: &DamageQueue) -> bool {
        let PageScope { region, capture } = page.scope;
        if plan.refresh.is_some() || plan.viewport.intersect(region) != Some(region) {
            return false;
        }
        let since = match capture {
            Capture::Refresh => return true,
            Capture::Repair => return damage.pending(plan.viewport).is_none(),
            Capture::Update { since, .. } => since,
        };
        let Some(latest) = damage.newer(region, page.started) else {
            return true;
        };
        let progress = page.started.saturating_duration_since(since);
        let horizon = plan.horizon();
        let quiet = latest.elapsed() >= SEND_INTERVAL;
        let grace = if quiet { horizon * 2 } else { horizon };
        if progress >= grace {
            return true;
        }
        let queue = self.draft.remaining;
        let remaining = queue.flat + queue.text + queue.photo;
        let photo = queue.photo > remaining / 2;
        let cost = if photo {
            &self.delta.photos
        } else {
            &self.delta.cost
        };
        let (bytes, work) = cost.predict(remaining);
        let tail = plan.completion(bytes, work);
        if tail <= SEND_INTERVAL || bytes <= self.desktop_limit(plan) {
            return true;
        }
        let age = page.started.elapsed();
        if age >= horizon && quiet {
            return false;
        }
        let (mut fresh, mut encode) = cost.predict(region.area());
        if photo && let Some(video) = &self.encoder.video {
            if let Some(cost) = video.demand(region) {
                fresh = cost.bytes;
                encode = cost.work;
            } else {
                fresh = fresh.min(self.encoder.tile_limit());
            }
        }
        let replace = plan.completion(fresh, encode);
        age + tail < replace
    }

    pub(super) fn cancel_page(&mut self, damage: &DamageQueue) {
        let Some(page) = self.page.take() else { return };
        self.pixels.shared = None;
        self.encoder.invalidate(page.scope.region);
        self.draft.clear();
        if page.scope.capture == Capture::Repair {
            return;
        }
        damage.restore(&self.regions);
    }

    pub(super) fn arrange(&mut self, capture: Capture) {
        if self.draft.parts.is_empty() {
            return;
        }
        self.draft.parts.reverse();
        if !self.encoder.pages {
            return;
        }
        let tiles = self.draft.parts.iter();
        let targets = tiles.map(|part| part.tile.translated(part.source.rect));
        let region = targets.reduce(Rect::union).unwrap();
        let page = Page {
            scope: PageScope { region, capture },
            part: 0,
            started: Instant::now(),
        };
        self.page = Some(page);
    }

    pub(super) fn desktop_limit(&self, plan: &Plan) -> usize {
        let refresh = self.encoder.tile_limit();
        let Some(link) = plan.budget else {
            return refresh;
        };
        if self.flow == Flow::Direct && plan.refresh.is_none() {
            return refresh;
        }
        let allowance = match self.flow {
            Flow::Feedback => return link.bytes.min(refresh),
            Flow::Stream if self.encoder.pages => plan.limits(refresh).page,
            _ => link.capacity,
        };
        let Some(page) = &self.page else {
            return allowance;
        };
        let photo = self.draft.remaining.photo;
        let opening = page.part == 0 && photo > self.bounds.area() / 4;
        let limit = match page.scope.capture {
            Capture::Repair if matches!(plan.path, Path::Media(_)) => {
                allowance.min(link.bytes.saturating_mul(2))
            }
            Capture::Update { .. } if opening => allowance.min(link.capacity),
            _ => allowance,
        };
        refresh.min(limit.max(self.encoder.minimum_batch() + 4 + Page::HEADER))
    }

    pub(super) fn copy_limit(&self, plan: &Plan) -> usize {
        let refresh = self.encoder.tile_limit();
        let ceiling = plan.limits(refresh).motion;
        let copies = &self.draft.copies;
        let load = self.draft.remaining;
        let pixels = load.flat + load.text + load.photo;
        let (bytes, encode) = self.delta.patches.predict(pixels);
        let headers = (FrameUpdate::RECTANGLE_HEADER_BYTES + 4) * copies.len();
        let estimate = bytes + headers;
        if estimate <= ceiling {
            return ceiling;
        }
        let saved: usize = copies.iter().map(|(_, c)| c.target.area()).sum();
        let (full, work) = self.delta.cost.predict(pixels + saved);
        let faster = plan.completion(estimate, encode) < plan.completion(full, work);
        if faster && estimate <= ceiling.saturating_mul(2) {
            ceiling
        } else {
            0
        }
    }

    pub(super) fn desktop(
        &mut self,
        plan: &Plan,
        capture: Capture,
        impact: &mut Impact,
    ) -> Result<u16> {
        if self.draft.parts.is_empty() {
            return Ok(0);
        }
        let limit = self.desktop_limit(plan);
        let mut batch = self.batch_plan(plan, limit);
        if capture == Capture::Repair {
            batch.jpeg = None;
        }
        impact.linked = batch.history == History::Linked;
        if self.page.is_some() {
            self.output.resize(4 + Page::HEADER, 0);
        } else {
            batch.limit = usize::MAX;
        }
        let count = self.write_parts(batch, 0)?;
        if let Some(page) = self.page.take() {
            return self.stage(page, count, impact);
        }
        if self.draft.parts.is_empty() {
            return Ok(count);
        }
        Err(io::Error::other("too many rectangles in one update"))
    }

    fn stage(&mut self, mut page: Page, count: u16, impact: &mut Impact) -> Result<u16> {
        let done = self.draft.parts.is_empty();
        if count == 0 {
            return Err(io::Error::other("empty page fragment"));
        }
        if page.part == 0 {
            if done {
                self.output.advance(Page::HEADER);
                return Ok(count);
            }
            self.generation = self.generation.wrapping_add(1);
        }
        let prefix = 4 + FrameUpdate::RECTANGLE_HEADER_BYTES - size_of::<i32>();
        let mut header = &mut self.output[prefix..4 + Page::HEADER];
        header.put_i32(PAGE);
        header.put_u32(self.generation);
        header.put_u32(page.part);
        let revisable = page.scope.capture != Capture::Refresh;
        header.put_u8(u8::from(done) | (u8::from(revisable) << 1));
        impact.publication = Publication::Page {
            generation: self.generation,
            part: page.part,
            last: done,
            scope: page.scope,
        };
        if !done {
            page.part += 1;
            self.page = Some(page);
        }
        Ok(count + 1)
    }

    pub(super) fn batch_plan(&mut self, plan: &Plan, limit: usize) -> BatchPlan {
        let copied = !self.draft.copies.is_empty();
        let moving = copied || !self.draft.videos.is_empty();
        let history = if moving || matches!(plan.path, Path::Media(_)) {
            History::Linked
        } else {
            History::Ordered
        };
        let Workload { flat, text, photo } = self.draft.remaining;
        let ui = flat + text;
        let area = ui + photo;
        let estimate = flat / 24 + text / 6;
        let cost = if !copied {
            &mut self.delta.cost
        } else {
            &mut self.delta.patches
        };
        let room = plan.budget.map_or(limit, |link| link.bytes.min(limit));
        let compact = plan.refresh.is_some() || !cost.fits(area, estimate, limit);
        let mixed = photo <= area / 8;
        let local = plan.native && (mixed || photo * 3 <= room);
        let jpeg = if moving || local {
            None
        } else if plan.native || !compact && area * 3 <= room {
            Some(JpegMode::High)
        } else if !compact && let Some(link) = plan.budget {
            let rate = link.bytes as f64 / SEND_INTERVAL.as_secs_f64();
            Some(JpegMode::Adaptive(rate))
        } else {
            Some(JpegMode::Compact)
        };
        let effort = if plan.native {
            Effort::Fastest
        } else {
            cost.choose(area, plan.budget, limit)
        };
        BatchPlan {
            history,
            photo_effort: self.delta.photos.photo_effort(photo, plan.budget),
            effort,
            jpeg,
            limit,
        }
    }
}
