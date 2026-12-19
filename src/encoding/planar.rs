use bytes::BytesMut;
use std::io;
use zstd_safe::{CCtx, compress_bound, get_error_name};

use super::{Image, Level};

#[derive(Default)]
pub(super) struct Planar {
    codec: Option<CCtx<'static>>,
    planes: Vec<u8>,
}

impl Planar {
    pub fn encode(&mut self, image: Image<'_>, output: &mut BytesMut) -> io::Result<()> {
        let pixels = image.data.as_chunks::<4>().0;
        let count = pixels.len();
        self.planes.resize(count * 3, 0);
        let (green, chroma) = self.planes.split_at_mut(count);
        let (red, blue) = chroma.split_at_mut(count);
        for (i, &[r, g, b, _]) in pixels.iter().enumerate() {
            green[i] = g;
            red[i] = r.wrapping_sub(g);
            blue[i] = b.wrapping_sub(g);
        }
        for plane in self.planes.chunks_exact_mut(count) {
            for i in (1..count).rev() {
                plane[i] = plane[i].wrapping_sub(plane[i - 1]);
            }
        }
        let codec = match &mut self.codec {
            Some(codec) => codec,
            None => self
                .codec
                .insert(CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?),
        };
        let start = output.len();
        let body = start + 4;
        output.resize(body + compress_bound(self.planes.len()), 0);
        let level = Level::Fastest as i32;
        let size = codec
            .compress(&mut output[body..], &self.planes, level)
            .map_err(|error| io::Error::other(get_error_name(error)))?;
        output[start..body].copy_from_slice(&(size as u32).to_be_bytes());
        output.truncate(body + size);
        Ok(())
    }
}
