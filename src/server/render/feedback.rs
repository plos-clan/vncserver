use std::io;

use super::{DamageQueue, FrameUpdate, Impact, Plan, Renderer};
use crate::encoding::{Fidelity, Image};
use crate::rect::Rect;
use crate::server::areas::{Capture, Publication};
use crate::server::delivery::Budget;

impl Renderer {
    pub(super) fn prioritize(&self, damage: &DamageQueue, plan: &mut Plan, room: usize) {
        if !self.encoder.planar_enabled() {
            return;
        }
        let bytes = plan.budget.map_or(room, |b| b.bytes.min(room));
        if bytes < FrameUpdate::MIN_BYTES + 4 {
            return;
        }
        let scope = self.page.as_ref().map(|p| p.scope);
        if let Some(rect) = damage.take_feedback(plan.viewport, bytes, scope) {
            plan.feedback = Some(rect);
            plan.budget = Some(Budget {
                bytes,
                capacity: bytes,
            });
        }
    }

    pub(super) fn respond(
        &mut self,
        rect: Rect,
        plan: &Plan,
        damage: &DamageQueue,
    ) -> io::Result<()> {
        let mut impact = Impact::default();
        let generation = self.page.as_ref().map(|_| self.generation);
        if let Some(id) = generation {
            impact.publication = Publication::Overlay(id);
        }
        FrameUpdate::header(&mut self.output, 1);
        FrameUpdate::coordinates(&mut self.output, rect);
        let image = Image::new(&self.feedback, rect.width, rect.height)?;
        self.encoder.feedback(image, &mut self.output, generation)?;
        if self.output.len() > self.desktop_limit(plan) {
            self.output.clear();
            damage.add(rect);
            return Ok(());
        }
        impact.changed.push(rect);
        if !self.send(plan.path, impact, damage)? {
            return Ok(());
        }
        self.delta.prepare(self.bounds);
        let image = Image::new(&self.feedback, rect.width, rect.height)?;
        let tile = Rect::new(0, 0, rect.width, rect.height);
        self.delta.remember(rect, image.rows(tile), Fidelity::Exact);
        let scope = self.page.as_ref().map(|p| p.scope);
        if scope.is_some_and(|s| s.capture == Capture::Repair) {
            self.pixels.revise(rect, image, &self.regions);
        }
        Ok(())
    }
}

impl super::Snapshot {
    fn revise(&mut self, rect: Rect, image: Image<'_>, regions: &[Rect]) {
        let mut pixels = self.packed.as_mut_slice();
        for &area in regions {
            let (target, rest) = pixels.split_at_mut(area.area() * 4);
            pixels = rest;
            let Some(overlap) = area.intersect(rect) else {
                continue;
            };
            let to = overlap.relative_to(area);
            let stride = usize::from(area.width) * 4;
            let start = usize::from(to.y) * stride + usize::from(to.x) * 4;
            let rows = image.rows(overlap.relative_to(rect));
            for (source, row) in rows.zip(target[start..].chunks_mut(stride)) {
                let source = source.as_flattened();
                row[..source.len()].copy_from_slice(source);
            }
        }
    }
}
