#[cfg(test)]
mod tests;

mod bands;
mod cost;
mod map;
mod scroll;

use map::DamageMap;
pub(super) use map::Zone;
use smallvec::SmallVec;
use std::cell::OnceCell;
use std::time::{Duration, Instant};

use cost::Cost;
pub(super) use scroll::CopyRect;
use scroll::ScrollSearch;

use super::areas::{Areas, Merge};
use super::protocol::FrameUpdate;
use crate::encoding::{Fidelity, Image, Rgba};
use crate::rect::Rect;

#[derive(Clone, Copy, Default)]
struct ReferencePixel(u32);

impl ReferencePixel {
    const RGB: u32 = 0x00ff_ffff;
    const KNOWN: u32 = Fidelity::Exact as u32;
    const LOSSY: u32 = Self::KNOWN ^ Fidelity::Video as u32;
    const MISSING_VIDEO: u32 = 0x0300_0000;
    const SOURCE: u32 = Self::RGB | (1 << 24);

    fn identical(old: &[Self], pixels: &[Rgba]) -> bool {
        let (words, rest) = old.as_chunks::<16>();
        let (blocks, tail) = pixels.as_chunks::<16>();
        let equal = words
            .iter()
            .zip(blocks)
            .all(|(row, block)| row.map(|p| p.0.to_le_bytes()) == *block);
        equal && rest.iter().zip(tail).all(|(p, &pixel)| p.reusable(pixel))
    }

    fn matches(self, pixel: Rgba) -> bool {
        self.0 | Self::LOSSY == u32::from_le_bytes(pixel) | Self::KNOWN
    }

    fn reusable(self, pixel: Rgba) -> bool {
        self.0 == u32::from_le_bytes(pixel) | Self::KNOWN
    }
}

struct Repair {
    regions: Areas,
    due: Instant,
}

#[derive(Default)]
pub(super) struct Delta {
    bounds: Rect,
    pixels: Vec<ReferencePixel>,
    repairs: SmallVec<[Repair; 4]>,
    pub cost: Cost,
    pub patches: Cost,
    pub photos: Cost,
    pub refinement: Cost,
}

impl Delta {
    pub fn scan<'a>(&'a self, region: Rect, image: Image<'a>) -> Scan<'a> {
        debug_assert_eq!(region.intersect(self.bounds), Some(region));
        debug_assert_eq!((region.width, region.height), (image.width, image.height));
        Scan {
            delta: self,
            region,
            image,
            candidate: OnceCell::new(),
        }
    }

    pub fn invalidate(&mut self) {
        self.bounds = Rect::default();
        self.repairs.clear();
        self.cost = Cost::default();
        self.patches = Cost::default();
        self.photos = Cost::default();
        self.refinement = Cost::default();
    }

    pub fn forget(&mut self, region: Rect) {
        let Some(rect) = region.intersect(self.bounds) else {
            return;
        };
        self.settle(rect);
        for row in self.rows(rect) {
            for pixel in row {
                let quality = pixel.0 & ReferencePixel::KNOWN;
                let video = quality == Fidelity::Video as u32;
                let mask = if video || quality == ReferencePixel::MISSING_VIDEO {
                    ReferencePixel::RGB | ReferencePixel::MISSING_VIDEO
                } else {
                    ReferencePixel::SOURCE
                };
                pixel.0 &= mask;
            }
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
        self.settle(target);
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

    pub fn deadline(&self, viewport: Rect) -> Option<Instant> {
        self.repairs
            .iter()
            .filter(|r| {
                r.regions
                    .iter()
                    .any(|&area| area.intersect(viewport).is_some())
            })
            .map(|r| r.due)
            .min()
    }

    pub fn collect_due(&self, viewport: Rect, budget: usize, output: &mut Vec<Rect>) {
        let now = Instant::now();
        for repair in self.repairs.iter().filter(|r| r.due <= now) {
            let visible = repair.regions.iter().filter_map(|r| r.intersect(viewport));
            output.extend(visible);
        }
        output.sort_unstable_by_key(|r| r.area());
        let mut room = self.refinement.capacity(budget);
        for (index, rect) in output.iter_mut().enumerate() {
            if rect.area() <= room {
                room -= rect.area();
                continue;
            }
            if index == 0 {
                let width = usize::from(rect.width).min(room);
                rect.width = width as u16;
                rect.height = (room / width) as u16;
            }
            output.truncate(index.max(1));
            break;
        }
    }

    fn settle(&mut self, region: Rect) {
        self.repairs.retain_mut(|repair| {
            repair.regions.subtract(region);
            !repair.regions.is_empty()
        });
    }

    pub fn refine(&mut self, regions: Areas, delay: Duration) {
        if regions.is_empty() {
            return;
        }
        let due = Instant::now() + delay;
        self.repairs.push(Repair { regions, due });
    }

    pub fn remember<'a>(
        &mut self,
        region: Rect,
        rows: impl Iterator<Item = &'a [Rgba]>,
        fidelity: Fidelity,
    ) {
        let flag = fidelity as u32;
        let store = |pixel| {
            let rgb = u32::from_le_bytes(pixel) & ReferencePixel::RGB;
            ReferencePixel(rgb | flag)
        };
        for (row, previous) in rows.zip(self.rows(region)) {
            let (src, tail) = row.as_chunks::<16>();
            let (dst, rest) = previous.as_chunks_mut::<16>();
            for (block, out) in src.iter().zip(dst) {
                *out = block.map(store);
            }
            for (&pixel, old) in tail.iter().zip(rest) {
                *old = store(pixel);
            }
        }
        self.settle(region);
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub map: DamageMap,
    pub original: Vec<Rect>,
    pub patches: Vec<Rect>,
    pub copies: Vec<CopyRect>,
}

pub(super) struct Scan<'a> {
    pub delta: &'a Delta,
    candidate: OnceCell<Option<CopyRect>>,
    pub image: Image<'a>,
    pub region: Rect,
}

impl Scan<'_> {
    pub fn shift(&self, changes: &mut Changes) -> Option<CopyRect> {
        let search = self.search(self.region);
        let candidate = *self.candidate.get_or_init(|| search.candidate());
        let copy = search.exact(candidate?)?;
        let bounds = Rect::new(0, 0, self.region.width, self.region.height);
        let target = copy.target.relative_to(self.region);
        changes.patches.clear();
        for band in bounds.without(target) {
            self.changed(band.translated(self.region), band, &mut changes.patches);
        }
        self.merge(&mut changes.patches);
        Some(copy)
    }

    pub fn locate(&self, changes: &mut Changes, crop: Rect, solid: bool) {
        changes.original.clear();
        changes.copies.clear();
        changes.patches.clear();
        if solid {
            changes.original.push(crop);
            return;
        }
        for row in changes.map.spans(crop) {
            self.add_row(&mut changes.original, row);
        }
    }

    pub fn scroll(&self, changes: &mut Changes, bounds: Rect, deadline: Instant) -> bool {
        let bytes = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        let cost = &self.delta.cost;
        if cost.merge(bounds.area(), bytes) || Instant::now() >= deadline {
            return false;
        }
        let search = self.search(bounds);
        let candidate = if bounds == self.region {
            *self.candidate.get_or_init(|| search.candidate())
        } else {
            search.candidate()
        };
        let scroll = candidate.and_then(|copy| search.find(copy));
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
        let pitch = self.image.pitch;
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
            let cost = &self.delta.cost;
            if cost.merge(extra, FrameUpdate::RECTANGLE_HEADER_BYTES) {
                *patches.last_mut().unwrap() = union;
                return;
            }
        }
        patches.push(row);
    }
}
