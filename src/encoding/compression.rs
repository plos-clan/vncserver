use bytes::BytesMut;
use flate2::{Compress, FlushCompress};
use std::io::{self, Result};
use zstd_safe::zstd_sys::ZSTD_EndDirective::{self, ZSTD_e_end, ZSTD_e_flush};
use zstd_safe::{CCtx, CParameter, InBuffer, OutBuffer, ResetDirective};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Algorithm {
    Zlib,
    Zstd,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Effort {
    Fastest,
    Fast,
    #[default]
    Balanced,
    Compact,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Fastest = 1,
    Fast = 3,
    Light = 5,
    Balanced = 6,
    Compact = 8,
}

#[derive(Clone, Copy)]
pub(super) enum Window {
    Tile = 20,
    Desktop = 23,
}

#[derive(Clone, Copy)]
pub(super) enum Compression {
    Zlib(u8),
    Zstd(Level, Window),
}

struct Zstd {
    context: CCtx<'static>,
    active: Option<Level>,
}

impl Zstd {
    fn new(window: Window) -> Result<Self> {
        let mut context = CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?;
        context
            .set_parameter(CParameter::WindowLog(window as u32))
            .map_err(Self::error)?;
        Ok(Self {
            context,
            active: None,
        })
    }

    fn error(code: usize) -> io::Error {
        io::Error::other(zstd_safe::get_error_name(code))
    }

    fn write(&mut self, level: Level, input: &[u8], output: &mut BytesMut) -> Result<()> {
        if self.active != Some(level) {
            if self.active.is_some() {
                self.compress(&[], output, ZSTD_e_end)?;
            }
            let parameter = CParameter::CompressionLevel(level as i32);
            self.context.set_parameter(parameter).map_err(Self::error)?;
            self.active = Some(level);
        }
        self.compress(input, output, ZSTD_e_flush)
    }

    fn compress(
        &mut self,
        input: &[u8],
        output: &mut BytesMut,
        directive: ZSTD_EndDirective,
    ) -> Result<()> {
        let mut src = InBuffer::around(input);
        let mut reserve = zstd_safe::compress_bound(input.len());
        loop {
            let start = output.len();
            output.resize(start + reserve, 0);
            let mut dst = OutBuffer::around(&mut output[start..]);
            let remaining = self.context.compress_stream2(&mut dst, &mut src, directive);
            let written = dst.pos();
            output.truncate(start + written);
            if remaining.map_err(Self::error)? == 0 && src.pos() == input.len() {
                return Ok(());
            }
            reserve = CCtx::out_size();
        }
    }
}

#[derive(Default)]
pub(super) struct Stream {
    deflate: Option<Compress>,
    zstd: Option<Zstd>,
}

impl Stream {
    pub(super) fn reset(&mut self) -> Result<()> {
        if let Some(z) = &mut self.deflate {
            z.reset();
        }
        if let Some(z) = &mut self.zstd {
            z.context
                .reset(ResetDirective::SessionOnly)
                .map_err(Zstd::error)?;
            z.active = None;
        }
        Ok(())
    }

    pub(super) fn write(
        &mut self,
        compression: Compression,
        input: &[u8],
        output: &mut BytesMut,
    ) -> Result<()> {
        let (level, window) = match compression {
            Compression::Zlib(level) => return self.deflate(level, input, output),
            Compression::Zstd(level, window) => (level, window),
        };
        let encoder = match &mut self.zstd {
            Some(encoder) => encoder,
            None => self.zstd.insert(Zstd::new(window)?),
        };
        encoder.write(level, input, output)
    }

    fn deflate(&mut self, level: u8, mut src: &[u8], dst: &mut BytesMut) -> Result<()> {
        let compressor = self.deflate.get_or_insert_with(|| {
            let level = flate2::Compression::new(u32::from(level));
            Compress::new(level, true)
        });
        let mut reserve = src.len() + src.len() / 1000 + 64;
        loop {
            let start = dst.len();
            dst.resize(start + reserve, 0);
            let before_in = compressor.total_in();
            let before_out = compressor.total_out();
            compressor.compress(src, &mut dst[start..], FlushCompress::Sync)?;
            let consumed = (compressor.total_in() - before_in) as usize;
            let produced = (compressor.total_out() - before_out) as usize;
            dst.truncate(start + produced);
            src = &src[consumed..];
            if src.is_empty() && produced < reserve {
                return Ok(());
            }
            if consumed == 0 && produced == 0 {
                return Err(io::Error::other("compression made no progress"));
            }
            reserve *= 2;
        }
    }
}

#[derive(Default)]
pub(crate) struct ZstdFrame(Option<CCtx<'static>>);

impl ZstdFrame {
    pub(crate) fn write(
        &mut self,
        source: &[u8],
        level: Level,
        output: &mut BytesMut,
    ) -> Result<()> {
        let codec = match &mut self.0 {
            Some(codec) => codec,
            None => {
                let context = CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?;
                self.0.insert(context)
            }
        };
        let start = output.len();
        output.resize(start + zstd_safe::compress_bound(source.len()), 0);
        let size = codec
            .compress(&mut output[start..], source, level as i32)
            .map_err(Zstd::error)?;
        output.truncate(start + size);
        Ok(())
    }
}
