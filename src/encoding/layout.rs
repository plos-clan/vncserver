use super::Image;
use super::image::Region;
use crate::rect::Rect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Flat,
    Gradient,
    Text,
    Photo,
    Illustration,
}

impl Surface {
    fn classify(image: Image<'_>) -> Self {
        let pairs = image.pairs(1024);
        let samples = pairs.len();
        let flat = pairs.filter(|pair| pair[0][..3] == pair[1][..3]).count();
        if flat * 8 >= samples * 7 {
            Self::Flat
        } else if flat * 4 >= samples {
            Self::Text
        } else {
            Self::Photo
        }
    }

    pub fn motion_bounds(image: Image<'_>, area: Rect) -> Option<Rect> {
        const SPAN: usize = Boundary::STRIDE;
        let step = (area.area() / 1024).isqrt().max(1);
        let texture = Texture::sample::<1>(image, area, step);
        match texture.surface() {
            Surface::Photo => return Self::photo_bounds::<1>(image, area),
            Surface::Text if texture.flat * 3 < texture.samples * 2 => {}
            _ => return None,
        }
        let broad = Texture::sample::<SPAN>(image, area, step);
        if broad.surface() != Surface::Photo {
            return None;
        }
        Self::photo_bounds::<SPAN>(image, area)
    }

    fn photo_bounds<const GAP: usize>(image: Image<'_>, area: Rect) -> Option<Rect> {
        let pitch = image.pitch;
        let left = usize::from(area.x);
        let top = usize::from(area.y);
        let columns = left..area.right() as usize;
        let rows = top..area.bottom() as usize;
        let vertical = columns.map(|x| top * pitch + x);
        let height = rows.len();
        let x = left + Self::margin::<GAP>(image, vertical.clone(), height, pitch)?;
        let right = area.right() as usize;
        let right = right - Self::margin::<GAP>(image, vertical.rev(), height, pitch)?;
        if x >= right {
            return None;
        }
        let width = right - x;
        let horizontal = rows.map(|y| y * pitch + x);
        let y = top + Self::margin::<GAP>(image, horizontal.clone(), width, 1)?;
        let bottom = area.bottom() as usize;
        let bottom = bottom - Self::margin::<GAP>(image, horizontal.rev(), width, 1)?;
        if y >= bottom {
            return None;
        }
        let height = bottom - y;
        Some(Rect::new(x as u16, y as u16, width as u16, height as u16))
    }

    fn margin<const GAP: usize>(
        image: Image<'_>,
        lines: impl Iterator<Item = usize>,
        len: usize,
        step: usize,
    ) -> Option<usize> {
        let samples = len.saturating_sub(GAP);
        let mut background = None;
        for (depth, start) in lines.enumerate() {
            let mut peak = start;
            let mut equal = 0;
            let mut longest = 0;
            let mut run = 0;
            for i in GAP..len {
                let at = start + i * step;
                if image.pixels[at] != image.pixels[at - GAP * step] {
                    run = 0;
                    continue;
                }
                run += 1;
                equal += 1;
                if run > longest {
                    longest = run;
                    peak = at;
                }
            }
            if equal * 2 >= samples || (equal * 4 >= samples && longest * 8 >= samples) {
                if depth == 0 && longest > 0 {
                    background = Some(image.pixels[peak]);
                }
                continue;
            }
            let Some(color) = background else {
                return Some(depth);
            };
            let matches = (0..len).filter(|i| image.pixels[start + i * step] == color);
            if matches.count() * 3 < len {
                return Some(depth);
            }
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Analysis {
    Whole,
    Spatial,
    Multiscale,
}

#[derive(Default)]
struct Texture {
    samples: usize,
    flat: usize,
    edges: usize,
}

impl Texture {
    fn sample<const GAP: usize>(image: Image<'_>, rect: Rect, step: usize) -> Self {
        let mut texture = Self::default();
        for row in image.rows(rect).step_by(step) {
            let pairs = row.iter().zip(row.iter().skip(GAP));
            for (&first, &second) in pairs.step_by(step) {
                let [r, g, b, _] = first;
                let [x, y, z, _] = second;
                let contrast = r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z));
                texture.samples += 1;
                texture.flat += usize::from(contrast == 0);
                texture.edges += usize::from(contrast > 20);
            }
        }
        texture
    }

    fn surface(&self) -> Surface {
        if self.edges == 0 && self.flat < self.samples && self.flat * 2 >= self.samples {
            return Surface::Gradient;
        }
        if self.flat * 8 >= self.samples * 7 {
            return Surface::Flat;
        }
        let smooth = self.edges * 120 < self.samples && self.flat * 3 < self.samples * 2;
        if smooth || self.flat * 4 < self.samples {
            Surface::Photo
        } else {
            Surface::Text
        }
    }
}

struct Boundary {
    gain: i64,
    offset: u16,
    text_first: bool,
}

impl Boundary {
    const STRIDE: usize = 8;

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
        if text.windows(Self::STRIDE).any(|s| sum(s) < 0) {
            return None;
        }
        if photo.windows(Self::STRIDE).any(|s| sum(s) > 0) {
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

    pub fn divide(&mut self, image: Image<'_>, analysis: Analysis) -> &[(Rect, Surface)] {
        let rect = Rect::new(0, 0, image.width, image.height);
        self.zones.clear();
        if analysis == Analysis::Whole {
            self.zones.push((rect, Surface::classify(image)));
            return &self.zones;
        }
        let region = Region { image, rect };
        let texture = Texture::sample::<1>(image, rect, Boundary::STRIDE);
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
                Surface::classify(image)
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
                let inner = Surface::photo_bounds::<1>(image, outer);
                self.trim(index, inner);
            }
        }
        &self.zones
    }

    fn partition(&mut self, region: Region<'_>) {
        if let Some((text, photo)) = self.separate(region) {
            self.zones.push((text, Surface::Text));
            self.zones.push((photo, Surface::Illustration));
        } else {
            self.split(region.image, region.rect);
        }
    }

    fn detect_scaled(&mut self, region: Region<'_>) {
        const GAP: usize = Boundary::STRIDE;
        let Region { image, rect } = region;
        let broad = Texture::sample::<GAP>(image, rect, GAP);
        if broad.flat * 3 >= broad.samples || broad.edges * 8 < broad.samples {
            return;
        }
        self.zones[0].1 = Surface::Photo;
        self.trim(0, Surface::photo_bounds::<GAP>(image, rect));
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

    fn separate(&mut self, region: Region<'_>) -> Option<(Rect, Rect)> {
        let Region { image, rect } = region;
        let step = Boundary::STRIDE;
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
            let texture = Texture::sample::<1>(image, cell, 4);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_blocked_texture_without_including_flat_edges() {
        let bounds = Rect::new(0, 0, 320, 192);
        let photo = Rect::new(8, 5, 304, 182);
        let mut pixels = vec![[0, 0, 0, 255]; bounds.area()];
        for y in photo.y..photo.y + photo.height {
            for x in photo.x..photo.x + photo.width {
                let pos = usize::from(y) * 320 + usize::from(x);
                let color = y.wrapping_mul(61).wrapping_add((x / 2) * 137);
                let [r, g] = color.to_le_bytes();
                pixels[pos] = [r, g, 51, 255];
            }
        }
        let image = Image::new(pixels.as_flattened(), 320, 192).unwrap();
        assert_eq!(Surface::motion_bounds(image, bounds), Some(photo));
        pixels.fill([0, 0, 0, 255]);
        let flat = Image::new(pixels.as_flattened(), 320, 192).unwrap();
        assert_eq!(Surface::motion_bounds(flat, bounds), None);
    }

    #[test]
    fn broad_sampling_is_reserved_for_bandwidth_limited_images() {
        let rect = Rect::new(0, 0, 128, 96);
        let mut pixels = vec![[0; 4]; rect.area()];
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let row = index / usize::from(rect.width);
            let phase = row / Boundary::STRIDE;
            let pair = ((index + phase) / 2) as u32;
            *pixel = pair.wrapping_mul(0x9e37_79b9).to_le_bytes();
        }
        let image = Image::new(pixels.as_flattened(), 128, 96).unwrap();
        let mut layout = Layout::default();
        let spatial = layout.divide(image, Analysis::Spatial);
        assert!(spatial.iter().all(|(_, kind)| *kind == Surface::Text));
        let wide = layout.divide(image, Analysis::Multiscale);
        assert!(wide.iter().any(|(_, kind)| *kind == Surface::Photo));
    }

    #[test]
    fn excludes_dense_marks_on_a_shared_background() {
        let bounds = Rect::new(0, 0, 128, 96);
        let photo = Rect::new(0, 0, 128, 80);
        let mut pixels = vec![[13, 17, 23, 255]; bounds.area()];
        for (i, pixel) in pixels[..photo.area()].iter_mut().enumerate() {
            let hash = (i as u32).wrapping_mul(0x9e37_79b9);
            *pixel = hash.to_le_bytes();
        }
        let (rows, _) = pixels.as_chunks_mut::<128>();
        for row in &mut rows[82..94] {
            for pixel in row.iter_mut().step_by(2) {
                *pixel = [65, 158, 230, 255];
            }
        }
        let image = Image::new(pixels.as_flattened(), 128, 96).unwrap();
        assert_eq!(Surface::photo_bounds::<1>(image, bounds), Some(photo));
    }

    #[test]
    fn keeps_lossy_writes_inside_the_photo() {
        let bounds = Rect::new(0, 0, 640, 480);
        let photo = Rect::new(111, 53, 422, 338);
        let mut pixels = vec![[14, 26, 32, 255]; bounds.area()];
        for y in photo.y..photo.y + photo.height {
            for x in photo.x..photo.x + photo.width {
                let pos = usize::from(y) * 640 + usize::from(x);
                let hash = (pos as u32).wrapping_mul(0x9e37_79b9);
                let [r, g, b, _] = hash.to_le_bytes();
                pixels[pos] = [r, g, b, 255];
            }
        }
        let image = Image::new(pixels.as_flattened(), 640, 480).unwrap();
        let mut layout = Layout::default();
        let zones = layout.divide(image, Analysis::Spatial);
        let mut lossy = 0;
        let mut covered = 0;
        for &(rect, kind) in zones {
            covered += rect.area();
            if matches!(kind, Surface::Photo | Surface::Illustration) {
                assert_eq!(rect.intersect(photo), Some(rect));
                lossy += rect.area();
            }
        }
        assert_eq!(covered, bounds.area());
        assert!(lossy > photo.area() / 2);
    }
}
