mod gradient;
mod jpeg;

use bytes::{Buf, BufMut, BytesMut};
use std::io::{self, Result};

use super::compression::{Compression, Stream, Window};
use super::palette::IndexedPalette;
use super::{Encoded, Fidelity, Level, PixelFormat, Surface};
use crate::frame::Image;
use gradient::Gradient;
use jpeg::Entropy;
pub(super) use jpeg::JpegSettings;

pub(super) enum Filter {
    Text,
    Gradient,
    Copy,
    Jpeg(JpegSettings),
}

pub(super) struct Format {
    pub(super) pixels: PixelFormat,
    pub(super) compression: Compression,
    pub(super) filter: Filter,
}

#[derive(Clone, Copy)]
enum Channel {
    Copy,
    Bitmap,
    Palette,
    Gradient,
}

impl Channel {
    fn compression(self, setting: Compression) -> Compression {
        use Compression::{Zlib, Zstd};
        match (self, setting) {
            (Self::Copy, Zstd(level, _)) => Zstd(level, Window::Desktop),
            (Self::Bitmap, Zlib(2 | 3)) => Zlib(3),
            (_, Zlib(2 | 3)) => Zlib(4),
            (Self::Bitmap, Zlib(4..)) => Zlib(7),
            (_, Zlib(4..)) => Zlib(5),
            _ => setting,
        }
    }
}

enum Block<'a> {
    Stream(Channel, Compression),
    Jpeg(Image<'a>, &'a JpegSettings),
}

#[derive(Default)]
pub(super) struct TightEncoder {
    streams: [Stream; 4],
    pub(super) reset: bool,
    palette: IndexedPalette,
    pub(super) entropy: Entropy,
    data: BytesMut,
}

impl TightEncoder {
    pub(super) fn encode(
        &mut self,
        image: Image<'_>,
        format: Format,
        output: &mut BytesMut,
    ) -> Result<Encoded> {
        let rgb = image.pixels.iter().map(|&[r, g, b, _]| [r, g, b]);
        let limit = if matches!(format.filter, Filter::Text) {
            16
        } else {
            256
        };
        let indexed = self.palette.index(rgb, limit, &mut self.data).is_some();
        let reset = std::mem::take(&mut self.reset);
        if reset {
            for stream in &mut self.streams {
                stream.reset()?;
            }
        }
        let control = output.len();
        let mut quality = Fidelity::Exact;
        if indexed {
            self.indexed(image, format, output)?;
        } else if let Filter::Jpeg(settings) = &format.filter {
            quality = Fidelity::Approximate;
            output.put_u8(0x90);
            self.write_block(Block::Jpeg(image, settings), output)?;
        } else {
            self.full_color(image, &format, output)?;
        }
        if reset {
            output[control] |= 0x0f;
        }
        Ok(Encoded::Written(quality))
    }

    fn full_color(
        &mut self,
        image: Image<'_>,
        format: &Format,
        output: &mut BytesMut,
    ) -> Result<()> {
        let channel = if matches!(format.filter, Filter::Gradient) {
            output.extend_from_slice(&[0x70, 2]);
            Gradient::new(image).write(&mut self.data);
            Channel::Gradient
        } else {
            output.put_u8(0);
            self.data.clear();
            format.pixels.write_tight(image.pixels, &mut self.data);
            Channel::Copy
        };
        self.write_block(Block::Stream(channel, format.compression), output)
    }

    fn indexed(&mut self, src: Image<'_>, fmt: Format, dst: &mut BytesMut) -> Result<()> {
        let colors = &self.palette.colors;
        if colors.len() == 1 {
            fmt.pixels.fill(colors[0], dst);
            return Ok(());
        }
        let bitmap = colors.len() == 2;
        let control = if bitmap { 0x50 } else { 0x60 };
        dst.extend_from_slice(&[control, 1, (colors.len() - 1) as u8]);
        fmt.pixels.write_tight(colors, dst);
        if !bitmap {
            let mut compression = fmt.compression;
            if let Compression::Zstd(_, window) = compression
                && Surface::classify(src.into()) == Surface::Photo
            {
                compression = Compression::Zstd(Level::Fastest, window);
            }
            let block = Block::Stream(Channel::Palette, compression);
            return self.write_block(block, dst);
        }
        let width = usize::from(src.width);
        let pack = |bits: &[u8]| bits.iter().fold(0, |value, &bit| value << 1 | bit);
        let mut written = 0;
        let tail = width % 8;
        for start in (0..self.data.len()).step_by(width) {
            let end = start + width;
            let split = end - tail;
            for offset in (start..split).step_by(8) {
                self.data[written] = pack(&self.data[offset..offset + 8]);
                written += 1;
            }
            if tail > 0 {
                self.data[written] = pack(&self.data[split..end]) << (8 - tail);
                written += 1;
            }
        }
        self.data.truncate(written);
        self.write_block(Block::Stream(Channel::Bitmap, fmt.compression), dst)
    }

    fn write_block(&mut self, block: Block<'_>, output: &mut BytesMut) -> Result<()> {
        if matches!(block, Block::Stream(..)) && self.data.len() < 12 {
            output.extend_from_slice(&self.data);
            return Ok(());
        }
        let header = output.len();
        output.put_bytes(0, 3);
        match block {
            Block::Jpeg(image, settings) => {
                self.entropy.compress(image, settings, output)?;
            }
            Block::Stream(channel, setting) => {
                let stream = &mut self.streams[channel as usize];
                stream.write(channel.compression(setting), &self.data, output)?;
            }
        }
        let len = output.len() - header - 3;
        let low = len as u8 | 0x80;
        let middle = (len >> 7) as u8;
        let prefix: &[u8] = match len {
            0..=0x7f => &[len as u8],
            0x80..=0x3fff => &[low, middle],
            0x4000..=0x3f_ffff => &[low, middle | 0x80, (len >> 14) as u8],
            _ => return Err(io::Error::other("oversized Tight block")),
        };
        let skip = 3 - prefix.len();
        if skip != 0 && len < header {
            output.copy_within(header + 3.., header + prefix.len());
            output.truncate(header + prefix.len() + len);
        } else if skip != 0 {
            output.copy_within(..header, skip);
            output.advance(skip);
        }
        output[header..header + prefix.len()].copy_from_slice(prefix);
        Ok(())
    }
}
