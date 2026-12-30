use std::io;
use std::ops::Range;

use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    rgba_to_yuv420,
};

use crate::frame::{ImageRegion, Rect};

#[derive(Clone, Copy)]
pub(super) struct I420 {
    pub(super) pitch: usize,
    pub(super) rows: usize,
    pub(super) range: YuvRange,
}

impl I420 {
    pub(super) fn planes(self, data: &mut [u8]) -> [&mut [u8]; 3] {
        let luma = self.pitch * self.rows;
        let (y, chroma) = data.split_at_mut(luma);
        let (u, v) = chroma.split_at_mut(luma / 4);
        [y, u, &mut v[..luma / 4]]
    }

    pub(super) fn convert(
        region: ImageRegion<'_>,
        range: YuvRange,
        data: &mut Vec<u8>,
    ) -> io::Result<Self> {
        let ImageRegion { image, rect: crop } = region;
        let bounds = Rect::new(0, 0, image.width, image.height);
        if bounds.intersect(crop) != Some(crop) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let width = usize::from(crop.width);
        let height = usize::from(crop.height);
        let pitch = width.next_multiple_of(2);
        let rows = height.next_multiple_of(2);
        let layout = Self { pitch, rows, range };
        let luma = pitch * rows;
        let length = luma + luma / 2;
        let stride = image.pitch * 4;
        let offset = usize::from(crop.y) * stride + usize::from(crop.x) * 4;
        let rgba = &image.pixels.as_flattened()[offset..];
        let incomplete = height.is_multiple_of(2) && rgba.len() < height * stride;
        let extra = if incomplete { width * 8 } else { 0 };
        if data.len() < length + extra {
            data.resize(length + extra, 0);
        }
        let (planes, tail) = data.split_at_mut(length);
        let [y, u, v] = layout.planes(planes);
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
                range,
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
        Ok(layout)
    }
}
