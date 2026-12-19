use bytes::{Buf, BufMut, BytesMut};
use std::io;
use std::time::Instant;

use super::{DamageQueue, FrameUpdate, Impact, Renderer, Source, UpdatePlan};
use crate::encoding::{Batch, BatchPlan, Encoded, Fidelity, Image, Route, Surface, TileKind};
use crate::encoding::{ENCODING_COPY_RECT, PAGE};
use crate::rect::Rect;
use crate::server::areas::{Content, Merge};
use crate::server::delivery::{FRAME_BUDGET, Flow};
use crate::server::delta::CopyRect;

#[derive(Clone, Copy)]
pub(super) struct Region {
    pub rect: Rect,
    pub offset: usize,
}

impl Region {
    pub(super) fn image(self, pixels: &[u8]) -> io::Result<Image<'_>> {
        let end = self.offset + self.rect.area() * 4;
        Image::new(&pixels[self.offset..end], self.rect.width, self.rect.height)
    }
}

#[derive(Default)]
pub(super) struct Draft {
    pub copies: Vec<CopyRect>,
    parts: Vec<Part<TileKind>>,
    patches: Vec<Part<Fidelity>>,
}

impl Draft {
    pub fn clear(&mut self) {
        self.copies.clear();
        self.parts.clear();
        self.patches.clear();
    }
}

struct Part<T> {
    source: Region,
    tile: Rect,
    kind: T,
}

impl Part<TileKind> {
    pub(super) fn rect(&self) -> Rect {
        self.tile.translated(self.source.rect)
    }

    fn subdivide(self, width: u16, height: u16) -> impl Iterator<Item = Self> {
        self.tile.tiles(width, height).rev().map(move |tile| Self {
            source: self.source,
            tile,
            kind: TileKind::Refined,
        })
    }

    fn write(
        &mut self,
        image: Image<'_>,
        batch: &mut Batch<'_>,
        output: &mut BytesMut,
        limit: usize,
    ) -> io::Result<Encoded> {
        let start = output.len();
        let room = limit - start;
        let original = self.tile;
        for retry in [false, true] {
            if self.kind == TileKind::Original(Surface::Photo) {
                let Some(tile) = batch.fit(original, room, retry) else {
                    break;
                };
                self.tile = tile;
            }
            FrameUpdate::coordinates(output, self.rect());
            let result = batch.encode(image, self.tile, self.kind, output)?;
            if matches!(result, Encoded::Written(_)) {
                return Ok(result);
            }
            output.truncate(start);
            if self.kind != TileKind::Original(Surface::Photo) {
                return Ok(result);
            }
            if start > 4 && room < limit / 8 {
                break;
            }
        }
        self.tile = original;
        Ok(Encoded::Full)
    }
}

pub(super) struct Page {
    pub region: Rect,
    part: u32,
    preemptible: bool,
}

impl Page {
    const HEADER: usize = FrameUpdate::RECTANGLE_HEADER_BYTES + 9;

    pub fn continues(&self, plan: &UpdatePlan, damage: &DamageQueue) -> bool {
        if plan.refresh.is_some() {
            return false;
        }
        let visible = plan.viewport.intersect(self.region) == Some(self.region);
        visible && (!self.preemptible || !damage.supersedes(self.region))
    }
}

impl Renderer {
    pub(super) fn cancel_page(&mut self, damage: &DamageQueue) {
        if self.page.take().is_none() {
            return;
        }
        self.draft.clear();
        for &region in &self.regions {
            damage.add(region);
        }
    }

    pub(super) fn tiles(
        &mut self,
        source: Region,
        limit: usize,
        translated: bool,
    ) -> io::Result<()> {
        let image = source.image(&self.pixels)?;
        let crops = if translated {
            self.draft.copies.append(&mut self.changes.copies);
            &self.changes.patches
        } else {
            &self.changes.original
        };
        for &crop in crops {
            let tiles = self.encoder.tiles(image, crop, limit);
            let parts = tiles.map(|(tile, surface)| Part {
                source,
                tile,
                kind: TileKind::Original(surface),
            });
            self.draft.parts.extend(parts);
        }
        Ok(())
    }

    pub(super) fn arrange(&mut self, plan: &UpdatePlan) {
        if self.draft.parts.is_empty() {
            return;
        }
        self.draft.parts.reverse();
        if !self.encoder.pages || self.flow == Flow::Feedback {
            return;
        }
        let region = self.regions.iter().copied().reduce(Rect::union).unwrap();
        let preemptible = plan.refresh.is_none()
            && self.encoder.video.is_some()
            && !self.motion.repeating(region);
        self.page = Some(Page {
            region,
            part: 0,
            preemptible,
        });
    }

    pub(super) fn desktop_limit(&self, plan: &UpdatePlan) -> usize {
        let refresh = self.encoder.refresh_limit();
        let Some(link) = plan.budget else {
            return refresh;
        };
        if self.flow == Flow::Direct && plan.refresh.is_none() {
            return refresh;
        }
        let allowance = match (self.flow, plan.datagram) {
            (Flow::Feedback, _) => link.bytes,
            (Flow::Stream, Some(channel)) => channel.page_bytes,
            (Flow::Stream, None) if self.encoder.pages => link.burst(),
            _ => link.capacity,
        };
        refresh.min(allowance.max(self.encoder.minimum_batch() + Page::HEADER))
    }

    pub(super) fn translate(
        &mut self,
        plan: &UpdatePlan,
        impact: &mut Impact,
    ) -> io::Result<Option<u16>> {
        let Ok(initial) = u16::try_from(self.draft.copies.len()) else {
            return Ok(None);
        };
        let limit = self.desktop_limit(plan);
        let header = FrameUpdate::RECTANGLE_HEADER_BYTES + 4;
        if 4 + usize::from(initial) * header > limit {
            return Ok(None);
        }
        self.draft.parts.reverse();
        for copy in &self.draft.copies {
            FrameUpdate::rectangle(&mut self.output, copy.target, ENCODING_COPY_RECT);
            self.output.put_u16(copy.source.x);
            self.output.put_u16(copy.source.y);
        }
        let mut count = initial;
        if !self.draft.parts.is_empty() {
            let mut batch = self.batch_plan(plan, limit);
            batch.route = Route::Independent;
            count = self.write_parts(batch, initial)?;
        }
        if !self.draft.parts.is_empty() {
            self.output.truncate(4);
            return Ok(None);
        }
        for copy in self.draft.copies.drain(..) {
            self.delta.apply_copy(&copy);
            if copy.video
                && let Some(video) = &mut self.encoder.video
            {
                video.schedule_repair(copy.target);
            }
            impact.changed.add(copy.target);
        }
        impact.content = Content::Copy;
        self.commit(impact)?;
        Ok(Some(count))
    }

    pub(super) fn desktop(
        &mut self,
        plan: &UpdatePlan,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> io::Result<u16> {
        if self.draft.parts.is_empty() {
            return Ok(0);
        }
        let limit = self.desktop_limit(plan);
        let mut batch = self.batch_plan(plan, limit);
        if self.page.is_some() {
            self.output.resize(4 + Page::HEADER, 0);
        } else if self.flow == Flow::Feedback {
            batch.route = Route::Independent;
        } else {
            batch.limit = usize::MAX;
        }
        let count = self.write_parts(batch, 0)?;
        if let Some(page) = self.page.take() {
            return self.stage(page, count, damage, impact);
        }
        if self.draft.parts.is_empty() {
            self.commit(impact)?;
            return Ok(count);
        }
        if self.flow != Flow::Feedback {
            return Err(io::Error::other("too many rectangles in one update"));
        }
        self.draft.clear();
        damage.add(self.regions[0]);
        Ok(0)
    }

    fn commit(&mut self, impact: &mut Impact) -> io::Result<()> {
        for patch in self.draft.patches.drain(..) {
            let rect = patch.tile.translated(patch.source.rect);
            let image = patch.source.image(&self.pixels)?;
            let source = Source::Desktop(patch.kind);
            self.delta.remember(rect, image.rows(patch.tile), source);
            impact.changed.add(rect);
        }
        Ok(())
    }

    fn stage(
        &mut self,
        mut page: Page,
        count: u16,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> io::Result<u16> {
        let done = self.draft.parts.is_empty();
        if count == 0 {
            return Err(io::Error::other("empty page fragment"));
        }
        if done {
            self.commit(impact)?;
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
        header.put_u8(u8::from(done));
        impact.content = Content::Page {
            generation: self.generation,
            last: done,
        };
        if !done {
            page.part += 1;
            self.page = Some(page);
            damage.notify.notify_one();
        }
        Ok(count + 1)
    }

    fn batch_plan(&mut self, plan: &UpdatePlan, limit: usize) -> BatchPlan {
        let route = if plan.datagram.is_some() {
            Route::Independent
        } else {
            Route::Ordered
        };
        let mut area = 0;
        let mut ui = 0;
        let mut estimate = 0;
        for part in &self.draft.parts {
            let pixels = part.tile.area();
            area += pixels;
            estimate += match part.kind {
                TileKind::Original(Surface::Flat) => pixels / 24,
                TileKind::Original(Surface::Photo) => continue,
                _ => pixels / 6,
            };
            ui += pixels;
        }
        let cost = &mut self.delta.cost;
        let room = plan.budget.map_or(limit, |link| link.bytes.min(limit));
        let compact = plan.refresh.is_some() || !cost.fits(area, estimate, limit);
        let jpeg_rate = plan
            .budget
            .filter(|_| !compact)
            .map(|link| link.bytes as f64 / FRAME_BUDGET.as_secs_f64());
        let photo_effort = cost.photo_effort(area - ui, plan.budget);
        BatchPlan {
            route,
            photo_effort,
            effort: cost.choose(area, plan.budget, limit),
            detail: cost.fits(ui, estimate, room),
            jpeg_rate,
            limit,
        }
    }

    fn write_parts(&mut self, plan: BatchPlan, mut sent: u16) -> io::Result<u16> {
        let draft = &mut self.draft;
        let start = self.output.len();
        let mut pixels = 0;
        let clock = Instant::now();
        let limit = plan.limit;
        let available = u16::MAX - u16::from(self.page.is_some());
        let mut batch = self.encoder.batch(plan);
        while let Some(mut part) = draft.parts.pop() {
            if self.output.len() >= limit || sent == available {
                draft.parts.push(part);
                break;
            }
            let image = part.source.image(&self.pixels)?;
            let original = part.tile;
            let result = part.write(image, &mut batch, &mut self.output, limit)?;
            let fidelity = match result {
                Encoded::Written(fidelity) => fidelity,
                Encoded::Full if sent == 0 && self.page.is_some() => {
                    let (width, height) = batch.partition(original)?;
                    draft.parts.extend(part.subdivide(width, height));
                    continue;
                }
                Encoded::Full => {
                    draft.parts.push(part);
                    break;
                }
                Encoded::Split(width, height) => {
                    draft.parts.extend(part.subdivide(width, height));
                    continue;
                }
            };
            if original != part.tile {
                let rest = original.without(part.tile);
                draft.parts.extend(rest.map(|tile| Part { tile, ..part }));
            }
            let patch = Part {
                source: part.source,
                tile: part.tile,
                kind: fidelity,
            };
            draft.patches.push(patch);
            pixels += part.tile.area();
            sent += 1;
        }
        if pixels != 0 {
            let bytes = self.output.len() - start;
            self.delta.cost.record(pixels, bytes, clock.elapsed());
        }
        Ok(sent)
    }
}
