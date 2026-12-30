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
        let bytes = count * 3;
        if bytes > self.planes.len() {
            self.planes.resize(bytes, 0);
        }
        let planes = &mut self.planes[..bytes];
        let (green, chroma) = planes.split_at_mut(count);
        let (red, blue) = chroma.split_at_mut(count);
        let mut previous = [0; 3];
        if let Some(pixels) = region.contiguous() {
            Self::split(pixels, [green, red, blue], &mut previous);
        } else {
            let width = usize::from(region.rect.width);
            let mut channels = [green, red, blue];
            for (y, pixels) in region.image.rows(region.rect).enumerate() {
                let offset = y * width;
                let rows = channels.each_mut().map(|p| &mut p[offset..offset + width]);
                Self::split(pixels, rows, &mut previous);
            }
        }
        let start = output.len();
        output.put_u32(0);
        self.codec.write(planes, level, output)?;
        let size = (output.len() - start - 4) as u32;
        output[start..start + 4].copy_from_slice(&size.to_be_bytes());
        Ok(())
    }

    fn split(pixels: &[Rgba], planes: [&mut [u8]; 3], previous: &mut [u8; 3]) {
        let [green, red, blue] = planes;
        for (i, &[r, g, b, _]) in pixels.iter().enumerate() {
            let dr = r.wrapping_sub(g);
            let db = b.wrapping_sub(g);
            green[i] = g.wrapping_sub(previous[0]);
            red[i] = dr.wrapping_sub(previous[1]);
            blue[i] = db.wrapping_sub(previous[2]);
            *previous = [g, dr, db];
        }
    }
}
