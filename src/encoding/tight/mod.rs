mod gradient;

use super::common::{IndexedPalette, rgb24_pixels};
use super::jpeg::{Entropy, JpegSettings};
use super::{Compression, Image, PixelFormat, Stream};
use bytes::{Buf, BufMut, BytesMut};
use gradient::Gradient;
use std::io;

pub(super) enum Filter {
    Adaptive,
    Continuous,
    Jpeg(JpegSettings),
}

pub(super) struct Format {
    pixels: PixelFormat,
    pixel_bytes: usize,
    compression: Compression,
    filter: Filter,
}

impl Format {
    pub fn new(format: PixelFormat, compression: Compression, filter: Filter) -> Self {
        let compact = format.bits_per_pixel == 32
            && format.depth == 24
            && [format.red_max, format.green_max, format.blue_max] == [255; 3];
        let pixel_bytes = if compact {
            3
        } else {
            usize::from(format.bits_per_pixel / 8)
        };
        Self {
            pixels: format,
            pixel_bytes,
            compression,
            filter,
        }
    }

    fn write_color(&self, output: &mut BytesMut, color: u32) {
        if self.pixel_bytes == 3 {
            output.extend_from_slice(&color.to_le_bytes()[..3]);
        } else {
            self.pixels.write_rgb(output, color);
        }
    }

    fn palette(&self, colors: &[u32], output: &mut BytesMut) {
        let control = if colors.len() == 2 { 0x50 } else { 0x60 };
        output.extend_from_slice(&[control, 1, (colors.len() - 1) as u8]);
        for &color in colors {
            self.write_color(output, color);
        }
    }

    fn translate(&self, pixels: &[u8], output: &mut BytesMut) {
        output.clear();
        if self.pixel_bytes != 3 {
            self.pixels.translate_into(pixels, output);
            return;
        }
        output.resize(pixels.len() / 4 * 3, 0);
        let source = pixels.as_chunks::<4>().0;
        let target = output.as_chunks_mut::<3>().0;
        for (source, target) in source.iter().zip(target) {
            target.copy_from_slice(&source[..3]);
        }
    }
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
    ) -> io::Result<()> {
        let start = output.len();
        let reset = std::mem::take(&mut self.reset);
        if reset {
            for stream in &mut self.streams {
                stream.reset()?;
            }
        }
        let pixels = rgb24_pixels(image.data);
        if self.palette.index(pixels, 256, &mut self.data) {
            self.indexed(usize::from(image.width), &format, output)?;
        } else {
            self.full_color(image, &format, output)?;
        }
        if reset {
            output[start] |= 0x0f;
        }
        Ok(())
    }

    fn full_color(
        &mut self,
        image: Image<'_>,
        format: &Format,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        if let Filter::Jpeg(settings) = &format.filter {
            output.put_u8(0x90);
            return write_block(output, |out| self.entropy.compress(image, settings, out));
        }
        let gradient = Gradient::new(image);
        let predict = match format.filter {
            Filter::Continuous => image.correlated(),
            _ => gradient.select(),
        };
        let stream = if format.pixel_bytes == 3 && predict {
            output.extend_from_slice(&[0x70, 2]);
            gradient.write(&mut self.data);
            3
        } else {
            output.put_u8(0);
            format.translate(image.data, &mut self.data);
            0
        };
        self.compress(stream, format, output)
    }

    fn indexed(&mut self, width: usize, format: &Format, output: &mut BytesMut) -> io::Result<()> {
        if let [color] = self.palette.colors.as_slice() {
            output.put_u8(0x80);
            format.write_color(output, *color);
            return Ok(());
        }
        format.palette(&self.palette.colors, output);
        if self.palette.colors.len() != 2 {
            return self.compress(2, format, output);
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
        self.compress(1, format, output)
    }

    fn compress(&mut self, index: usize, format: &Format, output: &mut BytesMut) -> io::Result<()> {
        if self.data.len() < 12 {
            output.extend_from_slice(&self.data);
            return Ok(());
        }
        let compression = match format.compression {
            Compression::Zlib(2 | 3) => Compression::Zlib(if index == 1 { 3 } else { 4 }),
            Compression::Zlib(4..) => Compression::Zlib(if index == 1 { 7 } else { 5 }),
            other => other,
        };
        let stream = &mut self.streams[index];
        write_block(output, |out| stream.write(compression, &self.data, out))
    }
}

fn write_block(
    output: &mut BytesMut,
    write: impl FnOnce(&mut BytesMut) -> io::Result<()>,
) -> io::Result<()> {
    let header = output.len();
    output.extend_from_slice(&[0; 3]);
    write(output)?;
    let len = output.len() - header - 3;
    let low = len as u8 | 0x80;
    let middle = (len >> 7) as u8;
    let prefix: &[u8] = match len {
        0..=0x7f => &[len as u8],
        0x80..=0x3fff => &[low, middle],
        0x4000..=0x3f_ffff => &[low, middle | 0x80, (len >> 14) as u8],
        _ => {
            return Err(io::Error::other(
                "Tight block exceeds the wire length limit",
            ));
        }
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
