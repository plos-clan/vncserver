use bytes::{BufMut, BytesMut};
use std::io::{self, Result};

use super::compression::{Compression, Stream};
use super::format::{PixelFormat, Width};
use super::palette::IndexedPalette;
use crate::frame::ImageRegion;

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
        let colors = pixels.iter().copied();
        let raw = pixels.len() * N;
        let mut plain = 0;
        let Some(count) = self.palette.index(colors, 127, &mut self.indices) else {
            let mut runs = pixels.chunk_by(|a, b| a == b);
            let smaller = runs.all(|run| {
                plain += N + run.len().div_ceil(255);
                plain < raw
            });
            return if smaller {
                TileMode::Runs
            } else {
                TileMode::Raw
            };
        };
        if count == 1 {
            return TileMode::Solid;
        }
        let mut palette = count * N;
        for run in self.indices.chunk_by(|a, b| a == b) {
            let bytes = run.len().div_ceil(255);
            plain += N + bytes;
            palette += 1;
            if run.len() > 1 {
                palette += bytes;
            }
        }
        let mut best = (raw, TileMode::Raw);
        if plain < best.0 {
            best = (plain, TileMode::Runs);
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
                output.extend_from_slice(&color[..N]);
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
pub(super) struct ZrleEncoder {
    stream: Stream,
    encoder: TileEncoder,
    tile: Vec<u8>,
    bytes: BytesMut,
}

impl ZrleEncoder {
    pub(super) fn prepare(
        &mut self,
        source: ImageRegion<'_>,
        format: PixelFormat,
        budget: usize,
    ) -> bool {
        let Some(limit) = budget.checked_sub(64) else {
            return false;
        };
        let limit = limit - (limit + 1) / 9;
        self.bytes.clear();
        match format.width {
            Width::Byte => self.pack::<1>(source, format, 0, limit),
            Width::Word => self.pack::<2>(source, format, 0, limit),
            Width::DoubleWord => match format.compact_offset() {
                Some(offset) => self.pack::<3>(source, format, offset, limit),
                None => self.pack::<4>(source, format, 0, limit),
            },
        }
    }

    fn pack<const N: usize>(
        &mut self,
        source: ImageRegion<'_>,
        format: PixelFormat,
        offset: usize,
        limit: usize,
    ) -> bool {
        for tile in source.rect.tiles(TILE, TILE) {
            let len = tile.area() * N;
            if self.tile.len() < len {
                self.tile.resize(len, 0);
            }
            let width = usize::from(tile.width);
            let pixels = self.tile[..len].as_chunks_mut::<N>().0;
            let rows = pixels.chunks_exact_mut(width);
            for (src, dst) in source.image.rows(tile).zip(rows) {
                format.pack_row(src, dst, offset);
            }
            let mode = self.encoder.choose(pixels, width);
            self.encoder.write(mode, pixels, width, &mut self.bytes);
            if self.bytes.len() > limit {
                return false;
            }
        }
        true
    }

    pub(super) fn write(&mut self, mode: Compression, dst: &mut BytesMut) -> Result<()> {
        let header = dst.len();
        dst.put_u32(0);
        self.stream.write(mode, &self.bytes, dst)?;
        let length = u32::try_from(dst.len() - header - 4).map_err(io::Error::other)?;
        dst[header..header + 4].copy_from_slice(&length.to_be_bytes());
        Ok(())
    }
}
