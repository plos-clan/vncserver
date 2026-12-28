use bytes::{BufMut, BytesMut};
use std::io;

use super::compression::Level;
use super::image::Region;
use super::tight::{Filter, Format, JpegSettings};
use super::{Effort, Encoder, Image, Still, Surface};
use crate::rect::Rect;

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
    Planar(Level),
}

#[derive(Clone, Copy)]
pub(crate) enum JpegMode {
    Compact,
    Adaptive(f64),
    High,
}

pub(crate) struct BatchPlan {
    pub history: History,
    pub effort: Effort,
    pub jpeg: Option<JpegMode>,
    pub photo_effort: Effort,
    pub limit: usize,
}

impl BatchPlan {
    fn method(&self, surface: Surface, encoder: &Encoder) -> Method {
        if surface == Surface::Text && self.history != History::Ordered {
            return Method::Tight(Filter::Text);
        }
        if matches!(surface, Surface::Flat | Surface::Text) {
            return Method::Tight(Filter::Copy);
        }
        if matches!(surface, Surface::Photo | Surface::Illustration)
            && let Some(mode) = self.jpeg
            && let Some(quality) = encoder.options.jpeg_quality(encoder.format)
        {
            let extra = match (mode, surface) {
                (JpegMode::High, _) => 6,
                (_, Surface::Illustration) => 3,
                _ => 0,
            };
            let quality = (quality + extra).min(100);
            let settings = JpegSettings { quality, mode };
            return Method::Tight(Filter::Jpeg(settings));
        }
        if !encoder.planar_enabled() {
            return Method::Tight(Filter::Continuous);
        }
        let level = match (surface, self.effort) {
            (Surface::Gradient, Effort::Fastest) => Level::Fastest,
            (Surface::Gradient, _) => Level::Fast,
            _ => Level::Fastest,
        };
        Method::Planar(level)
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
        if pixels < 4096 {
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

impl Encoder {
    pub fn batch(&mut self, plan: BatchPlan) -> Batch<'_> {
        Batch {
            encoder: self,
            plan,
        }
    }
}

impl Batch<'_> {
    pub fn finish(self, publish: bool) {
        self.encoder.tight.reset |= !publish;
    }

    pub fn partition(&self, tile: Rect, room: usize) -> Option<Rect> {
        if room < self.encoder.minimum_batch() {
            return None;
        }
        let (width, height) = self.encoder.options.tile_size(tile, room);
        let head = Rect {
            width,
            height,
            ..tile
        };
        (head != tile).then_some(head)
    }

    pub fn fit(&self, mut tile: Rect, kind: Surface, used: usize) -> Option<Rect> {
        let encoder = &self.encoder;
        let options = encoder.options;
        let remaining = self.plan.limit.saturating_sub(used);
        let room = remaining.min(encoder.tile_limit());
        if room < encoder.minimum_batch() {
            return None;
        }
        let photo = matches!(kind, Surface::Photo | Surface::Illustration);
        let jpeg = photo && self.plan.jpeg.is_some();
        if !jpeg || options.jpeg_quality(encoder.format).is_none() {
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

    pub fn encode(
        &mut self,
        image: Image<'_>,
        rect: Rect,
        surface: Surface,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let start = output.len();
        let room = self.plan.limit.saturating_sub(start);
        let format = self.encoder.format;
        let region = Region { image, rect };
        if self.encoder.options.primary == Still::Raw {
            return Ok(region.raw(format, room, output));
        }
        let result = self.compress(region, surface, output)?;
        if !matches!(result, Encoded::Written(_)) {
            output.truncate(start);
            return Ok(result);
        }
        if matches!(result, Encoded::Written(Fidelity::Exact)) {
            let bytes = output.len() - start;
            self.encoder.density.sample(surface, rect.area(), bytes);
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
        surface: Surface,
        output: &mut BytesMut,
    ) -> io::Result<Encoded> {
        let encoder = &mut *self.encoder;
        let options = encoder.options;
        let format = encoder.format;
        let tight = matches!(options.primary, Still::Tight(_));
        let method = self.plan.method(surface, encoder);
        let region = if tight {
            let image = source.crop(&mut encoder.crop);
            let rect = Rect::new(0, 0, image.width, image.height);
            Region { image, rect }
        } else {
            source
        };
        let image = region.image;
        let ordered = self.plan.history == History::Ordered;
        let effort = match (surface, self.plan.effort) {
            (Surface::Gradient, _) | (_, Effort::Fastest) => Effort::Fastest,
            (Surface::Text, Effort::Fast) if !ordered => Effort::Balanced,
            (Surface::Illustration | Surface::Photo, _) => self.plan.photo_effort,
            _ => self.plan.effort,
        };
        let room = self.plan.limit.saturating_sub(output.len() + 8);
        let limit = if tight {
            room.min(region.rect.area().div_ceil(8) + 64)
        } else {
            room
        };
        if ordered
            && let Some(codec) = options.zrle(surface)
            && encoder.zrle.prepare(region, format, limit)
        {
            let compression = options.policy(codec, effort, surface);
            output.put_i32(Still::Zrle(codec).id());
            encoder.zrle.write(compression, output)?;
            return Ok(Encoded::Written(Fidelity::Exact));
        }
        let Still::Tight(codec) = options.primary else {
            return Ok(Encoded::Full);
        };
        let filter = match method {
            Method::Planar(_) if !image.correlated() => Filter::Copy,
            Method::Planar(level) => {
                output.put_i32(super::PLANAR);
                encoder.planar.encode(image, level, output)?;
                return Ok(Encoded::Written(Fidelity::Exact));
            }
            Method::Tight(filter) => filter,
        };
        let settings = Format {
            pixels: format,
            compression: options.policy(codec, effort, surface),
            filter,
        };
        output.put_i32(options.primary.id());
        encoder.tight.encode(image, settings, output)
    }
}
