use bytes::BytesMut;
use std::io;
use zstd_safe::{CCtx, compress_bound, get_error_name};

use super::Image;
use super::compression::Level;

#[derive(Default)]
pub(super) struct Planar {
    codec: Option<CCtx<'static>>,
    planes: Vec<u8>,
}

impl Planar {
    pub fn encode(
        &mut self,
        image: Image<'_>,
        level: Level,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        let pixels = image.pixels;
        let count = pixels.len();
        let bytes = count * 3;
        if bytes > self.planes.len() {
            self.planes.resize(bytes, 0);
        }
        let planes = &mut self.planes[..bytes];
        let (green, chroma) = planes.split_at_mut(count);
        let (red, blue) = chroma.split_at_mut(count);
        let mut previous = [0; 3];
        for (i, &[r, g, b, _]) in pixels.iter().enumerate() {
            let dr = r.wrapping_sub(g);
            let db = b.wrapping_sub(g);
            green[i] = g.wrapping_sub(previous[0]);
            red[i] = dr.wrapping_sub(previous[1]);
            blue[i] = db.wrapping_sub(previous[2]);
            previous = [g, dr, db];
        }
        let codec = match &mut self.codec {
            Some(codec) => codec,
            None => self
                .codec
                .insert(CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?),
        };
        let start = output.len();
        let body = start + 4;
        output.resize(body + compress_bound(bytes), 0);
        let size = codec
            .compress(&mut output[body..], planes, level as i32)
            .map_err(|error| io::Error::other(get_error_name(error)))?;
        output[start..body].copy_from_slice(&(size as u32).to_be_bytes());
        output.truncate(body + size);
        Ok(())
    }
}
