use std::io;
use std::time::Instant;

use bytes::{BufMut, BytesMut};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

use crate::encoding::{Image, JpegMode};
use crate::rect::Rect;

pub(in crate::encoding) struct JpegSettings {
    pub quality: u8,
    pub mode: JpegMode,
}

impl JpegSettings {
    const HEADER: usize = 640;
    pub(in crate::encoding) const WIDTH: u16 = 2048;

    fn sampling(&self, image: Image<'_>) -> SamplingFactor {
        if !matches!(self.mode, JpegMode::High) || image.width < 2 {
            return SamplingFactor::R_4_2_2;
        }
        let width = usize::from(image.width);
        let stride = image.pixels.len().div_ceil(512).max(1) | 1;
        let mut contrast = 0;
        let mut samples = 0;
        for pos in (0..image.pixels.len() - 1).step_by(stride) {
            if (pos + 1).is_multiple_of(width) {
                continue;
            }
            let first = image.pixels[pos].map(i16::from);
            let next = image.pixels[pos + 1].map(i16::from);
            let [r, g, b, _] = std::array::from_fn(|i| first[i] - next[i]);
            contrast += i32::from(r.max(g).max(b) - r.min(g).min(b));
            samples += 1;
        }
        if contrast > samples {
            SamplingFactor::R_4_4_4
        } else {
            SamplingFactor::R_4_2_2
        }
    }

    pub fn size(bounds: Rect, area: usize) -> (u16, u16) {
        let columns = (area / 8).max(1);
        let mut width = columns
            .min(usize::from(bounds.width))
            .min(Self::WIDTH.into()) as u16;
        if width < bounds.width && width >= 16 {
            width -= width % 16;
        }
        let rows = area / usize::from(width);
        let mut height = rows.min(usize::from(bounds.height)) as u16;
        if height < bounds.height && height >= 8 {
            height -= height % 8;
        }
        (width, height)
    }
}

#[derive(Default)]
pub(in crate::encoding) struct Entropy {
    seconds_per_pixel: f64,
    bytes_per_pixel: f64,
}

impl Entropy {
    const TABLE_BYTES: f64 = 300.0;
    const SAVINGS: f64 = 0.03;
    const EXTRA_WORK: f64 = 1.0 / 3.0;

    pub fn tile_area(&self, bytes: usize) -> usize {
        let density = if self.seconds_per_pixel == 0.0 {
            0.5
        } else {
            self.bytes_per_pixel.max(0.125)
        };
        let payload = bytes.saturating_sub(JpegSettings::HEADER);
        let predicted = (payload as f64 / density) as usize;
        predicted.min(usize::from(JpegSettings::WIDTH) * 64)
    }

    fn optimize(&self, pixels: f64, mode: JpegMode) -> bool {
        let rate = match mode {
            JpegMode::Compact => return true,
            JpegMode::High => return false,
            JpegMode::Adaptive(rate) => rate,
        };
        let saved = Self::TABLE_BYTES + self.bytes_per_pixel * pixels * Self::SAVINGS;
        let cost = self.seconds_per_pixel * pixels * Self::EXTRA_WORK;
        saved >= cost * rate
    }

    pub fn compress(
        &mut self,
        image: Image<'_>,
        settings: &JpegSettings,
        output: &mut BytesMut,
    ) -> io::Result<()> {
        let pixels = image.pixels.len() as f64;
        let optimized = self.optimize(pixels, settings.mode);
        let start = output.len();
        let clock = Instant::now();
        let mut encoder = Encoder::new(output.writer(), settings.quality);
        encoder.set_sampling_factor(settings.sampling(image));
        encoder.set_optimized_huffman_tables(optimized);
        let rgba = image.pixels.as_flattened();
        encoder
            .encode(rgba, image.width, image.height, ColorType::Rgba)
            .map_err(io::Error::other)?;
        let time = clock.elapsed().as_secs_f64();
        let elapsed = if optimized {
            time
        } else {
            time / (1.0 - Self::EXTRA_WORK)
        };
        let header = if optimized {
            JpegSettings::HEADER / 2
        } else {
            JpegSettings::HEADER
        };
        let bytes = (output.len() - start).saturating_sub(header) as f64;
        let weight = if self.seconds_per_pixel == 0.0 {
            1.0
        } else {
            0.25
        };
        self.seconds_per_pixel += weight * (elapsed / pixels - self.seconds_per_pixel);
        self.bytes_per_pixel += weight * (bytes / pixels - self.bytes_per_pixel);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_detail_preserves_chroma_at_vertical_edges() {
        let mut settings = JpegSettings {
            mode: JpegMode::High,
            quality: 90,
        };
        let colors = [[160, 20, 20, 255], [20, 160, 20, 255]];
        let shades = [[0, 0, 0, 255], [240, 240, 240, 255]];
        let color = Image::new(colors.as_flattened(), 2, 1).unwrap();
        let gray = Image::new(shades.as_flattened(), 2, 1).unwrap();
        assert_eq!(settings.sampling(color), SamplingFactor::R_4_4_4);
        assert_eq!(settings.sampling(gray), SamplingFactor::R_4_2_2);
        settings.mode = JpegMode::Compact;
        assert_eq!(settings.sampling(color), SamplingFactor::R_4_2_2);
    }
}
