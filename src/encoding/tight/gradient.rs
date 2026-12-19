use bytes::BytesMut;

use crate::encoding::{Image, Rgba};

pub(super) struct Gradient<'a> {
    pixels: &'a [Rgba],
    width: usize,
}

impl<'a> Gradient<'a> {
    pub fn new(image: Image<'a>) -> Self {
        Self {
            pixels: image.pixels,
            width: usize::from(image.width),
        }
    }

    pub fn select(&self) -> bool {
        let mut raw = [0_u16; 256];
        let mut filtered = [0_u16; 256];
        let step = self.pixels.len().div_ceil(raw.len());
        let mut count = 0;
        let mut repeated = 0;
        for index in (0..self.pixels.len()).step_by(step) {
            let (residual, matches) = self.sample(index);
            let color = &self.pixels[index][..3];
            repeated += usize::from(matches);
            for (&value, residual) in color.iter().zip(residual) {
                raw[usize::from(value)] += 1;
                filtered[usize::from(residual)] += 1;
            }
            count += 3;
        }
        let cost = |frequency: u16| {
            let frequency = usize::from(frequency);
            let ratio = (count - 1) / frequency;
            let length = usize::BITS - ratio.leading_zeros();
            frequency * length as usize
        };
        let bits = |frequencies: &[u16]| -> usize {
            frequencies
                .iter()
                .copied()
                .filter(|&n| n != 0)
                .map(cost)
                .sum()
        };
        let samples = count / 3;
        let literals = samples - repeated;
        let predicted = (bits(&filtered) + count) * samples;
        predicted < bits(&raw) * literals
    }

    pub fn write(&self, output: &mut BytesMut) {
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

    fn sample(&self, index: usize) -> ([u8; 3], bool) {
        let pixel = self.pixels[index];
        let left = (!index.is_multiple_of(self.width)).then(|| self.pixels[index - 1]);
        let previous = index.checked_sub(self.width);
        let above = previous.map(|i| self.pixels[i]);
        let corner = match previous {
            Some(i) if left.is_some() => self.pixels[i - 1],
            _ => [0; 4],
        };
        let mut neighbors = [left, above].into_iter().flatten();
        let repeated = neighbors.any(|other| other[..3] == pixel[..3]);
        let residual = Self::difference(
            pixel,
            left.unwrap_or_default(),
            above.unwrap_or_default(),
            corner,
        );
        (residual, repeated)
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
