mod i420;
mod stream;

use bytes::BytesMut;
use std::collections::VecDeque;
use std::io;
use std::time::Instant;

use i420::I420;
use stream::{Frame, Stream};
pub(crate) use stream::{Picture, VideoBudget};

use super::image::Region;
use super::{Image, Surface};
use crate::rect::Rect;

pub(crate) struct VideoRegion {
    pub rect: Rect,
    pub crop: Rect,
}

struct Track {
    rect: Rect,
    stream: Box<Stream>,
}

struct Repair {
    rect: Rect,
    updated: Instant,
}

pub(crate) struct Video {
    tracks: VecDeque<Track>,
    repairs: VecDeque<Repair>,
    samples: I420,
    ceiling: u8,
}

impl Video {
    const MAX_STREAMS: usize = 64;

    pub fn new(quality: u8) -> Self {
        Self {
            tracks: VecDeque::new(),
            repairs: VecDeque::new(),
            samples: I420::default(),
            ceiling: 40 - quality.clamp(2, 9),
        }
    }

    pub fn oldest(&self, viewport: Rect) -> Option<Instant> {
        self.repairs
            .iter()
            .find(|area| area.rect.intersect(viewport).is_some())
            .map(|area| area.updated)
    }

    pub fn restore(
        &mut self,
        cutoff: Instant,
        viewport: Rect,
        mut restore: impl FnMut(Rect) -> bool,
    ) {
        self.repairs.retain(|area| {
            if area.updated > cutoff || area.rect.intersect(viewport).is_none() {
                return true;
            }
            if !restore(area.rect) {
                return true;
            }
            self.tracks
                .retain(|track| track.rect.intersect(area.rect).is_none());
            false
        });
    }

    pub fn schedule_repair(&mut self, rect: Rect) {
        let updated = Instant::now();
        for index in (0..self.repairs.len()).rev() {
            let prior = &self.repairs[index];
            let Some(overlap) = prior.rect.intersect(rect) else {
                continue;
            };
            let prior = self.repairs.remove(index).unwrap();
            if overlap == rect {
                let rect = prior.rect;
                self.repairs.push_back(Repair { rect, updated });
                return;
            }
            for rect in prior.rect.without(overlap) {
                self.repairs.insert(index, Repair { rect, ..prior });
            }
        }
        self.repairs.push_back(Repair { rect, updated });
    }

    pub fn region(&self, detected: Rect, viewport: Rect) -> Option<VideoRegion> {
        if detected.width < 16 || detected.height < 16 {
            return None;
        }
        let mut tracks = self.tracks.iter().map(|track| track.rect);
        let similar = tracks.find_map(|old| {
            let overlap = old.intersect(detected)?;
            let covered = old.area().max(detected.area());
            (overlap.area() >= covered - covered / 4).then_some((old, overlap))
        });
        let region = match similar {
            Some((old, overlap)) if overlap == detected => old.intersect(viewport)?,
            Some((old, _)) => Self::aligned(old.union(detected), viewport),
            None => Self::aligned(detected, viewport),
        };
        let (width, height) = if region.width >= region.height {
            (3840, 2160)
        } else {
            (2160, 3840)
        };
        if region.width > width || region.height > height {
            return None;
        }
        Some(VideoRegion {
            rect: region,
            crop: region.relative_to(viewport),
        })
    }

    fn aligned(area: Rect, viewport: Rect) -> Rect {
        const BLOCK: u32 = 16;
        let span = |position: u16, end: u32, min: u16, max: u32| {
            let start = u32::from(position).saturating_sub(BLOCK);
            let start = (start / BLOCK * BLOCK).max(u32::from(min));
            let end = (end + BLOCK).next_multiple_of(BLOCK).min(max);
            (start as u16, (end - start) as u16)
        };
        let (x, width) = span(area.x, area.right(), viewport.x, viewport.right());
        let (y, height) = span(area.y, area.bottom(), viewport.y, viewport.bottom());
        Rect::new(x, y, width, height)
    }

    pub fn invalidate(&mut self, region: Rect) {
        self.tracks
            .retain(|track| track.rect.intersect(region).is_none());
    }

    pub fn encode(
        &mut self,
        region: VideoRegion,
        image: Image<'_>,
        budget: VideoBudget,
        output: &mut BytesMut,
    ) -> io::Result<Picture> {
        let VideoRegion { rect, crop } = region;
        let slot = self.tracks.iter().rposition(|track| track.rect == rect);
        let cached = slot
            .and_then(|i| self.tracks.remove(i))
            .map(|track| track.stream);
        let source = Region { image, rect: crop };
        let frame = Frame {
            samples: self.samples.convert(source)?,
            budget,
            output,
        };
        let (stream, picture) = match cached {
            Some(stream) => frame.resume(stream)?,
            None => {
                let surface = Surface::sample(image, crop);
                frame.start(rect.area(), surface, self.ceiling)?
            }
        };
        if matches!(picture, Picture::Oversize) {
            return Ok(picture);
        }
        self.invalidate(rect);
        if self.tracks.len() == Self::MAX_STREAMS {
            self.tracks.pop_front();
        }
        self.tracks.push_back(Track { rect, stream });
        self.schedule_repair(rect);
        Ok(picture)
    }
}
