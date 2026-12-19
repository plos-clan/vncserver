mod gradient;
mod jpeg;

use bytes::{Buf, BufMut, BytesMut};
use std::io::{self, Result};

use super::compression::{Compression, Stream};
use super::palette::{IndexedPalette, Reduction, Shades};
use super::{Encoded, Fidelity, Image, PixelFormat, Rgba};
use gradient::Gradient;
use jpeg::Entropy;
pub(super) use jpeg::JpegSettings;

pub(super) enum Filter {
    Adaptive(Option<u8>),
    Continuous,
    Copy,
    Jpeg(JpegSettings),
}

pub(super) struct Format {
    pub pixels: PixelFormat,
    pub compression: Compression,
    pub filter: Filter,
}

impl Format {
    fn write_pixels(&self, pixels: &[Rgba], output: &mut BytesMut) {
        if !self.pixels.tight_rgb() {
            self.pixels.translate(pixels, output);
            return;
        }
        let start = output.len();
        output.resize(start + pixels.len() * 3, 0);
        let target = output[start..].as_chunks_mut::<3>().0;
        for (source, target) in pixels.iter().zip(target) {
            target.copy_from_slice(&source[..3]);
        }
    }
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
        use Compression::Zlib;
        match (self, setting) {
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
    shades: Shades,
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
        let mut fidelity = format.pixels.fidelity();
        let rgb = image.pixels.iter().map(|&[r, g, b, _]| [r, g, b]);
        let mut indexed = self.palette.index(rgb, 256, &mut self.data).is_some();
        if !indexed && let Filter::Adaptive(Some(tolerance)) = format.filter {
            let reduced = self
                .shades
                .reduce(image, tolerance, &mut self.palette, &mut self.data);
            if let Reduction::Split(w, h) = reduced {
                return Ok(Encoded::Split(w, h));
            }
            indexed = matches!(reduced, Reduction::Indexed);
            if indexed {
                fidelity = Fidelity::Approximate;
            }
        }
        let reset = std::mem::take(&mut self.reset);
        if reset {
            for stream in &mut self.streams {
                stream.reset()?;
            }
        }
        let control = output.len();
        if indexed {
            self.indexed(usize::from(image.width), &format, output)?;
        } else if let Filter::Jpeg(settings) = &format.filter {
            fidelity = Fidelity::Approximate;
            output.put_u8(0x90);
            self.write_block(Block::Jpeg(image, settings), output)?;
        } else {
            self.full_color(image, &format, output)?;
        }
        if reset {
            output[control] |= 0x0f;
        }
        Ok(Encoded::Written(fidelity))
    }

    fn full_color(
        &mut self,
        image: Image<'_>,
        format: &Format,
        output: &mut BytesMut,
    ) -> Result<()> {
        let gradient = Gradient::new(image);
        let predict = format.pixels.tight_rgb()
            && match format.filter {
                Filter::Continuous => image.correlated(),
                Filter::Adaptive(_) => gradient.select(),
                _ => false,
            };
        let channel = if predict {
            output.extend_from_slice(&[0x70, 2]);
            gradient.write(&mut self.data);
            Channel::Gradient
        } else {
            output.put_u8(0);
            self.data.clear();
            format.write_pixels(image.pixels, &mut self.data);
            Channel::Copy
        };
        self.write_block(Block::Stream(channel, format.compression), output)
    }

    fn indexed(&mut self, width: usize, fmt: &Format, dst: &mut BytesMut) -> Result<()> {
        let colors = &self.palette.colors;
        if colors.len() == 1 {
            dst.put_u8(0x80);
            fmt.write_pixels(colors, dst);
            return Ok(());
        }
        let bitmap = colors.len() == 2;
        let control = if bitmap { 0x50 } else { 0x60 };
        dst.extend_from_slice(&[control, 1, (colors.len() - 1) as u8]);
        fmt.write_pixels(colors, dst);
        if !bitmap {
            let block = Block::Stream(Channel::Palette, fmt.compression);
            return self.write_block(block, dst);
        }
        let mut written = 0;
        for start in (0..self.data.len()).step_by(width) {
            let end = start + width;
            for offset in (start..end).step_by(8) {
                let group = &self.data[offset..end.min(offset + 8)];
                let value = group.iter().fold(0, |mask, &bit| mask << 1 | bit);
                self.data[written] = value << (8 - group.len());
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
