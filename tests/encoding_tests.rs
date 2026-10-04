mod support;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use support::decoders::{Canvas, Decoder};
use vncserver::encoding::*;

const ENCODINGS: [i32; 10] = [
    ENCODING_RAW,
    ENCODING_RRE,
    ENCODING_CORRE,
    ENCODING_HEXTILE,
    ENCODING_ZLIB,
    ENCODING_ZLIBHEX,
    ENCODING_ZRLE,
    ENCODING_ZYWRLE,
    ENCODING_TIGHT,
    ENCODING_TIGHTPNG,
];

struct RoundTrip {
    encoder: Encoder,
    decoder: Decoder,
    bpp: usize,
}

impl RoundTrip {
    fn new(encoding: i32, format: PixelFormat) -> Self {
        let mut encoder = Encoder::default();
        encoder.select(&[encoding]);
        encoder.set_format(format).unwrap();
        Self {
            encoder,
            decoder: Decoder::new(format),
            bpp: usize::from(format.bits_per_pixel / 8),
        }
    }

    fn check(&mut self, rgba: &[u8], width: u16, height: u16) {
        let mut canvas = Canvas::new(width, height, self.bpp);
        let image = Image::new(rgba, width, height).unwrap();
        let mut area = 0;
        self.encoder
            .encode(image, |encoded| {
                let rect = encoded.rect;
                area += rect.area();
                let pixels = self.decoder.decode(encoded);
                canvas.blit(rect, &pixels);
            })
            .unwrap();
        assert_eq!(area, usize::from(width) * usize::from(height));
        assert_eq!(canvas.pixels, self.decoder.expected(rgba));
    }
}

#[test]
fn every_encoding_supports_negotiated_pixel_formats() {
    let rgba = PixelFormat::rgba32();
    let mut big_rgba = rgba;
    big_rgba.big_endian_flag = 1;
    let mut bgra = rgba;
    bgra.red_shift = 16;
    bgra.blue_shift = 0;
    let mut high_rgb = rgba;
    high_rgb.red_shift = 8;
    high_rgb.green_shift = 16;
    high_rgb.blue_shift = 24;
    let rgb565 = PixelFormat::rgb565();
    let mut big_rgb565 = rgb565;
    big_rgb565.big_endian_flag = 1;
    let formats = [
        rgba,
        big_rgba,
        bgra,
        high_rgb,
        rgb565,
        big_rgb565,
        PixelFormat::rgb555(),
        PixelFormat::bgr233(),
    ];
    let mut rng = StdRng::seed_from_u64(0);
    let mut random = vec![0; 65 * 67 * 4];
    rng.fill(random.as_mut_slice());
    let mono: Vec<_> = (0..17 * 19)
        .flat_map(|pixel| {
            if pixel % 3 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        })
        .collect();
    for (encoding, format) in ENCODINGS
        .into_iter()
        .flat_map(|encoding| formats.map(|format| (encoding, format)))
    {
        let mut roundtrip = RoundTrip::new(encoding, format);
        roundtrip.check(&[255, 0, 0, 255], 1, 1);
        roundtrip.check(&mono, 17, 19);
        roundtrip.check(&random, 65, 67);
        roundtrip.check(&random, 65, 67);
    }
}

#[test]
fn corre_preserves_rectangles_across_tile_boundaries() {
    let mut rng = StdRng::seed_from_u64(1);
    let mut pixels = vec![0; 257 * 257 * 4];
    rng.fill(pixels.as_mut_slice());
    RoundTrip::new(ENCODING_CORRE, PixelFormat::rgb565()).check(&pixels, 257, 257);
}

#[test]
fn persistent_compression_handles_large_incompressible_frames() {
    let mut rng = StdRng::seed_from_u64(2);
    let mut pixels = vec![0; 960 * 540 * 4];
    rng.fill(pixels.as_mut_slice());
    for encoding in [ENCODING_ZLIB, ENCODING_ZRLE, ENCODING_TIGHT] {
        let mut roundtrip = RoundTrip::new(encoding, PixelFormat::rgba32());
        roundtrip.check(&pixels, 960, 540);
        roundtrip.check(&pixels, 960, 540);
    }
}

#[test]
fn randomized_frame_sequences_roundtrip() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut sessions: Vec<_> = ENCODINGS
        .into_iter()
        .map(|encoding| RoundTrip::new(encoding, PixelFormat::rgb565()))
        .collect();
    let mut pixels = Vec::new();
    for _ in 0..128 {
        let width = rng.random_range(1..=67);
        let height = rng.random_range(1..=67);
        pixels.resize(usize::from(width) * usize::from(height) * 4, 0);
        rng.fill(pixels.as_mut_slice());
        let index = rng.random_range(0..sessions.len());
        sessions[index].check(&pixels, width, height);
    }
}

#[test]
fn rejects_invalid_image_dimensions_and_lengths() {
    assert!(Image::new(&[], 0, 0).is_err());
    assert!(Image::new(&[], 1, 1).is_err());
    assert!(Image::new(&[0; 5], 1, 1).is_err());
    assert!(Image::new(&[0; 4], 1, 1).is_ok());
}

#[test]
fn every_encoding_roundtrips_the_golden_source_images() {
    for (encoding, (width, height)) in ENCODINGS
        .into_iter()
        .flat_map(|encoding| [(64, 64), (100, 75)].map(|size| (encoding, size)))
    {
        let name = format!("tests/fixtures/frame_{width}x{height}.rgba");
        let pixels = std::fs::read(name).unwrap();
        RoundTrip::new(encoding, PixelFormat::rgba32()).check(&pixels, width, height);
    }
}

#[test]
fn compression_preferences_can_change_without_resetting_streams() {
    let mut rng = StdRng::seed_from_u64(7);
    let mut pixels = vec![0; 17 * 19 * 4];
    rng.fill(pixels.as_mut_slice());
    let encodings = [ENCODING_ZLIB, ENCODING_ZRLE, ENCODING_TIGHT];
    for encoding in encodings {
        let mut roundtrip = RoundTrip::new(encoding, PixelFormat::rgba32());
        for level in [0, 9, 3, 0, 6] {
            roundtrip.encoder.select(&[encoding, -256 + level]);
            roundtrip.check(&pixels, 17, 19);
        }
    }
}

#[test]
fn skinny_images_do_not_overflow_tight_tile_dimensions() {
    let pixels = [255, 0, 0, 255].repeat(65_535);
    for encoding in [ENCODING_TIGHT, ENCODING_TIGHTPNG] {
        let mut roundtrip = RoundTrip::new(encoding, PixelFormat::rgba32());
        roundtrip.check(&pixels, 1, 65_535);
        roundtrip.check(&pixels, 65_535, 1);
    }
}
