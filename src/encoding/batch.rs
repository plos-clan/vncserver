use bytes::{BufMut, BytesMut};
use std::io;

use super::compression::Level;
use super::surface::Texture;
use super::tight::{Filter, Format, JpegSettings};
use super::{Effort, Encoder, Still, Surface};
use crate::frame::{Image, ImageRegion, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum History {
    Ordered,
    Linked,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Fidelity {
    Exact = 0xff00_0000,
    Approximate = 0x7f00_0000,
    Video = 0x3f00_0000,
}

pub(crate) enum Encoded {
    Written(Fidelity),
    Full,
}

enum Method {
    Tight(Filter),
    Planar {
        level: Level,
        fallback: Option<JpegSettings>,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum JpegMode {
    Compact,
    Adaptive { rate: f64, chroma_budget: bool },
    High,
}

pub(crate) struct BatchPlan {
    pub(crate) history: History,
    pub(crate) effort: Effort,
    pub(crate) jpeg: Option<JpegMode>,
    pub(crate) photo_effort: Effort,
    pub(crate) limit: usize,
}

impl BatchPlan {
    fn effort(&self, surface: Surface) -> Effort {
        use Effort::{Balanced, Fast, Fastest};
        match (surface, self.effort) {
            (Surface::Gradient, _) | (_, Fastest) => Fastest,
            (Surface::Text, Fast) if self.history == History::Linked => Balanced,
            (Surface::Illustration | Surface::Photo, _) => self.photo_effort,
            _ => self.effort,
        }
    }

    fn jpeg_settings(&self, kind: Surface, encoder: &Encoder) -> Option<JpegSettings> {
        if !matches!(kind, Surface::Photo | Surface::Illustration) {
            return None;
        }
        let mode = self.jpeg?;
        let base = encoder.options.jpeg_quality(encoder.format)?;
        let extra = match (mode, kind) {
            (JpegMode::High, _) => 6,
            (_, Surface::Illustration) => 3,
            _ => 0,
        };
        let quality = (base + extra).min(100);
        Some(JpegSettings { quality, mode })
    }

    fn method(&self, src: ImageRegion<'_>, kind: Surface, encoder: &Encoder) -> Method {
        if kind == Surface::Text && self.history == History::Linked {
            return Method::Tight(Filter::Text);
        }
        if matches!(kind, Surface::Flat | Surface::Text) {
            return Method::Tight(Filter::Copy);
        }
        let planar = encoder.planar_enabled();
        if let Some(settings) = self.jpeg_settings(kind, encoder) {
            if !planar || !Texture::predictable(src) {
                return Method::Tight(Filter::Jpeg(settings));
            }
            return Method::Planar {
                level: Level::Fast,
                fallback: Some(settings),
            };
        }
        if !encoder.format.tight_rgb() || !Texture::correlated(src) {
            return Method::Tight(Filter::Copy);
        }
        if !planar {
            return Method::Tight(Filter::Gradient);
        }
        let level = if kind == Surface::Gradient {
            Level::Fast
        } else {
            Level::Fastest
        };
        Method::Planar {
            level,
            fallback: None,
        }
    }
}

pub(super) struct Density {
    desktop: f64,
    continuous: f64,
}

impl Default for Density {
    fn default() -> Self {
        Self {
            desktop: 1.0,
            continuous: 2.0,
        }
    }
}

impl Density {
    fn sample(&mut self, kind: Surface, pixels: usize, bytes: usize) {
        if pixels < 4096 || matches!(kind, Surface::Solid(_)) {
            return;
        }
        let rate = (bytes as f64 / pixels as f64).clamp(0.25, 4.0);
        match kind {
            Surface::Text | Surface::Flat => {
                self.desktop = rate.max(rate.midpoint(self.desktop));
            }
            _ => self.continuous = rate,
        }
    }

    fn estimate(&self, kind: Surface, room: usize) -> usize {
        let density = match kind {
            Surface::Text | Surface::Flat => self.desktop * 1.25,
            _ => self.continuous * 1.08,
        };
        ((room - 128) as f64 / density.min(4.0)) as usize
    }
}

pub(crate) struct Batch<'a> {
    encoder: &'a mut Encoder,
    plan: BatchPlan,
}

impl<'a> Batch<'a> {
    pub(crate) fn new(encoder: &'a mut Encoder, plan: BatchPlan) -> Self {
        Self { encoder, plan }
    }

    pub(crate) fn finish(self, publish: bool) {
        self.encoder.tight.reset |= !publish;
    }

    pub(crate) fn partition(&self, tile: Rect, room: usize) -> Option<Rect> {
        if room < self.encoder.minimum_batch() {
            return None;
        }
        let available = room.min(self.encoder.tile_limit());
        let (width, height) = self.encoder.options.tile_size(tile, available);
        let head = Rect {
            width,
            height,
            ..tile
        };
        (head != tile).then_some(head)
    }

    pub(crate) fn fit(&self, mut tile: Rect, kind: Surface, used: usize) -> Option<Rect> {
        let encoder = &self.encoder;
        let options = encoder.options;
        if matches!(kind, Surface::Solid(_)) {
            (tile.width, tile.height) = options.dimensions(tile, tile.area());
            return Some(tile);
        }
        let remaining = self.plan.limit.saturating_sub(used);
        let room = remaining.min(encoder.tile_limit());
        if room < encoder.minimum_batch() {
            return None;
        }
        let photo = matches!(kind, Surface::Photo | Surface::Illustration);
        if self.plan.jpeg_settings(kind, encoder).is_none() {
            let continuous = photo || kind == Surface::Gradient;
            if !matches!(options.primary, Still::Tight(_)) {
                (tile.width, tile.height) = options.tile_size(tile, room);
                return Some(tile);
            }
            let area = encoder.density.estimate(kind, room);
            let rows = area / usize::from(tile.width);
            let small = remaining < self.plan.limit / 2 && area < tile.area();
            if continuous && small && rows < 8 {
                return None;
            }
            (tile.width, tile.height) = options.dimensions(tile, area);
            return Some(tile);
        }
        let safe = room.saturating_sub(16) / 4;
        let estimate = encoder.tight.entropy.tile_area(room);
        let area = (estimate * 7 / 8).max(safe);
        if area < tile.area() || tile.width > JpegSettings::WIDTH {
            (tile.width, tile.height) = JpegSettings::size(tile, area);
        }
        Some(tile)
    }

    pub(crate) fn encode(
        &mut self,
        image: Image<'_>,
        rect: Rect,
        surface: Surface,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let start = output.len();
        let tile = self.encoder.tile_limit().saturating_sub(8);
        let room = self.plan.limit.saturating_sub(start).min(tile);
        let format = self.encoder.format;
        let region = ImageRegion { image, rect };
        if self.encoder.options.primary == Still::Raw {
            return Ok(format.raw(region, room, output));
        }
        let result = self.compress(region, surface, room, output)?;
        if !matches!(result, Encoded::Written(_)) {
            output.truncate(start);
            return Ok(result);
        }
        if matches!(result, Encoded::Written(Fidelity::Exact)) {
            let bytes = output.len() - start;
            self.encoder.density.sample(surface, rect.area(), bytes);
        }
        if output.len() - start <= room {
            return Ok(result);
        }
        output.truncate(start);
        if matches!(surface, Surface::Solid(_)) {
            return Ok(Encoded::Full);
        }
        self.encoder.tight.reset = true;
        Ok(format.raw(region, room, output))
    }

    fn compress(
        &mut self,
        source: ImageRegion<'_>,
        surface: Surface,
        room: usize,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let exact = Encoded::Written(Fidelity::Exact);
        let encoder = &mut *self.encoder;
        let options = encoder.options;
        let format = encoder.format;
        let tight = matches!(options.primary, Still::Tight(_));
        let fill = match surface {
            Surface::Solid(color) => Some(color),
            Surface::Flat if tight => source.solid(),
            _ => None,
        };
        if let Some(color) = fill {
            output.put_i32(options.primary.id());
            format.fill(color, output);
            return Ok(exact);
        }
        let effort = self.plan.effort(surface);
        let room = room.saturating_sub(8);
        let limit = if tight {
            room.min(source.rect.area().div_ceil(8) + 64)
        } else {
            room
        };
        if self.plan.history == History::Ordered
            && let Some(codec) = options.zrle(surface)
            && encoder.zrle.prepare(source, format, limit)
        {
            let compression = options.compression(codec, effort, surface);
            output.put_i32(Still::Zrle(codec).id());
            encoder.zrle.write(compression, output)?;
            return Ok(exact);
        }
        let Still::Tight(codec) = options.primary else {
            return Ok(Encoded::Full);
        };
        let method = self.plan.method(source, surface, encoder);
        let filter = match method {
            Method::Tight(filter) => filter,
            Method::Planar { level, fallback } => {
                let start = output.len();
                output.put_i32(super::PLANAR);
                encoder.planar.encode(source, level, output)?;
                let jpeg = fallback.filter(|_| output.len() - start > limit);
                let Some(settings) = jpeg else {
                    return Ok(exact);
                };
                output.truncate(start);
                Filter::Jpeg(settings)
            }
        };
        let settings = Format {
            pixels: format,
            compression: options.compression(codec, effort, surface),
            filter,
        };
        let image = source.crop(&mut encoder.crop);
        output.put_i32(options.primary.id());
        encoder.tight.encode(image, settings, output)
    }
}
