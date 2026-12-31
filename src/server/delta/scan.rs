use std::cell::OnceCell;
use std::time::Instant;

use super::scroll::{ANCHOR, Anchor, ScrollSearch, Shift};
use super::{Changes, CopyRect, Delta, ReferencePixel};
use crate::frame::{Image, Rect};
use crate::server::protocol::FrameUpdate;

pub(in crate::server) struct Scan<'a> {
    pub(in crate::server) delta: &'a Delta,
    pub(super) previous: &'a [ReferencePixel],
    full_shift: OnceCell<Option<Shift>>,
    pub(in crate::server) image: Image<'a>,
    pub(in crate::server) region: Rect,
}

impl<'a> Scan<'a> {
    pub(crate) fn new(delta: &'a Delta, rect: Rect, image: Image<'a>) -> Option<Self> {
        debug_assert_eq!(rect.intersect(delta.bounds), Some(rect));
        debug_assert_eq!((rect.width, rect.height), (image.width, image.height));
        Some(Self {
            delta,
            previous: delta.pixels.as_deref()?,
            region: rect,
            image,
            full_shift: OnceCell::new(),
        })
    }

    pub(in crate::server) fn shift(&self, changes: &mut Changes) -> Option<CopyRect> {
        let full = self
            .full_shift
            .get_or_init(|| self.search(self.region).find());
        let shift = full.as_ref()?;
        changes.patches.clear();
        self.patches(self.region, shift, &mut changes.patches);
        self.merge(&mut changes.patches);
        Some(shift.copy)
    }

    fn patches(&self, bounds: Rect, shift: &Shift, patches: &mut Vec<Rect>) {
        let copy = shift.copy;
        let crop = bounds.relative_to(self.region);
        let target = copy.target.relative_to(self.region);
        if let Some(columns) = &shift.columns {
            for source in columns.bands(copy.source) {
                let dest = source.relative_to(copy.source).translated(target);
                self.changed(source, dest, patches);
            }
        }
        for band in crop.without(target) {
            self.changed(band.translated(self.region), band, patches);
        }
    }

    pub(in crate::server) fn locate(&self, out: &mut Changes, crop: Rect, solid: bool) {
        out.original.clear();
        out.copies.clear();
        out.patches.clear();
        if solid {
            out.original.push(crop);
            return;
        }
        for row in out.map.spans(crop) {
            self.add_row(&mut out.original, row);
        }
    }

    pub(in crate::server) fn scroll(
        &self,
        changes: &mut Changes,
        bounds: Rect,
        deadline: Instant,
    ) -> bool {
        let bytes = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        let cost = &self.delta.cost;
        if cost.merge(bounds.area(), bytes) {
            return false;
        }
        let shift = match self.full_shift.get() {
            Some(found) if bounds == self.region => found,
            _ if Instant::now() >= deadline => return false,
            _ => &self.search(bounds).find(),
        };
        let vertical = shift
            .as_ref()
            .is_some_and(|s| s.copy.source.y != s.copy.target.y);
        if !vertical && changes.original.len() > 1 && Instant::now() < deadline {
            self.bands(changes, bounds, deadline);
        }
        if changes.copies.is_empty() {
            let Some(shift) = shift else {
                return false;
            };
            self.patches(bounds, shift, &mut changes.patches);
            changes.copies.push(shift.copy);
        }
        self.merge(&mut changes.patches);
        let area = |items: &[Rect]| items.iter().map(|r| r.area()).sum::<usize>();
        let saved = area(&changes.original).saturating_sub(area(&changes.patches));
        let headers = changes.copies.len() * bytes;
        !cost.merge(saved, headers)
    }

    pub(super) fn search(&self, bounds: Rect) -> ScrollSearch<'_> {
        let stride = usize::from(self.delta.bounds.width);
        let pitch = self.image.pitch;
        let crop = bounds.relative_to(self.region);
        let offset = bounds.offset(stride);
        let start = crop.offset(pitch);
        ScrollSearch {
            region: bounds,
            current: &self.image.pixels[start..],
            pitch,
            reference: &self.previous[offset..],
            stride,
        }
    }

    pub(in crate::server) fn merge(&self, bands: &mut Vec<Rect>) {
        if bands.len() < 2 {
            return;
        }
        let bounds = bands.iter().copied().reduce(Rect::union).unwrap();
        let area: usize = bands.iter().map(|rect| rect.area()).sum();
        let saved = bounds.area().saturating_sub(area);
        let headers = (bands.len() - 1) * FrameUpdate::RECTANGLE_HEADER_BYTES;
        if self.delta.cost.merge(saved, headers) {
            bands.clear();
            bands.push(bounds);
        }
    }

    fn changed(&self, region: Rect, crop: Rect, patches: &mut Vec<Rect>) {
        let width = usize::from(crop.width);
        let stride = usize::from(self.delta.bounds.width);
        let x = usize::from(region.x);
        let y = usize::from(region.y);
        let start = y * stride + x;
        for (y, row) in self.image.rows(crop).enumerate() {
            let offset = start + y * stride;
            let previous = &self.previous[offset..offset + width];
            let mut differs = row
                .iter()
                .zip(previous)
                .map(|(&pixel, old)| !old.matches(pixel));
            let Some(first) = differs.clone().position(|changed| changed) else {
                continue;
            };
            let last = differs.rposition(|changed| changed).unwrap() + 1;
            let width = (last - first) as u16;
            let row = Rect::new(crop.x + first as u16, crop.y + y as u16, width, 1);
            self.add_row(patches, row);
        }
    }

    fn add_row(&self, patches: &mut Vec<Rect>, row: Rect) {
        if let Some(band) = patches.last().copied()
            && band.bottom() == u32::from(row.y)
        {
            let union = band.union(row);
            let extra = union.area() - band.area() - row.area();
            let cost = &self.delta.cost;
            if cost.merge(extra, FrameUpdate::RECTANGLE_HEADER_BYTES) {
                *patches.last_mut().unwrap() = union;
                return;
            }
        }
        patches.push(row);
    }

    fn strip(&self, target: Rect, source: Rect, shift: i32) -> Option<CopyRect> {
        if source.height < target.height || usize::from(target.width) < ANCHOR {
            return None;
        }
        let crop = target.relative_to(self.region);
        let pitch = self.image.pitch;
        let stride = usize::from(self.delta.bounds.width);
        let start = crop.offset(pitch);
        let offset = source.offset(stride);
        let strip = Strip {
            pixels: &self.image.pixels[start..],
            reference: &self.previous[offset..],
            pitch,
            stride,
            source,
            target,
        };
        strip.find(shift)
    }

    fn bands(&self, changes: &mut Changes, bounds: Rect, deadline: Instant) {
        let continuous = |a: &Rect, b: &Rect| a.bottom() == u32::from(b.y);
        let bands = changes.original.chunk_by(continuous).map(|rows| {
            let band = rows.iter().copied().reduce(Rect::union).unwrap();
            band.translated(self.region)
        });
        let Some(first) = bands.clone().next() else {
            return;
        };
        if first.height == bounds.height {
            return;
        }
        let source = |band: Rect| Rect::new(bounds.x, band.y, bounds.width, band.height);
        let sample = bands.clone().max_by_key(|band| band.area()).unwrap();
        let mut direction = self.strip(sample, source(sample), 0);
        let displacement = |c: &CopyRect| i32::from(c.source.x) - i32::from(c.target.x);
        let mut shift = direction.as_ref().map_or(0, displacement);
        let reverse = shift < 0;
        let mut sequence = bands;
        let mut next = || {
            if reverse {
                sequence.next_back()
            } else {
                sequence.next()
            }
        };
        let mut current = next();
        let mut saved = 0;
        let mut total = 0;
        while let Some(band) = current {
            current = next();
            total += band.area();
            let candidate = if band == sample {
                direction.take()
            } else if Instant::now() < deadline {
                self.strip(band, source(band), shift)
            } else {
                None
            };
            let Some(copy) = candidate else {
                changes.patches.push(band.relative_to(self.region));
                continue;
            };
            shift = displacement(&copy);
            let target = copy.target;
            saved += target.area();
            changes.copies.push(copy);
            for gap in band.without(target) {
                let tail = (gap.x == band.x) == reverse;
                let neighbor = current.filter(|_| tail).map(source);
                let extra = self.patch_gap(gap, neighbor, &mut changes.patches);
                saved += extra.as_ref().map_or(0, |c| c.target.area());
                changes.copies.extend(extra);
            }
        }
        if saved <= total / 2 || changes.copies.is_empty() {
            changes.copies.clear();
            changes.patches.clear();
        }
    }

    fn patch_gap(
        &self,
        gap: Rect,
        from: Option<Rect>,
        patches: &mut Vec<Rect>,
    ) -> Option<CopyRect> {
        let Some(copy) = from.and_then(|source| self.strip(gap, source, 0)) else {
            self.changed(gap, gap.relative_to(self.region), patches);
            return None;
        };
        for rest in gap.without(copy.target) {
            self.changed(rest, rest.relative_to(self.region), patches);
        }
        Some(copy)
    }
}

struct Strip<'a> {
    pixels: &'a [[u8; 4]],
    reference: &'a [ReferencePixel],
    pitch: usize,
    stride: usize,
    source: Rect,
    target: Rect,
}

impl Strip<'_> {
    fn anchor(&self) -> Option<(usize, usize)> {
        let width = usize::from(self.target.width);
        let height = usize::from(self.target.height);
        let margin = (width - ANCHOR) / 4;
        let step = (width / 32).max(1);
        let rows = self.pixels.chunks(self.pitch).take(height);
        let stride = (height / ANCHOR).max(1);
        let samples = rows.enumerate().step_by(stride).flat_map(|(y, row)| {
            let middle = &row[margin..width - margin];
            let windows = middle.windows(ANCHOR).enumerate().step_by(step);
            windows.map(move |(x, pixels)| ((x + margin, y), pixels))
        });
        let mut best = None;
        let mut score = 0;
        for (position, pixels) in samples {
            let contrast = Anchor::contrast(pixels);
            if contrast > score {
                score = contrast;
                best = Some(position);
            }
        }
        best
    }

    fn find(&self, shift: i32) -> Option<CopyRect> {
        let center = (usize::from(self.target.width) - ANCHOR) / 2;
        let from = i32::from(self.target.x - self.source.x) + center as i32 + shift;
        let last = i32::from(self.source.width) - ANCHOR as i32;
        if shift != 0 && (0..=last).contains(&from) {
            let guess = self.verify(center, from as usize);
            let sufficient = |c: &CopyRect| c.target.width > self.target.width / 2;
            if guess.as_ref().is_some_and(sufficient) {
                return guess;
            }
        }
        let (x, y) = self.anchor()?;
        let start = y * self.pitch + x;
        let pattern = &self.pixels[start..start + ANCHOR];
        let row = y * self.stride;
        let reference = &self.reference[row..row + usize::from(self.source.width)];
        let candidates = reference.windows(ANCHOR).enumerate();
        let aligned = self.target.y == self.source.y;
        let origin = usize::from(self.target.x - self.source.x) + x;
        let matches = |block: &[ReferencePixel]| {
            block
                .iter()
                .zip(pattern)
                .all(|(old, &pixel)| old.reusable(pixel))
        };
        let (column, _) = candidates
            .filter(|(i, _)| !aligned || *i != origin)
            .filter(|(_, block)| matches(block))
            .min_by_key(|(i, _)| i.abs_diff(origin))?;
        self.verify(x, column)
    }

    fn verify(&self, x: usize, column: usize) -> Option<CopyRect> {
        let mut left = x.min(column);
        let target = usize::from(self.target.width) - x;
        let source = usize::from(self.source.width) - column;
        let mut right = target.min(source);
        let rows = self.pixels.chunks(self.pitch);
        let reference = self.reference.chunks(self.stride);
        for (row, old) in rows.zip(reference).take(usize::from(self.target.height)) {
            let pixels = &row[x - left..x + right];
            let source = &old[column - left..column + right];
            let equal = |(p, r): &(&[u8; 4], &ReferencePixel)| r.reusable(**p);
            let pairs = pixels.iter().zip(source);
            right = pairs.clone().skip(left).take_while(equal).count();
            if right < ANCHOR {
                return None;
            }
            left = pairs.take(left).rev().take_while(equal).count();
        }
        let width = (left + right) as u16;
        let height = self.target.height;
        let from = self.source.x + (column - left) as u16;
        let to = self.target.x + (x - left) as u16;
        Some(CopyRect {
            source: Rect::new(from, self.source.y, width, height),
            target: Rect::new(to, self.target.y, width, height),
        })
    }
}
