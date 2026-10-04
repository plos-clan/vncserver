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

use super::zlib::ZlibStream;
use super::{Image, PixelFormat};
use bytes::{BufMut, BytesMut};
use std::io;

#[derive(Default)]
pub(crate) struct ZlibHexEncoder {
    stream: Option<ZlibStream>,
    tile: BytesMut,
}

impl ZlibHexEncoder {
    pub fn encode(
        &mut self,
        image: Image<'_>,
        format: &PixelFormat,
        level: u8,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        let stream = self.stream.get_or_insert_with(|| ZlibStream::new(level));
        for y in (0..image.height).step_by(16) {
            for x in (0..image.width).step_by(16) {
                let width = (image.width - x).min(16);
                let height = (image.height - y).min(16);
                self.tile.clear();
                for row in y..y + height {
                    let pixel = usize::from(row) * usize::from(image.width);
                    let start = (pixel + usize::from(x)) * 4;
                    let end = start + usize::from(width) * 4;
                    format.translate_into(&image.data[start..end], &mut self.tile);
                }
                output.put_u8(32);
                let header = output.len();
                output.put_u16(0);
                stream.write(&self.tile, output)?;
                let len =
                    u16::try_from(output.len() - header - 2).expect("compressed Hextile size");
                output[header..header + 2].copy_from_slice(&len.to_be_bytes());
            }
        }
        Ok(())
    }
}
