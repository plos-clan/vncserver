mod bands;
mod cost;
mod scroll;

use std::time::Instant;

use cost::Cost;
pub(super) use scroll::CopyRect;
use scroll::ScrollSearch;

use super::protocol::FrameUpdate;
use crate::encoding::{Fidelity, Image, Rgba};
use crate::rect::Rect;

#[derive(Clone, Copy, Default)]
struct ReferencePixel(u32);

impl ReferencePixel {
    const KNOWN: u32 = 1 << 24;
    const VIDEO: u32 = 1 << 25;
    const APPROXIMATE: u32 = 1 << 26;

    fn matches(self, pixel: [u8; 4]) -> bool {
        let rgb = u32::from_le_bytes(pixel) & 0x00ff_ffff;
        self.0 & !(Self::VIDEO | Self::APPROXIMATE) == rgb | Self::KNOWN
    }
}

#[derive(Clone, Copy)]
pub(super) enum Source {
    Desktop(Fidelity),
    Video,
}

#[derive(Default)]
pub(super) struct Delta {
    bounds: Rect,
    pixels: Vec<ReferencePixel>,
    pub cost: Cost,
}

impl Delta {
    pub fn invalidate(&mut self) {
        self.bounds = Rect::default();
        self.cost = Cost::default();
    }

    pub fn forget(&mut self, region: Rect) {
        let Some(rect) = region.intersect(self.bounds) else {
            return;
        };
        for row in self.rows(rect) {
            row.fill(ReferencePixel::default());
        }
    }

    fn rows(&mut self, rect: Rect) -> impl Iterator<Item = &mut [ReferencePixel]> {
        let stride = usize::from(self.bounds.width);
        let start = usize::from(rect.y) * stride + usize::from(rect.x);
        self.pixels[start..]
            .chunks_mut(stride)
            .take(usize::from(rect.height))
            .map(move |row| &mut row[..usize::from(rect.width)])
    }

    pub fn apply_copy(&mut self, copy: &CopyRect) {
        let target = copy.target;
        let stride = usize::from(self.bounds.width);
        let offset = |x, y| usize::from(y) * stride + usize::from(x);
        let from = offset(copy.source.x, copy.source.y);
        let to = offset(target.x, target.y);
        let width = usize::from(target.width);
        if width == stride {
            self.pixels.copy_within(from..from + target.area(), to);
            return;
        }
        let height = usize::from(target.height);
        let copy_row = |y: usize| {
            let row = y * stride;
            self.pixels
                .copy_within(from + row..from + row + width, to + row);
        };
        if target.y > copy.source.y {
            (0..height).rev().for_each(copy_row);
        } else {
            (0..height).for_each(copy_row);
        }
    }

    pub fn prepare(&mut self, bounds: Rect) {
        if self.bounds == bounds {
            return;
        }
        self.bounds = bounds;
        self.pixels.clear();
        self.pixels.resize(bounds.area(), ReferencePixel::default());
    }

    pub fn restore_detail(&mut self, region: Rect) -> bool {
        let mut changed = false;
        for pixel in self.rows(region).flatten() {
            if pixel.0 & (ReferencePixel::VIDEO | ReferencePixel::APPROXIMATE) != 0 {
                *pixel = ReferencePixel::default();
                changed = true;
            }
        }
        changed
    }

    pub fn remember<'a>(
        &mut self,
        region: Rect,
        rows: impl Iterator<Item = &'a [Rgba]>,
        source: Source,
    ) {
        let flag = match source {
            Source::Desktop(Fidelity::Exact) => ReferencePixel::KNOWN,
            Source::Desktop(Fidelity::Approximate) => {
                ReferencePixel::KNOWN | ReferencePixel::APPROXIMATE
            }
            Source::Video => ReferencePixel::KNOWN | ReferencePixel::VIDEO,
        };
        for (row, previous) in rows.zip(self.rows(region)) {
            for (&pixel, old) in row.iter().zip(previous) {
                let rgb = u32::from_le_bytes(pixel) & 0x00ff_ffff;
                *old = ReferencePixel(rgb | flag);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub original: Vec<Rect>,
    pub patches: Vec<Rect>,
    pub copies: Vec<CopyRect>,
}

pub(super) struct Scan<'a> {
    pub delta: &'a Delta,
    pub image: Image<'a>,
    pub region: Rect,
}

impl Scan<'_> {
    pub fn detect(&self, changes: &mut Changes, refresh: Option<Rect>) -> Option<Rect> {
        changes.original.clear();
        changes.copies.clear();
        changes.patches.clear();
        let local = Rect::new(0, 0, self.region.width, self.region.height);
        if refresh.and_then(|area| area.intersect(self.region)) == Some(self.region) {
            changes.original.push(local);
            return Some(self.region);
        }
        self.changed(self.region, local, &mut changes.original);
        let bounds = changes.original.iter().copied().reduce(Rect::union)?;
        Some(bounds.translated(self.region))
    }

    pub fn scroll(&self, changes: &mut Changes, bounds: Rect, deadline: Instant) -> bool {
        let bytes = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        let cost = &self.delta.cost;
        if cost.merge(bounds.area(), bytes) || Instant::now() >= deadline {
            return false;
        }
        let scroll = self.search(bounds).find();
        let vertical = scroll
            .as_ref()
            .is_some_and(|(c, _)| c.source.y != c.target.y);
        if !vertical && changes.original.len() > 1 && Instant::now() < deadline {
            self.bands(changes, bounds, deadline);
        }
        if changes.copies.is_empty() {
            let Some((copy, columns)) = scroll else {
                return false;
            };
            let crop = bounds.relative_to(self.region);
            let target = copy.target.relative_to(self.region);
            for source in columns.bands(copy.source) {
                let dest = source.relative_to(copy.source).translated(target);
                self.changed(source, dest, &mut changes.patches);
            }
            for band in crop.without(target) {
                self.changed(band.translated(self.region), band, &mut changes.patches);
            }
            changes.copies.push(copy);
        }
        self.merge(&mut changes.patches);
        let area = |items: &[Rect]| items.iter().map(|r| r.area()).sum::<usize>();
        let saved = area(&changes.original).saturating_sub(area(&changes.patches));
        let headers = changes.copies.len() * bytes;
        !cost.merge(saved, headers)
    }

    fn search(&self, bounds: Rect) -> ScrollSearch<'_> {
        let stride = usize::from(self.delta.bounds.width);
        let pitch = usize::from(self.region.width);
        let crop = bounds.relative_to(self.region);
        let offset = usize::from(bounds.y) * stride + usize::from(bounds.x);
        let start = usize::from(crop.y) * pitch + usize::from(crop.x);
        ScrollSearch {
            region: bounds,
            current: &self.image.pixels[start..],
            pitch,
            reference: &self.delta.pixels[offset..],
            stride,
        }
    }

    pub fn merge(&self, bands: &mut Vec<Rect>) {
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
            let previous = &self.delta.pixels[offset..offset + width];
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
            if self
                .delta
                .cost
                .merge(extra, FrameUpdate::RECTANGLE_HEADER_BYTES)
            {
                *patches.last_mut().unwrap() = union;
                return;
            }
        }
        patches.push(row);
    }
}
