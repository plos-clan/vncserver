use bytes::BytesMut;
use flate2::{Compress, FlushCompress};
use std::io;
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
    Balanced,
    #[default]
    Compact,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Level {
    Fastest = 1,
    Fast = 3,
    Light = 5,
    Balanced = 6,
    Compact = 8,
}

#[derive(Clone, Copy)]
pub(super) enum Compression {
    Zlib(u8),
    Zstd(Level),
}

struct Zstd {
    context: CCtx<'static>,
    active: Option<Level>,
}

impl Zstd {
    fn new() -> io::Result<Self> {
        let mut context = CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?;
        context
            .set_parameter(CParameter::WindowLog(20))
            .map_err(Self::error)?;
        Ok(Self {
            context,
            active: None,
        })
    }

    fn error(code: usize) -> io::Error {
        io::Error::other(zstd_safe::get_error_name(code))
    }

    fn write(&mut self, level: Level, input: &[u8], output: &mut BytesMut) -> io::Result<()> {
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
    ) -> io::Result<()> {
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
    pub fn reset(&mut self) -> io::Result<()> {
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

    pub fn write(
        &mut self,
        compression: Compression,
        input: &[u8],
        output: &mut BytesMut,
    ) -> io::Result<()> {
        let level = match compression {
            Compression::Zlib(level) => return self.deflate(level, input, output),
            Compression::Zstd(level) => level,
        };
        let encoder = match &mut self.zstd {
            Some(encoder) => encoder,
            None => self.zstd.insert(Zstd::new()?),
        };
        encoder.write(level, input, output)
    }

    fn deflate(&mut self, level: u8, mut input: &[u8], output: &mut BytesMut) -> io::Result<()> {
        let compressor = self
            .deflate
            .get_or_insert_with(|| Compress::new(flate2::Compression::new(u32::from(level)), true));
        let mut reserve = input.len() + input.len() / 1000 + 64;
        loop {
            let start = output.len();
            output.resize(start + reserve, 0);
            let before_in = compressor.total_in();
            let before_out = compressor.total_out();
            compressor.compress(input, &mut output[start..], FlushCompress::Sync)?;
            let consumed = (compressor.total_in() - before_in) as usize;
            let produced = (compressor.total_out() - before_out) as usize;
            output.truncate(start + produced);
            input = &input[consumed..];
            if input.is_empty() && produced < reserve {
                return Ok(());
            }
            if consumed == 0 && produced == 0 {
                return Err(io::Error::other("compression made no progress"));
            }
            reserve *= 2;
        }
    }
}
