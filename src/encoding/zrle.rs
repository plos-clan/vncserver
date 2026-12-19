use bytes::{BufMut, BytesMut};
use std::io;

use super::common::IndexedPalette;
use super::{Compression, PixelFormat, Stream};
use crate::rect::Rect;

const TILE: u16 = 64;

enum TileMode {
    Solid,
    Raw,
    Packed(u8),
    Runs,
    IndexedRuns,
}

#[derive(Default)]
struct TileEncoder {
    palette: IndexedPalette,
    indices: BytesMut,
}

impl TileEncoder {
    fn choose<const N: usize>(&mut self, pixels: &[[u8; N]], width: usize) -> TileMode {
        let first = &pixels[0];
        if pixels[1..].iter().all(|pixel| pixel == first) {
            return TileMode::Solid;
        }
        let colors = pixels.iter().map(|pixel| {
            let mut color = [0; 4];
            color[..N].copy_from_slice(pixel);
            u32::from_le_bytes(color)
        });
        let indexed = self.palette.index(colors, 127, &mut self.indices);
        let count = self.palette.colors.len();

        let raw = pixels.len() * N;
        let mut plain = 0;
        let mut palette = count * N;
        for run in pixels.chunk_by(|a, b| a == b) {
            let length_bytes = (run.len() - 1) / 255 + 1;
            plain += N + length_bytes;
            palette += 1;
            if run.len() > 1 {
                palette += length_bytes;
            }
            if !indexed && plain >= raw {
                return TileMode::Raw;
            }
        }
        let mut best = (raw, TileMode::Raw);
        if plain < best.0 {
            best = (plain, TileMode::Runs);
        }
        if !indexed {
            return best.1;
        }
        if palette < best.0 {
            best = (palette, TileMode::IndexedRuns);
        }
        let bits = match count {
            2 => 1,
            3..=4 => 2,
            5..=16 => 4,
            _ => return best.1,
        };
        let row_bytes = (width * bits).div_ceil(8);
        let packed = count * N + row_bytes * (pixels.len() / width);
        if packed < best.0 {
            TileMode::Packed(bits as u8)
        } else {
            best.1
        }
    }

    fn write<const N: usize>(
        &self,
        mode: TileMode,
        pixels: &[[u8; N]],
        width: usize,
        output: &mut BytesMut,
    ) {
        let count = self.palette.colors.len() as u8;
        let tag = match mode {
            TileMode::Solid => 1,
            TileMode::Raw => 0,
            TileMode::Packed(_) => count,
            TileMode::Runs => 128,
            TileMode::IndexedRuns => 128 | count,
        };
        output.put_u8(tag);
        if matches!(mode, TileMode::Packed(_) | TileMode::IndexedRuns) {
            for color in &self.palette.colors {
                output.extend_from_slice(&color.to_le_bytes()[..N]);
            }
        }
        match mode {
            TileMode::Solid => output.extend_from_slice(&pixels[0]),
            TileMode::Raw => output.extend_from_slice(pixels.as_flattened()),
            TileMode::Runs => Self::write_runs(pixels, output),
            TileMode::IndexedRuns => self.write_indexed(output),
            TileMode::Packed(bits) => self.write_packed(output, width, bits),
        }
    }

    fn write_runs<const N: usize>(pixels: &[[u8; N]], output: &mut BytesMut) {
        for run in pixels.chunk_by(|a, b| a == b) {
            output.extend_from_slice(&run[0]);
            Self::write_length(output, run.len());
        }
    }

    fn write_indexed(&self, output: &mut BytesMut) {
        for run in self.indices.chunk_by(|a, b| a == b) {
            if run.len() == 1 {
                output.put_u8(run[0]);
                continue;
            }
            output.put_u8(run[0] | 128);
            Self::write_length(output, run.len());
        }
    }

    fn write_packed(&self, output: &mut BytesMut, width: usize, bits: u8) {
        let per_byte = usize::from(8 / bits);
        let rows = self.indices.chunks_exact(width);
        for group in rows.flat_map(|row| row.chunks(per_byte)) {
            let packed = group.iter().fold(0, |byte, index| byte << bits | index);
            let padding = (per_byte - group.len()) * usize::from(bits);
            output.put_u8(packed << padding);
        }
    }

    fn write_length(output: &mut BytesMut, count: usize) {
        let extra = count - 1;
        output.put_bytes(255, extra / 255);
        output.put_u8((extra % 255) as u8);
    }
}

#[derive(Default)]
struct TileStream {
    encoder: TileEncoder,
    tile: Vec<u8>,
    bytes: BytesMut,
}

#[derive(Default)]
pub(super) struct ZrleEncoder {
    stream: Stream,
    tiles: TileStream,
    translated: BytesMut,
}

impl ZrleEncoder {
    pub fn prepare(&mut self, image: super::Image<'_>, format: &PixelFormat, room: usize) -> bool {
        let size = Rect::new(0, 0, image.width, image.height);
        let Some(limit) = room.checked_sub(64) else {
            return false;
        };
        let limit = limit - (limit + 1) / 9;
        let data = format.translated(image.data, &mut self.translated);
        self.tiles.bytes.clear();
        match format.bits_per_pixel {
            8 => self.tiles.pack::<1, 1>(data, size, 0, limit),
            16 => self.tiles.pack::<2, 2>(data, size, 0, limit),
            32 => match Self::compact_offset(format) {
                Some(offset) => self.tiles.pack::<4, 3>(data, size, offset, limit),
                None => self.tiles.pack::<4, 4>(data, size, 0, limit),
            },
            _ => unreachable!("validated pixel format"),
        }
    }

    pub fn write(&mut self, compression: Compression, output: &mut BytesMut) -> io::Result<()> {
        let header = output.len();
        output.put_u32(0);
        self.stream.write(compression, &self.tiles.bytes, output)?;
        let length = u32::try_from(output.len() - header - 4).map_err(io::Error::other)?;
        output[header..header + 4].copy_from_slice(&length.to_be_bytes());
        Ok(())
    }

    fn compact_offset(format: &PixelFormat) -> Option<usize> {
        if format.depth > 24 {
            return None;
        }
        let mask = (u32::from(format.red_max) << format.red_shift)
            | (u32::from(format.green_max) << format.green_shift)
            | (u32::from(format.blue_max) << format.blue_shift);
        let big_endian = format.big_endian_flag != 0;
        if mask <= 0xff_ffff {
            Some(usize::from(big_endian))
        } else if mask & 0xff == 0 {
            Some(usize::from(!big_endian))
        } else {
            None
        }
    }
}

impl TileStream {
    fn compact<const B: usize, const N: usize>(
        &mut self,
        source: &[u8],
        stride: usize,
        tile: Rect,
        offset: usize,
    ) {
        self.tile.resize(tile.area() * N, 0);
        let width = usize::from(tile.width);
        let targets = self.tile.chunks_exact_mut(width * N);
        for (dst, src) in targets.zip(source.chunks(stride)) {
            if B == N {
                dst.copy_from_slice(&src[..width * B]);
                continue;
            }
            let pixels = src.as_chunks::<B>().0;
            for (target, pixel) in dst.as_chunks_mut::<N>().0.iter_mut().zip(pixels) {
                target.copy_from_slice(&pixel[offset..offset + N]);
            }
        }
    }

    fn pack<const B: usize, const N: usize>(
        &mut self,
        data: &[u8],
        size: Rect,
        offset: usize,
        limit: usize,
    ) -> bool {
        let stride = usize::from(size.width) * B;
        for tile in size.tiles(TILE, TILE) {
            let width = usize::from(tile.width);
            let start = usize::from(tile.y) * stride + usize::from(tile.x) * B;
            let source = &data[start..];
            let bytes = tile.area() * N;
            let packed = if B == N && (tile.width == size.width || tile.height == 1) {
                &source[..bytes]
            } else {
                self.compact::<B, N>(source, stride, tile, offset);
                &self.tile
            };
            let compact = packed.as_chunks::<N>().0;
            let mode = self.encoder.choose(compact, width);
            self.encoder.write(mode, compact, width, &mut self.bytes);
            if self.bytes.len() > limit {
                return false;
            }
        }
        true
    }
}
