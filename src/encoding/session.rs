use bytes::BytesMut;
use std::io;

use super::corre::CorRreEncoding;
use super::hextile::HextileEncoding;
use super::raw::RawEncoding;
use super::rre::RreEncoding;
use super::tight::TightEncoder;
use super::tightpng::TightPngEncoder;
use super::zlib::ZlibStream;
use super::zlibhex::ZlibHexEncoder;
use super::zrle::ZrleEncoder;
use super::{
    ENCODING_CORRE, ENCODING_HEXTILE, ENCODING_RAW, ENCODING_RRE, ENCODING_TIGHT,
    ENCODING_TIGHTPNG, ENCODING_ZLIB, ENCODING_ZLIBHEX, ENCODING_ZRLE, ENCODING_ZYWRLE,
    PixelFormat, zywrle,
};
use crate::rect::Rect;

#[derive(Clone, Copy)]
pub struct Image<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl<'a> Image<'a> {
    pub fn new(data: &'a [u8], width: u16, height: u16) -> io::Result<Self> {
        let size = usize::from(width) * usize::from(height) * 4;
        if width == 0 || height == 0 || data.len() != size {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "image size"));
        }
        Ok(Self {
            data,
            width,
            height,
        })
    }

    pub(super) fn copy_rect(self, rect: Rect, output: &mut Vec<u8>) {
        output.clear();
        output.reserve(rect.area() * 4);
        for y in rect.y..rect.y + rect.height {
            let pixel = usize::from(y) * usize::from(self.width);
            let start = (pixel + usize::from(rect.x)) * 4;
            let end = start + usize::from(rect.width) * 4;
            output.extend_from_slice(&self.data[start..end]);
        }
    }
}

pub struct EncodedRect<'a> {
    pub rect: Rect,
    pub encoding: i32,
    pub data: &'a [u8],
}

pub(super) struct Options {
    pub format: PixelFormat,
    pub quality: u8,
    pub compression: u8,
}

pub struct Encoder {
    encoding: i32,
    options: Options,
    zlib: Option<ZlibStream>,
    zlibhex: ZlibHexEncoder,
    zrle: ZrleEncoder,
    tight: TightEncoder,
    translated: BytesMut,
    output: BytesMut,
    png: TightPngEncoder,
    tile: Vec<u8>,
    coefficients: Vec<i32>,
}

impl Default for Encoder {
    fn default() -> Self {
        Self {
            encoding: ENCODING_RAW,
            options: Options {
                format: PixelFormat::rgba32(),
                quality: 255,
                compression: 6,
            },
            zlib: None,
            zlibhex: ZlibHexEncoder::default(),
            zrle: ZrleEncoder::default(),
            tight: TightEncoder::default(),
            translated: BytesMut::new(),
            output: BytesMut::new(),
            png: TightPngEncoder::default(),
            tile: Vec::new(),
            coefficients: Vec::new(),
        }
    }
}

impl Encoder {
    pub fn set_format(&mut self, format: PixelFormat) -> io::Result<()> {
        if !format.is_valid() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "pixel format"));
        }
        self.options.format = format;
        Ok(())
    }

    pub fn select(&mut self, encodings: &[i32]) {
        self.encoding = encodings
            .iter()
            .copied()
            .find(|encoding| Self::supports(*encoding))
            .unwrap_or(ENCODING_RAW);
        for &encoding in encodings {
            match encoding {
                -32..=-23 => self.options.quality = (encoding + 32) as u8,
                -256..=-247 => self.options.compression = (encoding + 256) as u8,
                _ => {}
            }
        }
    }

    pub fn supports(encoding: i32) -> bool {
        matches!(
            encoding,
            ENCODING_RAW
                | ENCODING_RRE
                | ENCODING_CORRE
                | ENCODING_HEXTILE
                | ENCODING_ZLIB
                | ENCODING_ZLIBHEX
                | ENCODING_ZRLE
                | ENCODING_ZYWRLE
                | ENCODING_TIGHT
                | ENCODING_TIGHTPNG
        )
    }

    pub fn encode(
        &mut self,
        image: Image<'_>,
        mut emit: impl FnMut(EncodedRect<'_>),
    ) -> io::Result<()> {
        if self.encoding == ENCODING_TIGHT {
            self.tight.encode(image, &self.options, &mut emit);
            return Ok(());
        }

        let (width, height) = match self.encoding {
            ENCODING_CORRE => (image.width.min(255), image.height.min(255)),
            ENCODING_TIGHTPNG => {
                let width = image.width.min(2048);
                let rows = (0x3f_ffff - 1024) / (usize::from(width) * 4);
                (width, usize::from(image.height).min(rows) as u16)
            }
            _ => (image.width, image.height),
        };
        if (width, height) == (image.width, image.height) {
            self.encode_payload(image)?;
            let encoded = EncodedRect {
                rect: Rect::new(0, 0, width, height),
                encoding: self.encoding,
                data: &self.output,
            };
            emit(encoded);
            return Ok(());
        }

        let mut tile = std::mem::take(&mut self.tile);
        for y in (0..image.height).step_by(usize::from(height)) {
            for x in (0..image.width).step_by(usize::from(width)) {
                let tile_width = width.min(image.width - x);
                let tile_height = height.min(image.height - y);
                let rect = Rect::new(x, y, tile_width, tile_height);
                image.copy_rect(rect, &mut tile);
                let cropped = Image::new(&tile, tile_width, tile_height)?;
                self.encode_payload(cropped)?;
                let encoded = EncodedRect {
                    rect,
                    encoding: self.encoding,
                    data: &self.output,
                };
                emit(encoded);
            }
        }
        self.tile = tile;
        Ok(())
    }

    fn encode_payload(&mut self, image: Image<'_>) -> io::Result<()> {
        self.output.clear();
        let format = &self.options.format;
        let compression = self.options.compression;
        match self.encoding {
            ENCODING_RAW => RawEncoding::encode(image, format, &mut self.output),
            ENCODING_RRE => RreEncoding::encode(image, format, &mut self.output),
            ENCODING_CORRE => CorRreEncoding::encode(image, format, &mut self.output),
            ENCODING_HEXTILE => {
                HextileEncoding::encode(image, format, &mut self.output);
            }
            ENCODING_TIGHTPNG => {
                self.png.encode(image, compression, &mut self.output)?;
            }
            ENCODING_ZLIBHEX => {
                self.zlibhex
                    .encode(image, format, compression, &mut self.output)?;
            }
            ENCODING_ZLIB => {
                self.translated.clear();
                format.translate_into(image.data, &mut self.translated);
                let stream = self
                    .zlib
                    .get_or_insert_with(|| ZlibStream::new(compression));
                stream.write_block(&self.translated, &mut self.output)?;
            }
            ENCODING_ZRLE | ENCODING_ZYWRLE => self.encode_zrle(image)?,
            _ => unreachable!("selected encoding"),
        }
        Ok(())
    }

    fn encode_zrle(&mut self, image: Image<'_>) -> io::Result<()> {
        let size = Rect::new(0, 0, image.width, image.height);
        let quality = self.options.quality;
        let level = match quality {
            0..=2 => 3,
            3..=5 => 2,
            6..=8 => 1,
            _ => 0,
        };
        let transformed = if self.encoding == ENCODING_ZYWRLE && level != 0 {
            self.coefficients.resize(size.area(), 0);
            zywrle::zywrle_analyze(
                image.data,
                usize::from(image.width),
                usize::from(image.height),
                level,
                &mut self.coefficients,
            )
        } else {
            None
        };
        let data = transformed.as_deref().unwrap_or(image.data);
        self.translated.clear();
        self.options
            .format
            .translate_into(data, &mut self.translated);
        self.zrle
            .encode(&self.translated, size, &self.options, &mut self.output)
    }
}
