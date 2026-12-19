use super::Image;
use super::image::Region;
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
        let pixels = image.pixels;
        let step = pixels.len().div_ceil(1024) | 1;
        let pairs = pixels.array_windows::<2>().step_by(step);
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
            for pair in row.array_windows::<2>().step_by(step) {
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

    pub fn divide(&mut self, region: Region<'_>, partition: bool) -> &[(Rect, Surface)] {
        let Region { image, rect } = region;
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
        let range = texture.samples * 2..=texture.samples * 9;
        let mixed = range.contains(&(texture.flat * 10));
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
