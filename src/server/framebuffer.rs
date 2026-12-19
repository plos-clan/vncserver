use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, RwLockReadGuard};

use super::areas::{Areas, MAX_DAMAGE, Merge};
use super::motion::CONTINUITY;
use crate::rect::Rect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Interaction {
    Key,
    Pointer([u16; 2]),
    Scroll,
}

struct Feedback {
    focus: Interaction,
    until: Instant,
    candidates: Areas,
}

impl Feedback {
    fn observe(&mut self, changes: &[Rect]) -> bool {
        let waiting = self.candidates.is_empty();
        let priority = |rect: &Rect| {
            let outside = matches!(self.focus, Interaction::Pointer([x,y]) if !rect.contains(x,y));
            (outside, rect.area())
        };
        for &rect in changes {
            let rank = priority(&rect);
            let slot = self.candidates.partition_point(|r| priority(r) < rank);
            if slot == MAX_DAMAGE || self.candidates[slot..].contains(&rect) {
                continue;
            }
            self.candidates.truncate(MAX_DAMAGE - 1);
            self.candidates.insert(slot, rect);
        }
        waiting && !self.candidates.is_empty()
    }

    fn select(
        &mut self,
        viewport: Rect,
        moving: impl Iterator<Item = Rect> + Clone,
        bytes: usize,
    ) -> Areas {
        let mut selected = Areas::new();
        let mut room = bytes;
        let candidates = self
            .candidates
            .drain(..)
            .filter_map(|r| r.intersect(viewport));
        for rect in candidates {
            let limit = if selected.is_empty() {
                bytes.saturating_mul(8)
            } else {
                room / 4
            };
            if rect.area() > limit || rect == viewport {
                continue;
            }
            let video = moving.clone().any(|region| {
                let overlap = region.intersect(rect).map_or(0, Rect::area);
                overlap >= region.area().div_ceil(2)
            });
            if video {
                continue;
            }
            selected.add(rect);
            room = room.saturating_sub(rect.area() * 4);
            if room == 0 {
                break;
            }
        }
        selected
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Capture {
    Fresh,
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
            candidates: Areas::new(),
        });
    }

    pub fn cancel_feedback(&self) {
        self.pending.lock().unwrap().feedback = None;
    }

    pub fn feedback(
        &self,
        viewport: Rect,
        moving: impl Iterator<Item = Rect> + Clone,
        bytes: usize,
    ) -> Areas {
        let mut pending = self.pending.lock().unwrap();
        let Some(feedback) = &mut pending.feedback else {
            return Areas::new();
        };
        let selected = feedback.select(viewport, moving, bytes);
        if !selected.is_empty() {
            pending.feedback = None;
            for &region in &selected {
                pending.regions.subtract(region);
            }
        }
        selected
    }

    fn publish(&self, changes: &[Rect], now: Instant) {
        let mut pending = self.pending.lock().unwrap();
        pending.published = Some(now);
        for &region in changes {
            pending.add(region);
        }
        let wake = match &mut pending.feedback {
            Some(feedback) if now <= feedback.until => {
                feedback.focus != Interaction::Scroll && feedback.observe(changes)
            }
            Some(_) => {
                pending.feedback = None;
                false
            }
            None => false,
        };
        drop(pending);
        if wake {
            self.wake.notify_one();
        }
        self.notify.notify_one();
    }

    pub fn add(&self, region: Rect) {
        self.pending.lock().unwrap().add(region);
        self.notify.notify_one();
    }

    pub fn defer(&self, regions: impl ExactSizeIterator<Item = Rect>) {
        if regions.len() == 0 {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        for region in regions {
            pending.add(region);
        }
        drop(pending);
        self.notify.notify_one();
    }

    pub(super) fn supersedes(&self, region: Rect) -> bool {
        let pending = self.pending.lock().unwrap();
        let recent = pending
            .published
            .is_some_and(|at| at.elapsed() <= CONTINUITY);
        recent && pending.regions.covers_motion(region)
    }

    pub(super) fn snapshot(&self, viewport: Rect, regions: &mut Vec<Rect>) -> Capture {
        let mut pending = self.pending.lock().unwrap();
        let scroll = pending.feedback.as_mut().is_some_and(|feedback| {
            feedback.candidates.clear();
            feedback.focus == Interaction::Scroll && Instant::now() <= feedback.until
        });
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
            if area >= bounds.area().div_ceil(2) || regions.len() > MAX_DAMAGE {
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

    fn changed(source: &[[u8; 4]], target: &[[u8; 4]]) -> Option<std::ops::Range<usize>> {
        let (blocks, _) = source.as_chunks::<8>();
        let (reference, _) = target.as_chunks::<8>();
        let same = blocks.iter().zip(reference).take_while(|(bgra, rgba)| {
            let converted = bgra.map(|[b, g, r, _]| [r, g, b, 255]);
            converted == **rgba
        });
        let offset = same.count() * 8;
        let mut pixels = source[offset..].iter().zip(&target[offset..]);
        let differs = |(src, dst): (&[u8; 4], &[u8; 4])| [src[2], src[1], src[0], 255] != *dst;
        let first = offset + pixels.position(differs)?;
        let length = pixels.rposition(differs).map_or(1, |offset| offset + 2);
        Some(first..first + length)
    }
}

impl Frame {
    fn copy_region(&mut self, image: &BgraImage<'_>, region: Rect, trim: bool) {
        let row_bytes = usize::from(region.width) * 4;
        let x = usize::from(region.x) * 4;
        let mut changed: Option<Rect> = None;
        for y in region.y..region.y + region.height {
            let source_y = if image.inverted {
                image.height - 1 - y
            } else {
                y
            };
            let source = usize::from(source_y) * image.stride + x;
            let target = usize::from(y) * usize::from(image.width) * 4 + x;
            let source = &image.data[source..source + row_bytes];
            let target = &mut self.pixels[target..target + row_bytes];
            let source = source.as_chunks::<4>().0;
            let target = target.as_chunks_mut::<4>().0;
            let span = if trim {
                BgraImage::changed(source, target)
            } else {
                Some(0..source.len())
            };
            let Some(span) = span else {
                if self.changes.len() < MAX_DAMAGE {
                    self.changes.extend(changed.take());
                }
                continue;
            };
            if trim {
                let left = region.x + span.start as u16;
                let line = Rect::new(left, y, span.len() as u16, 1);
                changed = Some(changed.map_or(line, |rect| rect.union(line)));
            }
            for (src, dst) in source[span.clone()].iter().zip(&mut target[span]) {
                *dst = [src[2], src[1], src[0], 255];
            }
        }
        if trim {
            self.changes.extend(changed);
        } else {
            self.changes.push(region);
        }
    }

    fn update(&mut self, image: BgraImage<'_>, damage: &[Rect], interactive: bool) {
        self.changes.clear();
        let bounds = self.bounds;
        for rect in damage.iter().filter_map(|r| r.intersect(bounds)) {
            let trim = interactive || rect.area() < bounds.area() / 2;
            self.copy_region(&image, rect, trim);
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
            surface.copy_region(&image, bounds, false);
            surface.bounds = bounds;
            self.publish(bounds, None);
            return Ok(());
        }
        let now = Instant::now();
        let interactive = self.waiting_for_feedback(now);
        surface.update(image, damage, interactive);
        if !surface.changes.is_empty() {
            self.publish(bounds, Some(&surface.changes));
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
            let immediate = feedback.focus != Interaction::Scroll;
            immediate && now <= feedback.until && feedback.candidates.is_empty()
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

    fn publish(&self, bounds: Rect, changes: Option<&[Rect]>) {
        let now = Instant::now();
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| {
            let Some(queue) = receiver.upgrade() else {
                return false;
            };
            if let Some(changes) = changes {
                queue.publish(changes, now);
            } else {
                queue.reset(bounds);
            }
            true
        });
    }
}
