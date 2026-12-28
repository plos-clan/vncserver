use std::io::Result;
use std::time::{Duration, Instant};

use bytes::BufMut;
use smallvec::SmallVec;

use super::draft::{Draft, Part, Region};
use super::{Capture, FrameUpdate, Impact, Plan, Renderer};
use crate::encoding::{ENCODING_COPY_RECT, ENCODING_H264, Picture, Surface};
use crate::encoding::{FrameKind, Video, VideoBudget, VideoFrame};
use crate::rect::Rect;
use crate::server::areas::{Areas, Merge, Prediction};
use crate::server::datagram::Path;

use crate::server::delta::{Changes, Scan, Zone};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Motion {
    Written(u16),
    Still,
    Deferred,
}

struct Layer<'a> {
    source: Region,
    scan: Scan<'a>,
    active: Option<Rect>,
    deadline: Option<Instant>,
    video: Option<(&'a Video, usize)>,
}

impl Layer<'_> {
    fn shifted(&self, plan: &Plan, changes: &mut Changes, draft: &mut Draft) -> bool {
        let source = self.source;
        let rect = source.rect;
        let scan = &self.scan;
        let Some(copy) = scan.shift(changes) else {
            return false;
        };
        let patches = &changes.patches;
        let area = patches.iter().map(|p| p.area()).sum();
        let (bytes, work) = scan.delta.patches.predict(area);
        let (full, redraw) = scan.delta.cost.predict(rect.area());
        let headers = (patches.len() + 1) * FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        if plan.completion(bytes + headers, work) >= plan.completion(full, redraw)
            && bytes + headers >= full
        {
            return false;
        }
        let tile = Rect::new(0, 0, rect.width, rect.height);
        let part = Part {
            source,
            tile,
            kind: Surface::Text,
        };
        draft.copies.push((source, copy));
        draft.extend(patches.iter().map(|&tile| Part { tile, ..part }));
        true
    }

    fn protection(&self, zone: &Zone, changes: &Changes) -> Option<Areas> {
        let crop = zone.rect;
        if !zone.continuous || zone.changed + zone.missing <= crop.area() / 2 {
            return None;
        }
        let inner = self.scan.image.motion_bounds(crop)?;
        let mut protected = changes.map.protect(inner)?;
        protected.extend(crop.without(inner));
        Some(protected)
    }

    fn select(&self, zone: Zone, changes: &mut Changes, draft: &mut Draft) {
        let tile = zone.rect;
        let source = self.source;
        let bounds = tile.translated(source.rect);
        let guarded = self.protection(&zone, changes);
        let photo = guarded.is_some();
        let scan = &self.scan;
        scan.locate(changes, tile, photo);
        let copied = self
            .deadline
            .is_some_and(|due| scan.scroll(changes, bounds, due));
        let kind = match &guarded {
            None => Surface::Text,
            Some(areas) if !areas.is_empty() => Surface::Gradient,
            Some(_) => Surface::Photo,
        };
        let part = Part { source, tile, kind };
        if copied {
            let copies = changes.copies.drain(..).map(|copy| (source, copy));
            draft.copies.extend(copies);
            let patches = changes.patches.iter().map(|&tile| Part { tile, ..part });
            draft.extend(patches);
            return;
        }
        if let (Some((video, early)), Some(protected)) = (self.video, guarded)
            && bounds.width.min(bounds.height) >= 16
            && (zone.missing > 0 || self.moving(bounds, zone.changed, early))
        {
            self.animate(video, zone, protected, draft);
            return;
        }
        scan.merge(&mut changes.original);
        draft.extend(changes.original.iter().map(|&tile| Part { tile, ..part }));
    }

    fn animate(&self, video: &Video, zone: Zone, protected: Areas, draft: &mut Draft) {
        let source = self.source;
        let bounds = zone.rect.translated(source.rect);
        let stable = video
            .stable(bounds)
            .filter(|&r| zone.isolated && r.intersect(source.rect) == Some(r))
            .unwrap_or(bounds);
        let density = zone.changed + zone.missing;
        for mut region in video.regions(stable, source.rect, density) {
            if zone.missing > 0 {
                region.estimate.kind = FrameKind::Recovery;
            }
            draft.videos.push((source, region));
        }
        let tile = stable.relative_to(source.rect);
        let shared = zone.rect.intersect(tile).unwrap();
        let guarded = protected.into_iter().filter_map(|p| p.intersect(shared));
        let edges = zone.rect.without(shared).chain(tile.without(shared));
        let mut patches = Areas::new();
        for rect in guarded.chain(edges) {
            patches.add(rect);
        }
        let overlays = patches.into_iter().map(|tile| Part {
            source,
            tile,
            kind: Surface::Text,
        });
        draft.extend(overlays);
    }

    fn moving(&self, bounds: Rect, changed: usize, limit: usize) -> bool {
        if changed * 3 > limit {
            return true;
        }
        self.active
            .and_then(|r| r.intersect(bounds))
            .is_some_and(|area| area.area() >= bounds.area() / 2)
    }
}

impl Renderer {
    pub(super) fn compose(&mut self, plan: &Plan, capture: Capture) -> Result<()> {
        let updating = matches!(capture, Capture::Update { .. });
        let copies = updating && self.encoder.copy_rect && self.encoder.independent();
        let search = Duration::from_millis(20);
        let deadline = copies.then(|| Instant::now() + search);
        let limit = self.encoder.tile_limit();
        let active = match capture {
            Capture::Update { active, .. } => active,
            _ => None,
        };
        let mut offset = 0;
        for &rect in &self.regions {
            let source = Region { rect, offset };
            offset += rect.area() * 4;
            let image = source.image(&self.pixels)?;
            if capture == Capture::Repair {
                let tile = Rect::new(0, 0, rect.width, rect.height);
                let part = Part {
                    source,
                    tile,
                    kind: Surface::Photo,
                };
                self.draft.extend([part]);
                continue;
            }
            if plan.refresh.and_then(|r| r.intersect(rect)) == Some(rect) {
                let zones = self.encoder.layout(image, plan.native);
                let parts = zones
                    .iter()
                    .map(|&(tile, kind)| Part { source, tile, kind });
                self.draft.extend(parts);
                continue;
            }
            let scan = self.delta.scan(rect, image);
            let video = self
                .encoder
                .video
                .as_ref()
                .filter(|_| plan.refresh.is_none());
            let layer = Layer {
                source,
                scan,
                active,
                video: video.map(|codec| (codec, limit)),
                deadline,
            };
            let candidate = copies && rect.area() >= self.bounds.area() / 4;
            if candidate && layer.shifted(plan, &mut self.changes, &mut self.draft) {
                continue;
            }
            self.changes.map.detect(&layer.scan);
            while let Some(zone) = self.changes.map.next() {
                layer.select(zone, &mut self.changes, &mut self.draft);
            }
        }
        Ok(())
    }

    pub(super) fn motion(&mut self, plan: &Plan, impact: &mut Impact) -> Result<Motion> {
        if self.draft.copies.is_empty() && self.draft.videos.is_empty() {
            return Ok(Motion::Still);
        }
        let attempt = self.encode_motion(plan, impact)?;
        if matches!(attempt, Motion::Written(_)) {
            return Ok(attempt);
        }
        self.output.truncate(4);
        if impact.video.is_some() {
            for (_, region) in &self.draft.videos {
                self.encoder.invalidate(region.rect);
            }
        }
        *impact = Impact::default();
        if attempt == Motion::Deferred {
            self.draft.clear();
        } else {
            self.draft.flatten();
        }
        Ok(attempt)
    }

    fn encode_motion(&mut self, plan: &Plan, impact: &mut Impact) -> Result<Motion> {
        let count = self.draft.copies.len() + self.draft.videos.len();
        let Ok(count) = u16::try_from(count) else {
            return Ok(Motion::Still);
        };
        let demand = self.draft.video_cost();
        let limit = match demand {
            Some(cost) => plan.video_limit(cost, self.encoder.tile_limit()),
            None => self.copy_limit(plan),
        };
        let header = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        if 4 + self.draft.copies.len() * header > limit {
            return Ok(Motion::Still);
        }
        for (_, copy) in &self.draft.copies {
            FrameUpdate::rectangle(&mut self.output, copy.target, ENCODING_COPY_RECT);
            self.output.put_u16(copy.source.x);
            self.output.put_u16(copy.source.y);
        }
        if let Some(cost) = demand {
            let header = FrameUpdate::RECTANGLE_HEADER_BYTES + 8;
            let reserved = self.output.len() + self.draft.videos.len() * header;
            if let Path::Media(channel) = plan.path
                && !channel.admits(cost, reserved)
            {
                return Ok(Motion::Deferred);
            }
            let available = limit.saturating_sub(reserved);
            match self.video(plan, available)? {
                VideoResult::Ready(prediction) => impact.video = Some(prediction),
                VideoResult::PreferStill => return Ok(Motion::Still),
                VideoResult::Insufficient => return Ok(plan.constrained_motion()),
                VideoResult::Failed(error) => {
                    eprintln!("OpenH264 region failed: {error}");
                    return Ok(Motion::Still);
                }
            }
        }
        if self.draft.parts.is_empty() {
            return Ok(Motion::Written(count));
        }
        self.draft.parts.reverse();
        let batch = self.batch_plan(plan, limit);
        impact.linked = true;
        let total = self.write_parts(batch, count)?;
        if self.draft.parts.is_empty() {
            return Ok(Motion::Written(total));
        }
        Ok(Motion::Still)
    }

    fn video(&mut self, plan: &Plan, available: usize) -> Result<VideoResult> {
        let target = plan
            .budget
            .map_or(available, |link| link.bytes.min(available));
        let page = self.desktop_limit(plan);
        let Some(video) = &mut self.encoder.video else {
            return Ok(VideoResult::PreferStill);
        };
        let videos = &self.draft.videos;
        let total: usize = videos.iter().map(|(_, r)| r.rect.area()).sum();
        if available == 0 {
            return Ok(VideoResult::Insufficient);
        }
        if self.delta.cost.fits(total, total / 8, target) {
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
            let share = available.saturating_mul(area) / total;
            let budget = VideoBudget {
                target: (target.saturating_mul(area) / total).max(1),
                intra: page.min(share).saturating_mul(share).isqrt(),
                threads: VideoBudget::parallelism(area, workers.into()),
            };
            let frame = VideoFrame {
                image: source.image(&self.pixels)?,
                region: *region,
                budget,
            };
            frames.push(frame);
        }
        let output = &mut self.output;
        let result = video.encode(&frames, available, permits, |rect, stream| {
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
}

enum VideoResult {
    Ready(Prediction),
    PreferStill,
    Insufficient,
    Failed(std::io::Error),
}

impl Plan {
    fn constrained_motion(&self) -> Motion {
        if matches!(self.path, Path::Media(channel) if !channel.ordered) {
            Motion::Deferred
        } else {
            Motion::Still
        }
    }
}
