use bytes::BytesMut;
use smallvec::SmallVec;
use std::io::Result;

use super::plan::Path;
use super::{FrameUpdate, Plan};
use crate::encoding::{Batch, BatchPlan, Encoded, Fidelity, Surface, VideoRegion};
use crate::encoding::{Effort, History, JpegMode, VideoCost};
use crate::frame::{FrameSource, Rect, Snapshot};
use crate::server::delivery::SEND_INTERVAL;
use crate::server::delta::{CopyRect, Delta};
use crate::server::update::Write;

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
        let budget = plan.path.budget();
        let room = budget.map_or(cap, |link| link.bytes.min(cap));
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
        let Some(link) = budget else {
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
    pub(super) copies: SmallVec<[CopyRect; 2]>,
    redraw: Vec<Part>,
    pub(super) videos: SmallVec<[(FrameSource, VideoRegion); 1]>,
    paints: Vec<Write>,
    pub(super) parts: Vec<Part>,
    pub(super) remaining: Workload,
}

impl Extend<Part> for Draft {
    fn extend<I: IntoIterator<Item = Part>>(&mut self, tiles: I) {
        let first = self.parts.len();
        self.parts.extend(tiles);
        if !self.redraw.is_empty() {
            self.redraw.extend_from_slice(&self.parts[first..]);
        }
    }
}

impl Draft {
    pub(super) fn substitute(
        &mut self,
        originals: impl IntoIterator<Item = Part>,
        patches: impl IntoIterator<Item = Part>,
    ) {
        if self.redraw.is_empty() {
            self.redraw.extend_from_slice(&self.parts);
        }
        self.redraw.extend(originals);
        self.parts.extend(patches);
    }

    pub(super) fn prepare(&mut self) {
        let mut load = Workload::default();
        for part in &self.parts {
            *load.group(part.kind) += part.tile.area();
        }
        self.remaining = load;
        self.parts.reverse();
    }

    pub(super) fn repaint(&mut self) {
        std::mem::swap(&mut self.parts, &mut self.redraw);
        self.redraw.clear();
        self.copies.clear();
        self.videos.clear();
        self.paints.clear();
        self.prepare();
    }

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
                self.paints
                    .push(Write::Paint(part.source, target, fidelity));
                return Ok(true);
            }
            self.parts.push(Part { tile, ..part });
        }
        Ok(false)
    }

    pub(super) fn copy_limit(&self, plan: &Plan, delta: &Delta) -> Option<usize> {
        let limit = plan.increment_limit();
        let headers = 4 + (FrameUpdate::RECTANGLE_HEADER_BYTES + 4) * self.copies.len();
        if headers > limit {
            return None;
        }
        let (bytes, encode) = delta.patches.predict(self.remaining.pixels());
        let patches = self.parts.len() * FrameUpdate::RECTANGLE_HEADER_BYTES;
        let estimate = headers + bytes + patches;
        if estimate <= limit {
            return Some(limit);
        }
        if estimate > limit.saturating_mul(2) {
            return None;
        }
        let area = self.redraw.iter().map(|part| part.tile.area()).sum();
        let (full, work) = delta.cost.predict(area);
        let faster = plan.completion(estimate, encode) < plan.completion(full, work);
        faster.then_some(limit)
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
        let link = plan.path.budget();
        let effort = if plan.native {
            Effort::Fastest
        } else if copied {
            delta.patches.choose(area, link, cap)
        } else {
            delta.cost.choose(area, link, cap)
        };
        BatchPlan {
            history,
            photo_effort: delta.photos.photo(self.remaining.photo, link),
            effort,
            jpeg,
            limit: cap,
        }
    }

    pub(super) fn writes(&self) -> impl Iterator<Item = Write> + Clone + '_ {
        let copies = self.copies.iter().copied().map(Write::Copy);
        let videos = self
            .videos
            .iter()
            .map(|&(source, video)| Write::Paint(source, video.rect, Fidelity::Video));
        copies.chain(videos).chain(self.paints.iter().copied())
    }

    pub(super) fn clear(&mut self) {
        self.copies.clear();
        self.videos.clear();
        self.paints.clear();
        self.parts.clear();
        self.redraw.clear();
        self.remaining = Workload::default();
    }
}
