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

use super::common::{Subrects, analyze_tile_colors, extract_tile, rgba_to_rgb24_pixels};
use super::{
    HEXTILE_ANY_SUBRECTS, HEXTILE_BACKGROUND_SPECIFIED, HEXTILE_FOREGROUND_SPECIFIED, HEXTILE_RAW,
    HEXTILE_SUBRECTS_COLOURED, Image, PixelFormat,
};
use crate::rect::Rect;
use bytes::{BufMut, BytesMut};

#[derive(Default)]
pub(crate) struct HextileEncoding {
    background: Option<u32>,
    foreground: Option<u32>,
}

impl HextileEncoding {
    pub fn encode(image: Image<'_>, format: &PixelFormat, output: &mut BytesMut) {
        let pixels = rgba_to_rgb24_pixels(image.data);
        let mut encoder = Self::default();
        for y in (0..image.height).step_by(16) {
            for x in (0..image.width).step_by(16) {
                let width = (image.width - x).min(16);
                let height = (image.height - y).min(16);
                let tile = extract_tile(
                    &pixels,
                    usize::from(image.width),
                    usize::from(x),
                    usize::from(y),
                    usize::from(width),
                    usize::from(height),
                );
                let size = Rect::new(0, 0, width, height);
                encoder.write_tile(&tile, size, format, output);
            }
        }
    }

    fn write_tile(
        &mut self,
        pixels: &[u32],
        size: Rect,
        format: &PixelFormat,
        output: &mut BytesMut,
    ) {
        let (solid, mono, background, foreground) = analyze_tile_colors(pixels);
        let header = output.len();
        let mut flags = 0;
        output.put_u8(0);
        if self.background != Some(background) {
            flags |= HEXTILE_BACKGROUND_SPECIFIED;
            format.write_rgb(output, background);
            self.background = Some(background);
        }
        if solid {
            output[header] = flags;
            return;
        }
        let subrects: Vec<_> = Subrects::new(
            pixels,
            usize::from(size.width),
            usize::from(size.height),
            background,
        )
        .collect();
        let pixel_bytes = usize::from(format.bits_per_pixel / 8);
        let new_foreground = mono && self.foreground != Some(foreground);
        let foreground_bytes = usize::from(new_foreground) * pixel_bytes;
        let rect_bytes = if mono { 2 } else { pixel_bytes + 2 };
        let encoded_size =
            output.len() - header - 1 + foreground_bytes + 1 + subrects.len() * rect_bytes;
        let raw_size = pixels.len() * pixel_bytes;
        if subrects.len() > 255 || encoded_size > raw_size {
            output.truncate(header);
            output.put_u8(HEXTILE_RAW);
            for &pixel in pixels {
                format.write_rgb(output, pixel);
            }
            self.background = None;
            self.foreground = None;
            return;
        }
        flags |= HEXTILE_ANY_SUBRECTS;
        if new_foreground {
            flags |= HEXTILE_FOREGROUND_SPECIFIED;
            format.write_rgb(output, foreground);
            self.foreground = Some(foreground);
        }
        if !mono {
            flags |= HEXTILE_SUBRECTS_COLOURED;
            self.foreground = None;
        }
        output.put_u8(subrects.len() as u8);
        for rect in subrects {
            if !mono {
                format.write_rgb(output, rect.color);
            }
            let position = (rect.x << 4) | rect.y;
            let dimensions = ((rect.w - 1) << 4) | (rect.h - 1);
            output.put_u8(position as u8);
            output.put_u8(dimensions as u8);
        }
        output[header] = flags;
    }
}
