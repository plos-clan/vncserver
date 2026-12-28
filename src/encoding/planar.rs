use super::ZstdFrame;
use bytes::{BufMut, BytesMut};
use std::io;

use super::Image;
use super::compression::Level;

#[derive(Default)]
pub(super) struct Planar {
    codec: ZstdFrame,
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
        let start = output.len();
        output.put_u32(0);
        self.codec.write(planes, level, output)?;
        let size = (output.len() - start - 4) as u32;
        output[start..start + 4].copy_from_slice(&size.to_be_bytes());
        Ok(())
    }
}
