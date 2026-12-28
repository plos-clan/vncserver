use bytes::BytesMut;
use smallvec::SmallVec;
use std::io::Result;
use std::time::Instant;

use super::{Areas, Delta, Flow, FrameUpdate, Impact, Renderer, Snapshot};
use crate::encoding::VideoCost;
use crate::encoding::{Batch, BatchPlan, Encoded, Fidelity, Image, Surface, VideoRegion};
use crate::rect::Rect;
use crate::server::areas::Merge;
use crate::server::delta::CopyRect;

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

#[derive(Default)]
pub(super) struct Draft {
    pub copies: SmallVec<[(Region, CopyRect); 2]>,
    pub videos: SmallVec<[(Region, VideoRegion); 1]>,
    paints: Vec<(Region, Rect, Fidelity)>,
    pub parts: Vec<Part>,
    pub remaining: Workload,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Workload {
    pub flat: usize,
    pub text: usize,
    pub photo: usize,
}

impl Workload {
    fn group(&mut self, kind: Surface) -> &mut usize {
        use Surface::*;
        match kind {
            Flat => &mut self.flat,
            Photo | Illustration | Gradient => &mut self.photo,
            Text => &mut self.text,
        }
    }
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

    fn next_tile(&mut self) -> Option<Part> {
        let part = self.parts.pop()?;
        *self.remaining.group(part.kind) -= part.tile.area();
        Some(part)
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

#[derive(Clone, Copy)]
pub(super) struct Part {
    pub source: Region,
    pub tile: Rect,
    pub kind: Surface,
}

impl Part {
    fn write(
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

impl Renderer {
    pub(super) fn write_parts(&mut self, plan: BatchPlan, mut sent: u16) -> Result<u16> {
        let draft = &mut self.draft;
        let output = &mut self.output;
        let start = output.len();
        let mut pixels = 0;
        let mut photos = 0;
        let clock = Instant::now();
        let limit = plan.limit;
        let paged = self.page.is_some();
        let available = u16::MAX - u16::from(paged);
        let filling = self.flow == Flow::Stream && paged;
        let mut batch = self.encoder.batch(plan);
        while let Some(mut part) = draft.next_tile() {
            if output.len() >= limit || sent == available {
                draft.extend([part]);
                break;
            }
            let image = part.source.image(&self.pixels)?;
            let original = part.tile;
            let result = part.write(image, &mut batch, output)?;
            let Encoded::Written(fidelity) = result else {
                let room = limit - output.len();
                let fits = filling && room > limit / 2;
                if (sent == 0 || fits)
                    && let Some(tile) = batch.partition(original, room)
                {
                    let remainder = original.without(tile);
                    draft.extend(remainder.map(|tile| Part { tile, ..part }));
                    draft.extend([Part { tile, ..part }]);
                    continue;
                }
                draft.extend([part]);
                break;
            };
            if original != part.tile {
                let rest = original.without(part.tile);
                draft.extend(rest.map(|tile| Part { tile, ..part }));
            }
            pixels += part.tile.area();
            if matches!(
                part.kind,
                Surface::Photo | Surface::Gradient | Surface::Illustration
            ) {
                photos += part.tile.area();
            }
            let target = part.tile.translated(part.source.rect);
            draft.paints.push((part.source, target, fidelity));
            sent += 1;
        }
        let publish = paged || draft.parts.is_empty();
        batch.finish(publish);
        let bytes = publish.then_some(output.len() - start);
        let repair = self
            .page
            .as_ref()
            .is_some_and(|page| page.scope.capture == super::Capture::Repair);
        let cost = if repair {
            &mut self.delta.refinement
        } else if !draft.copies.is_empty() {
            &mut self.delta.patches
        } else if photos > pixels / 2 {
            &mut self.delta.photos
        } else {
            &mut self.delta.cost
        };
        cost.record(pixels, bytes, clock.elapsed());
        Ok(sent)
    }
}
