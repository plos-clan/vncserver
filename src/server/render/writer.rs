use bytes::{Buf, BufMut, BytesMut};
use smallvec::SmallVec;
use std::io::{self, Result};
use std::time::Instant;

use super::draft::Part;
use super::plan::Page;
use super::{Capture, Flow, FrameUpdate, Impact, Path, Plan, Scene};
use crate::encoding::{Batch, BatchPlan, Encoded, Encoder, History, Surface};
use crate::encoding::{ENCODING_COPY_RECT, ENCODING_H264, PAGE};
use crate::encoding::{Picture, VideoBudget, VideoFrame};
use crate::server::areas::{Prediction, Publication};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Motion {
    Written(u16),
    Still,
    Deferred,
}

impl Motion {
    fn constrained(path: Path) -> Self {
        match path {
            Path::Media(channel) if !channel.ordered => Self::Deferred,
            _ => Self::Still,
        }
    }
}

enum VideoResult {
    Ready(Prediction),
    PreferStill,
    Insufficient,
    Failed(std::io::Error),
}

#[derive(Default)]
pub(in crate::server) struct FrameWriter {
    pub(super) encoder: Encoder,
    pub(super) page: Option<Page>,
    pub(super) generation: u32,
    pub flow: Flow,
    pub output: BytesMut,
}

impl FrameWriter {
    pub(super) fn motion(
        &mut self,
        scene: &mut Scene,
        plan: &Plan,
        impact: &mut Impact,
    ) -> Result<Motion> {
        if scene.draft.copies.is_empty() && scene.draft.videos.is_empty() {
            return Ok(Motion::Still);
        }
        let attempt = self.encode_motion(scene, plan, impact)?;
        if matches!(attempt, Motion::Written(_)) {
            return Ok(attempt);
        }
        self.output.truncate(4);
        if impact.video.is_some() {
            for (_, region) in &scene.draft.videos {
                self.encoder.invalidate(region.rect);
            }
        }
        *impact = Impact::default();
        if attempt == Motion::Deferred {
            scene.draft.clear();
        } else {
            scene.draft.flatten();
        }
        Ok(attempt)
    }

    fn encode_motion(
        &mut self,
        scene: &mut Scene,
        plan: &Plan,
        impact: &mut Impact,
    ) -> Result<Motion> {
        let count = scene.draft.copies.len() + scene.draft.videos.len();
        let Ok(count) = u16::try_from(count) else {
            return Ok(Motion::Still);
        };
        let demand = scene.draft.video_cost();
        let refresh = self.encoder.tile_limit();
        let limit = match demand {
            Some(cost) => plan.video_limit(cost, refresh),
            None => scene.draft.copy_limit(plan, &scene.delta, refresh),
        };
        let header = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        if 4 + scene.draft.copies.len() * header > limit {
            return Ok(Motion::Still);
        }
        for (_, copy) in &scene.draft.copies {
            FrameUpdate::rectangle(&mut self.output, copy.target, ENCODING_COPY_RECT);
            self.output.put_u16(copy.source.x);
            self.output.put_u16(copy.source.y);
        }
        if let Some(cost) = demand {
            let header = FrameUpdate::RECTANGLE_HEADER_BYTES + 8;
            let reserved = self.output.len() + scene.draft.videos.len() * header;
            if let Path::Media(channel) = plan.path
                && !channel.admits(cost, reserved)
            {
                return Ok(Motion::Deferred);
            }
            let available = limit.saturating_sub(reserved);
            match self.video(scene, plan, available)? {
                VideoResult::Ready(prediction) => impact.video = Some(prediction),
                VideoResult::PreferStill => return Ok(Motion::Still),
                VideoResult::Insufficient => return Ok(Motion::constrained(plan.path)),
                VideoResult::Failed(error) => {
                    eprintln!("OpenH264 region failed: {error}");
                    return Ok(Motion::Still);
                }
            }
        }
        if scene.draft.parts.is_empty() {
            return Ok(Motion::Written(count));
        }
        scene.draft.parts.reverse();
        let batch = scene.draft.batch_plan(plan, &mut scene.delta, limit);
        impact.linked = true;
        let total = self.write_parts(scene, batch, count)?;
        if scene.draft.parts.is_empty() {
            return Ok(Motion::Written(total));
        }
        Ok(Motion::Still)
    }

    fn video(&mut self, scene: &Scene, plan: &Plan, room: usize) -> Result<VideoResult> {
        let target = plan.budget.map_or(room, |link| link.bytes.min(room));
        let page = plan.desktop_limit(scene, self);
        let Some(video) = &mut self.encoder.video else {
            return Ok(VideoResult::PreferStill);
        };
        let videos = &scene.draft.videos;
        let total: usize = videos.iter().map(|(_, r)| r.rect.area()).sum();
        if room == 0 {
            return Ok(VideoResult::Insufficient);
        }
        if scene.delta.cost.fits(total, total / 8, target) {
            return Ok(VideoResult::PreferStill);
        }
        let mut frames = SmallVec::<[_; 2]>::new();
        let permits = VideoBudget::parallelism(total, *super::WORKERS);
        let workers = if videos.len() > 1 {
            (permits / 2).max(1)
        } else {
            permits
        };
        for (source, region) in videos {
            let area = region.rect.area();
            let share = room.saturating_mul(area) / total;
            let budget = VideoBudget {
                target: (target.saturating_mul(area) / total).max(1),
                intra: page.min(share).saturating_mul(share).isqrt(),
                threads: VideoBudget::parallelism(area, workers.into()),
            };
            let frame = VideoFrame {
                image: source.image(&scene.pixels)?,
                region: *region,
                budget,
            };
            frames.push(frame);
        }
        let output = &mut self.output;
        let result = video.encode(&frames, room, permits, |rect, stream| {
            FrameUpdate::rectangle(output, rect, ENCODING_H264);
            stream.write(output)
        });
        Ok(match result {
            Ok(Picture::Keyframe) => VideoResult::Ready(Prediction::Intra),
            Ok(Picture::Predicted) => VideoResult::Ready(Prediction::Inter),
            Ok(Picture::Oversize) => VideoResult::Insufficient,
            Err(error) => VideoResult::Failed(error),
        })
    }

    pub(super) fn desktop(
        &mut self,
        scene: &mut Scene,
        plan: &Plan,
        capture: Capture,
        impact: &mut Impact,
    ) -> Result<u16> {
        if scene.draft.parts.is_empty() {
            return Ok(0);
        }
        if self.page.is_none() {
            scene.draft.parts.reverse();
            if self.encoder.pages {
                self.page = Page::start(&scene.draft.parts, capture);
            }
        }
        let limit = plan.desktop_limit(scene, self);
        let mut batch = scene.draft.batch_plan(plan, &mut scene.delta, limit);
        if capture == Capture::Repair {
            batch.jpeg = None;
        }
        impact.linked = batch.history == History::Linked;
        if self.page.is_some() {
            self.output.resize(4 + Page::HEADER, 0);
        } else {
            batch.limit = usize::MAX;
        }
        let count = self.write_parts(scene, batch, 0)?;
        if let Some(page) = self.page.take() {
            return self.stage(page, count, scene.draft.parts.is_empty(), impact);
        }
        if scene.draft.parts.is_empty() {
            return Ok(count);
        }
        Err(io::Error::other("too many rectangles in one update"))
    }

    fn stage(
        &mut self,
        mut page: Page,
        count: u16,
        done: bool,
        impact: &mut Impact,
    ) -> Result<u16> {
        if count == 0 {
            return Err(io::Error::other("empty page fragment"));
        }
        if page.part == 0 {
            if done {
                self.output.advance(Page::HEADER);
                return Ok(count);
            }
            self.generation = self.generation.wrapping_add(1);
        }
        let prefix = 4 + FrameUpdate::RECTANGLE_HEADER_BYTES - size_of::<i32>();
        let mut header = &mut self.output[prefix..4 + Page::HEADER];
        header.put_i32(PAGE);
        header.put_u32(self.generation);
        header.put_u32(page.part);
        let revisable = page.scope.capture != Capture::Refresh;
        header.put_u8(u8::from(done) | (u8::from(revisable) << 1));
        impact.publication = Publication::Page {
            generation: self.generation,
            part: page.part,
            last: done,
            scope: page.scope,
        };
        if !done {
            page.part += 1;
            self.page = Some(page);
        }
        Ok(count + 1)
    }

    fn write_parts(
        &mut self,
        scene: &mut Scene,
        batch_plan: BatchPlan,
        mut sent: u16,
    ) -> Result<u16> {
        let draft = &mut scene.draft;
        let output = &mut self.output;
        let start = output.len();
        let mut pixels = 0;
        let mut photos = 0;
        let clock = Instant::now();
        let limit = batch_plan.limit;
        let paged = self.page.is_some();
        let available = u16::MAX - u16::from(paged);
        let filling = self.flow == Flow::Stream && paged;
        let mut batch = Batch::new(&mut self.encoder, batch_plan);
        while let Some(mut part) = draft.next_tile() {
            if output.len() >= limit || sent == available {
                draft.extend([part]);
                break;
            }
            let image = part.source.image(&scene.pixels)?;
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
            .is_some_and(|page| page.scope.capture == Capture::Repair);
        let cost = if repair {
            &mut scene.delta.refinement
        } else if !draft.copies.is_empty() {
            &mut scene.delta.patches
        } else if photos > pixels / 2 {
            &mut scene.delta.photos
        } else {
            &mut scene.delta.cost
        };
        cost.record(pixels, bytes, clock.elapsed());
        Ok(sent)
    }
}
