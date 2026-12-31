use std::io::Result;
use std::time::{Duration, Instant};

use super::draft::{Draft, Part};
use super::{FrameUpdate, Plan, Update};
use crate::encoding::{Encoder, FrameKind, Surface, Video};
use crate::frame::{Areas, FrameSource, Merge, Rect, Snapshot};
use crate::server::delta::{Changes, Delta, Scan, Zone};

pub(super) struct Scene {
    pub(super) pixels: Snapshot,
    pub(super) regions: Vec<Rect>,
    pub(super) delta: Delta,
    pub(super) draft: Draft,
    pub(super) changes: Changes,
}

impl Scene {
    pub(super) fn new(bounds: Rect) -> Self {
        Self {
            pixels: Snapshot::default(),
            regions: Vec::new(),
            delta: Delta::new(bounds),
            draft: Draft::default(),
            changes: Changes::default(),
        }
    }

    pub(super) fn compose(
        &mut self,
        encoder: &mut Encoder,
        plan: &Plan,
        capture: Update,
    ) -> Result<()> {
        let sources = FrameSource::regions(&self.regions);
        if capture == Update::Repair {
            let repairs = sources.map(|source| Part::whole(source, Surface::Photo));
            self.draft.extend(repairs);
            return Ok(());
        }
        let updating = matches!(capture, Update::Incremental { .. });
        let copies = updating && encoder.copy_rect && encoder.independent();
        let search = Duration::from_millis(20);
        let deadline = copies.then(|| Instant::now() + search);
        let rate = plan
            .path
            .budget()
            .map_or_else(|| plan.increment_limit(), |link| link.bytes);
        let active = match capture {
            Update::Incremental { active, .. } => active,
            _ => None,
        };
        for source in sources {
            let rect = source.rect;
            let image = source.image(&self.pixels)?;
            if let Some(kind) = encoder.uniform(image) {
                self.draft.extend([Part::whole(source, kind)]);
                continue;
            }
            let scan = match plan.refresh {
                Some(area) if area.intersect(rect) == Some(rect) => None,
                _ => Scan::new(&self.delta, rect, image),
            };
            let Some(scan) = scan else {
                let zones = encoder.layout(image, plan.native);
                let part = |&(tile, kind)| Part { source, tile, kind };
                self.draft.extend(zones.iter().map(part));
                continue;
            };
            let video = encoder.video.as_ref().filter(|_| plan.refresh.is_none());
            let layer = Layer {
                source,
                scan,
                active,
                video: video.map(|codec| (codec, rate)),
                deadline,
            };
            let candidate = copies && rect.area() >= self.delta.bounds.area() / 4;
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

    pub(super) fn commit(&mut self, plan: &Plan, encoder: &Encoder) -> Result<()> {
        let debt = self.delta.commit(&self.pixels, self.draft.writes())?;
        self.draft.clear();
        if debt.is_empty() {
            return Ok(());
        }
        let area = debt.iter().map(|r| r.area()).sum();
        let (bytes, encode) = self.delta.refinement.predict(area);
        let cost = plan.completion(bytes, encode);
        let cadence = encoder
            .video
            .as_ref()
            .map_or(Duration::ZERO, |video| video.quiet_period(&debt));
        let minimum = Duration::from_millis(80);
        let maximum = Duration::from_millis(400);
        let delay = cost.max(cadence * 2).clamp(minimum, maximum);
        self.delta.refine(debt, delay);
        Ok(())
    }
}

struct Layer<'a> {
    source: FrameSource,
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
        draft.copies.push(copy);
        let parts = patches.iter().map(|&tile| Part {
            source,
            tile,
            kind: Surface::Text,
        });
        let base = Part::whole(source, Surface::Text);
        draft.substitute([base], parts);
        true
    }

    fn protection(&self, zone: &Zone, changes: &Changes) -> Option<Areas> {
        let crop = zone.rect;
        if !zone.continuous || zone.changed + zone.missing <= crop.area() / 2 {
            return None;
        }
        let inner = Surface::motion_bounds(self.scan.image, crop)?;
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
            draft.copies.extend(changes.copies.drain(..));
            scan.merge(&mut changes.original);
            let exact = |&tile| Part {
                source,
                tile,
                kind: Surface::Text,
            };
            let originals = changes.original.iter().map(exact);
            let patches = changes.patches.iter().map(exact);
            draft.substitute(originals, patches);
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
        let overlays = patches.iter().map(|&tile| Part {
            source,
            tile,
            kind: Surface::Text,
        });
        let kind = if patches.is_empty() {
            Surface::Photo
        } else {
            Surface::Gradient
        };
        let base = Part {
            source,
            tile: zone.rect,
            kind,
        };
        draft.substitute([base], overlays);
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
