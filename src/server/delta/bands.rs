use std::time::Instant;

use super::scroll::{ANCHOR, Anchor};
use super::{Changes, CopyRect, ReferencePixel, Scan};
use crate::rect::Rect;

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

impl Scan<'_> {
    fn strip(&self, target: Rect, source: Rect, shift: i32) -> Option<CopyRect> {
        if source.height < target.height || usize::from(target.width) < ANCHOR {
            return None;
        }
        let crop = target.relative_to(self.region);
        let pitch = self.image.pitch;
        let stride = usize::from(self.delta.bounds.width);
        let start = usize::from(crop.y) * pitch + usize::from(crop.x);
        let offset = usize::from(source.y) * stride + usize::from(source.x);
        let strip = Strip {
            pixels: &self.image.pixels[start..],
            reference: &self.delta.pixels[offset..],
            pitch,
            stride,
            source,
            target,
        };
        strip.find(shift)
    }

    pub(super) fn bands(&self, changes: &mut Changes, bounds: Rect, deadline: Instant) {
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
