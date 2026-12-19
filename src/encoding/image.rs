use std::io;

use crate::rect::Rect;

pub(crate) type Rgba = [u8; 4];

#[derive(Clone, Copy)]
pub(crate) struct Image<'a> {
    pub(crate) pixels: &'a [Rgba],
    pub(super) width: u16,
    pub(super) height: u16,
}

impl<'a> Image<'a> {
    pub fn new(data: &'a [u8], width: u16, height: u16) -> io::Result<Self> {
        let (pixels, tail) = data.as_chunks::<4>();
        let area = usize::from(width) * usize::from(height);
        if area == 0 || area != pixels.len() || !tail.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "image size"));
        }
        Ok(Self {
            pixels,
            width,
            height,
        })
    }

    pub(super) fn correlated(self) -> bool {
        let pairs = self.pixels.array_windows::<2>();
        let step = pairs.len().div_ceil(512).max(1) | 1;
        let samples = pairs.step_by(step);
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

    pub(crate) fn rows(self, rect: Rect) -> impl Iterator<Item = &'a [Rgba]> {
        let stride = usize::from(self.width);
        let start = usize::from(rect.y) * stride + usize::from(rect.x);
        let width = usize::from(rect.width);
        self.pixels[start..]
            .chunks(stride)
            .take(usize::from(rect.height))
            .map(move |row| &row[..width])
    }
}

#[derive(Clone, Copy)]
pub(super) struct Region<'a> {
    pub image: Image<'a>,
    pub rect: Rect,
}

impl<'a> Region<'a> {
    pub fn contiguous(self) -> Option<&'a [Rgba]> {
        let Self { image, rect } = self;
        if rect.width != image.width && rect.height != 1 {
            return None;
        }
        let start = usize::from(rect.y) * usize::from(image.width) + usize::from(rect.x);
        Some(&image.pixels[start..start + rect.area()])
    }

    pub fn crop(self, scratch: &'a mut Vec<Rgba>) -> Image<'a> {
        let pixels = self.contiguous().unwrap_or_else(|| {
            scratch.clear();
            scratch.reserve(self.rect.area());
            for row in self.image.rows(self.rect) {
                scratch.extend_from_slice(row);
            }
            scratch.as_slice()
        });
        Image {
            pixels,
            width: self.rect.width,
            height: self.rect.height,
        }
    }
}
