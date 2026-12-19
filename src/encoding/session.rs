use bytes::{BufMut, BytesMut};
use std::io;

use super::desktop::{Layout, Shades, Surface};
use super::h264::Video;
use super::jpeg::JpegSettings;
use super::planar::Planar;
use super::tight::{Filter, Format, TightEncoder};
use super::zrle::ZrleEncoder;
use super::{Algorithm, Compression, Effort, Level, PixelFormat};
use crate::rect::Rect;

#[derive(Clone, Copy)]
pub(crate) struct Image<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl<'a> Image<'a> {
    pub fn new(data: &'a [u8], width: u16, height: u16) -> io::Result<Self> {
        let pixels = usize::from(width) * usize::from(height);
        if width == 0 || height == 0 || pixels.checked_mul(4) != Some(data.len()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "image size"));
        }
        Ok(Self {
            data,
            width,
            height,
        })
    }

    pub(super) fn correlated(self) -> bool {
        let pairs = self.data.as_chunks::<4>().0.windows(2);
        let step = pairs.len().div_ceil(512).max(1) | 1;
        let samples = pairs.step_by(step);
        let count = samples.len();
        let contrast: usize = samples
            .map(|pair| {
                let [r, g, b, _] = pair[0];
                let [x, y, z, _] = pair[1];
                usize::from(r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z)))
            })
            .sum();
        let noise = usize::from(u8::MAX) / 3;
        contrast < count * noise
    }

    fn crop(self, rect: Rect, scratch: &'a mut Vec<u8>) -> Self {
        let data = if rect.width == self.width || rect.height == 1 {
            let start = usize::from(rect.y) * usize::from(self.width) + usize::from(rect.x);
            &self.data[start * 4..(start + rect.area()) * 4]
        } else {
            scratch.clear();
            scratch.reserve(rect.area() * 4);
            for row in self.rows(rect) {
                scratch.extend_from_slice(row);
            }
            scratch.as_slice()
        };
        Self {
            data,
            width: rect.width,
            height: rect.height,
        }
    }

    pub(crate) fn rows(self, rect: Rect) -> impl Iterator<Item = &'a [u8]> {
        let stride = usize::from(self.width) * 4;
        let start = usize::from(rect.y) * stride + usize::from(rect.x) * 4;
        let width = usize::from(rect.width) * 4;
        self.data[start..]
            .chunks(stride)
            .take(usize::from(rect.height))
            .map(move |row| &row[..width])
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Still {
    #[default]
    Raw,
    Tight(Algorithm),
    Zrle(Algorithm),
}

impl Still {
    const ENCODINGS: [(i32, Self); 5] = [
        (0, Self::Raw),
        (7, Self::Tight(Algorithm::Zlib)),
        (16, Self::Zrle(Algorithm::Zlib)),
        (26, Self::Tight(Algorithm::Zstd)),
        (28, Self::Zrle(Algorithm::Zstd)),
    ];

    fn id(self) -> i32 {
        let &(id, _) = Self::ENCODINGS
            .iter()
            .find(|&&(_, codec)| codec == self)
            .unwrap();
        id
    }
}

#[derive(Clone, Copy)]
struct Options {
    format: PixelFormat,
    quality: Option<u8>,
    compression: u8,
    primary: Still,
    alternate: Option<Algorithm>,
    planar: bool,
}

impl Options {
    fn select<'a>(
        &self,
        image: Image<'a>,
        kind: TileKind,
        shades: &'a mut Shades,
        detail: bool,
    ) -> Option<(Image<'a>, Surface)> {
        let surface = match kind {
            TileKind::Refined => Surface::Text,
            TileKind::Original(surface) if !matches!(self.primary, Still::Tight(_)) => {
                return Some((image, surface));
            }
            TileKind::Original(surface @ (Surface::Gradient | Surface::Photo)) => surface,
            TileKind::Original(_) => Surface::classify(image),
        };
        let Some(quality) = self.quality else {
            return Some((image, surface));
        };
        let radius = match surface {
            Surface::Gradient | Surface::Photo => return Some((image, surface)),
            Surface::Flat => 14,
            Surface::Text => 18,
        };
        if detail {
            return Some((image, surface));
        }
        let tolerance = radius - quality;
        match shades.prepare(image, tolerance) {
            Some(pixels) => Some((pixels, surface)),
            None if kind == TileKind::Refined => Some((image, surface)),
            None => None,
        }
    }

    fn compression(&self, codec: Algorithm, effort: Effort, surface: Surface) -> Compression {
        if codec == Algorithm::Zlib {
            return Compression::Zlib(self.compression);
        }
        let profile = self.quality.is_none().then_some(surface);
        let level = match (effort, profile) {
            (Effort::Fastest, _) => Level::Fastest,
            (Effort::Fast, _) => Level::Fast,
            (Effort::Compact, None) => Level::Compact,
            (Effort::Balanced, Some(Surface::Flat | Surface::Text)) => Level::Light,
            _ => Level::Balanced,
        };
        Compression::Zstd(level)
    }

    fn jpeg_quality(&self) -> Option<u8> {
        const LEVELS: [u8; 10] = [15, 29, 41, 42, 62, 77, 86, 89, 92, 100];
        if !matches!(self.primary, Still::Tight(_)) {
            return None;
        }
        if !matches!(self.format.bits_per_pixel, 16 | 32) {
            return None;
        }
        LEVELS.get(usize::from(self.quality?)).copied()
    }

    fn zrle(&self, surface: Surface, pixels: usize, room: usize) -> Option<(Algorithm, usize)> {
        match self.primary {
            Still::Zrle(codec) => Some((codec, room)),
            Still::Tight(_) if surface == Surface::Flat => {
                let bitmap = pixels.div_ceil(8);
                Some((self.alternate?, room.min(bitmap + 64)))
            }
            _ => None,
        }
    }

    fn tile_size(&self, bounds: Rect, limit: usize) -> (u16, u16) {
        let maximum = limit - 128;
        let (width, area) = match self.primary {
            Still::Tight(_) => (bounds.width.min(2048), maximum / 4),
            Still::Zrle(_) => (bounds.width, maximum / 6),
            Still::Raw => (bounds.width, maximum / 4),
        };
        let width = area.min(usize::from(width)) as u16;
        let rows = area / usize::from(width);
        let height = rows.min(usize::from(bounds.height)) as u16;
        (width, height)
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: PixelFormat::RGBA32,
            quality: None,
            compression: 6,
            primary: Still::Raw,
            alternate: None,
            planar: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    options: Options,
    pages: bool,
    copy_rect: bool,
    video: bool,
}

impl FromIterator<i32> for Selection {
    fn from_iter<I: IntoIterator<Item = i32>>(ids: I) -> Self {
        let mut selected = Self::default();
        let mut primary = None;
        let options = &mut selected.options;
        for id in ids {
            if let Some(&(_, codec)) = Still::ENCODINGS.iter().find(|&&(code, _)| code == id) {
                primary.get_or_insert(codec);
                if let Still::Zrle(algorithm) = codec {
                    options.alternate.get_or_insert(algorithm);
                }
                continue;
            }
            match id {
                super::PAGE => selected.pages = true,
                super::PLANAR => options.planar = true,
                super::ENCODING_COPY_RECT => selected.copy_rect = true,
                super::ENCODING_H264 => selected.video = true,
                -32..=-23 => options.quality = Some((id + 32) as u8),
                -256..=-247 => options.compression = (id + 256) as u8,
                _ => {}
            }
        }
        options.primary = primary.unwrap_or_default();
        selected
    }
}

#[derive(Default)]
pub(crate) struct Encoder {
    pub(crate) video: Option<Video>,
    pub(crate) copy_rect: bool,
    pub pages: bool,
    planar: Planar,
    options: Options,
    layout: Layout,
    shades: Shades,
    zrle: ZrleEncoder,
    tight: TightEncoder,
    tile: Vec<u8>,
}

impl Encoder {
    pub fn configure(&mut self, format: Option<PixelFormat>, selection: Option<Selection>) {
        let format = format.unwrap_or(self.options.format);
        if let Some(selected) = selection {
            self.options = selected.options;
            self.pages = selected.pages;
            self.copy_rect = selected.copy_rect;
            self.video = selected
                .video
                .then(|| Video::new(self.options.quality.unwrap_or(6)));
        }
        self.options.format = format;
        self.tight.reset = true;
    }

    pub fn refresh_limit(&self) -> usize {
        if self.options.primary == Still::Raw && self.options.quality.is_none() {
            return usize::MAX;
        }
        let quality = self.options.quality.unwrap_or(6);
        usize::from(quality.clamp(3, 6)) * 32 * 1024
    }

    pub fn independent(&self) -> bool {
        !matches!(self.options.primary, Still::Zrle(_))
    }

    pub fn minimum_batch(&self) -> usize {
        match self.options.primary {
            Still::Raw => 128 + 4,
            Still::Tight(_) => 128 + 16 * 8 * 4,
            Still::Zrle(_) => 128 + 64 * 6,
        }
    }

    pub fn tiles(
        &mut self,
        image: Image<'_>,
        crop: Rect,
        limit: usize,
    ) -> impl Iterator<Item = (Rect, Surface)> + '_ {
        let options = self.options;
        let lossy = options.jpeg_quality().is_some();
        let estimated = self.tight.entropy.tile_area(limit / 2);
        let area = estimated.max((limit - 128) / 4);
        let split = lossy || options.primary == Still::Tight(Algorithm::Zstd);
        let zones = self.layout.divide(image, crop, split);
        zones.iter().flat_map(move |&(bounds, surface)| {
            let (width, height) = if lossy && surface == Surface::Photo {
                JpegSettings::size(bounds, area)
            } else {
                options.tile_size(bounds, limit)
            };
            bounds.tiles(width, height).map(move |tile| (tile, surface))
        })
    }

    pub fn batch(&mut self, plan: BatchPlan) -> Batch<'_> {
        if plan.route == Route::Independent {
            self.tight.reset = true;
        }
        Batch {
            encoder: self,
            plan,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Ordered,
    Independent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TileKind {
    Original(Surface),
    Refined,
}

#[derive(Clone, Copy)]
pub(crate) enum Fidelity {
    Exact,
    Approximate,
}

pub(crate) enum Encoded {
    Written(Fidelity),
    Split(u16, u16),
    Full,
}

pub(crate) struct BatchPlan {
    pub route: Route,
    pub effort: Effort,
    pub detail: bool,
    pub jpeg_rate: Option<f64>,
    pub photo_effort: Effort,
    pub limit: usize,
}

impl BatchPlan {
    fn effort(&self, kind: TileKind, filter: &Filter) -> Effort {
        match (self.effort, kind, filter) {
            (Effort::Fastest, ..) => Effort::Fastest,
            (_, TileKind::Original(Surface::Gradient), _) => Effort::Fastest,
            (_, TileKind::Refined, _) => Effort::Fast,
            (_, _, Filter::Continuous) => self.photo_effort,
            _ => self.effort,
        }
    }

    fn filter(&self, options: &Options, surface: Surface) -> Filter {
        if !matches!(options.primary, Still::Tight(_)) {
            return Filter::Adaptive;
        }
        match surface {
            Surface::Gradient => return Filter::Continuous,
            Surface::Flat | Surface::Text => return Filter::Adaptive,
            Surface::Photo => {}
        }
        let Some(quality) = options.jpeg_quality() else {
            return Filter::Continuous;
        };
        let settings = JpegSettings {
            quality,
            bytes_per_second: self.jpeg_rate,
        };
        Filter::Jpeg(settings)
    }
}

pub(crate) struct Batch<'a> {
    encoder: &'a mut Encoder,
    plan: BatchPlan,
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if self.plan.route == Route::Independent {
            self.encoder.tight.reset = true;
        }
    }
}

impl Batch<'_> {
    pub fn partition(&self, tile: Rect) -> io::Result<(u16, u16)> {
        let size = self.encoder.options.tile_size(tile, self.plan.limit);
        if size == (tile.width, tile.height) {
            return Err(io::Error::other("insufficient room for rectangle"));
        }
        Ok(size)
    }

    pub fn fit(&self, mut tile: Rect, room: usize, retry: bool) -> Option<Rect> {
        let safe = room.saturating_sub(16) / 4;
        if tile.area() <= safe {
            return Some(tile);
        }
        let options = &self.encoder.options;
        if options.jpeg_quality().is_none() {
            return (!retry).then_some(tile);
        }
        if room < JpegSettings::HEADER {
            return None;
        }
        let estimate = self.encoder.tight.entropy.tile_area(room);
        let area = if retry {
            safe
        } else {
            (estimate * 7 / 8).max(safe)
        };
        if area < tile.area() {
            (tile.width, tile.height) = JpegSettings::size(tile, area);
        }
        Some(tile)
    }

    pub fn encode(
        &mut self,
        source: Image<'_>,
        tile: Rect,
        kind: TileKind,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let encoder = &mut *self.encoder;
        let options = &encoder.options;
        let image = source.crop(tile, &mut encoder.tile);
        let start = output.len();
        let selected = options.select(image, kind, &mut encoder.shades, self.plan.detail);
        let (pixels, surface) = match selected {
            Some(pair) => pair,
            None => {
                if let Some((w, h)) = Shades::subdivision(tile) {
                    return Ok(Encoded::Split(w, h));
                }
                (image, Surface::Text)
            }
        };
        let filter = self.plan.filter(options, surface);
        let effort = self.plan.effort(kind, &filter);
        let compression = |codec| options.compression(codec, effort, surface);
        let limit = self.plan.limit;
        let remaining = limit.saturating_sub(start + 8);
        let full = options.format == PixelFormat::RGBA32;
        let original = if full {
            Fidelity::Exact
        } else {
            Fidelity::Approximate
        };
        let mapped = !std::ptr::eq(pixels.data, image.data);
        let mut fidelity = if mapped {
            Fidelity::Approximate
        } else {
            original
        };
        if self.plan.route == Route::Ordered
            && let Some((codec, room)) = options.zrle(surface, tile.area(), remaining)
            && encoder.zrle.prepare(pixels, &options.format, room)
        {
            output.put_i32(Still::Zrle(codec).id());
            encoder.zrle.write(compression(codec), output)?;
            return Ok(Encoded::Written(fidelity));
        }
        let planar = options.planar && full && matches!(filter, Filter::Continuous);
        let level = match surface {
            Surface::Gradient if !matches!(self.plan.effort, Effort::Fastest) => Level::Fast,
            _ => Level::Fastest,
        };
        match options.primary {
            Still::Raw => {
                output.put_i32(0);
                options.format.translate_into(image.data, output);
            }
            Still::Tight(Algorithm::Zstd) if planar && pixels.correlated() => {
                output.put_i32(super::PLANAR);
                encoder.planar.encode(pixels, level, output)?;
            }
            Still::Tight(codec) => {
                output.put_i32(options.primary.id());
                if matches!(filter, Filter::Jpeg(_)) {
                    fidelity = Fidelity::Approximate;
                }
                let format = Format::new(options.format, compression(codec), filter);
                encoder.tight.encode(pixels, format, output)?;
            }
            Still::Zrle(_) => return Ok(Encoded::Full),
        }
        if output.len() > limit {
            encoder.tight.reset = true;
            let raw = image.data.len() + 4;
            if start + raw > limit {
                return Ok(Encoded::Full);
            }
            fidelity = original;
            output.truncate(start);
            output.put_i32(Still::Raw.id());
            options.format.translate_into(image.data, output);
        }
        Ok(Encoded::Written(fidelity))
    }
}
