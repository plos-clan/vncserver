use std::ops::Range;
use wide::u32x16;

use super::{ReferencePixel, Scan};
use crate::encoding::Fidelity;
use crate::frame::{Areas, Columns, MAX_DAMAGE, Rect, Rgba};

const BLOCK: usize = u16::BITS as usize;
const SIDE: usize = BLOCK / 4;

type Block<T> = [T; BLOCK];

#[derive(Default, Clone, Copy)]
struct Line {
    dirty: u16,
    moving: u16,
}

#[derive(Default, Clone, Copy)]
struct Cell {
    x: u16,
    y: u16,
    count: u16,
    missing: u16,
    lines: [Line; BLOCK],
}

impl Cell {
    fn stripes(&self, islands: &mut Areas, x: usize, y: usize) {
        if usize::from(self.count) > BLOCK * (BLOCK - 1) {
            return;
        }
        let active = self.lines.iter().fold(0, |mask, line| mask | line.moving);
        let mut fixed = u32::from(!active);
        while fixed != 0 {
            let first = fixed.trailing_zeros();
            let len = (fixed >> first).trailing_ones();
            let column = x as u16 + first as u16;
            let stripe = Rect::new(column, y as u16, len as u16, BLOCK as u16);
            DamageMap::island(islands, stripe);
            fixed &= u32::MAX << (first + len);
        }
    }

    fn compare(&mut self, row: usize, src: &Block<Rgba>, old: &Block<ReferencePixel>) {
        let previous = u32x16::from_array(old.map(|p| p.0));
        let source = u32x16::from_array(src.map(u32::from_le_bytes));
        let diff = previous ^ (source | ReferencePixel::KNOWN);
        let mismatch = diff & ReferencePixel::SOURCE;
        let changed = mismatch.simd_ne(0).to_bitmask() as u16;
        let mut dirty = changed;
        let mut moving = changed;
        if changed != u16::MAX {
            let quality = previous & ReferencePixel::KNOWN;
            let valid = quality | ReferencePixel::LOSSY;
            let lost = valid.simd_ne(ReferencePixel::KNOWN).to_bitmask() as u16;
            let video = quality.simd_eq(Fidelity::Video as u32);
            dirty |= lost;
            moving |= video.to_bitmask() as u16;
            if lost != 0 {
                let missing = quality.simd_eq(ReferencePixel::MISSING_VIDEO);
                let retry = missing.to_bitmask() as u16 & !changed;
                self.missing += retry.count_ones() as u16;
                moving |= retry;
            }
        }
        self.lines[row % BLOCK] = Line { dirty, moving };
        self.count += changed.count_ones() as u16;
        self.x |= dirty;
        self.y |= u16::from(dirty != 0) << (row % BLOCK);
    }
}

pub(in crate::server) struct Zone {
    pub(in crate::server) rect: Rect,
    pub(in crate::server) changed: usize,
    pub(in crate::server) missing: usize,
    pub(in crate::server) continuous: bool,
    pub(in crate::server) isolated: bool,
}

struct Axis {
    start: u16,
    length: u16,
    gap: Option<(u16, u16)>,
    solid: bool,
}

impl Axis {
    fn project(offset: u16, bits: &[u16]) -> Option<Self> {
        let first = bits.iter().position(|&n| n != 0)?;
        let last = bits.iter().rposition(|&n| n != 0)?;
        let mut longest = Columns::LANES.div_ceil(BLOCK) - 1;
        let mut gap = None;
        let mut begin = first;
        let mut occupied = 0;
        for (i, &mask) in bits.iter().enumerate().take(last + 1).skip(first) {
            if mask == 0 {
                continue;
            }
            if i - begin > longest {
                longest = i - begin;
                gap = Some((begin as u16, i as u16));
            }
            occupied += mask.count_ones() as usize;
            begin = i + 1;
        }
        let base = usize::from(offset);
        let start = (base + first) * BLOCK + bits[first].trailing_zeros() as usize;
        let end = (base + last + 1) * BLOCK - bits[last].leading_zeros() as usize;
        Some(Self {
            start: start as u16,
            length: (end - start) as u16,
            gap,
            solid: end - start == occupied,
        })
    }
}

#[derive(Default)]
pub(in crate::server) struct DamageMap {
    cells: Vec<Cell>,
    pitch: usize,
    stack: Vec<Rect>,
    columns: Vec<u16>,
    rows: Vec<u16>,
}

impl DamageMap {
    pub(in crate::server) fn detect(&mut self, scan: &Scan<'_>) {
        let area = scan.region;
        let width = usize::from(area.width);
        let height = usize::from(area.height);
        let pitch = width.div_ceil(BLOCK);
        let rows = height.div_ceil(BLOCK);
        self.pitch = pitch;
        self.stack.clear();
        self.stack.push(Rect::new(0, 0, pitch as u16, rows as u16));
        self.cells.clear();
        self.cells.resize(pitch * rows, Cell::default());
        let stride = usize::from(scan.delta.bounds.width);
        let start = usize::from(area.y) * stride + usize::from(area.x);
        let previous = scan.previous[start..].chunks(stride);
        let local = Rect::new(0, 0, area.width, area.height);
        let lines = scan.image.rows(local).zip(previous);
        for (y, (pixels, old)) in lines.enumerate() {
            let line = (y / BLOCK) * pitch;
            let cells = &mut self.cells[line..line + pitch];
            let (pixels, tail) = pixels.as_chunks::<BLOCK>();
            let (prior, rest) = old[..width].as_chunks::<BLOCK>();
            let pairs = pixels.iter().zip(prior);
            for (cell, (src, reference)) in cells.iter_mut().zip(pairs) {
                cell.compare(y, src, reference);
            }
            if !tail.is_empty() {
                let mut src = [[0; 4]; BLOCK];
                let mut prior = [ReferencePixel(ReferencePixel::KNOWN); BLOCK];
                src[..tail.len()].copy_from_slice(tail);
                prior[..rest.len()].copy_from_slice(rest);
                cells[pitch - 1].compare(y, &src, &prior);
            }
        }
    }

    pub(super) fn spans(&self, area: Rect) -> impl Iterator<Item = Rect> + '_ {
        let first = usize::from(area.x) / BLOCK;
        let last = (area.right() as usize).div_ceil(BLOCK);
        (area.y..area.y + area.height).filter_map(move |row| {
            let y = usize::from(row);
            let base = y / BLOCK * self.pitch;
            let cells = &self.cells[base + first..base + last];
            let mut masks = cells.iter().map(|c| c.lines[y % BLOCK].dirty);
            let a = masks.clone().position(|n| n != 0)?;
            let b = masks.rposition(|n| n != 0)?;
            let start = cells[a].lines[y % BLOCK].dirty.trailing_zeros() as usize;
            let x = (first + a) * BLOCK + start;
            let unused = cells[b].lines[y % BLOCK].dirty.leading_zeros() as usize;
            let end = (first + b + 1) * BLOCK - unused;
            Some(Rect::new(x as u16, row, (end - x) as u16, 1))
        })
    }

    fn line(&self, x: usize, y: usize) -> u16 {
        let cell = &self.cells[y / BLOCK * self.pitch + x / BLOCK];
        cell.lines[y % BLOCK].moving
    }

    fn extend_edges(
        span: Range<usize>,
        lines: Range<usize>,
        bounds: Range<usize>,
        fixed: impl Fn(usize, usize) -> bool,
    ) -> Range<usize> {
        let mut result = span.clone();
        let start = bounds.start.max(span.start.saturating_sub(BLOCK - 1));
        let end = bounds.end.min(span.end + BLOCK - 1);
        for line in lines {
            let stable = |&at: &usize| fixed(at, line);
            if result.start > start && fixed(span.start, line) {
                let before = (start..span.start).rev().take_while(stable).count();
                result.start = result.start.min(span.start - before);
            }
            if result.end < end && fixed(span.end - 1, line) {
                let after = (span.end..end).take_while(stable).count();
                result.end = result.end.max(span.end + after);
            }
            if result.start == start && result.end == end {
                break;
            }
        }
        result
    }

    fn expand(&self, rect: Rect, bounds: Rect) -> Rect {
        let columns = usize::from(rect.x)..rect.right() as usize;
        let rows = usize::from(rect.y)..rect.bottom() as usize;
        let width = usize::from(bounds.x)..bounds.right() as usize;
        let height = usize::from(bounds.y)..bounds.bottom() as usize;
        let fixed = |x: usize, y: usize| self.line(x, y) & (1 << (x % BLOCK)) == 0;
        let x = Self::extend_edges(columns.clone(), rows.clone(), width, fixed);
        let y = Self::extend_edges(rows, columns, height, |y, x| fixed(x, y));
        Rect::new(
            x.start as u16,
            y.start as u16,
            x.len() as u16,
            y.len() as u16,
        )
    }

    pub(in crate::server) fn protect(&self, bounds: Rect) -> Option<Areas> {
        let mut islands = Areas::new();
        for y in usize::from(bounds.y)..bounds.bottom() as usize {
            self.protect_row(bounds, y, &mut islands);
        }
        let mut covered = 0;
        for rect in &mut islands {
            *rect = self.expand(*rect, bounds);
            covered += rect.area();
        }
        (covered <= bounds.area() / 8).then_some(islands)
    }

    fn protect_row(&self, bounds: Rect, y: usize, islands: &mut Areas) {
        let left = usize::from(bounds.x);
        let right = bounds.right() as usize;
        let bottom = bounds.bottom() as usize;
        let offset = y - usize::from(bounds.y);
        let scan = offset.is_multiple_of(SIDE / 2) && y + SIDE <= bottom;
        let stripe = y.is_multiple_of(BLOCK) && y + BLOCK <= bottom;
        let start = y / BLOCK * self.pitch;
        let mut carry = 0;
        for column in left / BLOCK..right.div_ceil(BLOCK) {
            let x = column * BLOCK;
            let whole = x >= left && x + BLOCK <= right;
            let cell = &self.cells[start + column];
            let row = cell.lines[y % BLOCK].moving;
            if whole && row == 0 {
                let line = Rect::new(x as u16, y as u16, BLOCK as u16, 1);
                Self::island(islands, line);
            }
            if whole && stripe {
                cell.stripes(islands, x, y);
            }
            if !scan {
                continue;
            }
            let bits = (y + 1..y + SIDE).fold(row, |n, i| n | self.line(x, i));
            let skip = left.saturating_sub(x);
            let end = (right - x).min(BLOCK);
            let mask = (1u32 << end) - (1u32 << skip);
            let free = !u32::from(bits) & mask;
            let joined = (free << BLOCK) | carry;
            Self::runs(islands, x, y, joined);
            carry = free;
        }
    }

    fn runs(islands: &mut Areas, x: usize, y: usize, free: u32) {
        let pairs = free & (free >> 1);
        let mut starts = pairs & (pairs >> 2);
        let keep = (1 << (BLOCK - SIDE + 1)) - 1;
        starts &= !keep;
        while starts != 0 {
            let first = starts.trailing_zeros();
            let count = (starts >> first).trailing_ones();
            let left = x + first as usize - BLOCK;
            let width = count as u16 + SIDE as u16 - 1;
            let rect = Rect::new(left as u16, y as u16, width, SIDE as u16);
            Self::island(islands, rect);
            starts &= u32::MAX << (first + count);
        }
    }

    fn island(islands: &mut Areas, seed: Rect) {
        let touches = |rect: &&mut Rect| {
            rect.bottom() >= u32::from(seed.y)
                && rect.right() >= u32::from(seed.x)
                && seed.right() >= u32::from(rect.x)
        };
        if let Some(area) = islands.iter_mut().rev().find(touches) {
            *area = area.union(seed);
        } else if islands.len() < MAX_DAMAGE {
            islands.push(seed);
        } else {
            let nearest = islands
                .iter_mut()
                .min_by_key(|r| r.union(seed).area() - r.area());
            let area = nearest.unwrap();
            *area = area.union(seed);
        }
    }

    fn project(&mut self, area: Rect) -> Option<Zone> {
        let w = usize::from(area.width);
        let h = usize::from(area.height);
        self.columns.clear();
        self.columns.resize(w, 0);
        self.rows.clear();
        let offset = usize::from(area.y) * self.pitch + usize::from(area.x);
        let lines = self.cells[offset..].chunks(self.pitch).take(h);
        let mut count = 0;
        let mut missing = 0;
        for line in lines {
            let mut row = 0;
            for (column, cell) in self.columns.iter_mut().zip(line) {
                *column |= cell.x;
                row |= cell.y;
                count += usize::from(cell.count);
                missing += usize::from(cell.missing);
            }
            self.rows.push(row);
        }
        let x = Axis::project(area.x, &self.columns)?;
        let y = Axis::project(area.y, &self.rows)?;
        if let Some((left, right)) = x.gap {
            let tail = Rect {
                x: area.x + right,
                width: area.width - right,
                ..area
            };
            self.stack.push(tail);
            self.stack.push(Rect {
                width: left,
                ..area
            });
            return None;
        }
        if let Some((top, bottom)) = y.gap {
            let tail = Rect {
                y: area.y + bottom,
                height: area.height - bottom,
                ..area
            };
            self.stack.push(tail);
            self.stack.push(Rect {
                height: top,
                ..area
            });
            return None;
        }
        let rect = Rect::new(x.start, y.start, x.length, y.length);
        Some(Zone {
            rect,
            changed: count,
            missing,
            continuous: x.solid && y.solid,
            isolated: w * h == self.cells.len(),
        })
    }
}

impl Iterator for DamageMap {
    type Item = Zone;
    fn next(&mut self) -> Option<Zone> {
        while let Some(area) = self.stack.pop() {
            if let Some(zone) = self.project(area) {
                return Some(zone);
            }
        }
        None
    }
}
