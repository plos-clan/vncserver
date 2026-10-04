use bytes::Buf;
use flate2::{Decompress, FlushDecompress};
use vncserver::encoding::*;
use vncserver::rect::Rect;

struct Inflate(Decompress);

impl Default for Inflate {
    fn default() -> Self {
        Self(Decompress::new(true))
    }
}

impl Inflate {
    fn read(&mut self, input: &[u8]) -> Vec<u8> {
        let before = self.0.total_in();
        let mut output = Vec::new();
        loop {
            output.reserve(4096);
            let consumed = (self.0.total_in() - before) as usize;
            let size = output.len();
            self.0
                .decompress_vec(&input[consumed..], &mut output, FlushDecompress::Sync)
                .unwrap();
            let next = (self.0.total_in() - before) as usize;
            if next == input.len() && output.len() < output.capacity() {
                return output;
            }
            assert_ne!((next, output.len()), (consumed, size));
        }
    }

    fn block(&mut self, input: &mut &[u8]) -> Vec<u8> {
        let len = input.get_u32() as usize;
        assert_eq!(len, input.len());
        self.read(input)
    }
}

pub struct Decoder {
    format: PixelFormat,
    zlib: Inflate,
    zrle: Inflate,
    zlibhex: Inflate,
    tight: [Inflate; 4],
}

impl Decoder {
    pub fn new(format: PixelFormat) -> Self {
        Self {
            format,
            zlib: Inflate::default(),
            zrle: Inflate::default(),
            zlibhex: Inflate::default(),
            tight: std::array::from_fn(|_| Inflate::default()),
        }
    }

    pub fn expected(&self, rgba: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        for pixel in rgba.as_chunks::<4>().0 {
            output.extend(self.pack_rgb(pixel));
        }
        output
    }

    fn pack_rgb(&self, rgb: &[u8]) -> Vec<u8> {
        let format = self.format;
        let components = [
            (rgb[0], format.red_max, format.red_shift),
            (rgb[1], format.green_max, format.green_shift),
            (rgb[2], format.blue_max, format.blue_shift),
        ];
        let value = components
            .into_iter()
            .fold(0_u32, |value, (c, max, shift)| {
                value | ((u32::from(c) * u32::from(max) / 255) << shift)
            });
        let bpp = usize::from(format.bits_per_pixel / 8);
        if format.big_endian_flag != 0 {
            value.to_be_bytes()[4 - bpp..].to_vec()
        } else {
            value.to_le_bytes()[..bpp].to_vec()
        }
    }

    pub fn decode(&mut self, encoded: EncodedRect<'_>) -> Vec<u8> {
        let mut input = encoded.data;
        let bpp = usize::from(self.format.bits_per_pixel / 8);
        let mut canvas = Canvas::new(encoded.rect.width, encoded.rect.height, bpp);
        match encoded.encoding {
            ENCODING_RAW => return input.to_vec(),
            ENCODING_ZLIB => return self.zlib.block(&mut input),
            ENCODING_ZRLE | ENCODING_ZYWRLE => {
                let tiles = self.zrle.block(&mut input);
                self.decode_zrle(&tiles, &mut canvas);
            }
            ENCODING_RRE | ENCODING_CORRE => {
                let count = input.get_u32();
                let background = input.copy_to_bytes(bpp);
                canvas.fill(canvas.bounds(), &background);
                for _ in 0..count {
                    let color = input.copy_to_bytes(bpp);
                    let mut coordinate = || {
                        if encoded.encoding == ENCODING_CORRE {
                            u16::from(input.get_u8())
                        } else {
                            input.get_u16()
                        }
                    };
                    let rect = Rect::new(coordinate(), coordinate(), coordinate(), coordinate());
                    canvas.fill(rect, &color);
                }
                assert!(input.is_empty());
            }
            ENCODING_HEXTILE => Self::hextile(&mut input, &mut canvas),
            ENCODING_ZLIBHEX => {
                for tile in canvas.tiles(16) {
                    assert_eq!(input.get_u8(), 32);
                    let len = usize::from(input.get_u16());
                    let compressed = input.copy_to_bytes(len);
                    let pixels = self.zlibhex.read(&compressed);
                    canvas.blit(tile, &pixels);
                }
                assert!(input.is_empty());
            }
            ENCODING_TIGHTPNG => return self.png(&mut input, encoded.rect),
            ENCODING_TIGHT => {
                return self.decode_tight(&mut input, encoded.rect);
            }
            _ => panic!("unknown encoding"),
        }
        canvas.pixels
    }

    fn hextile(input: &mut &[u8], canvas: &mut Canvas) {
        let mut background = None;
        let mut foreground = None;
        for tile in canvas.tiles(16) {
            let flags = input.get_u8();
            if flags & 1 != 0 {
                let pixels = input.copy_to_bytes(tile.area() * canvas.bpp);
                canvas.blit(tile, &pixels);
                background = None;
                foreground = None;
                continue;
            }
            if flags & 2 != 0 {
                background = Some(input.copy_to_bytes(canvas.bpp));
            }
            if flags & 4 != 0 {
                foreground = Some(input.copy_to_bytes(canvas.bpp));
            }
            canvas.fill(tile, background.as_ref().expect("background"));
            if flags & 8 == 0 {
                continue;
            }
            for _ in 0..input.get_u8() {
                let color = if flags & 16 != 0 {
                    input.copy_to_bytes(canvas.bpp)
                } else {
                    foreground.as_ref().expect("foreground").clone()
                };
                let position = input.get_u8();
                let size = input.get_u8();
                let x = tile.x + u16::from(position >> 4);
                let y = tile.y + u16::from(position & 15);
                let width = u16::from(size >> 4) + 1;
                let height = u16::from(size & 15) + 1;
                let rect = Rect::new(x, y, width, height);
                canvas.fill(rect, &color);
            }
        }
        assert!(input.is_empty());
    }

    fn cpixel(&self, input: &mut &[u8]) -> Vec<u8> {
        let format = self.format;
        let masks = [
            u32::from(format.red_max) << format.red_shift,
            u32::from(format.green_max) << format.green_shift,
            u32::from(format.blue_max) << format.blue_shift,
        ];
        let mask = masks.into_iter().fold(0, |a, b| a | b);
        let high_padding = mask < (1 << 24);
        let low_padding = mask & 255 == 0;
        let compact = format.bits_per_pixel == 32 && format.depth <= 24;
        if !compact || !(high_padding || low_padding) {
            return input
                .copy_to_bytes(usize::from(format.bits_per_pixel / 8))
                .to_vec();
        }
        let mut pixel = vec![0; 4];
        let skip_first = high_padding == (format.big_endian_flag != 0);
        let start = usize::from(skip_first);
        input.copy_to_slice(&mut pixel[start..start + 3]);
        pixel
    }

    fn decode_zrle(&self, mut input: &[u8], canvas: &mut Canvas) {
        for tile in canvas.tiles(64) {
            let mode = input.get_u8();
            let colors = usize::from(mode & 127);
            let palette: Vec<_> = (0..colors).map(|_| self.cpixel(&mut input)).collect();
            let mut pixels = Vec::new();
            if mode == 0 {
                for _ in 0..tile.area() {
                    pixels.extend(self.cpixel(&mut input));
                }
            } else if mode == 1 {
                canvas.fill(tile, &palette[0]);
                continue;
            } else if mode < 128 {
                let bits = match colors {
                    2 => 1,
                    3..=4 => 2,
                    _ => 4,
                };
                let row_bytes = (usize::from(tile.width) * bits).div_ceil(8);
                let indices = input.copy_to_bytes(row_bytes * usize::from(tile.height));
                for position in 0..tile.area() {
                    let row = position / usize::from(tile.width);
                    let bit = position % usize::from(tile.width) * bits;
                    let shift = 8 - bits - bit % 8;
                    let index = (indices[row * row_bytes + bit / 8] >> shift) & ((1 << bits) - 1);
                    pixels.extend_from_slice(&palette[usize::from(index)]);
                }
            } else {
                while pixels.len() < tile.area() * canvas.bpp {
                    let index = if mode == 128 { 128 } else { input.get_u8() };
                    let color = if mode == 128 {
                        self.cpixel(&mut input)
                    } else {
                        palette[usize::from(index & 127)].clone()
                    };
                    let mut count = 1;
                    if index & 128 != 0 {
                        loop {
                            let extra = input.get_u8();
                            count += usize::from(extra);
                            if extra != 255 {
                                break;
                            }
                        }
                    }
                    for _ in 0..count {
                        pixels.extend_from_slice(&color);
                    }
                }
            }
            canvas.blit(tile, &pixels);
        }
        assert!(input.is_empty());
    }

    fn compact_length(input: &mut &[u8]) -> usize {
        let first = input.get_u8();
        if first & 128 == 0 {
            return usize::from(first);
        }
        let second = input.get_u8();
        let len = usize::from(first & 127) | (usize::from(second & 127) << 7);
        if second & 128 == 0 {
            return len;
        }
        len | (usize::from(input.get_u8()) << 14)
    }

    fn png(&self, input: &mut &[u8], rect: Rect) -> Vec<u8> {
        assert_eq!(input.get_u8(), TIGHT_PNG << 4);
        let len = Self::compact_length(input);
        assert_eq!(len, input.len());
        let png = png::Decoder::new(std::io::Cursor::new(input));
        let mut reader = png.read_info().unwrap();
        let mut rgb = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut rgb).unwrap();
        assert_eq!(
            (info.width, info.height),
            (u32::from(rect.width), u32::from(rect.height))
        );
        rgb.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| self.pack_rgb(pixel))
            .collect()
    }

    fn tight_pixel(&self, input: &mut &[u8]) -> Vec<u8> {
        let format = self.format;
        let compact = format.bits_per_pixel == 32
            && format.depth == 24
            && format.red_max == 255
            && format.green_max == 255
            && format.blue_max == 255;
        if compact {
            let rgb = input.copy_to_bytes(3);
            self.pack_rgb(&rgb)
        } else {
            input
                .copy_to_bytes(usize::from(format.bits_per_pixel / 8))
                .to_vec()
        }
    }

    fn decode_tight(&mut self, input: &mut &[u8], rect: Rect) -> Vec<u8> {
        let control = input.get_u8();
        for (index, stream) in self.tight.iter_mut().enumerate() {
            if control & (1 << index) != 0 {
                stream.0.reset(true);
            }
        }
        let mode = control >> 4;
        if mode == 8 {
            let color = self.tight_pixel(input);
            assert!(input.is_empty());
            return color.repeat(rect.area());
        }
        assert!(mode <= 7 || mode == 10 || mode == 14);
        let filter = if mode & 4 != 0 { input.get_u8() } else { 0 };
        let palette = if filter == 1 {
            let count = usize::from(input.get_u8()) + 1;
            (0..count)
                .map(|_| self.tight_pixel(input))
                .collect::<Vec<_>>()
        } else {
            assert_eq!(filter, 0);
            Vec::new()
        };
        let mut pixel_probe = &[0; 4][..];
        self.tight_pixel(&mut pixel_probe);
        let pixel_bytes = 4 - pixel_probe.len();
        let row_bytes = usize::from(rect.width).div_ceil(8);
        let size = match palette.len() {
            0 => rect.area() * pixel_bytes,
            2 => row_bytes * usize::from(rect.height),
            _ => rect.area(),
        };
        let data = if size < 12 {
            input.to_vec()
        } else {
            let len = Self::compact_length(input);
            assert_eq!(len, input.len());
            if mode >= 10 {
                input.to_vec()
            } else {
                self.tight[usize::from(mode & 3)].read(input)
            }
        };
        assert_eq!(data.len(), size);
        let mut source = &data[..];
        let mut pixels = Vec::new();
        for position in 0..rect.area() {
            if palette.is_empty() {
                pixels.extend(self.tight_pixel(&mut source));
                continue;
            }
            let index = if palette.len() == 2 {
                let row = position / usize::from(rect.width);
                let column = position % usize::from(rect.width);
                let byte = data[row * row_bytes + column / 8];
                usize::from((byte >> (7 - column % 8)) & 1)
            } else {
                usize::from(data[position])
            };
            pixels.extend_from_slice(&palette[index]);
        }
        pixels
    }
}

pub struct Canvas {
    width: u16,
    height: u16,
    bpp: usize,
    pub pixels: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u16, height: u16, bpp: usize) -> Self {
        let size = usize::from(width) * usize::from(height) * bpp;
        Self {
            width,
            height,
            bpp,
            pixels: vec![0; size],
        }
    }

    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    fn tiles(&self, size: usize) -> impl Iterator<Item = Rect> + use<> {
        let width = self.width;
        let height = self.height;
        (0..height).step_by(size).flat_map(move |y| {
            (0..width).step_by(size).map(move |x| {
                Rect::new(
                    x,
                    y,
                    (width - x).min(size as u16),
                    (height - y).min(size as u16),
                )
            })
        })
    }

    fn fill(&mut self, rect: Rect, pixel: &[u8]) {
        assert_eq!(pixel.len(), self.bpp);
        assert_eq!(rect.intersect(self.bounds()), Some(rect));
        for y in rect.y..rect.y + rect.height {
            let start = (usize::from(y) * usize::from(self.width) + usize::from(rect.x)) * self.bpp;
            let end = start + usize::from(rect.width) * self.bpp;
            for target in self.pixels[start..end].chunks_exact_mut(self.bpp) {
                target.copy_from_slice(pixel);
            }
        }
    }

    pub fn blit(&mut self, rect: Rect, pixels: &[u8]) {
        assert_eq!(pixels.len(), rect.area() * self.bpp);
        assert_eq!(rect.intersect(self.bounds()), Some(rect));
        let row_bytes = usize::from(rect.width) * self.bpp;
        for (row, source) in pixels.chunks_exact(row_bytes).enumerate() {
            let y = usize::from(rect.y) + row;
            let start = (y * usize::from(self.width) + usize::from(rect.x)) * self.bpp;
            self.pixels[start..start + row_bytes].copy_from_slice(source);
        }
    }
}
