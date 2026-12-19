use bytes::{BufMut, BytesMut};
use std::io;

use super::compression::{Algorithm, Level};
use super::image::Region;
use super::tight::{Filter, Format, JpegSettings};
use super::{Effort, Encoder, Image, PixelFormat, Still, Surface};
use crate::rect::Rect;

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

enum Method {
    Tight(Filter),
    Planar(Level),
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
            (_, _, Filter::Continuous | Filter::Copy) => self.photo_effort,
            _ => self.effort,
        }
    }

    fn method(
        &self,
        image: Image<'_>,
        surface: Surface,
        options: &super::Options,
        format: PixelFormat,
    ) -> Method {
        if matches!(surface, Surface::Flat | Surface::Text) {
            let radius = if surface == Surface::Flat { 14 } else { 18 };
            let quality = options.quality.filter(|_| !self.detail);
            let tolerance = quality.map(|level| radius - level);
            return Method::Tight(Filter::Adaptive(tolerance));
        }
        if surface == Surface::Photo
            && let Some(quality) = options.jpeg_quality(format)
        {
            let settings = JpegSettings {
                quality,
                bytes_per_second: self.jpeg_rate,
            };
            return Method::Tight(Filter::Jpeg(settings));
        }
        let zstd = options.primary == Still::Tight(Algorithm::Zstd);
        if !options.planar || !zstd || format != PixelFormat::RGBA32 {
            return Method::Tight(Filter::Continuous);
        }
        if !image.correlated() {
            return Method::Tight(Filter::Copy);
        }
        let level = match (surface, self.effort) {
            (Surface::Gradient, Effort::Fastest) => Level::Fastest,
            (Surface::Gradient, _) => Level::Fast,
            _ => Level::Fastest,
        };
        Method::Planar(level)
    }
}

pub(crate) struct Batch<'a> {
    encoder: &'a mut Encoder,
    plan: BatchPlan,
}

impl Encoder {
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
        let encoder = &self.encoder;
        if encoder.options.jpeg_quality(encoder.format).is_none() {
            return (!retry).then_some(tile);
        }
        if room < JpegSettings::HEADER {
            return None;
        }
        let estimate = encoder.tight.entropy.tile_area(room);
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
        image: Image<'_>,
        rect: Rect,
        kind: TileKind,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let start = output.len();
        let room = self.plan.limit.saturating_sub(start);
        let format = self.encoder.format;
        let region = Region { image, rect };
        if self.encoder.options.primary == Still::Raw {
            return Ok(region.raw(format, room, output));
        }
        let result = self.compress(region, kind, output)?;
        if !matches!(result, Encoded::Written(_)) {
            output.truncate(start);
            return Ok(result);
        }
        if output.len() <= self.plan.limit {
            return Ok(result);
        }
        self.encoder.tight.reset = true;
        output.truncate(start);
        Ok(region.raw(format, room, output))
    }

    fn compress(
        &mut self,
        source: Region<'_>,
        kind: TileKind,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let encoder = &mut *self.encoder;
        let options = encoder.options;
        let format = encoder.format;
        let tight = matches!(options.primary, Still::Tight(_));
        let region = if tight {
            let image = source.crop(&mut encoder.crop);
            let rect = Rect::new(0, 0, image.width, image.height);
            Region { image, rect }
        } else {
            source
        };
        let image = region.image;
        let surface = match kind {
            TileKind::Refined => Surface::Text,
            TileKind::Original(surface) if !tight => surface,
            TileKind::Original(Surface::Flat | Surface::Text) => Surface::classify(image),
            TileKind::Original(surface) => surface,
        };
        let room = self.plan.limit.saturating_sub(output.len() + 8);
        let limit = if tight {
            room.min(region.rect.area().div_ceil(8) + 64)
        } else {
            room
        };
        if self.plan.route == Route::Ordered
            && let Some(codec) = options.zrle(surface)
            && encoder.zrle.prepare(region, format, limit)
        {
            let effort = self.plan.effort(kind, &Filter::Adaptive(None));
            let compression = options.policy(codec, effort, surface);
            output.put_i32(Still::Zrle(codec).id());
            encoder.zrle.write(compression, output)?;
            return Ok(Encoded::Written(format.fidelity()));
        }
        let Still::Tight(codec) = options.primary else {
            return Ok(Encoded::Full);
        };
        let filter = match self.plan.method(image, surface, &options, format) {
            Method::Planar(level) => {
                output.put_i32(super::PLANAR);
                encoder.planar.encode(image, level, output)?;
                return Ok(Encoded::Written(Fidelity::Exact));
            }
            Method::Tight(filter) => filter,
        };
        let effort = self.plan.effort(kind, &filter);
        let settings = Format {
            pixels: format,
            compression: options.policy(codec, effort, surface),
            filter,
        };
        output.put_i32(options.primary.id());
        encoder.tight.encode(image, settings, output)
    }
}
