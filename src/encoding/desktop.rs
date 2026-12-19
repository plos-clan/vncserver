use super::Image;
use super::common::ColorTable;
use crate::rect::Rect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Flat,
    Gradient,
    Text,
    Photo,
}

impl Surface {
    pub fn sample(image: Image<'_>, rect: Rect) -> Self {
        let step = (rect.area() / 1024).isqrt().max(1);
        Texture::sample(image, rect, step).surface()
    }

    pub fn classify(image: Image<'_>) -> Self {
        let pixels = image.data.as_chunks::<4>().0;
        let step = pixels.len().div_ceil(1024) | 1;
        let pairs = pixels.windows(2).step_by(step);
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
}

#[derive(Default)]
pub(super) struct Layout {
    zones: Vec<(Rect, Surface)>,
}

#[derive(Default)]
struct Texture {
    samples: usize,
    flat: usize,
    edges: usize,
}

impl Texture {
    fn sample(image: Image<'_>, rect: Rect, step: usize) -> Self {
        let mut texture = Self::default();
        for row in image.rows(rect).step_by(step) {
            let pixels = row.as_chunks::<4>().0;
            for pair in pixels.windows(2).step_by(step) {
                let [r, g, b, _] = pair[0];
                let [x, y, z, _] = pair[1];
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

impl Layout {
    const WIDTH: u16 = 64;
    const HEIGHT: u16 = 48;

    pub fn divide(&mut self, image: Image<'_>, rect: Rect, partition: bool) -> &[(Rect, Surface)] {
        self.zones.clear();
        if !partition || rect.width < Self::WIDTH || rect.height < Self::HEIGHT {
            let full = rect.width == image.width && rect.height == image.height;
            let surface = if full {
                Surface::classify(image)
            } else {
                Surface::sample(image, rect)
            };
            self.zones.push((rect, surface));
            return &self.zones;
        }
        let texture = Texture::sample(image, rect, 8);
        let surface = texture.surface();
        let mixed = texture.flat * 5 >= texture.samples && texture.flat * 10 <= texture.samples * 9;
        if mixed && texture.edges * 120 >= texture.samples {
            self.split(image, rect);
        }
        if self.zones.is_empty() {
            self.zones.push((rect, surface));
        }
        &self.zones
    }

    fn split(&mut self, image: Image<'_>, rect: Rect) {
        let cells = rect.tiles(Self::WIDTH, Self::HEIGHT);
        let limit = cells.len().isqrt().max(4);
        let mut run: Option<(Rect, Surface)> = None;
        for cell in cells {
            let texture = Texture::sample(image, cell, 4);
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

#[derive(Default, Clone, Copy)]
struct Sample {
    mapped: [u8; 4],
    count: u32,
    solid: bool,
}

impl Sample {
    fn distance(&self, [x, y, z, _]: [u8; 4]) -> u8 {
        let [r, g, b, _] = self.mapped;
        r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z))
    }
}

type ShadeTable = ColorTable<4096>;

#[derive(Default)]
pub(super) struct Shades {
    table: ShadeTable,
    samples: Vec<Sample>,
    palette: Vec<[u8; 4]>,
    order: Vec<usize>,
    indices: Vec<u16>,
    pixels: Vec<u8>,
}

impl Shades {
    const RUN: usize = 8;

    pub fn subdivision(tile: Rect) -> Option<(u16, u16)> {
        let area = ShadeTable::CAPACITY * 4;
        if tile.area() <= area {
            return None;
        }
        let width = usize::from(tile.width).min(area / (2 * Self::RUN));
        Some((width as u16, (area / width) as u16))
    }

    fn analyze(&mut self, image: Image<'_>) -> Option<()> {
        self.table.clear();
        self.samples.clear();
        self.indices.clear();
        let pixels = image.data.as_chunks::<4>().0;
        self.indices.reserve(pixels.len());
        for run in pixels.chunk_by(|a, b| a[..3] == b[..3]) {
            let rgb = u32::from_le_bytes(run[0]) & 0x00ff_ffff;
            let index = self.table.insert(rgb)?;
            if index == self.samples.len() {
                self.samples.push(Sample::default());
            }
            let color = &mut self.samples[index];
            color.count += run.len() as u32;
            color.solid |= run.len() >= Self::RUN;
            self.indices
                .resize(self.indices.len() + run.len(), index as u16);
        }
        Some(())
    }

    fn preserve_columns(&mut self, width: usize) {
        for group in self.indices.chunks_exact(width * Self::RUN) {
            let (top, rest) = group.split_at(width);
            for (x, &index) in top.iter().enumerate() {
                let color = &mut self.samples[usize::from(index)];
                let mut column = rest[x..].iter().step_by(width);
                color.solid = color.solid || column.all(|&id| id == index);
            }
        }
    }

    fn select(&mut self, tolerance: u8) -> bool {
        self.palette.clear();
        let frequent = self.indices.len().div_ceil(16) as u32;
        for (color, rgb) in self.samples.iter_mut().zip(&self.table.colors) {
            color.mapped = rgb.to_le_bytes();
            color.solid |= color.count >= frequent;
            if color.solid {
                self.palette.push(color.mapped);
            }
        }
        if self.palette.len() >= 256 || self.palette.len() == self.samples.len() {
            return false;
        }
        let mut changed = false;
        let order = &mut self.order;
        order.clear();
        let colors = &self.samples;
        order.extend((0..colors.len()).filter(|&i| !colors[i].solid));
        order.sort_unstable_by_key(|&i| {
            let color = &colors[i];
            (std::cmp::Reverse(color.count), color.mapped)
        });
        for &index in order.iter() {
            let color = &mut self.samples[index];
            let nearest = self
                .palette
                .iter()
                .map(|&rgb| (color.distance(rgb), rgb))
                .min();
            if let Some((distance, rgb)) = nearest
                && distance <= tolerance
            {
                color.mapped = rgb;
                changed = true;
            } else if self.palette.len() < 256 {
                self.palette.push(color.mapped);
            }
        }
        changed
    }

    pub fn prepare<'a>(&'a mut self, image: Image<'a>, tolerance: u8) -> Option<Image<'a>> {
        self.analyze(image)?;
        if self.samples.len() < 2 {
            return Some(image);
        }
        self.preserve_columns(usize::from(image.width));
        if !self.select(tolerance) {
            return Some(image);
        }
        self.pixels.resize(image.data.len(), 0);
        let target = self.pixels.as_chunks_mut::<4>().0;
        for (pixel, &index) in target.iter_mut().zip(&self.indices) {
            *pixel = self.samples[usize::from(index)].mapped;
        }
        let image = Image {
            data: &self.pixels,
            ..image
        };
        Some(image)
    }
}
