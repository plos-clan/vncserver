mod cost;
mod map;
mod scan;
mod scroll;

use cost::Cost;
use map::DamageMap;
use smallvec::SmallVec;
use std::time::{Duration, Instant};

use super::update::Write;
use crate::frame::{Areas, Merge, Rect, Rgba, Snapshot};

pub(super) use map::Zone;
pub(super) use scan::Scan;
pub(super) use scroll::CopyRect;

use crate::encoding::Fidelity;

#[derive(Clone, Copy, Default)]
struct ReferencePixel(u32);

impl ReferencePixel {
    const RGB: u32 = 0x00ff_ffff;
    const KNOWN: u32 = Fidelity::Exact as u32;
    const LOSSY: u32 = Self::KNOWN ^ Fidelity::Video as u32;
    const MISSING_VIDEO: u32 = 0x0300_0000;
    const SOURCE: u32 = Self::RGB | (1 << 24);

    fn new(pixel: Rgba, fidelity: Fidelity) -> Self {
        let rgb = u32::from_le_bytes(pixel) & Self::RGB;
        Self(rgb | fidelity as u32)
    }

    fn forget(&mut self) {
        let quality = self.0 & Self::KNOWN;
        let video = quality == Fidelity::Video as u32 || quality == Self::MISSING_VIDEO;
        self.0 &= if video {
            Self::RGB | Self::MISSING_VIDEO
        } else {
            Self::SOURCE
        };
    }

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

pub(super) struct Delta {
    pub(super) bounds: Rect,
    pixels: Option<Box<[ReferencePixel]>>,
    repairs: SmallVec<[Repair; 4]>,
    pub(super) cost: Cost,
    pub(super) patches: Cost,
    pub(super) photos: Cost,
    pub(super) refinement: Cost,
}

impl Delta {
    pub(super) fn new(bounds: Rect) -> Self {
        Self {
            bounds,
            pixels: None,
            repairs: SmallVec::new(),
            cost: Cost::default(),
            patches: Cost::default(),
            photos: Cost::default(),
            refinement: Cost::default(),
        }
    }

    pub(super) fn commit(
        &mut self,
        src: &Snapshot,
        writes: impl Iterator<Item = Write> + Clone,
    ) -> std::io::Result<Areas> {
        let mut debt = Areas::new();
        if self.pixels.is_none() && self.initialize(src, writes.clone())? {
            return Ok(debt);
        }
        for write in writes {
            let (source, rect, quality) = match write {
                Write::Copy(copy) => {
                    self.apply_copy(&copy);
                    continue;
                }
                Write::Paint(source, target, quality) => (source, target, quality),
            };
            let image = source.image(src)?;
            let tile = rect.relative_to(source.rect);
            self.remember(rect, image.rows(tile), quality);
            if quality == Fidelity::Exact {
                debt.subtract(rect);
            } else {
                debt.add(rect);
            }
        }
        Ok(debt)
    }

    fn initialize(
        &mut self,
        src: &Snapshot,
        mut writes: impl Iterator<Item = Write>,
    ) -> std::io::Result<bool> {
        let Some(Write::Paint(source, first, Fidelity::Exact)) = writes.next() else {
            return Ok(false);
        };
        if source.rect != self.bounds {
            return Ok(false);
        }
        let mut coverage = smallvec::smallvec![first];
        for write in writes {
            let Write::Paint(next, rect, Fidelity::Exact) = write else {
                return Ok(false);
            };
            if next != source {
                return Ok(false);
            }
            coverage.add(rect);
        }
        if !coverage.covers(self.bounds) {
            return Ok(false);
        }
        let image = source.image(src)?;
        let exact = |&pixel| ReferencePixel::new(pixel, Fidelity::Exact);
        self.pixels = Some(image.pixels.iter().map(exact).collect());
        Ok(true)
    }

    pub(super) fn forget(&mut self, region: Rect) {
        if self.pixels.is_none() {
            return;
        }
        let Some(rect) = region.intersect(self.bounds) else {
            return;
        };
        self.settle(rect);
        self.rows(rect).flatten().for_each(ReferencePixel::forget);
    }

    fn rows(&mut self, rect: Rect) -> impl Iterator<Item = &mut [ReferencePixel]> {
        let stride = usize::from(self.bounds.width);
        let start = rect.offset(stride);
        let pixels = self.pixels.get_or_insert_with(|| {
            vec![ReferencePixel::default(); self.bounds.area()].into_boxed_slice()
        });
        pixels[start..]
            .chunks_mut(stride)
            .take(usize::from(rect.height))
            .map(move |row| &mut row[..usize::from(rect.width)])
    }

    fn apply_copy(&mut self, copy: &CopyRect) {
        let target = copy.target;
        self.settle(target);
        let Some(pixels) = self.pixels.as_deref_mut() else {
            return;
        };
        let stride = usize::from(self.bounds.width);
        let offset = |x, y| usize::from(y) * stride + usize::from(x);
        let from = offset(copy.source.x, copy.source.y);
        let to = offset(target.x, target.y);
        let width = usize::from(target.width);
        if width == stride {
            pixels.copy_within(from..from + target.area(), to);
            return;
        }
        let height = usize::from(target.height);
        let copy_row = |y: usize| {
            let row = y * stride;
            pixels.copy_within(from + row..from + row + width, to + row);
        };
        if target.y > copy.source.y {
            (0..height).rev().for_each(copy_row);
        } else {
            (0..height).for_each(copy_row);
        }
    }

    pub(super) fn deadline(&self, viewport: Rect) -> Option<Instant> {
        let visible = |area: &Rect| area.intersect(viewport).is_some();
        self.repairs
            .iter()
            .filter(|repair| repair.regions.iter().any(visible))
            .map(|repair| repair.due)
            .min()
    }

    pub(super) fn collect_due(&self, view: Rect, budget: usize, output: &mut Vec<Rect>) {
        let now = Instant::now();
        for repair in self.repairs.iter().filter(|r| r.due <= now) {
            let visible = repair.regions.iter().filter_map(|r| r.intersect(view));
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

    pub(super) fn refine(&mut self, regions: Areas, delay: Duration) {
        if regions.is_empty() {
            return;
        }
        let due = Instant::now() + delay;
        self.repairs.push(Repair { regions, due });
    }

    pub(super) fn remember<'a>(
        &mut self,
        region: Rect,
        rows: impl Iterator<Item = &'a [Rgba]>,
        fidelity: Fidelity,
    ) {
        for (row, previous) in rows.zip(self.rows(region)) {
            for (&pixel, old) in row.iter().zip(previous) {
                *old = ReferencePixel::new(pixel, fidelity);
            }
        }
        self.settle(region);
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub(super) map: DamageMap,
    pub(super) original: Vec<Rect>,
    pub(super) patches: Vec<Rect>,
    pub(super) copies: Vec<CopyRect>,
}
