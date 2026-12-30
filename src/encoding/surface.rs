use crate::frame::{Image, ImageRegion, Rect, Rgba};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Solid(Rgba),
    Flat,
    Gradient,
    Text,
    Photo,
    Illustration,
}

impl Surface {
    pub(super) fn classify(region: ImageRegion<'_>) -> Self {
        let pairs = region.samples::<2>(1024);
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

    pub(crate) fn motion_bounds(image: Image<'_>, area: Rect) -> Option<Rect> {
        const SPAN: usize = Texture::STRIDE;
        let region = ImageRegion { image, rect: area };
        let step = (area.area() / 1024).isqrt().max(1);
        let texture = Texture::sample::<1>(region, step);
        match texture.surface() {
            Surface::Photo => return Self::photo_bounds::<1>(region),
            Surface::Text if texture.flat * 3 < texture.samples * 2 => {}
            _ => return None,
        }
        let broad = Texture::sample::<SPAN>(region, step);
        if broad.surface() != Surface::Photo {
            return None;
        }
        Self::photo_bounds::<SPAN>(region)
    }

    pub(super) fn photo_bounds<const GAP: usize>(src: ImageRegion<'_>) -> Option<Rect> {
        let ImageRegion { image, rect: area } = src;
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
        mut lines: impl Iterator<Item = usize>,
        len: usize,
        step: usize,
    ) -> Option<usize> {
        if len <= GAP {
            return None;
        }
        let line = |at: usize| Border {
            pixels: &image.pixels[at..],
            step,
            len,
        };
        let first = line(lines.next()?);
        let Some(color) = first.background::<GAP>() else {
            return Some(0);
        };
        let threshold = len.div_ceil(3);
        for (index, start) in lines.enumerate() {
            let scan = line(start);
            let mut matches = (0..len).filter(|i| scan.pixels[i * step] == color);
            if matches.nth(threshold - 1).is_some() {
                continue;
            }
            if scan.background::<GAP>().is_none() {
                return Some(index + 1);
            }
        }
        None
    }
}

struct Border<'a> {
    pixels: &'a [Rgba],
    step: usize,
    len: usize,
}

impl Border<'_> {
    fn background<const GAP: usize>(&self) -> Option<Rgba> {
        let mut peak = 0;
        let mut equal = 0;
        let mut longest = 0;
        let mut run = 0;
        for i in GAP..self.len {
            let at = i * self.step;
            if self.pixels[at] != self.pixels[at - GAP * self.step] {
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
        let samples = self.len - GAP;
        let uniform = equal * 2 >= samples;
        let streak = equal * 4 >= samples && longest * 8 >= samples;
        (uniform || streak).then(|| self.pixels[peak])
    }
}

#[derive(Default)]
pub(super) struct Texture {
    pub(super) samples: usize,
    pub(super) flat: usize,
    pub(super) edges: usize,
}

impl Texture {
    pub(super) const STRIDE: usize = 8;

    pub(super) fn correlated(region: ImageRegion<'_>) -> bool {
        let samples = region.samples::<2>(512);
        let count = samples.len();
        let contrast: usize = samples
            .map(|pair| {
                let [r, g, b, _] = pair[0];
                let [x, y, z, _] = pair[1];
                usize::from(r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z)))
            })
            .sum();
        let noise = usize::from(u8::MAX) / 3;
        contrast < count * noise
    }

    pub(super) fn predictable(region: ImageRegion<'_>) -> bool {
        let triples = region.samples::<3>(512);
        let count = triples.len();
        let linear = triples.filter(|[a, b, c]| {
            let sum = |i: usize| u16::from(a[i]) + u16::from(c[i]);
            (0..3).all(|i| sum(i) == 2 * u16::from(b[i]))
        });
        linear.count() * 3 > count * 2
    }

    pub(super) fn sample<const GAP: usize>(region: ImageRegion<'_>, step: usize) -> Self {
        let ImageRegion { image, rect } = region;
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

    pub(super) fn surface(&self) -> Surface {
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
