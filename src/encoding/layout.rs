use crate::frame::{Image, ImageRegion, Rect};

use super::surface::{Surface, Texture};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Analysis {
    Whole,
    Spatial,
    Multiscale,
}

struct Boundary {
    gain: i64,
    offset: u16,
    text_first: bool,
}

impl Boundary {
    fn detect(profile: &[i32], samples: usize) -> Option<Self> {
        let total: i64 = profile.iter().map(|&n| i64::from(n)).sum();
        let extent = (samples * profile.len()) as i64;
        let mut left = 0;
        let mut best = None;
        let mut score = total.abs() + extent / 9;
        for (i, &value) in profile.iter().enumerate() {
            left += i64::from(value);
            let gain = left.abs() + (total - left).abs();
            if gain <= score || gain < extent / 2 {
                continue;
            }
            score = gain;
            best = Some((i + 1, left > 0));
        }
        let (cut, text_first) = best?;
        let (a, b) = profile.split_at(cut);
        let (text, photo) = if text_first { (a, b) } else { (b, a) };
        let sum = |values: &[i32]| values.iter().sum::<i32>();
        if text.windows(Texture::STRIDE).any(|s| sum(s) < 0) {
            return None;
        }
        if photo.windows(Texture::STRIDE).any(|s| sum(s) > 0) {
            return None;
        }
        let offset = if text_first { cut + 1 } else { cut - 1 };
        if offset == 0 || offset >= profile.len() {
            return None;
        }
        Some(Self {
            gain: score - total.abs(),
            offset: offset as u16,
            text_first,
        })
    }
}

#[derive(Default)]
pub(super) struct Layout {
    zones: Vec<(Rect, Surface)>,
    profile: Vec<i32>,
}

impl Layout {
    const WIDTH: u16 = 64;
    const HEIGHT: u16 = 48;

    pub(super) fn split_zones(
        &mut self,
        image: Image<'_>,
        analysis: Analysis,
    ) -> &[(Rect, Surface)] {
        let region = ImageRegion::from(image);
        let rect = region.rect;
        self.zones.clear();
        if analysis == Analysis::Whole {
            self.zones.push((rect, Surface::classify(region)));
            return &self.zones;
        }
        let texture = Texture::sample::<1>(region, Texture::STRIDE);
        let large = rect.width >= Self::WIDTH && rect.height >= Self::HEIGHT;
        let range = texture.samples * 2..=texture.samples * 9;
        let mixed = large && range.contains(&(texture.flat * 10));
        if mixed && texture.edges * 120 >= texture.samples {
            self.partition(region);
        }
        if self.zones.is_empty() {
            let kind = if large {
                texture.surface()
            } else {
                Surface::classify(region)
            };
            self.zones.push((rect, kind));
        }
        let ambiguous = mixed && texture.flat * 3 < texture.samples * 2;
        let uniform = matches!(self.zones.as_slice(), [(_, Surface::Text)]);
        if analysis == Analysis::Multiscale && ambiguous && uniform {
            self.detect_scaled(region);
            return &self.zones;
        }
        for index in 0..self.zones.len() {
            let (outer, kind) = self.zones[index];
            if matches!(kind, Surface::Photo | Surface::Illustration) {
                let area = ImageRegion { image, rect: outer };
                let inner = Surface::photo_bounds::<1>(area);
                self.trim(index, inner);
            }
        }
        &self.zones
    }

    fn partition(&mut self, region: ImageRegion<'_>) {
        if let Some((text, photo)) = self.separate(region) {
            self.zones.push((text, Surface::Text));
            self.zones.push((photo, Surface::Illustration));
        } else {
            self.split(region.image, region.rect);
        }
    }

    fn detect_scaled(&mut self, region: ImageRegion<'_>) {
        const GAP: usize = Texture::STRIDE;
        let broad = Texture::sample::<GAP>(region, GAP);
        if broad.flat * 3 >= broad.samples || broad.edges * 8 < broad.samples {
            return;
        }
        self.zones[0].1 = Surface::Photo;
        self.trim(0, Surface::photo_bounds::<GAP>(region));
    }

    fn trim(&mut self, index: usize, bounds: Option<Rect>) {
        let (outer, kind) = &mut self.zones[index];
        let Some(inner) = bounds else {
            *kind = Surface::Text;
            return;
        };
        if *outer != inner {
            let rest = std::mem::replace(outer, inner).without(inner);
            self.zones.extend(rest.map(|edge| (edge, Surface::Text)));
        }
    }

    fn separate(&mut self, region: ImageRegion<'_>) -> Option<(Rect, Rect)> {
        let ImageRegion { image, rect } = region;
        let step = Texture::STRIDE;
        let w = usize::from(rect.width);
        let h = usize::from(rect.height);
        let horizontal = (w - 1).div_ceil(step);
        self.profile.clear();
        self.profile.reserve(w + h);
        for row in image.rows(rect) {
            let pairs = row.array_windows::<2>().step_by(step);
            let flat = pairs.filter(|[a, b]| a[..3] == b[..3]).count();
            self.profile.push(2 * flat as i32 - horizontal as i32);
        }
        self.profile.resize(h + w, 0);
        let (rows, columns) = self.profile.split_at_mut(h);
        let below = image.rows(rect).skip(1).step_by(step);
        for (a, b) in image.rows(rect).step_by(step).zip(below) {
            for (score, (top, bottom)) in columns.iter_mut().zip(a.iter().zip(b)) {
                *score += if top[..3] == bottom[..3] { 1 } else { -1 };
            }
        }
        let x = Boundary::detect(columns, (h - 1).div_ceil(step));
        let y = Boundary::detect(rows, horizontal);
        let (mut first, mut last) = (rect, rect);
        let vertical = x
            .as_ref()
            .is_some_and(|x| y.as_ref().is_none_or(|y| x.gain > y.gain));
        let text_first = if vertical {
            let edge = x?;
            first.width = edge.offset;
            last.width -= edge.offset;
            last.x += edge.offset;
            edge.text_first
        } else {
            let edge = y?;
            first.height = edge.offset;
            last.height -= edge.offset;
            last.y += edge.offset;
            edge.text_first
        };
        Some(if text_first {
            (first, last)
        } else {
            (last, first)
        })
    }

    fn split(&mut self, image: Image<'_>, rect: Rect) {
        let cells = rect.tiles(Self::WIDTH, Self::HEIGHT);
        let limit = (2 * cells.len().isqrt()).max(4);
        let mut run: Option<(Rect, Surface)> = None;
        for cell in cells {
            let region = ImageRegion { image, rect: cell };
            let texture = Texture::sample::<1>(region, 4);
            let surface = if texture.flat * 2 < texture.samples {
                Surface::Photo
            } else {
                Surface::Text
            };
            if let Some((span, kind)) = &mut run
                && span.y == cell.y
                && *kind == surface
            {
                span.width += cell.width;
                continue;
            }
            if let Some((span, kind)) = run.replace((cell, surface)) {
                self.merge(span, kind);
            }
            if self.zones.len() > limit {
                break;
            }
        }
        if let Some((span, kind)) = run {
            self.merge(span, kind);
        }
        if self.zones.len() > limit {
            self.zones.clear();
        }
    }

    fn merge(&mut self, span: Rect, kind: Surface) {
        let above = self.zones.iter_mut().rev().find(|(zone, surface)| {
            let aligned = zone.x == span.x && zone.width == span.width;
            aligned && *surface == kind && zone.bottom() == u32::from(span.y)
        });
        if let Some((zone, _)) = above {
            zone.height += span.height;
        } else {
            self.zones.push((span, kind));
        }
    }
}
