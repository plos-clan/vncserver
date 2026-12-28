use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use super::areas::{Areas, Capture, MAX_DAMAGE, Merge, PageScope};
use crate::rect::Rect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Interaction {
    Key,
    Pointer([u16; 2]),
    Scroll,
}

#[derive(Clone, Copy)]
pub(super) struct Activity {
    pub at: Instant,
    pub previous: Option<Rect>,
}

#[derive(Clone, Copy)]
pub(super) struct FrameChanges<'a> {
    pub changes: &'a [Rect],
    pub activity: Activity,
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
    published: Option<Activity>,
    regions: Areas,
    spare: Areas,
    feedback: Option<Feedback>,
}

impl DamageRegions {
    fn add(&mut self, region: Rect) {
        self.regions.add(region);
        if self.regions.len() <= MAX_DAMAGE {
            return;
        }
        let last = self.regions.pop().unwrap();
        let nearest = self
            .regions
            .iter_mut()
            .min_by_key(|old| old.union(last).area() - old.area());
        let old = nearest.unwrap();
        *old = old.union(last);
    }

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
    pub notify: Notify,
    pub wake: Notify,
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

    pub fn cancel_feedback(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.feedback = None;
    }

    pub(super) fn take_feedback(
        &self,
        viewport: Rect,
        bytes: usize,
        scope: Option<PageScope>,
    ) -> Option<Rect> {
        if scope.is_some_and(|s| s.capture == Capture::Refresh) {
            return None;
        }
        let mut pending = self.pending.lock().unwrap();
        let limit = bytes.saturating_mul(8);
        let repairing = scope.is_some_and(|s| s.capture == Capture::Repair);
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
            && page.capture != Capture::Repair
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
        for &region in frame.changes {
            pending.add(region);
        }
        drop(pending);
        if wake {
            self.wake.notify_one();
        }
        self.notify.notify_one();
    }

    pub(super) fn restore(&self, regions: &[Rect]) {
        let mut pending = self.pending.lock().unwrap();
        for &region in regions {
            pending.add(region);
        }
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

    pub fn add(&self, region: Rect) {
        let mut pending = self.pending.lock().unwrap();
        pending.add(region);
        drop(pending);
        self.notify.notify_one();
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

    pub(super) fn reset(&self, bounds: Rect) {
        let mut pending = self.pending.lock().unwrap();
        pending.feedback = None;
        pending.published = None;
        pending.regions.clear();
        pending.regions.push(bounds);
        self.notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_gaps_do_not_break_motion_or_absorb_an_independent_click() {
        let queue = DamageQueue::default();
        let view = Rect::new(0, 0, 401, 230);
        let list = Rect::new(100, 12, 290, 210);
        let button = Rect::new(4, 6, 14, 16);
        let activity = Activity {
            at: Instant::now(),
            previous: Some(list),
        };
        let rows = (0..7).map(|i| Rect::new(100, 12 + i * 30, 290, 9));
        let mut changes: Vec<_> = rows.collect();
        changes.push(button);
        queue.interact(Interaction::Pointer([7, 10]), Duration::from_secs(1));
        let publication = FrameChanges {
            changes: &changes,
            activity,
        };
        queue.publish(publication);
        assert!(queue.preempt(&[list]));
        assert!(!queue.preempt(&[view]));
        assert_eq!(queue.take_feedback(view, 512, None), Some(button));
        let mut regions = Vec::new();
        queue.drain(view, &mut regions);
        assert_eq!(regions, [Rect::new(100, 12, 290, 189)]);
    }

    #[test]
    fn feedback_waits_for_conflicting_pages_without_losing_the_candidate() {
        let queue = DamageQueue::default();
        let viewport = Rect::new(0, 0, 320, 240);
        let button = Rect::new(16, 8, 32, 24);
        let remote = Rect::new(48, 0, 272, 240);
        queue.interact(Interaction::Key, Duration::from_secs(1));
        let activity = Activity {
            at: Instant::now(),
            previous: None,
        };
        let frame = FrameChanges {
            changes: &[button],
            activity,
        };
        queue.publish(frame);
        queue.interact(Interaction::Scroll, Duration::from_secs(1));
        let take = |capture, region| {
            let page = PageScope { region, capture };
            queue.take_feedback(viewport, 1024, Some(page))
        };
        let update = Capture::Update {
            active: None,
            since: activity.at,
        };
        assert_eq!(take(Capture::Refresh, viewport), None);
        assert_eq!(take(update, viewport), None);
        assert_eq!(take(update, remote), Some(button));
        assert_eq!(take(update, remote), None);
    }

    #[test]
    fn only_new_publications_can_replace_intersecting_work() {
        let queue = DamageQueue::default();
        let first = Rect::new(0, 0, 128, 96);
        let second = Rect::new(128, 0, 128, 96);
        let area = Rect::new(127, 0, 1, 1);
        queue.add(area);
        let now = Instant::now();
        assert_eq!(queue.newer(first, now), None);
        let at = now + Duration::from_millis(1);
        let activity = Activity { at, previous: None };
        let frame = FrameChanges {
            changes: &[area],
            activity,
        };
        queue.publish(frame);
        assert_eq!(queue.newer(first, now), Some(at));
        assert_eq!(queue.newer(first, at), None);
        assert_eq!(queue.newer(second, now), None);
        queue.drain(first, &mut Vec::new());
        assert_eq!(queue.newer(first, now), None);
    }
}
