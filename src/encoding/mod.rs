// Copyright 2025 Dustin McAfee
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use bytes::{Buf, BufMut, BytesMut};
use std::io;

mod common;
mod compression;
mod desktop;
mod h264;
mod jpeg;
mod planar;
mod session;
mod tight;
mod translate;
mod zrle;

pub(crate) use compression::Effort;
use compression::{Algorithm, Compression, Level, Stream};
pub(crate) use desktop::Surface;
pub(crate) use h264::{Picture, VideoBudget};
pub(crate) use session::{Batch, BatchPlan, Encoded, Encoder, Image, Route, TileKind};

pub(crate) const ENCODING_COPY_RECT: i32 = 1;
const PLANAR: i32 = i32::from_be_bytes(*b"VPD1");
pub(crate) const PAGE: i32 = i32::from_be_bytes(*b"VPG1");
pub(crate) const ENCODING_H264: i32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    bits_per_pixel: u8,
    depth: u8,
    big_endian_flag: u8,
    red_max: u16,
    green_max: u16,
    blue_max: u16,
    red_shift: u8,
    green_shift: u8,
    blue_shift: u8,
}

impl PixelFormat {
    pub const RGBA32: Self = Self {
        bits_per_pixel: 32,
        depth: 24,
        big_endian_flag: 0,
        red_max: 255,
        green_max: 255,
        blue_max: 255,
        red_shift: 0,
        green_shift: 8,
        blue_shift: 16,
    };

    fn is_valid(&self) -> bool {
        if !matches!(self.bits_per_pixel, 8 | 16 | 32) {
            return false;
        }
        if self.depth == 0 || self.depth > self.bits_per_pixel {
            return false;
        }
        if self.big_endian_flag > 1 {
            return false;
        }

        let components = [
            (self.red_max, self.red_shift),
            (self.green_max, self.green_shift),
            (self.blue_max, self.blue_shift),
        ];
        let mut mask = 0_u64;
        let mut depth = 0;
        for (max, shift) in components {
            let bits = max.count_ones();
            if max == 0 || u32::from(max) != (1_u32 << bits) - 1 {
                return false;
            }
            if u32::from(shift) + bits > u32::from(self.bits_per_pixel) {
                return false;
            }
            let component = u64::from(max) << shift;
            if mask & component != 0 {
                return false;
            }
            mask |= component;
            depth += bits;
        }
        depth <= u32::from(self.depth)
    }

    pub fn write_to(&self, buf: &mut BytesMut) {
        buf.put_u8(self.bits_per_pixel);
        buf.put_u8(self.depth);
        buf.put_u8(self.big_endian_flag);
        buf.put_u8(1);
        buf.put_u16(self.red_max);
        buf.put_u16(self.green_max);
        buf.put_u16(self.blue_max);
        buf.put_u8(self.red_shift);
        buf.put_u8(self.green_shift);
        buf.put_u8(self.blue_shift);
        buf.put_bytes(0, 3); // padding
    }

    pub fn from_bytes(buf: &mut impl Buf) -> io::Result<Self> {
        if buf.remaining() < 16 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough bytes for PixelFormat",
            ));
        }

        let bits_per_pixel = buf.get_u8();
        let depth = buf.get_u8();
        let big_endian_flag = buf.get_u8();
        let true_color = buf.get_u8();
        let format = Self {
            bits_per_pixel,
            depth,
            big_endian_flag,
            red_max: buf.get_u16(),
            green_max: buf.get_u16(),
            blue_max: buf.get_u16(),
            red_shift: buf.get_u8(),
            green_shift: buf.get_u8(),
            blue_shift: buf.get_u8(),
        };
        buf.advance(3);
        if true_color != 1 || !format.is_valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid pixel format",
            ));
        }
        Ok(format)
    }
}
