use bytes::BytesMut;

use crate::frame::{Image, Rgba};

pub(super) struct Gradient<'a> {
    pixels: &'a [Rgba],
    width: usize,
}

impl<'a> Gradient<'a> {
    pub(super) fn new(image: Image<'a>) -> Self {
        Self {
            pixels: image.pixels,
            width: usize::from(image.width),
        }
    }

    pub(super) fn write(&self, output: &mut BytesMut) {
        output.clear();
        output.resize(self.pixels.len() * 3, 0);
        let stride = self.width * 3;
        let (first, remaining) = output.split_at_mut(stride);
        let mut left = [0; 4];
        for (pixel, target) in self.pixels.iter().zip(first.as_chunks_mut::<3>().0) {
            *target = std::array::from_fn(|c| pixel[c].wrapping_sub(left[c]));
            left = *pixel;
        }
        for (y, row) in remaining.chunks_exact_mut(stride).enumerate() {
            let offset = (y + 1) * self.width;
            let current = &self.pixels[offset..offset + self.width];
            let previous = &self.pixels[offset - self.width..offset];
            let targets = row.as_chunks_mut::<3>().0;
            let first = current[0];
            let above = previous[0];
            targets[0] = std::array::from_fn(|c| first[c].wrapping_sub(above[c]));
            let neighbors = current.array_windows().zip(previous.array_windows());
            let pairs = neighbors.zip(&mut targets[1..]);
            for ((&[left, pixel], &[corner, above]), target) in pairs {
                *target = Self::difference(pixel, left, above, corner);
            }
        }
    }

    fn difference(pixel: Rgba, left: Rgba, above: Rgba, corner: Rgba) -> [u8; 3] {
        std::array::from_fn(|channel| {
            let sum = i16::from(left[channel]) + i16::from(above[channel]);
            let estimate = sum - i16::from(corner[channel]);
            let predicted = estimate.clamp(0, 255) as u8;
            pixel[channel].wrapping_sub(predicted)
        })
    }
}
