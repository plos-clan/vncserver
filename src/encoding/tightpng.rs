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
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{Image, TIGHT_PNG};
use bytes::{BufMut, BytesMut};
use std::io;

#[derive(Default)]
pub(super) struct TightPngEncoder {
    rgb: Vec<u8>,
    png: Vec<u8>,
}

impl TightPngEncoder {
    pub fn encode(
        &mut self,
        image: Image<'_>,
        compression: u8,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        self.rgb.clear();
        self.rgb
            .reserve(usize::from(image.width) * usize::from(image.height) * 3);
        for pixel in image.data.as_chunks::<4>().0 {
            self.rgb.extend_from_slice(&pixel[..3]);
        }
        self.png.clear();
        let mut encoder = png::Encoder::new(
            &mut self.png,
            u32::from(image.width),
            u32::from(image.height),
        );
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let compression = match compression {
            0..=2 => png::Compression::Fast,
            3..=6 => png::Compression::Balanced,
            _ => png::Compression::High,
        };
        encoder.set_compression(compression);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.rgb)?;
        writer.finish()?;
        if self.png.len() > 0x3f_ffff {
            return Err(io::Error::other("PNG exceeds Tight length limit"));
        }
        output.put_u8(TIGHT_PNG << 4);
        let mut len = self.png.len();
        for _ in 0..2 {
            if len < 128 {
                break;
            }
            output.put_u8((len as u8 & 0x7f) | 0x80);
            len >>= 7;
        }
        output.put_u8(len as u8);
        output.extend_from_slice(&self.png);
        Ok(())
    }
}
