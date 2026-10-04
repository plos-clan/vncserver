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

use super::session::Options;
use super::{ENCODING_TIGHT, EncodedRect, Image, PixelFormat};
use crate::rect::Rect;
use bytes::{BufMut, BytesMut};

// Tight encoding protocol constants (RFC 6143 section 7.7.4)
const TIGHT_EXPLICIT_FILTER: u8 = 0x04;
const TIGHT_FILL: u8 = 0x08;
const TIGHT_JPEG: u8 = 0x09;

// Filter types
const TIGHT_FILTER_PALETTE: u8 = 0x01;

/// Zlib stream ID for full-color data (RFC 6143 section 7.7.4)
pub const STREAM_ID_FULL_COLOR: u8 = 0;
/// Zlib stream ID for monochrome bitmap data (RFC 6143 section 7.7.4)
pub const STREAM_ID_MONO: u8 = 1;

// Compression thresholds for Tight encoding optimization
const TIGHT_MIN_TO_COMPRESS: usize = 12;
const TIGHT_MAX_RECT_SIZE: usize = 65536;
const TIGHT_MAX_RECT_WIDTH: u16 = 2048;

/// Compression configuration for different quality levels
struct TightConf {
    mono_min_size: usize,
    mono_level: u8,
    color_level: u8,
}

impl TightConf {
    fn for_level(level: u8) -> Self {
        let (mono_min_size, mono_level, color_level) = match level {
            0 => (6, 0, 0),
            1 => (32, 1, 1),
            2 | 3 => (32, 3, 3),
            _ => (32, 7, 5),
        };
        Self {
            mono_min_size,
            mono_level,
            color_level,
        }
    }
}

/// Serializes canonical RGB colors as Tight TPIXEL values in the client's format.
struct TightPixelFormat<'a> {
    format: &'a PixelFormat,
    pixel_bytes: usize,
}

impl<'a> TightPixelFormat<'a> {
    fn new(format: &'a PixelFormat) -> Self {
        let compact = format.bits_per_pixel == 32
            && format.depth == 24
            && format.red_max == 255
            && format.green_max == 255
            && format.blue_max == 255;
        let pixel_bytes = if compact {
            3
        } else {
            usize::from(format.bits_per_pixel / 8)
        };
        Self {
            format,
            pixel_bytes,
        }
    }

    fn write_color(&self, buf: &mut BytesMut, color: u32) {
        if self.pixel_bytes == 3 {
            buf.extend_from_slice(&color.to_le_bytes()[..3]);
        } else {
            self.format.write_rgb(buf, color);
        }
    }
}

#[derive(Default)]
pub(super) struct TightEncoder {
    compressor: TightCompressor,
    pixels: Vec<u8>,
    jpeg: super::jpeg::JpegEncoder,
}

impl TightEncoder {
    pub fn encode(
        &mut self,
        image: Image<'_>,
        options: &Options,
        emit: &mut impl FnMut(EncodedRect<'_>),
    ) {
        let width = image.width.min(TIGHT_MAX_RECT_WIDTH);
        let rows = TIGHT_MAX_RECT_SIZE / usize::from(width);
        let height = usize::from(image.height).min(rows) as u16;
        for y in (0..image.height).step_by(usize::from(height)) {
            for x in (0..image.width).step_by(usize::from(width)) {
                let width = width.min(image.width - x);
                let height = height.min(image.height - y);
                let rect = Rect::new(x, y, width, height);
                let pixels = if width == image.width && height == image.height {
                    image.data
                } else {
                    image.copy_rect(rect, &mut self.pixels);
                    &self.pixels
                };
                let data = encode_subrect_single(
                    pixels,
                    rect,
                    options,
                    &mut self.compressor,
                    &mut self.jpeg,
                );
                let encoded = EncodedRect {
                    rect,
                    encoding: ENCODING_TIGHT,
                    data: &data,
                };
                emit(encoded);
            }
        }
    }
}

/// Low-level encoding: analyze and encode a single subrectangle
/// Analyzes palette and selects optimal encoding mode
/// Never splits - assumes rectangle is within size limits
fn encode_subrect_single<C: TightStreamCompressor>(
    pixels: &[u8],
    rect: Rect,
    options: &Options,
    compressor: &mut C,
    jpeg: &mut super::jpeg::JpegEncoder,
) -> BytesMut {
    let quality = options.quality;
    let compression = options.compression;
    let client_format = &options.format;
    let config = TightConf::for_level(compression);
    let palette = Palette::analyze(pixels, config.mono_min_size);
    let jpeg_enabled = quality < 10 && cfg!(feature = "turbojpeg");
    let pixel_format = TightPixelFormat::new(client_format);
    match palette {
        Palette::FullColor if jpeg_enabled => {
            let qualities = [15, 29, 41, 42, 62, 77, 79, 86, 92, 100];
            let quality = qualities[usize::from(quality)];
            encode_jpeg_rect(
                pixels,
                rect.width,
                rect.height,
                quality,
                &pixel_format,
                compressor,
                jpeg,
            )
        }
        Palette::FullColor => encode_full_color_rect(
            pixels,
            rect.width,
            rect.height,
            compression,
            &pixel_format,
            compressor,
        ),
        Palette::Solid(color) => encode_solid_rect(color, &pixel_format),
        Palette::Mono {
            background,
            foreground,
        } => encode_mono_rect(
            pixels,
            rect.width,
            rect.height,
            background,
            foreground,
            compression,
            &pixel_format,
            compressor,
        ),
    }
}

enum Palette {
    Solid(u32),
    Mono { background: u32, foreground: u32 },
    FullColor,
}

impl Palette {
    fn analyze(pixels: &[u8], mono_min_size: usize) -> Self {
        let mut colors = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) & 0x00ff_ffff);
        let background = colors.next().expect("nonempty image");
        let mut foreground = None;
        let mut background_count = 1;
        let mut foreground_count = 0;
        for color in colors {
            if color == background {
                background_count += 1;
                continue;
            }
            let foreground = foreground.get_or_insert(color);
            if color != *foreground {
                return Self::FullColor;
            }
            foreground_count += 1;
        }
        let Some(foreground) = foreground else {
            return Self::Solid(background);
        };
        if pixels.len() / 4 < mono_min_size {
            return Self::FullColor;
        }
        if foreground_count > background_count {
            return Self::Mono {
                background: foreground,
                foreground: background,
            };
        }
        Self::Mono {
            background,
            foreground,
        }
    }
}

/// Convert RGBA to RGB24
/// Matches the format used in `common::rgba_to_rgb24_pixels`
/// Internal format: 0x00BBGGRR (R at bits 0-7, G at 8-15, B at 16-23)
#[inline]
fn rgba_to_rgb24(r: u8, g: u8, b: u8) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

/// Encode solid rectangle
/// Implements solid fill encoding mode (1 color)
/// Uses client's pixel format for color encoding
fn encode_solid_rect(color: u32, pixel_format: &TightPixelFormat<'_>) -> BytesMut {
    let color_size = pixel_format.pixel_bytes;
    let mut buf = BytesMut::with_capacity(1 + color_size);
    buf.put_u8(TIGHT_FILL << 4); // 0x80
    pixel_format.write_color(&mut buf, color);

    #[cfg(feature = "debug-logging")]
    {
        let client_format = pixel_format.format;
        let color_bytes = &buf[1..];
        let use_24bit = color_size == 3;
        #[cfg(feature = "debug-logging")]
        log::info!(
            "Tight solid: color=0x{:06x}, translated bytes={:02x?}, use_24bit={}, client: depth={} bpp={} rshift={} gshift={} bshift={}",
            color,
            color_bytes,
            use_24bit,
            client_format.depth,
            client_format.bits_per_pixel,
            client_format.red_shift,
            client_format.green_shift,
            client_format.blue_shift
        );
    }

    #[cfg(feature = "debug-logging")]
    log::info!(
        "Tight solid: 0x{:06x}, control=0x{:02x}, color_len={}, total={} bytes",
        color,
        TIGHT_FILL << 4,
        color_size,
        buf.len()
    );
    buf
}

/// Encode mono rectangle (2 colors)
/// Implements monochrome bitmap encoding with palette
/// Uses client's pixel format for palette colors
#[allow(clippy::too_many_arguments)] // All parameters are necessary for proper encoding
fn encode_mono_rect<C: TightStreamCompressor>(
    pixels: &[u8],
    width: u16,
    height: u16,
    bg: u32,
    fg: u32,
    compression: u8,
    pixel_format: &TightPixelFormat<'_>,
    compressor: &mut C,
) -> BytesMut {
    let config = TightConf::for_level(compression);
    let zlib_level = config.mono_level;

    // Encode bitmap
    let bitmap = encode_mono_bitmap(pixels, width, height, bg);

    let mut buf = BytesMut::new();

    // Control byte
    buf.put_u8((STREAM_ID_MONO | TIGHT_EXPLICIT_FILTER) << 4);

    // Filter and palette
    buf.put_u8(TIGHT_FILTER_PALETTE);
    buf.put_u8(1); // 2 colors - 1

    #[cfg(feature = "debug-logging")]
    let palette_start = buf.len();
    pixel_format.write_color(&mut buf, bg);
    pixel_format.write_color(&mut buf, fg);

    #[cfg(feature = "debug-logging")]
    {
        let client_format = pixel_format.format;
        let color_size = pixel_format.pixel_bytes;
        let bg_bytes = &buf[palette_start..palette_start + color_size];
        let fg_bytes = &buf[palette_start + color_size..];
        let use_24bit = color_size == 3;
        log::info!(
            "Tight mono palette: bg=0x{:06x} -> {:02x?}, fg=0x{:06x} -> {:02x?}, use_24bit={}, depth={} bpp={}",
            bg,
            bg_bytes,
            fg,
            fg_bytes,
            use_24bit,
            client_format.depth,
            client_format.bits_per_pixel
        );
    }

    // Compress data
    compress_data(&mut buf, &bitmap, zlib_level, STREAM_ID_MONO, compressor);

    #[cfg(feature = "debug-logging")]
    log::info!(
        "Tight mono: {}x{}, {} bytes ({}bpp)",
        width,
        height,
        buf.len(),
        pixel_format.format.bits_per_pixel
    );
    buf
}

/// Encode full-color rectangle
/// Implements full-color zlib encoding for truecolor images
fn encode_full_color_rect<C: TightStreamCompressor>(
    pixels: &[u8],
    width: u16,
    height: u16,
    compression: u8,
    pixel_format: &TightPixelFormat<'_>,
    compressor: &mut C,
) -> BytesMut {
    let config = TightConf::for_level(compression);
    let zlib_level = config.color_level;

    let pixel_count = width as usize * height as usize;
    let pixel_bytes = pixel_format.pixel_bytes;
    let mut pixel_data = BytesMut::with_capacity(pixel_count * pixel_bytes);
    for chunk in pixels.as_chunks::<4>().0 {
        pixel_format.write_color(&mut pixel_data, rgba_to_rgb24(chunk[0], chunk[1], chunk[2]));
    }

    let mut buf = BytesMut::new();

    // Control byte
    let control_byte = STREAM_ID_FULL_COLOR << 4;
    buf.put_u8(control_byte);

    #[cfg(feature = "debug-logging")]
    log::info!(
        "Tight full-color: {}x{}, zlib_level={}, control_byte=0x{:02x}, pixel_data_len={}",
        width,
        height,
        zlib_level,
        control_byte,
        pixel_data.len()
    );

    // Compress data
    compress_data(
        &mut buf,
        &pixel_data,
        zlib_level,
        STREAM_ID_FULL_COLOR,
        compressor,
    );

    #[cfg(feature = "debug-logging")]
    log::info!(
        "Tight full-color: {}x{}, {} bytes total",
        width,
        height,
        buf.len()
    );
    buf
}

/// Encode JPEG rectangle
/// Implements lossy JPEG compression for photographic content
fn encode_jpeg_rect<C: TightStreamCompressor>(
    pixels: &[u8],
    width: u16,
    height: u16,
    quality: u8,
    pixel_format: &TightPixelFormat<'_>,
    compressor: &mut C,
    jpeg: &mut super::jpeg::JpegEncoder,
) -> BytesMut {
    let Ok(data) = jpeg.encode(pixels, width, height, quality) else {
        return encode_full_color_rect(pixels, width, height, 6, pixel_format, compressor);
    };
    let mut output = BytesMut::new();
    output.put_u8(TIGHT_JPEG << 4);
    write_compact_length(&mut output, data.len());
    output.extend_from_slice(&data);
    output
}

/// Compress data with zlib using persistent streams or send uncompressed
/// Handles compression based on data size and level settings
///
/// Uses persistent zlib streams via the `TightStreamCompressor` trait.
/// Persistent streams maintain their dictionary state across multiple compress operations.
fn compress_data<C: TightStreamCompressor>(
    buf: &mut BytesMut,
    data: &[u8],
    zlib_level: u8,
    stream_id: u8,
    compressor: &mut C,
) {
    #[cfg_attr(not(feature = "debug-logging"), allow(unused_variables))]
    let before_len = buf.len();

    // Data < 12 bytes sent raw WITHOUT length
    if data.len() < TIGHT_MIN_TO_COMPRESS {
        buf.put_slice(data);
        #[cfg(feature = "debug-logging")]
        log::info!(
            "compress_data: {} bytes < 12, sent raw (no length), buf grew by {} bytes",
            data.len(),
            buf.len() - before_len
        );
        return;
    }

    let compressed = compressor
        .compress_tight_stream(stream_id, zlib_level, data)
        .expect("Tight compression");
    write_compact_length(buf, compressed.len());
    buf.put_slice(&compressed);
}

/// Encode mono bitmap (1 bit per pixel)
/// Converts 2-color image to packed bitmap format
fn encode_mono_bitmap(pixels: &[u8], width: u16, height: u16, bg: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let bytes_per_row = w.div_ceil(8);
    let mut bitmap = vec![0u8; bytes_per_row * h];

    let mut bitmap_idx = 0;
    for y in 0..h {
        let mut byte_val = 0u8;
        let mut bit_pos = 7i32; // MSB first

        for x in 0..w {
            let pix_offset = (y * w + x) * 4;
            let color = rgba_to_rgb24(
                pixels[pix_offset],
                pixels[pix_offset + 1],
                pixels[pix_offset + 2],
            );

            if color != bg {
                byte_val |= 1 << bit_pos;
            }

            bit_pos -= 1;

            // Write byte after 8 pixels (when bit_pos becomes -1)
            if bit_pos < 0 {
                bitmap[bitmap_idx] = byte_val;
                bitmap_idx += 1;
                byte_val = 0;
                bit_pos = 7;
            }
        }

        // Write partial byte at end of row if width not multiple of 8
        if !w.is_multiple_of(8) {
            bitmap[bitmap_idx] = byte_val;
            bitmap_idx += 1;
        }
    }

    bitmap
}

/// Write compact length encoding
/// Implements variable-length integer encoding for Tight protocol
#[allow(clippy::cast_possible_truncation)] // Compact length encoding uses variable-length u8 packing per RFC 6143
fn write_compact_length(buf: &mut BytesMut, len: usize) {
    if len < 128 {
        buf.put_u8(len as u8);
    } else if len < 16384 {
        buf.put_u8(((len & 0x7F) | 0x80) as u8);
        buf.put_u8(((len >> 7) & 0x7F) as u8); // Mask to ensure high bit is clear
    } else {
        buf.put_u8(((len & 0x7F) | 0x80) as u8);
        buf.put_u8((((len >> 7) & 0x7F) | 0x80) as u8);
        buf.put_u8((len >> 14) as u8);
    }
}

/// Trait for managing persistent zlib compression streams
///
/// Implementations of this trait maintain separate compression streams for different
/// data types (full-color, mono, indexed) to improve compression ratios across
/// multiple rectangle updates.
pub trait TightStreamCompressor {
    /// Compresses data using a persistent zlib stream
    ///
    /// # Arguments
    /// * `stream_id` - Stream identifier (`STREAM_ID_FULL_COLOR`, `STREAM_ID_MONO`, or `STREAM_ID_INDEXED`)
    /// * `level` - Compression level (0-9)
    /// * `input` - Data to compress
    ///
    /// # Returns
    ///
    /// Compressed data or error message
    ///
    /// # Errors
    ///
    /// Returns an error if compression fails
    fn compress_tight_stream(
        &mut self,
        stream_id: u8,
        level: u8,
        input: &[u8],
    ) -> Result<BytesMut, String>;
}

#[derive(Default)]
pub struct TightCompressor {
    streams: [Option<super::zlib::ZlibStream>; 4],
}

impl TightStreamCompressor for TightCompressor {
    fn compress_tight_stream(
        &mut self,
        stream_id: u8,
        level: u8,
        input: &[u8],
    ) -> Result<BytesMut, String> {
        let slot = self
            .streams
            .get_mut(usize::from(stream_id))
            .ok_or_else(|| format!("Invalid stream ID: {stream_id}"))?;
        let stream = slot.get_or_insert_with(|| super::zlib::ZlibStream::new(level));
        let mut output = BytesMut::new();
        stream
            .write(input, &mut output)
            .map_err(|err| err.to_string())?;
        Ok(output)
    }
}
