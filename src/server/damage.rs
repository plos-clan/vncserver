use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::frame::{Areas, MAX_DAMAGE, Merge, Rect};
use crate::server::update::{PageScope, Update};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Interaction {
    Key,
    Pointer([u16; 2]),
    Scroll,
}

#[derive(Clone, Copy)]
pub(super) struct Activity {
    pub(super) at: Instant,
    pub(super) previous: Option<Rect>,
}

#[derive(Clone, Copy)]
pub(super) struct FrameChanges<'a> {
    pub(super) changes: &'a [Rect],
    pub(super) activity: Activity,
}

#[derive(Clone, Copy)]
struct Island {
    rect: Rect,
}

impl Island {
    fn allows(self, other: Rect) -> bool {
        let rect = self.rect;
        let span = rect.union(other);
        let width = u32::from(rect.width) + u32::from(other.width);
        let height = u32::from(rect.height) + u32::from(other.height);
        let dx = u32::from(span.width).saturating_sub(width);
        let dy = u32::from(span.height).saturating_sub(height);
        dx.max(dy) >= u32::from(rect.width.max(rect.height))
    }
}

struct Feedback {
    focus: Option<[u16; 2]>,
    until: Instant,
    candidate: Option<Island>,
}

impl Feedback {
    fn observe(&mut self, frame: FrameChanges<'_>) -> bool {
        if let Some(active) = self.candidate
            && frame.changes.iter().all(|&region| active.allows(region))
        {
            return false;
        }
        self.candidate = None;
        let rect = match self.focus {
            Some([x, y]) => frame.changes.iter().find(|r| r.contains(x, y)).copied(),
            None => frame
                .changes
                .first()
                .copied()
                .filter(|_| frame.changes.len() == 1),
        };
        let Some(rect) = rect else { return false };
        let candidate = Island { rect };
        if frame
            .changes
            .iter()
            .any(|&r| r != rect && !candidate.allows(r))
        {
            return false;
        }
        self.candidate = Some(candidate);
        true
    }
}

#[derive(Default)]
struct DamageRegions {
    replaced: bool,
    published: Option<Activity>,
    regions: Areas,
    spare: Areas,
    feedback: Option<Feedback>,
}

impl DamageRegions {
    fn drain(&mut self, request: Rect, mut take: impl FnMut(Rect)) {
        self.spare.clear();
        for region in self.regions.drain(..) {
            if let Some(overlap) = region.intersect(request) {
                take(overlap);
                self.spare.extend(region.without(overlap));
            } else {
                self.spare.push(region);
            }
        }
        std::mem::swap(&mut self.regions, &mut self.spare);
    }
}

#[derive(Default)]
pub(super) struct DamageQueue {
    pending: Mutex<DamageRegions>,
    pub(super) notify: Notify,
    pub(super) wake: Notify,
}

impl DamageQueue {
    pub(super) fn interact(&self, focus: Interaction, horizon: Duration) {
        let focus = match focus {
            Interaction::Scroll => return,
            Interaction::Pointer(point) => Some(point),
            Interaction::Key => None,
        };
        let now = Instant::now();
        let until = now + horizon;
        let mut pending = self.pending.lock().unwrap();
        if let Some(previous) = &mut pending.feedback
            && previous.focus == focus
            && previous.until >= now
        {
            previous.until = until;
            return;
        }
        pending.feedback = Some(Feedback {
            focus,
            until,
            candidate: None,
        });
    }

    pub(super) fn waiting_for_feedback(&self, now: Instant) -> bool {
        let pending = self.pending.lock().unwrap();
        let Some(feedback) = &pending.feedback else {
            return false;
        };
        now <= feedback.until && feedback.candidate.is_none()
    }

    pub(super) fn cancel_feedback(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.feedback = None;
    }

    pub(super) fn take_feedback(
        &self,
        viewport: Rect,
        bytes: usize,
        scope: Option<PageScope>,
    ) -> Option<Rect> {
        if scope.is_some_and(|s| s.kind == Update::Refresh) {
            return None;
        }
        let mut pending = self.pending.lock().unwrap();
        let limit = bytes.saturating_mul(8);
        let repairing = scope.is_some_and(|s| s.kind == Update::Repair);
        if repairing && pending.published.is_some() {
            let span = pending.regions.iter().copied().reduce(Rect::union)?;
            if span.area() <= limit && span.intersect(viewport) == Some(span) {
                pending.regions.clear();
                pending.feedback = None;
                pending.published = None;
                return Some(span);
            }
        }
        let feedback = pending.feedback.as_ref()?;
        let candidate = feedback.candidate?;
        let rect = candidate.rect;
        if rect.area() > limit {
            return None;
        }
        if let Some(page) = scope
            && page.kind != Update::Repair
            && page.region.intersect(rect).is_some()
        {
            return None;
        }
        let mut others = pending.regions.iter().copied().filter(|&r| r != rect);
        if others.any(|r| !candidate.allows(r)) {
            return None;
        }
        if rect == viewport || rect.intersect(viewport) != Some(rect) {
            return None;
        }
        let index = pending.regions.iter().position(|&area| area == rect)?;
        pending.regions.swap_remove(index);
        pending.feedback = None;
        Some(rect)
    }

    pub(super) fn publish(&self, frame: FrameChanges<'_>) {
        let now = frame.activity.at;
        let mut pending = self.pending.lock().unwrap();
        pending.published = Some(frame.activity);
        let mut wake = false;
        if let Some(mut feedback) = pending.feedback.take() {
            if now <= feedback.until {
                wake = feedback.observe(frame);
                pending.feedback = Some(feedback);
            } else if let Some(active) = feedback.candidate
                && frame.changes.iter().all(|&rect| active.allows(rect))
            {
                pending.feedback = Some(feedback);
            }
        }
        pending.regions.record_damage(frame.changes);
        drop(pending);
        if wake {
            self.wake.notify_one();
        }
        self.notify.notify_one();
    }

    pub(super) fn restore(&self, regions: &[Rect]) {
        let mut pending = self.pending.lock().unwrap();
        pending.regions.record_damage(regions);
        drop(pending);
        self.notify.notify_one();
    }

    pub(super) fn preempt(&self, regions: &[Rect]) -> bool {
        let pending = self.pending.lock().unwrap();
        let Some(island) = pending.feedback.as_ref().and_then(|f| f.candidate) else {
            return false;
        };
        regions.iter().all(|&area| island.allows(area))
    }

    pub(super) fn newer(&self, region: Rect, since: Instant) -> Option<Instant> {
        let pending = self.pending.lock().unwrap();
        let at = pending.published?.at;
        if at <= since {
            return None;
        }
        let overlaps = pending
            .regions
            .iter()
            .any(|r| r.intersect(region).is_some());
        overlaps.then_some(at)
    }

    pub(super) fn pending(&self, viewport: Rect) -> Option<Rect> {
        let pending = self.pending.lock().unwrap();
        pending
            .regions
            .iter()
            .filter_map(|r| r.intersect(viewport))
            .reduce(Rect::union)
    }

    pub(super) fn drain(&self, viewport: Rect, regions: &mut Vec<Rect>) -> Option<Rect> {
        let mut pending = self.pending.lock().unwrap();
        if let Some(feedback) = &mut pending.feedback {
            feedback.candidate = None;
        }
        regions.clear();
        let publication = pending.published.take();
        pending.drain(viewport, |rect| regions.push(rect));
        drop(pending);
        if regions.len() > 1 {
            let bounds = regions.iter().copied().reduce(Rect::union).unwrap();
            let active = publication.and_then(|frame| frame.previous);
            if Self::coherent(regions, bounds, active) {
                regions.clear();
                regions.push(bounds);
            }
        }
        publication.and_then(|activity| activity.previous)
    }

    fn coherent(regions: &[Rect], bounds: Rect, active: Option<Rect>) -> bool {
        if regions.len() > MAX_DAMAGE {
            return true;
        }
        let area: usize = regions.iter().map(|r| r.area()).sum();
        if area >= bounds.area().div_ceil(2) {
            return true;
        }
        let bands: usize = regions
            .iter()
            .filter(|r| r.width > bounds.width / 2 || r.height > bounds.height / 2)
            .map(|r| r.area())
            .sum();
        let motion = active.and_then(|rect| rect.intersect(bounds));
        let moving = motion.is_some_and(|r| r.area() >= bounds.area() / 2);
        let coverage = if moving { 4 } else { 3 };
        if bands >= bounds.area().div_ceil(coverage) {
            return true;
        }
        regions
            .iter()
            .enumerate()
            .any(|(i, rect)| regions[..i].iter().any(|r| rect.intersect(*r).is_some()))
    }

    pub(super) fn reset(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.replaced = true;
        pending.feedback = None;
        pending.published = None;
        pending.regions.clear();
        drop(pending);
        self.notify.notify_one();
        self.wake.notify_one();
    }

    pub(super) fn take_reset(&self, bounds: Option<Rect>) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if !std::mem::take(&mut pending.replaced) {
            return false;
        }
        pending.regions.clear();
        pending.regions.extend(bounds);
        true
    }
}
