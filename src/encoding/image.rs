use std::io;

use crate::rect::Rect;

pub(crate) type Rgba = [u8; 4];

#[derive(Clone, Copy)]
pub(crate) struct Image<'a> {
    pub(crate) pixels: &'a [Rgba],
    pub(crate) pitch: usize,
    pub(crate) width: u16,
    pub(crate) height: u16,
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
            pitch: width.into(),
            width,
            height,
        })
    }

    pub fn window(data: &'a [u8], stride: u16, rect: Rect) -> io::Result<Self> {
        let pitch = usize::from(stride);
        let (pixels, extra) = data.as_chunks::<4>();
        if rect.area() == 0 || rect.right() > u32::from(stride) || !extra.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let start = usize::from(rect.y) * pitch + usize::from(rect.x);
        let end = (rect.bottom() as usize - 1) * pitch + rect.right() as usize;
        let pixels = pixels.get(start..end).ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            pixels,
            width: rect.width,
            height: rect.height,
            pitch,
        })
    }

    pub(super) fn pairs(self, count: usize) -> impl ExactSizeIterator<Item = [Rgba; 2]> {
        let width = usize::from(self.width);
        let area = width * usize::from(self.height);
        let step = area.div_ceil(count) | 1;
        let columns = width - 1;
        let pairs = columns * usize::from(self.height);
        (0..pairs).step_by(step).map(move |index| {
            let start = index / columns * self.pitch + index % columns;
            [self.pixels[start], self.pixels[start + 1]]
        })
    }

    pub(super) fn correlated(self) -> bool {
        let samples = self.pairs(512);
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
        let stride = self.pitch;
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
        if usize::from(rect.width) != image.pitch && rect.height != 1 {
            return None;
        }
        let start = usize::from(rect.y) * image.pitch + usize::from(rect.x);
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
            pitch: self.rect.width.into(),
            width: self.rect.width,
            height: self.rect.height,
        }
    }
}
