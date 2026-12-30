mod areas;
mod bgra;
mod geometry;
mod snapshot;

use std::io;

pub(crate) use areas::{Areas, Columns, MAX_DAMAGE, Merge};
pub use bgra::{BgraImage, RowOrder};
pub use geometry::Rect;
pub(crate) use snapshot::{FrameSource, Snapshot};

pub(crate) type Rgba = [u8; 4];

#[derive(Clone, Copy)]
pub(crate) struct Image<'a> {
    pub(crate) pixels: &'a [Rgba],
    pub(crate) pitch: usize,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl<'a> Image<'a> {
    pub(crate) fn new(pixels: &'a [Rgba], width: u16, height: u16) -> io::Result<Self> {
        let area = usize::from(width) * usize::from(height);
        if area == 0 || pixels.len() != area {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            pixels,
            pitch: width.into(),
            width,
            height,
        })
    }

    fn window(data: &'a [Rgba], stride: u16, rect: Rect) -> io::Result<Self> {
        let pitch = usize::from(stride);
        if rect.area() == 0 || rect.right() > u32::from(stride) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let start = usize::from(rect.y) * pitch + usize::from(rect.x);
        let end = (rect.bottom() as usize - 1) * pitch + rect.right() as usize;
        let pixels = data.get(start..end).ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            pixels,
            width: rect.width,
            height: rect.height,
            pitch,
        })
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
pub(crate) struct ImageRegion<'a> {
    pub(crate) image: Image<'a>,
    pub(crate) rect: Rect,
}

impl<'a> From<Image<'a>> for ImageRegion<'a> {
    fn from(image: Image<'a>) -> Self {
        let rect = Rect::new(0, 0, image.width, image.height);
        Self { image, rect }
    }
}

impl<'a> ImageRegion<'a> {
    pub(crate) fn samples<const N: usize>(
        self,
        count: usize,
    ) -> impl ExactSizeIterator<Item = &'a [Rgba; N]> {
        const { assert!(N > 0) };
        let Self { image, rect } = self;
        let origin = usize::from(rect.y) * image.pitch + usize::from(rect.x);
        let columns = usize::from(rect.width).saturating_sub(N - 1);
        let windows = columns * usize::from(rect.height);
        let step = windows.div_ceil(count) | 1;
        (0..windows).step_by(step).map(move |index| {
            let offset = index / columns * image.pitch + index % columns;
            image.pixels[origin + offset..].first_chunk().unwrap()
        })
    }

    pub(crate) fn solid(self) -> Option<Rgba> {
        let mut rows = self.image.rows(self.rect);
        let first = rows.next()?;
        let color = *first.first()?;
        let (blocks, tail) = first.as_chunks::<16>();
        let uniform = blocks.iter().all(|block| *block == [color; 16]);
        if !uniform || tail.iter().any(|&pixel| pixel != color) {
            return None;
        }
        rows.all(|row| row == first).then_some(color)
    }

    pub(crate) fn contiguous(self) -> Option<&'a [Rgba]> {
        let Self { image, rect } = self;
        if usize::from(rect.width) != image.pitch && rect.height != 1 {
            return None;
        }
        let start = usize::from(rect.y) * image.pitch + usize::from(rect.x);
        Some(&image.pixels[start..start + rect.area()])
    }

    pub(crate) fn crop(self, scratch: &'a mut Vec<Rgba>) -> Image<'a> {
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
