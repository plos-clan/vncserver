use bytes::{Buf, BufMut, BytesMut};
use std::io;
use std::time::Instant;

use super::{DamageQueue, FrameUpdate, Impact, Renderer, Source, UpdatePlan};
use crate::encoding::{Batch, BatchPlan, Encoded, Image, Route, Surface, TileKind};
use crate::encoding::{ENCODING_COPY_RECT, PAGE};
use crate::rect::Rect;
use crate::server::areas::{Merge, PagePart};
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

pub(super) struct Part {
    source: Region,
    tile: Rect,
    kind: TileKind,
}

impl Part {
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
            if matches!(result, Encoded::Written) {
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
    limit: usize,
    datagram: bool,
    preemptible: bool,
}

impl Page {
    const HEADER: usize = FrameUpdate::RECTANGLE_HEADER_BYTES + 9;

    pub fn continues(&self, plan: &UpdatePlan, damage: &DamageQueue) -> bool {
        if plan.requested.is_some() || plan.datagram.is_some() != self.datagram {
            return false;
        }
        let visible = plan.viewport.intersect(self.region) == Some(self.region);
        visible && (!self.preemptible || !damage.supersedes(self.region))
    }
}

#[derive(PartialEq, Eq)]
enum Write {
    Scroll,
    Page,
    Desktop,
}

impl Renderer {
    pub(super) fn cancel_page(&mut self, damage: &DamageQueue) {
        if let Some(page) = self.page.take() {
            self.parts.clear();
            damage.add(page.region);
        }
    }

    pub(super) fn tiles(&mut self, source: Region, limit: usize) -> io::Result<()> {
        let image = source.image(&self.pixels)?;
        for &crop in &self.delta.regions {
            let tiles = self.encoder.tiles(image, crop, limit);
            let parts = tiles.map(|(tile, surface)| Part {
                source,
                tile,
                kind: TileKind::Original(surface),
            });
            self.parts.extend(parts);
        }
        Ok(())
    }

    pub(super) fn arrange(&mut self, plan: &UpdatePlan, impact: &Impact, limit: usize) {
        if plan.refresh.is_some() {
            self.parts.sort_unstable_by_key(|part| {
                let rect = part.rect();
                let photo = part.kind == TileKind::Original(Surface::Photo);
                (photo, rect.y, rect.x)
            });
        }
        self.parts.reverse();
        if !self.encoder.pages || self.flow != Flow::Stream || plan.refresh.is_some() {
            return;
        }
        let [region] = self.regions.as_slice() else {
            return;
        };
        if self.parts.is_empty() || !impact.video.is_empty() || !self.encoder.independent() {
            return;
        }
        let area: usize = self.parts.iter().map(|p| p.tile.area()).sum();
        if area < plan.viewport.area().div_ceil(4) {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let page = Page {
            region: *region,
            part: 0,
            limit,
            datagram: plan.datagram.is_some(),
            preemptible: self.encoder.video.is_some() && !self.motion.repeating(*region),
        };
        self.page = Some(page);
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

    pub(super) fn scroll(
        &mut self,
        plan: &UpdatePlan,
        source: Region,
        copy: CopyRect,
        impact: &mut Impact,
    ) -> io::Result<Option<u16>> {
        let limit = self.desktop_limit(plan);
        self.tiles(source, limit)?;
        self.parts.reverse();
        FrameUpdate::rectangle(&mut self.output, copy.target, ENCODING_COPY_RECT);
        self.output.put_u16(copy.source.x);
        self.output.put_u16(copy.source.y);
        let mut batch = self.batch_plan(plan, limit);
        batch.route = Route::Datagram;
        let count = self.write_parts(batch, Write::Scroll, impact)?;
        if !self.parts.is_empty() {
            self.parts.clear();
            self.output.truncate(4);
            return Ok(None);
        }
        let image = source.image(&self.pixels)?;
        self.delta.commit(source.rect, image, Some(copy));
        if copy.video
            && let Some(video) = &mut self.encoder.video
        {
            video.copied(copy.target);
        }
        impact.reads.add(copy.source);
        impact.changed.add(copy.target);
        let patches = self.delta.regions.iter().map(|r| r.translated(source.rect));
        for rect in patches {
            impact.changed.add(rect);
        }
        Ok(Some(count))
    }

    pub(super) fn desktop(
        &mut self,
        plan: &UpdatePlan,
        damage: &DamageQueue,
        impact: &mut Impact,
    ) -> io::Result<u16> {
        if self.parts.is_empty() {
            return Ok(impact.video.len() as u16);
        }
        let (kind, limit) = if let Some(page) = &self.page {
            self.output.resize(4 + Page::HEADER, 0);
            (Write::Page, page.limit)
        } else {
            (Write::Desktop, self.desktop_limit(plan))
        };
        let batch = self.batch_plan(plan, limit);
        let count = self.write_parts(batch, kind, impact)?;
        if self.page.is_some() {
            return self.stage(count, damage, impact);
        }
        if !self.parts.is_empty() {
            damage.defer(self.parts.drain(..).rev().map(|part| part.rect()));
        }
        Ok(count)
    }

    fn stage(&mut self, count: u16, damage: &DamageQueue, impact: &mut Impact) -> io::Result<u16> {
        let mut page = self.page.take().unwrap();
        let done = self.parts.is_empty();
        if count == 0 {
            return Err(io::Error::other("empty page fragment"));
        }
        if done {
            let source = Region {
                rect: page.region,
                offset: 0,
            };
            let image = source.image(&self.pixels)?;
            self.delta.commit(page.region, image, None);
            for rect in &self.delta.regions {
                impact.changed.add(rect.translated(page.region));
            }
        }
        if done && page.part == 0 {
            self.output.advance(Page::HEADER);
            return Ok(count);
        }
        let prefix = 4 + FrameUpdate::RECTANGLE_HEADER_BYTES - size_of::<i32>();
        let mut header = &mut self.output[prefix..4 + Page::HEADER];
        header.put_i32(PAGE);
        header.put_u32(self.generation);
        header.put_u32(page.part);
        header.put_u8(u8::from(done));
        let part = PagePart {
            generation: self.generation,
            last: done,
        };
        impact.page = Some(part);
        if !done {
            page.part += 1;
            self.page = Some(page);
            damage.notify.notify_one();
        }
        Ok(count + 1)
    }

    fn batch_plan(&mut self, plan: &UpdatePlan, limit: usize) -> BatchPlan {
        let route = if plan.datagram.is_some() {
            Route::Datagram
        } else {
            Route::Ordered
        };
        let mut area = 0;
        let mut ui = 0;
        let mut estimate = 0;
        for part in &self.parts {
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

    fn write_parts(
        &mut self,
        plan: BatchPlan,
        kind: Write,
        impact: &mut Impact,
    ) -> io::Result<u16> {
        let start = self.output.len();
        let mut pixels = 0;
        let mut sent = impact.video.len() as u16 + u16::from(kind == Write::Scroll);
        let clock = Instant::now();
        let limit = plan.limit;
        let available = u16::MAX - u16::from(kind == Write::Page);
        let mut batch = self.encoder.batch(plan);
        while let Some(mut part) = self.parts.pop() {
            if self.output.len() >= limit || sent == available {
                self.parts.push(part);
                break;
            }
            let image = part.source.image(&self.pixels)?;
            let original = part.tile;
            match part.write(image, &mut batch, &mut self.output, limit)? {
                Encoded::Written => {}
                Encoded::Full => {
                    self.parts.push(part);
                    break;
                }
                Encoded::Split(width, height) => {
                    self.parts.extend(part.subdivide(width, height));
                    continue;
                }
            }
            if original != part.tile {
                let rest = original.without(part.tile);
                self.parts.extend(rest.map(|tile| Part { tile, ..part }));
            }
            let rect = part.rect();
            if kind == Write::Desktop {
                impact.changed.add(rect);
                self.delta
                    .remember(rect, image.rows(part.tile), Source::Desktop);
            }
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
