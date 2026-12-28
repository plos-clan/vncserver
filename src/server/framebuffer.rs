use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, RwLockReadGuard};

use super::areas::{Areas, Capture, Columns, MAX_DAMAGE, Merge, PageScope};
use crate::rect::Rect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Interaction {
    Key,
    Pointer([u16; 2]),
    Scroll,
}

struct Feedback {
    focus: Option<[u16; 2]>,
    until: Instant,
    candidate: Option<Island>,
}

#[derive(Clone, Copy)]
struct Publication<'a> {
    changes: &'a [Rect],
    activity: Activity,
}

#[derive(Clone, Copy)]
struct Activity {
    at: Instant,
    previous: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Island {
    rect: Rect,
}

impl Island {
    fn independent(rect: Rect, other: Rect) -> bool {
        let span = rect.union(other);
        let width = u32::from(rect.width) + u32::from(other.width);
        let height = u32::from(rect.height) + u32::from(other.height);
        let dx = u32::from(span.width).saturating_sub(width);
        let dy = u32::from(span.height).saturating_sub(height);
        dx.max(dy) >= u32::from(rect.width.max(rect.height))
    }

    fn allows(&self, region: Rect) -> bool {
        Self::independent(self.rect, region)
    }
}

impl Feedback {
    fn observe(&mut self, frame: Publication<'_>) -> bool {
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
pub(crate) struct DamageQueue {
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

    fn publish(&self, frame: Publication<'_>) {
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

    fn reset(&self, bounds: Rect) {
        let mut pending = self.pending.lock().unwrap();
        pending.feedback = None;
        pending.published = None;
        pending.regions.clear();
        pending.regions.push(bounds);
        self.notify.notify_one();
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub packed: Vec<u8>,
    pub shared: Option<(Arc<Vec<u8>>, u16)>,
}

pub(super) struct Frame {
    pixels: Arc<Vec<u8>>,
    spare: Arc<Vec<u8>>,
    pub bounds: Rect,
    changes: Vec<Rect>,
    last_change: Option<(Instant, Rect)>,
}

struct Shared {
    surface: RwLock<Frame>,
    receivers: Mutex<Vec<Weak<DamageQueue>>>,
}

#[derive(Clone)]
pub struct Framebuffer {
    shared: Arc<Shared>,
}

pub struct BgraImage<'a> {
    pub data: &'a [u8],
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub inverted: bool,
}

impl BgraImage<'_> {
    fn validate(&self) -> io::Result<()> {
        let row_bytes = usize::from(self.width) * 4;
        let last = usize::from(self.height).saturating_sub(1);
        let size = last.checked_mul(self.stride);
        let size = size.and_then(|size| size.checked_add(row_bytes));
        let valid_size = size.is_some_and(|size| size <= self.data.len());
        let valid_stride = self.stride >= row_bytes;
        if self.width == 0 || self.height == 0 || !valid_size || !valid_stride {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "BGRA layout"));
        }
        Ok(())
    }

    fn rows(&self, region: Rect) -> impl Iterator<Item = &[[u8; 4]]> {
        let x = usize::from(region.x) * 4;
        let width = usize::from(region.width) * 4;
        (region.y..region.y + region.height).map(move |y| {
            let row = if self.inverted {
                self.height - 1 - y
            } else {
                y
            };
            let start = usize::from(row) * self.stride + x;
            self.data[start..start + width].as_chunks().0
        })
    }

    fn changed(source: &[[u8; 4]], target: &[[u8; 4]]) -> Option<Range<usize>> {
        let (blocks, _) = source.as_chunks::<8>();
        let (reference, _) = target.as_chunks::<8>();
        let same = blocks.iter().zip(reference).take_while(|(bgra, rgba)| {
            let converted = bgra.map(|[b, g, r, _]| [r, g, b, 255]);
            converted == **rgba
        });
        let offset = same.count() * 8;
        let mut pixels = source[offset..].iter().zip(&target[offset..]);
        let differs = |(&[b, g, r, _], &p): (&[u8; 4], &[u8; 4])| [r, g, b, 255] != p;
        let first = offset + pixels.position(differs)?;
        let length = pixels.rposition(differs).map_or(1, |offset| offset + 2);
        Some(first..first + length)
    }

    fn copy_changed(src: &[[u8; 4]], dst: &mut [[u8; 4]]) -> Option<Range<usize>> {
        let span = Self::changed(src, dst)?;
        Self::convert(&src[span.clone()], &mut dst[span.clone()]);
        Some(span)
    }

    fn convert(src: &[[u8; 4]], dst: &mut [[u8; 4]]) {
        let (blocks, tail) = src.as_chunks::<16>();
        let (out, rest) = dst.as_chunks_mut::<16>();
        let rgba = |[b, g, r, _]: [u8; 4]| [r, g, b, 255];
        for (block, to) in blocks.iter().zip(out) {
            *to = block.map(rgba);
        }
        for (&pixel, to) in tail.iter().zip(rest) {
            *to = rgba(pixel);
        }
    }
}

impl Frame {
    const MOTION_GAP: Duration = Duration::from_millis(160);

    fn publication(&mut self, now: Instant) -> Option<Publication<'_>> {
        let bounds = self.changes.iter().copied().reduce(Rect::union)?;
        let last = self.last_change.replace((now, bounds));
        let previous = last.filter(|(time, _)| now - *time <= Self::MOTION_GAP);
        let previous = previous.map(|(_, rect)| rect);
        Some(Publication {
            changes: &self.changes,
            activity: Activity { at: now, previous },
        })
    }

    fn copy_columns(&mut self, image: &BgraImage<'_>, rect: Rect) {
        let stride = usize::from(image.width);
        let x = usize::from(rect.x);
        let start = usize::from(rect.y) * stride + x;
        let pixels = Arc::make_mut(&mut self.pixels);
        let previous = pixels.as_chunks_mut::<4>().0[start..].chunks_mut(stride);
        let count = usize::from(rect.width).div_ceil(Columns::LANES);
        let mut bands = smallvec::SmallVec::<[Option<Rect>; 64]>::new();
        bands.resize(count, None);
        for (row, (src, dst)) in image.rows(rect).zip(previous).enumerate() {
            let blocks = src
                .chunks(Columns::LANES)
                .zip(dst.chunks_mut(Columns::LANES));
            let y = rect.y + row as u16;
            for (i, (block, out)) in blocks.enumerate() {
                let hit = BgraImage::copy_changed(block, &mut out[..block.len()]);
                let Some(span) = hit else { continue };
                let left = x + i * Columns::LANES + span.start;
                let line = Rect::new(left as u16, y, span.len() as u16, 1);
                bands[i] = Some(bands[i].map_or(line, |r| r.union(line)));
            }
        }
        for group in bands.split(Option::is_none) {
            let bounds = group.iter().flatten().copied().reduce(Rect::union);
            self.changes.extend(bounds);
        }
    }

    fn rotate(&mut self, region: Rect) {
        if Arc::get_mut(&mut self.spare).is_none() {
            self.spare = Arc::default();
        }
        std::mem::swap(&mut self.spare, &mut self.pixels);
        let current = Arc::get_mut(&mut self.pixels).unwrap();
        current.resize(self.spare.len(), 0);
        let pitch = usize::from(self.bounds.width) * 4;
        for area in self.bounds.without(region) {
            let start = usize::from(area.y) * pitch + usize::from(area.x) * 4;
            let width = usize::from(area.width) * 4;
            let rows = current[start..].chunks_mut(pitch);
            let source = self.spare[start..].chunks(pitch);
            for (dst, src) in rows.zip(source).take(usize::from(area.height)) {
                dst[..width].copy_from_slice(&src[..width]);
            }
        }
    }

    fn copy_region(&mut self, image: &BgraImage<'_>, region: Rect) {
        let stride = usize::from(image.width);
        let start = usize::from(region.y) * stride + usize::from(region.x);
        let replace = Arc::get_mut(&mut self.pixels).is_none();
        if replace {
            self.rotate(region);
        }
        let pixels = Arc::get_mut(&mut self.pixels).unwrap();
        let destination = pixels.as_chunks_mut::<4>().0[start..].chunks_mut(stride);
        let mut changed: Option<Rect> = None;
        for (index, (source, dest)) in image.rows(region).zip(destination).enumerate() {
            let target = &mut dest[..source.len()];
            let span = if replace {
                let old = self.spare.as_chunks::<4>().0;
                BgraImage::convert(source, target);
                let offset = start + index * stride;
                BgraImage::changed(source, &old[offset..offset + source.len()])
            } else {
                BgraImage::copy_changed(source, target)
            };
            if let Some(span) = span {
                let left = region.x + span.start as u16;
                let y = region.y + index as u16;
                let line = Rect::new(left, y, span.len() as u16, 1);
                changed = Some(changed.map_or(line, |rect| rect.union(line)));
            } else if self.changes.len() < MAX_DAMAGE {
                self.changes.extend(changed.take());
            }
        }
        self.changes.extend(changed);
    }

    fn update(&mut self, image: BgraImage<'_>, damage: &[Rect], interactive: bool) {
        self.changes.clear();
        let bounds = self.bounds;
        for rect in damage.iter().filter_map(|r| r.intersect(bounds)) {
            if interactive && usize::from(rect.width) > Columns::LANES {
                self.copy_columns(&image, rect);
            } else {
                self.copy_region(&image, rect);
            }
        }
    }

    pub fn snapshot(&self, regions: &[Rect], output: &mut Snapshot) {
        if let [area] = regions
            && area.area() >= self.bounds.area().div_ceil(2)
        {
            output.shared = Some((self.pixels.clone(), self.bounds.width));
            return;
        }
        output.shared = None;
        self.copy_regions(regions, &mut output.packed);
    }

    pub fn copy_regions(&self, regions: &[Rect], output: &mut Vec<u8>) {
        output.clear();
        let size: usize = regions.iter().map(|rect| rect.area() * 4).sum();
        output.reserve(size);
        let bounds = self.bounds;
        let stride = usize::from(bounds.width) * 4;
        for &rect in regions {
            debug_assert_eq!(rect.intersect(bounds), Some(rect));
            let width = usize::from(rect.width) * 4;
            let start = usize::from(rect.y) * stride + usize::from(rect.x) * 4;
            let source = &self.pixels[start..];
            if width == stride {
                output.extend_from_slice(&source[..rect.area() * 4]);
                continue;
            }
            for row in source.chunks(stride).take(usize::from(rect.height)) {
                output.extend_from_slice(&row[..width]);
            }
        }
    }
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Self {
        assert!(width > 0 && height > 0);
        let bounds = Rect::new(0, 0, width, height);
        let surface = Frame {
            pixels: Arc::new(vec![0; bounds.area() * 4]),
            spare: Arc::default(),
            bounds,
            changes: Vec::new(),
            last_change: None,
        };
        let shared = Shared {
            surface: RwLock::new(surface),
            receivers: Mutex::new(Vec::new()),
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    pub(super) fn blocking_read(&self) -> RwLockReadGuard<'_, Frame> {
        self.shared.surface.blocking_read()
    }

    pub fn publish_bgra(&self, image: BgraImage<'_>, damage: &[Rect]) -> io::Result<()> {
        image.validate()?;
        let bounds = Rect::new(0, 0, image.width, image.height);
        let mut surface = self.shared.surface.blocking_write();
        if bounds != surface.bounds {
            surface.spare = Arc::default();
            surface.pixels = Arc::new(vec![0; bounds.area() * 4]);
            surface.changes.clear();
            surface.last_change = None;
            surface.copy_region(&image, bounds);
            surface.bounds = bounds;
            self.publish(bounds, None);
            return Ok(());
        }
        let now = Instant::now();
        let interactive = self.waiting_for_feedback(now);
        surface.update(image, damage, interactive);
        if let Some(frame) = surface.publication(now) {
            self.publish(bounds, Some(frame));
        }
        Ok(())
    }

    fn waiting_for_feedback(&self, now: Instant) -> bool {
        let receivers = self.shared.receivers.lock().unwrap();
        receivers.iter().filter_map(Weak::upgrade).any(|queue| {
            let pending = queue.pending.lock().unwrap();
            let Some(feedback) = &pending.feedback else {
                return false;
            };
            now <= feedback.until && feedback.candidate.is_none()
        })
    }

    pub(super) async fn subscribe(&self) -> (Rect, Arc<DamageQueue>) {
        let surface = self.shared.surface.read().await;
        let bounds = surface.bounds;
        let queue = Arc::new(DamageQueue::default());
        queue.add(bounds);
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| receiver.strong_count() != 0);
        receivers.push(Arc::downgrade(&queue));
        (bounds, queue)
    }

    fn publish(&self, bounds: Rect, frame: Option<Publication<'_>>) {
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| {
            let Some(queue) = receiver.upgrade() else {
                return false;
            };
            if let Some(frame) = frame {
                queue.publish(frame);
            } else {
                queue.reset(bounds);
            }
            true
        });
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
        let publication = Publication {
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
        let frame = Publication {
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
        let frame = Publication {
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

    #[test]
    fn snapshots_remain_immutable_during_full_and_partial_writes() {
        let (width, height) = (33, 5);
        let bounds = Rect::new(0, 0, width, height);
        let fb = Framebuffer::new(width, height);
        let put = |red, area| {
            let data = [2, 1, red, 0].repeat(bounds.area());
            let source = BgraImage {
                data: &data,
                width,
                height,
                stride: usize::from(width) * 4,
                inverted: true,
            };
            fb.publish_bgra(source, &[area]).unwrap();
        };
        put(5, bounds);
        let mut snapshot = Snapshot::default();
        fb.blocking_read().snapshot(&[bounds], &mut snapshot);
        let (first, _) = snapshot.shared.take().unwrap();
        let wide = Rect::new(3, 1, 30, 4);
        fb.blocking_read().snapshot(&[wide], &mut snapshot);
        let (window, pitch) = snapshot.shared.take().unwrap();
        assert_eq!(pitch, width);
        assert!(Arc::ptr_eq(&first, &window));
        put(7, bounds);
        fb.blocking_read().snapshot(&[bounds], &mut snapshot);
        let (second, _) = snapshot.shared.take().unwrap();
        let dot = Rect::new(0, 0, 1, 1);
        put(9, dot);
        fb.blocking_read().snapshot(&[dot], &mut snapshot);
        assert!(snapshot.shared.is_none());
        assert_eq!(snapshot.packed, [9, 1, 2, 255]);
        assert_eq!(*first, [5, 1, 2, 255].repeat(bounds.area()));
        assert_eq!(*second, [7, 1, 2, 255].repeat(bounds.area()));
        assert_eq!(fb.blocking_read().pixels[..8], [9, 1, 2, 255, 7, 1, 2, 255]);
    }
}
