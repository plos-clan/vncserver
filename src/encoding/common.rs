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

//! Common helper functions shared across multiple VNC encodings.

use std::collections::HashMap;

/// Represents a subrectangle in RRE/CoRRE/Hextile encoding.
#[derive(Debug)]
pub struct Subrect {
    /// The color value of this subrectangle in 32-bit RGB format
    pub color: u32,
    /// The X coordinate of the subrectangle's top-left corner
    pub x: u16,
    /// The Y coordinate of the subrectangle's top-left corner
    pub y: u16,
    /// The width of the subrectangle in pixels
    pub w: u16,
    /// The height of the subrectangle in pixels
    pub h: u16,
}

/// Convert RGBA (4 bytes/pixel) to RGB24 pixel values in VNC pixel format.
/// Our pixel format has: `red_shift=0`, `green_shift=8`, `blue_shift=16`, little-endian
/// So pixel = (R << 0) | (G << 8) | (B << 16) = 0x00BBGGRR
#[must_use]
pub fn rgba_to_rgb24_pixels(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| {
            u32::from(chunk[0]) | // R at bits 0-7
            (u32::from(chunk[1]) << 8)  | // G at bits 8-15
            (u32::from(chunk[2]) << 16) // B at bits 16-23
        })
        .collect()
}

/// Find the most common color in the pixel array.
#[must_use]
pub fn get_background_color(pixels: &[u32]) -> u32 {
    if pixels.is_empty() {
        return 0;
    }

    let mut counts: HashMap<u32, usize> = HashMap::new();
    for &pixel in pixels {
        *counts.entry(pixel).or_insert(0) += 1;
    }

    counts
        .into_iter()
        .max_by_key(|(color, count)| (*count, std::cmp::Reverse(*color)))
        .map_or(pixels[0], |(color, _)| color)
}

#[derive(Clone, Copy)]
struct Axis {
    stride: usize,
    length: usize,
}

pub struct Subrects<'a> {
    pixels: &'a [u32],
    width: usize,
    height: usize,
    background: u32,
    marked: Vec<bool>,
    cursor: usize,
}

impl<'a> Subrects<'a> {
    pub fn new(pixels: &'a [u32], width: usize, height: usize, background: u32) -> Self {
        assert_eq!(pixels.len(), width * height);
        Self {
            pixels,
            width,
            height,
            background,
            marked: vec![false; pixels.len()],
            cursor: 0,
        }
    }

    fn span(&self, start: usize, axis: Axis, color: u32) -> usize {
        let mut length = 0;
        for offset in 0..axis.length {
            let index = start + offset * axis.stride;
            if self.marked[index] || self.pixels[index] != color {
                break;
            }
            length += 1;
        }
        length
    }

    fn grow(&self, start: usize, row: Axis, column: Axis) -> (usize, usize) {
        let color = self.pixels[start];
        let width = self.span(start, row, color);
        let row = Axis {
            stride: row.stride,
            length: width,
        };
        let mut height = 0;
        for offset in 0..column.length {
            let index = start + offset * column.stride;
            let length = self.span(index, row, color);
            if length != width {
                break;
            }
            height += 1;
        }
        (width, height)
    }
}

impl Iterator for Subrects<'_> {
    type Item = Subrect;

    fn next(&mut self) -> Option<Subrect> {
        while self.cursor < self.pixels.len() {
            let index = self.cursor;
            self.cursor += 1;
            let color = self.pixels[index];
            if self.marked[index] || color == self.background {
                continue;
            }
            let x = index % self.width;
            let y = index / self.width;
            let row = Axis {
                stride: 1,
                length: self.width - x,
            };
            let column = Axis {
                stride: self.width,
                length: self.height - y,
            };
            let (mut width, mut height) = self.grow(index, row, column);
            let (vertical_height, vertical_width) = self.grow(index, column, row);
            if vertical_width * vertical_height > width * height {
                width = vertical_width;
                height = vertical_height;
            }
            for offset in 0..height {
                let start = index + offset * self.width;
                self.marked[start..start + width].fill(true);
            }
            let rect = Subrect {
                color,
                x: x as u16,
                y: y as u16,
                w: width as u16,
                h: height as u16,
            };
            return Some(rect);
        }
        None
    }
}

/// Extract a tile from the pixel array.
#[must_use]
pub fn extract_tile(
    pixels: &[u32],
    width: usize,
    x: usize,
    y: usize,
    tw: usize,
    th: usize,
) -> Vec<u32> {
    let mut tile = Vec::with_capacity(tw * th);
    for dy in 0..th {
        let start = (y + dy) * width + x;
        tile.extend_from_slice(&pixels[start..start + tw]);
    }
    tile
}

/// Analyze tile colors to determine if solid, monochrome, or multicolor.
/// Returns: (`is_solid`, `is_mono`, `bg_color`, `fg_color`)
#[must_use]
pub fn analyze_tile_colors(pixels: &[u32]) -> (bool, bool, u32, u32) {
    if pixels.is_empty() {
        return (true, true, 0, 0);
    }

    let mut colors: HashMap<u32, usize> = HashMap::new();
    for &pixel in pixels {
        *colors.entry(pixel).or_insert(0) += 1;
    }

    if colors.len() == 1 {
        return (true, true, pixels[0], 0);
    }

    if colors.len() == 2 {
        let mut sorted: Vec<_> = colors.into_iter().collect();
        sorted.sort_by_key(|(color, count)| (std::cmp::Reverse(*count), *color));
        return (false, true, sorted[0].0, sorted[1].0);
    }

    let bg = colors
        .into_iter()
        .max_by_key(|(color, count)| (*count, std::cmp::Reverse(*color)))
        .map_or(pixels[0], |(color, _)| color);
    (false, false, bg, 0)
}
