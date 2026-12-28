use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, RwLockReadGuard};

use super::areas::{Columns, MAX_DAMAGE};
use super::damage::{Activity, DamageQueue, FrameChanges};
use crate::encoding::Image;
use crate::rect::Rect;

#[derive(Default)]
pub(super) struct Snapshot {
    pub packed: Vec<u8>,
    pub shared: Option<(Arc<Vec<u8>>, u16)>,
}

impl Snapshot {
    pub(super) fn revise(&mut self, rect: Rect, image: Image<'_>, regions: &[Rect]) {
        let mut pixels = self.packed.as_mut_slice();
        for &area in regions {
            let (target, rest) = pixels.split_at_mut(area.area() * 4);
            pixels = rest;
            let Some(overlap) = area.intersect(rect) else {
                continue;
            };
            let to = overlap.relative_to(area);
            let stride = usize::from(area.width) * 4;
            let start = usize::from(to.y) * stride + usize::from(to.x) * 4;
            let rows = image.rows(overlap.relative_to(rect));
            for (source, row) in rows.zip(target[start..].chunks_mut(stride)) {
                let source = source.as_flattened();
                row[..source.len()].copy_from_slice(source);
            }
        }
    }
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

pub(super) struct Frame {
    pixels: Arc<Vec<u8>>,
    spare: Arc<Vec<u8>>,
    pub bounds: Rect,
    changes: Vec<Rect>,
    last_change: Option<(Instant, Rect)>,
}

impl Frame {
    const MOTION_GAP: Duration = Duration::from_millis(160);

    fn publication(&mut self, now: Instant) -> Option<FrameChanges<'_>> {
        let bounds = self.changes.iter().copied().reduce(Rect::union)?;
        let last = self.last_change.replace((now, bounds));
        let previous = last.filter(|(time, _)| now - *time <= Self::MOTION_GAP);
        let previous = previous.map(|(_, rect)| rect);
        Some(FrameChanges {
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

struct Shared {
    surface: RwLock<Frame>,
    receivers: Mutex<Vec<Weak<DamageQueue>>>,
}

#[derive(Clone)]
pub struct Framebuffer {
    shared: Arc<Shared>,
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
        receivers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|queue| queue.waiting_for_feedback(now))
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

    fn publish(&self, bounds: Rect, frame: Option<FrameChanges<'_>>) {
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
