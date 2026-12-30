use bytes::BytesMut;
use smallvec::SmallVec;
use std::io::Result;

use super::{Areas, FrameUpdate, Impact, Plan};
use crate::encoding::{Batch, BatchPlan, Encoded, Fidelity, Surface, VideoRegion};
use crate::encoding::{Effort, History, JpegMode, VideoCost};
use crate::frame::{FrameSource, Merge, Rect, Snapshot};
use crate::server::datagram::Path;
use crate::server::delivery::SEND_INTERVAL;
use crate::server::delta::{CopyRect, Delta};

#[derive(Clone, Copy)]
pub(super) struct Part {
    pub(super) source: FrameSource,
    pub(super) tile: Rect,
    pub(super) kind: Surface,
}

impl Part {
    pub(super) fn whole(source: FrameSource, kind: Surface) -> Self {
        let rect = source.rect;
        Self {
            source,
            tile: Rect::new(0, 0, rect.width, rect.height),
            kind,
        }
    }

    fn write(
        self,
        pixels: &Snapshot,
        batch: &mut Batch<'_>,
        output: &mut BytesMut,
    ) -> Result<Option<(Rect, Fidelity)>> {
        let start = output.len();
        let Some(tile) = batch.fit(self.tile, self.kind, start) else {
            return Ok(None);
        };
        let image = self.source.image(pixels)?;
        FrameUpdate::coordinates(output, tile.translated(self.source.rect));
        let result = batch.encode(image, tile, self.kind, output)?;
        if let Encoded::Written(quality) = result {
            return Ok(Some((tile, quality)));
        }
        output.truncate(start);
        Ok(None)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Workload {
    pub(super) flat: usize,
    pub(super) text: usize,
    pub(super) photo: usize,
}

impl Workload {
    pub(super) fn pixels(self) -> usize {
        self.flat + self.text + self.photo
    }

    pub(super) fn jpeg(self, plan: &Plan, delta: &Delta, cap: usize) -> Option<JpegMode> {
        if self.photo == 0 {
            return None;
        }
        let area = self.pixels();
        let room = plan.budget.map_or(cap, |link| link.bytes.min(cap));
        if plan.native {
            let exact = self.photo <= area / 8 || self.photo * 3 <= room;
            return (!exact).then_some(JpegMode::High);
        }
        let estimate = self.flat / 24 + self.text / 6;
        if plan.refresh.is_some() || !delta.cost.fits(area, estimate, cap) {
            return Some(JpegMode::Compact);
        }
        if area * 3 <= room {
            return Some(JpegMode::High);
        }
        let Some(link) = plan.budget else {
            return Some(JpegMode::Compact);
        };
        let rate = link.bytes as f64 / SEND_INTERVAL.as_secs_f64();
        let available = room.saturating_sub(estimate);
        let chroma_budget = delta
            .photos
            .fits(self.photo, self.photo.div_ceil(2), available);
        let mode = JpegMode::Adaptive {
            rate,
            chroma_budget,
        };
        Some(mode)
    }

    fn group(&mut self, kind: Surface) -> &mut usize {
        use Surface::*;
        match kind {
            Flat | Solid(_) => &mut self.flat,
            Photo | Illustration | Gradient => &mut self.photo,
            Text => &mut self.text,
        }
    }
}

#[derive(Default)]
pub(super) struct Draft {
    pub(super) copies: SmallVec<[(FrameSource, CopyRect); 2]>,
    pub(super) videos: SmallVec<[(FrameSource, VideoRegion); 1]>,
    paints: Vec<(FrameSource, Rect, Fidelity)>,
    pub(super) parts: Vec<Part>,
    pub(super) remaining: Workload,
}

impl Extend<Part> for Draft {
    fn extend<I: IntoIterator<Item = Part>>(&mut self, tiles: I) {
        self.parts.extend(tiles.into_iter().inspect(|part| {
            *self.remaining.group(part.kind) += part.tile.area();
        }));
    }
}

impl Draft {
    pub(super) fn video_cost(&self) -> Option<VideoCost> {
        self.videos
            .iter()
            .map(|(_, region)| region.estimate)
            .reduce(VideoCost::combine)
    }

    pub(super) fn write_next(
        &mut self,
        pixels: &Snapshot,
        batch: &mut Batch<'_>,
        output: &mut BytesMut,
        split: Option<usize>,
    ) -> Result<bool> {
        while let Some(&part) = self.parts.last() {
            let written = part.write(pixels, batch, output)?;
            let retry = || split.and_then(|room| batch.partition(part.tile, room));
            let Some(tile) = written.map(|(tile, _)| tile).or_else(retry) else {
                return Ok(false);
            };
            self.parts.pop();
            if part.tile != tile {
                let rest = part.tile.without(tile);
                self.parts.extend(rest.map(|tile| Part { tile, ..part }));
            }
            if let Some((_, fidelity)) = written {
                *self.remaining.group(part.kind) -= tile.area();
                let target = tile.translated(part.source.rect);
                self.paints.push((part.source, target, fidelity));
                return Ok(true);
            }
            self.parts.push(Part { tile, ..part });
        }
        Ok(false)
    }

    pub(super) fn copy_limit(&self, plan: &Plan, delta: &Delta, refresh: usize) -> usize {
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

    pub(super) fn batch(
        &self,
        plan: &Plan,
        delta: &mut Delta,
        cap: usize,
        jpeg: Option<JpegMode>,
    ) -> BatchPlan {
        let copied = !self.copies.is_empty();
        let moving = copied || !self.videos.is_empty();
        let history = if moving || matches!(plan.path, Path::Media(_)) {
            History::Linked
        } else {
            History::Ordered
        };
        let area = self.remaining.pixels();
        let effort = if plan.native {
            Effort::Fastest
        } else if copied {
            delta.patches.choose(area, plan.budget, cap)
        } else {
            delta.cost.choose(area, plan.budget, cap)
        };
        BatchPlan {
            history,
            photo_effort: delta.photos.photo(self.remaining.photo, plan.budget),
            effort,
            jpeg,
            limit: cap,
        }
    }

    pub(super) fn flatten(&mut self) {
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

    pub(super) fn describe(&self, impact: &mut Impact) {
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

    fn full_image(&self, bounds: Rect) -> Option<FrameSource> {
        let &(source, ..) = self.paints.first()?;
        if source.rect != bounds || !self.copies.is_empty() || !self.videos.is_empty() {
            return None;
        }
        let mut area = 0;
        for &(_, rect, quality) in &self.paints {
            if quality != Fidelity::Exact {
                return None;
            }
            area += rect.area();
        }
        (area == bounds.area()).then_some(source)
    }

    pub(super) fn commit(&mut self, src: &Snapshot, delta: &mut Delta) -> Result<Areas> {
        if let Some(source) = self.full_image(delta.bounds)
            && delta.initialize(source.image(src)?)
        {
            self.paints.clear();
            return Ok(Areas::new());
        }
        for (_, copy) in self.copies.drain(..) {
            delta.apply_copy(&copy);
        }
        let mut debt = Areas::new();
        let video = self
            .videos
            .drain(..)
            .map(|(source, region)| (source, region.rect, Fidelity::Video));
        for (source, rect, quality) in video.chain(self.paints.drain(..)) {
            let image = source.image(src)?;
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

    pub(super) fn clear(&mut self) {
        self.copies.clear();
        self.videos.clear();
        self.paints.clear();
        self.parts.clear();
        self.remaining = Workload::default();
    }
}
