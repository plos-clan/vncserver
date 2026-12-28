use bytes::BytesMut;
use smallvec::SmallVec;
use std::io::Result;

use super::{Areas, FrameUpdate, Impact, Plan};
use crate::encoding::{Batch, BatchPlan, Encoded, Fidelity, Image, Surface, VideoRegion};
use crate::encoding::{Effort, History, JpegMode, VideoCost};
use crate::rect::Rect;
use crate::server::areas::Merge;
use crate::server::datagram::Path;
use crate::server::delivery::SEND_INTERVAL;
use crate::server::delta::{CopyRect, Delta};
use crate::server::framebuffer::Snapshot;

#[derive(Clone, Copy)]
pub(super) struct Region {
    pub rect: Rect,
    pub offset: usize,
}

impl Region {
    pub(super) fn image(self, pixels: &Snapshot) -> Result<Image<'_>> {
        if let Some((data, pitch)) = &pixels.shared {
            return Image::window(data, *pitch, self.rect);
        }
        let end = self.offset + self.rect.area() * 4;
        let data = &pixels.packed[self.offset..end];
        Image::new(data, self.rect.width, self.rect.height)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Part {
    pub source: Region,
    pub tile: Rect,
    pub kind: Surface,
}

impl Part {
    pub fn write(
        &mut self,
        image: Image<'_>,
        batch: &mut Batch<'_>,
        output: &mut BytesMut,
    ) -> Result<Encoded> {
        let start = output.len();
        let Some(tile) = batch.fit(self.tile, self.kind, start) else {
            return Ok(Encoded::Full);
        };
        FrameUpdate::coordinates(output, tile.translated(self.source.rect));
        let result = batch.encode(image, tile, self.kind, output)?;
        if matches!(result, Encoded::Written(_)) {
            self.tile = tile;
        } else {
            output.truncate(start);
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Workload {
    pub flat: usize,
    pub text: usize,
    pub photo: usize,
}

impl Workload {
    pub fn pixels(self) -> usize {
        self.flat + self.text + self.photo
    }

    fn group(&mut self, kind: Surface) -> &mut usize {
        use Surface::*;
        match kind {
            Flat => &mut self.flat,
            Photo | Illustration | Gradient => &mut self.photo,
            Text => &mut self.text,
        }
    }
}

#[derive(Default)]
pub(super) struct Draft {
    pub copies: SmallVec<[(Region, CopyRect); 2]>,
    pub videos: SmallVec<[(Region, VideoRegion); 1]>,
    pub paints: Vec<(Region, Rect, Fidelity)>,
    pub parts: Vec<Part>,
    pub remaining: Workload,
}

impl Extend<Part> for Draft {
    fn extend<I: IntoIterator<Item = Part>>(&mut self, tiles: I) {
        self.parts.extend(tiles.into_iter().inspect(|part| {
            *self.remaining.group(part.kind) += part.tile.area();
        }));
    }
}

impl Draft {
    pub fn video_cost(&self) -> Option<VideoCost> {
        self.videos
            .iter()
            .map(|(_, region)| region.estimate)
            .reduce(VideoCost::combine)
    }

    pub fn next_tile(&mut self) -> Option<Part> {
        let part = self.parts.pop()?;
        *self.remaining.group(part.kind) -= part.tile.area();
        Some(part)
    }

    pub fn copy_limit(&self, plan: &Plan, delta: &Delta, refresh: usize) -> usize {
        let ceiling = plan.limits(refresh).motion;
        let copies = &self.copies;
        let load = self.remaining;
        let pixels = load.pixels();
        let (bytes, encode) = delta.patches.predict(pixels);
        let headers = (FrameUpdate::RECTANGLE_HEADER_BYTES + 4) * copies.len();
        let estimate = bytes + headers;
        if estimate <= ceiling {
            return ceiling;
        }
        let saved: usize = copies.iter().map(|(_, c)| c.target.area()).sum();
        let (full, work) = delta.cost.predict(pixels + saved);
        let faster = plan.completion(estimate, encode) < plan.completion(full, work);
        if faster && estimate <= ceiling.saturating_mul(2) {
            ceiling
        } else {
            0
        }
    }

    pub fn batch_plan(&self, plan: &Plan, delta: &mut Delta, limit: usize) -> BatchPlan {
        let copied = !self.copies.is_empty();
        let moving = copied || !self.videos.is_empty();
        let history = if moving || matches!(plan.path, Path::Media(_)) {
            History::Linked
        } else {
            History::Ordered
        };
        let Workload { flat, text, photo } = self.remaining;
        let ui = flat + text;
        let area = ui + photo;
        let estimate = flat / 24 + text / 6;
        let cost = if !copied {
            &mut delta.cost
        } else {
            &mut delta.patches
        };
        let room = plan.budget.map_or(limit, |link| link.bytes.min(limit));
        let compact = plan.refresh.is_some() || !cost.fits(area, estimate, limit);
        let mixed = photo <= area / 8;
        let local = plan.native && (mixed || photo * 3 <= room);
        let jpeg = if moving || local {
            None
        } else if plan.native || !compact && area * 3 <= room {
            Some(JpegMode::High)
        } else if !compact && let Some(link) = plan.budget {
            let rate = link.bytes as f64 / SEND_INTERVAL.as_secs_f64();
            Some(JpegMode::Adaptive(rate))
        } else {
            Some(JpegMode::Compact)
        };
        let effort = if plan.native {
            Effort::Fastest
        } else {
            cost.choose(area, plan.budget, limit)
        };
        BatchPlan {
            history,
            photo_effort: delta.photos.photo_effort(photo, plan.budget),
            effort,
            jpeg,
            limit,
        }
    }

    pub fn flatten(&mut self) {
        let copied = self
            .copies
            .drain(..)
            .map(|(source, copy)| (source, copy.target));
        let painted = self
            .paints
            .drain(..)
            .map(|(source, target, _)| (source, target));
        for (source, target) in copied.chain(painted) {
            let part = Part {
                source,
                tile: target.relative_to(source.rect),
                kind: Surface::Text,
            };
            self.parts.push(part);
        }
        for (source, region) in self.videos.drain(..) {
            let tile = region.rect.relative_to(source.rect);
            let mut guarded = false;
            self.parts.retain(|p| {
                let rect = p.tile.translated(p.source.rect);
                let inside = region.rect.intersect(rect) == Some(rect);
                guarded |= inside;
                !inside
            });
            let kind = if guarded {
                Surface::Gradient
            } else {
                Surface::Photo
            };
            self.parts.push(Part { source, tile, kind });
        }
        self.remaining = Workload::default();
        for part in &self.parts {
            *self.remaining.group(part.kind) += part.tile.area();
        }
    }

    pub fn describe(&self, impact: &mut Impact) {
        for (_, copy) in &self.copies {
            impact.reads.push(copy.source);
            impact.changed.add(copy.target);
        }
        for (_, region) in &self.videos {
            impact.changed.add(region.rect);
        }
        for &(_, target, _) in &self.paints {
            impact.changed.add(target);
        }
    }

    pub fn commit(&mut self, pixels: &Snapshot, delta: &mut Delta) -> Result<Areas> {
        for (_, copy) in self.copies.drain(..) {
            delta.apply_copy(&copy);
        }
        let mut debt = Areas::new();
        let video = self
            .videos
            .drain(..)
            .map(|(source, region)| (source, region.rect, Fidelity::Video));
        for (source, rect, quality) in video.chain(self.paints.drain(..)) {
            let image = source.image(pixels)?;
            let tile = rect.relative_to(source.rect);
            delta.remember(rect, image.rows(tile), quality);
            if quality == Fidelity::Exact {
                debt.subtract(rect);
            } else {
                debt.add(rect);
            }
        }
        Ok(debt)
    }

    pub fn clear(&mut self) {
        self.copies.clear();
        self.videos.clear();
        self.paints.clear();
        self.parts.clear();
        self.remaining = Workload::default();
    }
}
