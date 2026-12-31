use bytes::{BufMut, BytesMut};
use std::io;

use super::ZstdFrame;
use super::compression::Level;
use crate::frame::{ImageRegion, Rgba};

#[derive(Default)]
pub(super) struct Planar {
    codec: ZstdFrame,
    planes: Vec<u8>,
}

impl Planar {
    pub(super) fn encode(
        &mut self,
        region: ImageRegion<'_>,
        level: Level,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        let count = region.rect.area();
        if count == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let bytes = count * 3;
        if bytes > self.planes.len() {
            self.planes.resize(bytes, 0);
        }
        let planes = &mut self.planes[..bytes];
        let (green, chroma) = planes.split_at_mut(count);
        let (red, blue) = chroma.split_at_mut(count);
        let mut channels = [green, red, blue];
        let mut previous = [0; 4];
        let width = usize::from(region.rect.width);
        for (y, row) in region.image.rows(region.rect).enumerate() {
            let offset = y * width;
            let [g, r, b] = channels.each_mut().map(|p| &mut p[offset..offset + width]);
            let mut delta = |x: usize, prev: Rgba, next: Rgba| {
                let green = next[1].wrapping_sub(prev[1]);
                g[x] = green;
                r[x] = next[0].wrapping_sub(prev[0]).wrapping_sub(green);
                b[x] = next[2].wrapping_sub(prev[2]).wrapping_sub(green);
            };
            delta(0, previous, row[0]);
            for x in 1..width {
                delta(x, row[x - 1], row[x]);
            }
            previous = row[width - 1];
        }
        let start = output.len();
        output.put_u32(0);
        self.codec.write(planes, level, output)?;
        let size = (output.len() - start - 4) as u32;
        output[start..start + 4].copy_from_slice(&size.to_be_bytes());
        Ok(())
    }
}
