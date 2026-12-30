use super::ReferencePixel;
use crate::frame::{Columns, Rect};

pub(super) const ANCHOR: usize = 8;
const GRID: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(in crate::server) struct CopyRect {
    pub(in crate::server) source: Rect,
    pub(in crate::server) target: Rect,
}

#[derive(Default)]
struct Errors {
    changed: usize,
    residual: usize,
    invalid: u32,
}

impl Errors {
    fn compare(
        &mut self,
        current: &[[u8; 4]],
        source: &[ReferencePixel],
        old: &[ReferencePixel],
    ) -> bool {
        let mut residual = 0_u32;
        let mut changed = 0_u32;
        let mut invalid = 0;
        for ((&pixel, src), dst) in current.iter().zip(source).zip(old) {
            residual += u32::from(!src.reusable(pixel));
            changed += u32::from(!dst.matches(pixel));
            invalid |= (src.0 ^ ReferencePixel::KNOWN) & !ReferencePixel::RGB;
        }
        self.residual += residual as usize;
        self.changed += changed as usize;
        self.invalid |= invalid;
        residual != 0
    }
}

#[derive(Clone, Copy)]
pub(super) struct Anchor {
    score: u16,
    x: usize,
    y: usize,
    pixels: [[u8; 4]; ANCHOR],
}

impl Anchor {
    pub(super) fn contrast(pixels: &[[u8; 4]]) -> u16 {
        let mut score = 0;
        for &[a, next] in pixels.array_windows::<2>() {
            let [r, g, b, _] = a;
            let [red, green, blue, _] = next;
            let edge = r.abs_diff(red).max(g.abs_diff(green)).max(b.abs_diff(blue));
            score += u16::from(edge);
        }
        score
    }

    fn positions(center: usize, extent: usize) -> impl Iterator<Item = usize> {
        (1..=extent / 2).flat_map(move |distance| {
            let left = center.checked_sub(distance);
            let right = center + distance;
            [left, (right < extent).then_some(right)]
                .into_iter()
                .flatten()
        })
    }
}

pub(super) struct ScrollSearch<'a> {
    pub(super) region: Rect,
    pub(super) current: &'a [[u8; 4]],
    pub(super) pitch: usize,
    pub(super) reference: &'a [ReferencePixel],
    pub(super) stride: usize,
}

impl ScrollSearch<'_> {
    pub(super) fn candidate(&self) -> Option<CopyRect> {
        let width = usize::from(self.region.width);
        let height = usize::from(self.region.height);
        let span = width.checked_sub(ANCHOR)?;
        let mut anchors: [Option<Anchor>; 4] = [None; 4];
        for index in 0..GRID * GRID {
            let (row, col) = (index / GRID, index % GRID);
            let x = Self::sample(span, col, row);
            let y = Self::sample(height - 1, row, col);
            let start = y * self.pitch + x;
            let block = &self.current[start..start + ANCHOR];
            let offset = y * self.stride + x;
            let previous = &self.reference[offset..offset + ANCHOR];
            let differs = previous
                .iter()
                .zip(block)
                .any(|(old, &pixel)| !old.matches(pixel));
            if !differs {
                continue;
            }
            let score = Anchor::contrast(block);
            if score == 0 {
                continue;
            }
            let quadrant = 2 * (row / (GRID / 2)) + col / (GRID / 2);
            let slot = &mut anchors[quadrant];
            if slot.is_some_and(|a| a.score >= score) {
                continue;
            }
            let pixels = block.try_into().unwrap();
            let anchor = Anchor {
                score,
                x,
                y,
                pixels,
            };
            *slot = Some(anchor);
        }
        self.best_copy(&mut anchors)
    }

    fn sample(span: usize, band: usize, within: usize) -> usize {
        let middle = span - 2 * (span / 4);
        span / 4 + (band * GRID + within) * middle / (GRID * GRID)
    }

    fn best_copy(&self, anchors: &mut [Option<Anchor>]) -> Option<CopyRect> {
        anchors.sort_unstable_by_key(|a| std::cmp::Reverse(a.as_ref().map(|a| a.score)));
        let width = usize::from(self.region.width) - ANCHOR + 1;
        let height = usize::from(self.region.height);
        let mut best = None;
        let mut minimum = usize::MAX;
        let candidates = anchors.iter().flatten().flat_map(|anchor| {
            let vertical = Anchor::positions(anchor.y, height).map(|y| [anchor.x, y]);
            let horizontal = Anchor::positions(anchor.x, width).map(|x| [x, anchor.y]);
            vertical.chain(horizontal).map(move |pos| (anchor, pos))
        });
        for (anchor, position) in candidates {
            if !self.matches(anchor, position) {
                continue;
            }
            let score = self.error(anchor, position, minimum);
            if score >= minimum {
                continue;
            }
            minimum = score;
            best = Some((anchor, position));
            if minimum == 0 {
                break;
            }
        }
        let (anchor, position) = best?;
        self.overlap(anchor, position)
    }

    fn matches(&self, anchor: &Anchor, [x, y]: [usize; 2]) -> bool {
        let start = y * self.stride + x;
        self.reference[start..]
            .iter()
            .zip(&anchor.pixels)
            .all(|(old, &pixel)| old.reusable(pixel))
    }

    fn error(&self, anchor: &Anchor, [x, y]: [usize; 2], limit: usize) -> usize {
        let width = usize::from(self.region.width);
        let height = usize::from(self.region.height);
        let mut error = 0;
        for i in 0..GRID * GRID {
            let u = width / 4 + (i % GRID) * width / (2 * GRID);
            let v = height / 4 + (i / GRID) * height / (2 * GRID);
            let prev_x = (u + x).wrapping_sub(anchor.x);
            let prev_y = (v + y).wrapping_sub(anchor.y);
            if prev_x >= width || prev_y >= height {
                error += 1;
                continue;
            }
            let old = self.reference[prev_y * self.stride + prev_x];
            error += usize::from(!old.matches(self.current[v * self.pitch + u]));
            if error >= limit {
                break;
            }
        }
        error
    }

    fn overlap(&self, anchor: &Anchor, [x, y]: [usize; 2]) -> Option<CopyRect> {
        let dx = x.abs_diff(anchor.x) as u16;
        let dy = y.abs_diff(anchor.y) as u16;
        let width = self.region.width - dx;
        let height = self.region.height - dy;
        let overlap = usize::from(width) * usize::from(height);
        if overlap <= self.region.area() / 2 {
            return None;
        }
        let sx = x.saturating_sub(anchor.x);
        let sy = y.saturating_sub(anchor.y);
        let tx = anchor.x.saturating_sub(x);
        let ty = anchor.y.saturating_sub(y);
        let position = |x, y| {
            Rect::new(
                self.region.x + x as u16,
                self.region.y + y as u16,
                width,
                height,
            )
        };
        Some(CopyRect {
            source: position(sx, sy),
            target: position(tx, ty),
        })
    }

    pub(super) fn exact(&self, copy: CopyRect) -> Option<CopyRect> {
        let source = copy.source.relative_to(self.region);
        let target = copy.target.relative_to(self.region);
        let from = usize::from(source.y) * self.stride + usize::from(source.x);
        let to = usize::from(target.y) * self.pitch + usize::from(target.x);
        let width = usize::from(target.width);
        let current = self.current[to..].chunks(self.pitch);
        let reference = self.reference[from..].chunks(self.stride);
        let lines = reference.zip(current).take(usize::from(target.height));
        for (old, row) in lines {
            if !ReferencePixel::identical(&old[..width], &row[..width]) {
                return None;
            }
        }
        Some(copy)
    }

    pub(super) fn find(&self, copy: CopyRect) -> Option<(CopyRect, Columns)> {
        let source = copy.source.relative_to(self.region);
        let target = copy.target.relative_to(self.region);
        let sx = usize::from(source.x);
        let sy = usize::from(source.y);
        let tx = usize::from(target.x);
        let ty = usize::from(target.y);
        let width = usize::from(target.width);
        let overlap = target.area();
        let mut columns = Columns::new(width);
        let mut errors = Errors::default();
        for row in 0..usize::from(target.height) {
            let from = (sy + row) * self.stride + sx;
            let to = (ty + row) * self.stride + tx;
            let start = (ty + row) * self.pitch + tx;
            let pixels = self.current[start..start + width].chunks(Columns::LANES);
            let source = self.reference[from..from + width].chunks(Columns::LANES);
            let old = self.reference[to..to + width].chunks(Columns::LANES);
            let blocks = pixels.zip(source).zip(old);
            for (mark, ((current, src), dst)) in columns.occupied.iter_mut().zip(blocks) {
                *mark |= errors.compare(current, src, dst);
            }
            if errors.invalid != 0 || errors.residual > overlap / 8 {
                return None;
            }
        }
        if errors.changed <= errors.residual * 2 {
            return None;
        }
        Some((copy, columns))
    }
}
