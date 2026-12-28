use std::io;
use std::ops::Range;

use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    rgba_to_yuv420,
};

use crate::encoding::image::Region;
use crate::rect::Rect;

pub(super) struct Samples<'a> {
    pub y: &'a mut [u8],
    pub u: &'a mut [u8],
    pub v: &'a mut [u8],
    pub pitch: i32,
    pub rows: i32,
}

#[derive(Default)]
pub(super) struct I420 {
    data: Vec<u8>,
    pitch: usize,
    rows: usize,
}

impl I420 {
    pub fn samples(&mut self) -> Samples<'_> {
        let luma = self.pitch * self.rows;
        let (y, chroma) = self.data.split_at_mut(luma);
        let (u, rest) = chroma.split_at_mut(luma / 4);
        Samples {
            y,
            u,
            v: &mut rest[..luma / 4],
            pitch: self.pitch as i32,
            rows: self.rows as i32,
        }
    }

    pub fn convert(&mut self, region: Region<'_>) -> io::Result<()> {
        let Region { image, rect: crop } = region;
        let bounds = Rect::new(0, 0, image.width, image.height);
        if bounds.intersect(crop) != Some(crop) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let width = usize::from(crop.width);
        let height = usize::from(crop.height);
        let pitch = width.next_multiple_of(2);
        let rows = height.next_multiple_of(2);
        let luma = pitch * rows;
        let length = luma + luma / 2;
        let stride = image.pitch * 4;
        let offset = usize::from(crop.y) * stride + usize::from(crop.x) * 4;
        let rgba = &image.pixels.as_flattened()[offset..];
        let incomplete = height.is_multiple_of(2) && rgba.len() < height * stride;
        let extra = if incomplete { width * 8 } else { 0 };
        if self.data.len() < length + extra {
            self.data.resize(length + extra, 0);
        }
        let (planes, tail) = self.data.split_at_mut(length);
        let (y, chroma) = planes.split_at_mut(luma);
        let (u, v) = chroma.split_at_mut(luma / 4);
        let mut convert = |lines: Range<usize>, data: &[u8], step: usize| {
            let Range { start, end } = lines;
            let uv = start / 2 * (pitch / 2)..end.div_ceil(2) * (pitch / 2);
            let mut output = YuvPlanarImageMut {
                width: crop.width.into(),
                height: (end - start) as u32,
                y_stride: pitch as u32,
                u_stride: (pitch / 2) as u32,
                v_stride: (pitch / 2) as u32,
                y_plane: BufferStoreMut::Borrowed(&mut y[start * pitch..end * pitch]),
                u_plane: BufferStoreMut::Borrowed(&mut u[uv.clone()]),
                v_plane: BufferStoreMut::Borrowed(&mut v[uv]),
            };
            rgba_to_yuv420(
                &mut output,
                data,
                step as u32,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )
            .map_err(io::Error::other)
        };
        let direct = if incomplete { height - 2 } else { height };
        if direct > 0 {
            let end = (direct * stride).min(rgba.len());
            convert(0..direct, &rgba[..end], stride)?;
        }
        if incomplete {
            let pair = &rgba[direct * stride..];
            let row = width * 4;
            tail[..row].copy_from_slice(&pair[..row]);
            tail[row..extra].copy_from_slice(&pair[stride..stride + row]);
            convert(direct..height, &tail[..extra], row)?;
        }
        if width < pitch {
            for row in y.chunks_exact_mut(pitch).take(height) {
                row[width] = row[width - 1];
            }
        }
        if height < rows {
            let last = (height - 1) * pitch;
            y.copy_within(last..last + pitch, last + pitch);
        }
        self.pitch = pitch;
        self.rows = rows;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::Image;

    #[test]
    fn borrowed_window_matches_packed_pixels_at_an_unpadded_last_row() {
        let pixels: Vec<u8> = (0..43 * 29 * 4).map(|i| (i * 71) as u8).collect();
        for (width, height) in [(32, 24), (31, 24), (32, 23), (31, 23)] {
            let outer = Rect::new(7, 29 - height, width, height);
            let image = Image::window(&pixels, 43, outer).unwrap();
            let rect = Rect::new(0, 0, width, height);
            let view = Region { image, rect };
            let mut scratch = Vec::new();
            let image = view.crop(&mut scratch);
            let packed = Region { image, rect };
            let mut first = I420::default();
            let mut second = I420::default();
            first.convert(view).unwrap();
            second.convert(packed).unwrap();
            let observed = first.samples();
            let expected = second.samples();
            assert_eq!(observed.y, expected.y);
            assert_eq!(observed.u, expected.u);
            assert_eq!(observed.v, expected.v);
        }
    }
}
