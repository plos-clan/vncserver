mod cost;
mod scroll;

use cost::Cost;
pub(super) use scroll::CopyRect;
use scroll::ScrollSearch;

use super::protocol::FrameUpdate;
use crate::encoding::Image;
use crate::rect::Rect;

#[derive(Clone, Copy, Default)]
struct ReferencePixel(u32);

impl ReferencePixel {
    const KNOWN: u32 = 1 << 24;
    const VIDEO: u32 = 1 << 25;

    fn matches(self, pixel: [u8; 4]) -> bool {
        let rgb = u32::from_le_bytes(pixel) & 0x00ff_ffff;
        self.0 & !Self::VIDEO == rgb | Self::KNOWN
    }
}

#[derive(Clone, Copy)]
pub(super) enum Source {
    Desktop,
    Video,
}

#[derive(Default)]
pub(super) struct Delta {
    bounds: Rect,
    pixels: Vec<ReferencePixel>,
    pub regions: Vec<Rect>,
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

    fn apply_copy(&mut self, copy: CopyRect) {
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

    pub fn restore_video(&mut self, region: Rect) {
        for pixel in self.rows(region).flatten() {
            if pixel.0 & ReferencePixel::VIDEO != 0 {
                *pixel = ReferencePixel::default();
            }
        }
    }

    pub fn scan(&mut self, region: Rect, image: Image<'_>) -> Option<Rect> {
        self.regions.clear();
        let local = Rect::new(0, 0, region.width, region.height);
        self.changed(region, image, local);
        self.coalesce();
        let mut bounds = self.regions.iter().copied().reduce(Rect::union)?;
        bounds.x += region.x;
        bounds.y += region.y;
        Some(bounds)
    }

    pub fn scroll(&mut self, region: Rect, image: Image<'_>, bounds: Rect) -> Option<CopyRect> {
        let cost = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        if self.cost.merge(bounds.area(), cost) {
            return None;
        }
        let stride = usize::from(self.bounds.width);
        let pitch = usize::from(region.width);
        let offset = usize::from(bounds.y) * stride + usize::from(bounds.x);
        let start = usize::from(bounds.y - region.y) * pitch + usize::from(bounds.x - region.x);
        let search = ScrollSearch {
            region: bounds,
            current: &image.data.as_chunks::<4>().0[start..],
            pitch,
            reference: &self.pixels[offset..],
            stride,
        };
        let (copy, repair) = search.find()?;
        self.regions.clear();
        let crop = bounds.relative_to(region);
        let target = copy.target.relative_to(region);
        if repair {
            self.changed(copy.source, image, target);
        }
        for band in crop.without(target) {
            let source = band.translated(region);
            self.changed(source, image, band);
        }
        self.coalesce();
        Some(copy)
    }

    pub fn commit(&mut self, region: Rect, image: Image<'_>, copy: Option<CopyRect>) {
        if let Some(copy) = copy {
            self.apply_copy(copy);
        }
        for i in 0..self.regions.len() {
            let patch = self.regions[i];
            self.remember(patch.translated(region), image.rows(patch), Source::Desktop);
        }
    }

    fn coalesce(&mut self) {
        let bands = &self.regions;
        if bands.len() < 2 {
            return;
        }
        let bounds = bands.iter().copied().reduce(Rect::union).unwrap();
        let area: usize = bands.iter().map(|rect| rect.area()).sum();
        let saved = bounds.area() - area;
        let headers = (bands.len() - 1) * FrameUpdate::RECTANGLE_HEADER_BYTES;
        if self.cost.merge(saved, headers) {
            self.regions.clear();
            self.regions.push(bounds);
        }
    }

    fn changed(&mut self, region: Rect, image: Image<'_>, crop: Rect) {
        let width = usize::from(crop.width);
        let stride = usize::from(self.bounds.width);
        let x = usize::from(region.x);
        let y = usize::from(region.y);
        let start = y * stride + x;
        for (y, row) in image.rows(crop).enumerate() {
            let offset = start + y * stride;
            let previous = &self.pixels[offset..offset + width];
            let current = row.as_chunks::<4>().0;
            let mut differs = current
                .iter()
                .zip(previous)
                .map(|(&pixel, old)| !old.matches(pixel));
            let Some(first) = differs.clone().position(|changed| changed) else {
                continue;
            };
            let last = differs.rposition(|changed| changed).unwrap() + 1;
            let width = (last - first) as u16;
            let row = Rect::new(crop.x + first as u16, crop.y + y as u16, width, 1);
            self.add_row(row);
        }
    }

    fn add_row(&mut self, row: Rect) {
        if let Some(band) = self.regions.last().copied()
            && band.bottom() == u32::from(row.y)
        {
            let union = band.union(row);
            let extra = union.area() - band.area() - row.area();
            if self.cost.merge(extra, FrameUpdate::RECTANGLE_HEADER_BYTES) {
                *self.regions.last_mut().unwrap() = union;
                return;
            }
        }
        self.regions.push(row);
    }

    pub fn remember<'a>(
        &mut self,
        region: Rect,
        rows: impl Iterator<Item = &'a [u8]>,
        source: Source,
    ) {
        let flag = match source {
            Source::Desktop => ReferencePixel::KNOWN,
            Source::Video => ReferencePixel::KNOWN | ReferencePixel::VIDEO,
        };
        for (row, previous) in rows.zip(self.rows(region)) {
            let source = row.as_chunks::<4>().0;
            for (&pixel, old) in source.iter().zip(previous) {
                let rgb = u32::from_le_bytes(pixel) & 0x00ff_ffff;
                *old = ReferencePixel(rgb | flag);
            }
        }
    }
}
