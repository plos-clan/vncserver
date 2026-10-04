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

use super::PixelFormat;
use bytes::{BufMut, BytesMut};

impl PixelFormat {
    pub(crate) fn write_rgb(&self, output: &mut BytesMut, color: u32) {
        let [r, g, b, _] = color.to_le_bytes();
        let red = u32::from(r) * u32::from(self.red_max) / 255;
        let green = u32::from(g) * u32::from(self.green_max) / 255;
        let blue = u32::from(b) * u32::from(self.blue_max) / 255;
        let pixel =
            (red << self.red_shift) | (green << self.green_shift) | (blue << self.blue_shift);
        let size = usize::from(self.bits_per_pixel / 8);
        if self.big_endian_flag != 0 {
            output.extend_from_slice(&pixel.to_be_bytes()[4 - size..]);
        } else {
            output.extend_from_slice(&pixel.to_le_bytes()[..size]);
        }
    }

    pub(crate) fn translate_into(&self, rgba: &[u8], output: &mut BytesMut) {
        let size = usize::from(self.bits_per_pixel / 8);
        output.reserve(rgba.len() / 4 * size);
        if self.is_compatible_with_rgba32() {
            for pixel in rgba.as_chunks::<4>().0 {
                output.extend_from_slice(&pixel[..3]);
                output.put_u8(0);
            }
            return;
        }
        for pixel in rgba.as_chunks::<4>().0 {
            self.write_rgb(output, u32::from_le_bytes(*pixel));
        }
    }
}
