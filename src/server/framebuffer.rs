use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, RwLockReadGuard};

use super::areas::{Areas, Columns, MAX_DAMAGE, Merge};
use super::motion::CONTINUITY;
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
    previous: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Island {
    rect: Rect,
    background: Option<Rect>,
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
        self.background
            .is_some_and(|area| area.intersect(region) == Some(region))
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
        let &[rect] = frame.changes else {
            return false;
        };
        if self.focus.is_some_and(|[x, y]| !rect.contains(x, y)) {
            return false;
        }
        let background = frame.previous.filter(|&old| Island::independent(rect, old));
        self.candidate = Some(Island { rect, background });
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Capture {
    Fresh,
    Feedback,
    Scroll,
    Page,
    Pending,
}

#[derive(Default)]
struct DamageRegions {
    published: Option<Instant>,
    regions: Areas,
    spare: Areas,
    feedback: Option<Feedback>,
    scrolling: Option<Instant>,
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
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        let until = now + horizon;
        let focus = match focus {
            Interaction::Scroll => {
                pending.scrolling = Some(until);
                return;
            }
            Interaction::Pointer(point) => Some(point),
            Interaction::Key => None,
        };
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
        pending.scrolling = None;
    }

    pub(super) fn feedback(&self, viewport: Rect, bytes: usize) -> Option<Rect> {
        let mut pending = self.pending.lock().unwrap();
        let feedback = pending.feedback.as_ref()?;
        let candidate = feedback.candidate?;
        let rect = candidate.rect;
        let limit = bytes.saturating_mul(8);
        if rect.area() > limit || Instant::now() > feedback.until {
            return None;
        }
        let mut others = pending.regions.iter().copied().filter(|&r| r != rect);
        let uncertain = |r: Rect| r.area() <= limit || !candidate.allows(r);
        if others.any(uncertain) {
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

    fn publish(&self, frame: Publication<'_>, now: Instant) {
        let mut pending = self.pending.lock().unwrap();
        pending.published = Some(now);
        let mut wake = false;
        if let Some(mut feedback) = pending.feedback.take().filter(|f| now <= f.until) {
            wake = feedback.observe(frame);
            pending.feedback = Some(feedback);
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

    pub fn add(&self, region: Rect) {
        let mut pending = self.pending.lock().unwrap();
        pending.feedback = None;
        pending.add(region);
        drop(pending);
        self.notify.notify_one();
    }

    pub(super) fn supersedes(&self, region: Rect) -> bool {
        let pending = self.pending.lock().unwrap();
        let recent = pending
            .published
            .is_some_and(|at| at.elapsed() <= CONTINUITY);
        recent && pending.regions.covers(region, region.area() / 2)
    }

    pub(super) fn snapshot(&self, viewport: Rect, regions: &mut Vec<Rect>) -> Capture {
        let mut pending = self.pending.lock().unwrap();
        if let Some(feedback) = &mut pending.feedback {
            feedback.candidate = None;
        }
        let scroll = pending
            .scrolling
            .is_some_and(|until| Instant::now() <= until);
        regions.clear();
        let fresh = pending
            .published
            .take()
            .is_some_and(|at| at.elapsed() <= CONTINUITY);
        pending.drain(viewport, |rect| regions.push(rect));
        drop(pending);
        if regions.len() > 1 {
            let bounds = regions.iter().copied().reduce(Rect::union).unwrap();
            let area: usize = regions.iter().map(|r| r.area()).sum();
            let dense = area >= bounds.area().div_ceil(2) || regions.len() > MAX_DAMAGE;
            let overlaps = |(i, rect): (usize, &Rect)| {
                regions[..i].iter().any(|&r| rect.intersect(r).is_some())
            };
            if dense || regions.iter().enumerate().any(overlaps) {
                regions.clear();
                regions.push(bounds);
            }
        }
        match (fresh, scroll) {
            (false, _) => Capture::Pending,
            (true, true) => Capture::Scroll,
            (true, false) => Capture::Fresh,
        }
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

pub(super) struct Frame {
    pixels: Vec<u8>,
    pub bounds: Rect,
    changes: Vec<Rect>,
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
        let pixels = src[span.clone()].iter().zip(&mut dst[span.clone()]);
        for (&[b, g, r, _], pixel) in pixels {
            *pixel = [r, g, b, 255];
        }
        Some(span)
    }
}

impl Frame {
    fn changed_columns(&self, image: &BgraImage<'_>, region: Rect) -> Columns {
        let width = usize::from(region.width);
        let mut columns = Columns::new(width);
        let mut remaining = columns.occupied.len();
        let stride = usize::from(image.width);
        let start = usize::from(region.y) * stride + usize::from(region.x);
        let previous = self.pixels.as_chunks::<4>().0[start..].chunks(stride);
        for (src, dst) in image.rows(region).zip(previous) {
            let pairs = src.chunks(Columns::LANES).zip(dst.chunks(Columns::LANES));
            for (active, (a, b)) in columns.occupied.iter_mut().zip(pairs) {
                let changed = !*active && BgraImage::changed(a, &b[..a.len()]).is_some();
                *active |= changed;
                remaining -= usize::from(changed);
            }
            if remaining == 0 {
                break;
            }
        }
        columns
    }

    fn copy_region(&mut self, image: &BgraImage<'_>, region: Rect) {
        let stride = usize::from(image.width);
        let start = usize::from(region.y) * stride + usize::from(region.x);
        let destination = self.pixels.as_chunks_mut::<4>().0[start..].chunks_mut(stride);
        let mut changed: Option<Rect> = None;
        for (index, (source, dest)) in image.rows(region).zip(destination).enumerate() {
            let target = &mut dest[..source.len()];
            if let Some(span) = BgraImage::copy_changed(source, target) {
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
            if !interactive || usize::from(rect.width) <= Columns::LANES {
                self.copy_region(&image, rect);
                continue;
            }
            let columns = self.changed_columns(&image, rect);
            for band in columns.bands(rect) {
                self.copy_region(&image, band);
            }
        }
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
            pixels: vec![0; bounds.area() * 4],
            bounds,
            changes: Vec::new(),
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
            surface.pixels.resize(bounds.area() * 4, 0);
            surface.changes.clear();
            surface.copy_region(&image, bounds);
            surface.bounds = bounds;
            self.publish(bounds, None);
            return Ok(());
        }
        let now = Instant::now();
        let interactive = self.waiting_for_feedback(now);
        let previous = if surface.changes.len() < MAX_DAMAGE {
            surface.changes.iter().copied().reduce(Rect::union)
        } else {
            None
        };
        surface.update(image, damage, interactive);
        if !surface.changes.is_empty() {
            let frame = Publication {
                changes: &surface.changes,
                previous,
            };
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
        let now = Instant::now();
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| {
            let Some(queue) = receiver.upgrade() else {
                return false;
            };
            if let Some(frame) = frame {
                queue.publish(frame, now);
            } else {
                queue.reset(bounds);
            }
            true
        });
    }
}
