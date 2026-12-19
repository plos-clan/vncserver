use super::PixelFormat;
use bytes::BytesMut;

impl PixelFormat {
    pub(crate) fn write_rgb(&self, output: &mut BytesMut, color: u32) {
        let [r, g, b, _] = color.to_le_bytes();
        let channel = |value: u8, maximum: u16, shift| {
            let scaled = u32::from(value) * u32::from(maximum);
            ((scaled + 127) / 255) << shift
        };
        let red = channel(r, self.red_max, self.red_shift);
        let green = channel(g, self.green_max, self.green_shift);
        let blue = channel(b, self.blue_max, self.blue_shift);
        let pixel = red | green | blue;
        let size = usize::from(self.bits_per_pixel / 8);
        if self.big_endian_flag != 0 {
            output.extend_from_slice(&pixel.to_be_bytes()[4 - size..]);
        } else {
            output.extend_from_slice(&pixel.to_le_bytes()[..size]);
        }
    }

    pub(super) fn translated<'a>(&self, rgba: &'a [u8], scratch: &'a mut BytesMut) -> &'a [u8] {
        if *self == Self::RGBA32 {
            return rgba;
        }
        scratch.clear();
        self.translate_into(rgba, scratch);
        scratch
    }

    pub(crate) fn translate_into(&self, rgba: &[u8], output: &mut BytesMut) {
        let size = usize::from(self.bits_per_pixel / 8);
        output.reserve(rgba.len() / 4 * size);
        if *self == Self::RGBA32 {
            let start = output.len();
            output.extend_from_slice(rgba);
            for pixel in output[start..].as_chunks_mut::<4>().0 {
                pixel[3] = 0;
            }
            return;
        }
        for pixel in rgba.as_chunks::<4>().0 {
            self.write_rgb(output, u32::from_le_bytes(*pixel));
        }
    }
}
