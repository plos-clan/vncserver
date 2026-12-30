use bytes::{Buf, BufMut, BytesMut};
use std::io::{self, ErrorKind};

use super::{Encoded, Fidelity, Still};
use crate::frame::{ImageRegion, Rgba};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Width {
    Byte = 8,
    Word = 16,
    DoubleWord = 32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixelFormat {
    pub(super) width: Width,
    depth: u8,
    big_endian: bool,
    maxima: [u16; 3],
    shifts: [u8; 3],
}

impl Default for PixelFormat {
    fn default() -> Self {
        Self::RGBA32
    }
}

impl PixelFormat {
    pub(crate) const RGBA32: Self = Self {
        width: Width::DoubleWord,
        depth: 24,
        big_endian: false,
        maxima: [255; 3],
        shifts: [0, 8, 16],
    };

    pub(crate) fn from_bytes(buf: &mut impl Buf) -> io::Result<Self> {
        let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid pixel format");
        if buf.remaining() < 16 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let bits = buf.get_u8();
        let depth = buf.get_u8();
        let endian = buf.get_u8();
        let true_color = buf.get_u8();
        let maxima = std::array::from_fn(|_| buf.get_u16());
        let shifts = std::array::from_fn(|_| buf.get_u8());
        buf.advance(3);
        let width = match bits {
            8 => Width::Byte,
            16 => Width::Word,
            32 => Width::DoubleWord,
            _ => return Err(invalid()),
        };
        if true_color != 1 || endian > 1 || depth > bits {
            return Err(invalid());
        }
        let mut mask = 0_u32;
        for (&max, &shift) in maxima.iter().zip(&shifts) {
            let max = u32::from(max);
            if max == 0 || !(max + 1).is_power_of_two() {
                return Err(invalid());
            }
            if u32::from(shift) + max.count_ones() > u32::from(bits) {
                return Err(invalid());
            }
            let component = max << shift;
            if mask & component != 0 {
                return Err(invalid());
            }
            mask |= component;
        }
        if mask.count_ones() > u32::from(depth) {
            return Err(invalid());
        }
        Ok(Self {
            width,
            depth,
            big_endian: endian != 0,
            maxima,
            shifts,
        })
    }

    pub(crate) fn write_to(&self, buf: &mut BytesMut) {
        buf.put_u8(self.width as u8);
        buf.put_u8(self.depth);
        buf.put_u8(u8::from(self.big_endian));
        buf.put_u8(1);
        for max in self.maxima {
            buf.put_u16(max);
        }
        buf.extend_from_slice(&self.shifts);
        buf.put_bytes(0, 3);
    }

    pub(super) fn tight_rgb(&self) -> bool {
        self.width == Width::DoubleWord && self.depth == 24 && self.maxima == [255; 3]
    }

    pub(super) fn compact_offset(&self) -> Option<usize> {
        if self.depth > 24 {
            return None;
        }
        let channels = self.maxima.into_iter().zip(self.shifts);
        let mut mask = 0;
        for (max, shift) in channels {
            mask |= u32::from(max) << shift;
        }
        if mask <= 0xff_ffff {
            Some(usize::from(self.big_endian))
        } else if mask & 0xff == 0 {
            Some(usize::from(!self.big_endian))
        } else {
            None
        }
    }

    fn pack(&self, pixel: Rgba) -> [u8; 4] {
        let channel = |i: usize| {
            let scaled = u32::from(pixel[i]) * u32::from(self.maxima[i]);
            ((scaled + 127) / 255) << self.shifts[i]
        };
        let value = channel(0) | channel(1) | channel(2);
        if self.big_endian {
            (value << (32 - self.width as u8)).to_be_bytes()
        } else {
            value.to_le_bytes()
        }
    }

    pub(super) fn fill(&self, color: Rgba, output: &mut BytesMut) {
        output.put_u8(0x80);
        self.write_tight(&[color], output);
    }

    pub(super) fn write_tight(&self, pixels: &[Rgba], output: &mut BytesMut) {
        if !self.tight_rgb() {
            self.translate(pixels, output);
            return;
        }
        let start = output.len();
        output.resize(start + pixels.len() * 3, 0);
        let target = output[start..].as_chunks_mut::<3>().0;
        for (source, target) in pixels.iter().zip(target) {
            target.copy_from_slice(&source[..3]);
        }
    }

    pub(super) fn translate(&self, pixels: &[Rgba], output: &mut BytesMut) {
        if *self == Self::RGBA32 {
            let start = output.len();
            output.extend_from_slice(pixels.as_flattened());
            for pixel in output[start..].as_chunks_mut::<4>().0 {
                pixel[3] = 0;
            }
            return;
        }
        let bytes = usize::from(self.width as u8 / 8);
        let start = output.len();
        output.resize(start + pixels.len() * bytes, 0);
        let row = &mut output[start..];
        match self.width {
            Width::Byte => self.pack_row(pixels, row.as_chunks_mut::<1>().0, 0),
            Width::Word => self.pack_row(pixels, row.as_chunks_mut::<2>().0, 0),
            Width::DoubleWord => self.pack_row(pixels, row.as_chunks_mut::<4>().0, 0),
        }
    }

    pub(super) fn pack_row<const N: usize>(
        &self,
        pixels: &[Rgba],
        packed: &mut [[u8; N]],
        offset: usize,
    ) {
        if *self == Self::RGBA32 {
            for (out, pixel) in packed.iter_mut().zip(pixels) {
                out.copy_from_slice(&pixel[..N]);
            }
            return;
        }
        for (out, &pixel) in packed.iter_mut().zip(pixels) {
            let value = self.pack(pixel);
            out.copy_from_slice(&value[offset..offset + N]);
        }
    }

    pub(super) fn raw(
        self,
        region: ImageRegion<'_>,
        remaining: usize,
        output: &mut BytesMut,
    ) -> Encoded {
        let bytes = region.rect.area() * usize::from(self.width as u8 / 8);
        if bytes + 4 > remaining {
            return Encoded::Full;
        }
        output.reserve(4 + bytes);
        output.put_i32(Still::Raw.id());
        if let Some(pixels) = region.contiguous() {
            self.translate(pixels, output);
        } else {
            for row in region.image.rows(region.rect) {
                self.translate(row, output);
            }
        }
        Encoded::Written(Fidelity::Exact)
    }
}
