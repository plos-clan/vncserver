mod budget;
mod i420;
mod stream;
mod worker;

use std::collections::VecDeque;
use std::io::{self, Result};
use std::time::{Duration, Instant};
use worker::Worker;

use budget::History;
pub(crate) use budget::{FrameKind, VideoCost};
use i420::I420;
use stream::Stream;

use super::Image;
use super::image::Region;
use crate::rect::Rect;

#[derive(Clone, Copy)]
pub(crate) struct VideoRegion {
    pub rect: Rect,
    crop: Rect,
    pub estimate: VideoCost,
}

pub(crate) struct VideoFrame<'a> {
    pub image: Image<'a>,
    pub region: VideoRegion,
    pub budget: VideoBudget,
}

#[derive(Clone, Copy)]
pub(crate) struct VideoBudget {
    pub target: usize,
    pub intra: usize,
    pub threads: u16,
}

impl VideoBudget {
    pub fn parallelism(area: usize, available: usize) -> u16 {
        let threads = area.div_ceil(1 << 21).clamp(1, 4);
        threads.min(available) as u16
    }
}

pub(crate) enum Picture {
    Keyframe,
    Predicted,
    Oversize,
}

struct Prepared {
    start: Instant,
    budget: VideoBudget,
    fits: bool,
}

#[derive(Default)]
struct Track {
    rect: Rect,
    stream: Option<Stream>,
    history: History,
    samples: I420,
}

impl Track {
    fn prepare(&mut self, frame: &VideoFrame<'_>) -> Result<Prepared> {
        let start = Instant::now();
        let source = Region {
            image: frame.image,
            rect: frame.region.crop,
        };
        self.samples.convert(source)?;
        let budget = frame.budget;
        Ok(Prepared {
            start,
            budget,
            fits: frame.region.estimate.bytes <= budget.target,
        })
    }

    fn compress(&mut self, input: Prepared, ceiling: u8) -> Result<(usize, bool)> {
        let samples = self.samples.samples();
        let stream = match self.stream.as_mut() {
            Some(stream) => {
                stream.feedback(input.fits)?;
                stream
            }
            None => self
                .stream
                .insert(Stream::new(&samples, &input.budget, ceiling)?),
        };
        let (bytes, key) = stream.encode(samples)?;
        self.history.record(input.start, bytes, key);
        Ok((bytes, key))
    }
}

pub(crate) struct Video {
    tracks: VecDeque<Track>,
    worker: Option<Worker>,
    ceiling: u8,
}

impl Video {
    const MAX_STREAMS: usize = 64;
    const CACHE_PIXELS: usize = 128 * 1024 * 1024 / size_of::<super::Rgba>();
    const LONG: u16 = 3840;
    const SHORT: u16 = 2160;

    pub fn new(quality: u8) -> Self {
        Self {
            tracks: VecDeque::new(),
            worker: None,
            ceiling: 40 - quality.clamp(2, 9),
        }
    }

    pub fn invalidate(&mut self, region: Rect) {
        for track in &mut self.tracks {
            if track.rect.intersect(region).is_some() {
                track.stream = None;
            }
        }
    }

    pub fn stable(&self, bounds: Rect) -> Option<Rect> {
        self.tracks.iter().rev().find_map(|track| {
            let rect = track.rect;
            let overlap = bounds.intersect(rect)?;
            let largest = bounds.area().max(rect.area());
            if track.stream.is_none() || overlap.area() < largest - largest / 8 {
                return None;
            }
            let x = rect.width.abs_diff(bounds.width);
            let y = rect.height.abs_diff(bounds.height);
            (x.max(y) < 16).then_some(rect)
        })
    }

    pub fn quiet_period(&self, regions: &[Rect]) -> Duration {
        let intersects =
            |track: &&Track| regions.iter().any(|&r| track.rect.intersect(r).is_some());
        self.tracks
            .iter()
            .filter(intersects)
            .map(|track| track.history.interval)
            .max()
            .unwrap_or_default()
    }

    pub fn demand(&self, viewport: Rect) -> Option<VideoCost> {
        let mut demand: Option<VideoCost> = None;
        for track in self.tracks.iter().rev() {
            let Some(at) = track.history.captured else {
                continue;
            };
            if at.elapsed() > Duration::from_secs(1) || track.stream.is_none() {
                continue;
            }
            let rect = track.rect;
            let Some(area) = rect.intersect(viewport) else {
                continue;
            };
            if area.area() >= rect.area() / 2 {
                let cost = track.history.estimate(rect.area(), 1.0, true);
                demand = Some(demand.map_or(cost, |sum| sum.combine(cost)));
            }
        }
        demand
    }

    pub fn regions(
        &self,
        bounds: Rect,
        source: Rect,
        changed: usize,
    ) -> impl Iterator<Item = VideoRegion> + '_ {
        let (w, h) = if bounds.width >= bounds.height {
            (Self::LONG, Self::SHORT)
        } else {
            (Self::SHORT, Self::LONG)
        };
        let width = bounds.width.div_ceil(bounds.width.div_ceil(w));
        let height = bounds.height.div_ceil(bounds.height.div_ceil(h));
        let density = changed.min(bounds.area()) as f64 / bounds.area() as f64;
        bounds.tiles(width, height).map(move |rect| {
            let track = self.tracks.iter().rfind(|t| t.rect == rect);
            let area = rect.area();
            let estimate = match track {
                Some(t) => t.history.estimate(area, density, t.stream.is_some()),
                None => VideoCost::intra(area),
            };
            VideoRegion {
                rect,
                crop: rect.relative_to(source),
                estimate,
            }
        })
    }

    fn activate(&mut self, rect: Rect) {
        let slot = self.tracks.iter().rposition(|t| t.rect == rect);
        let track = slot
            .and_then(|i| self.tracks.remove(i))
            .unwrap_or_else(|| Track {
                rect,
                ..Track::default()
            });
        self.invalidate(rect);
        let mut pixels = rect.area();
        let recent = self.tracks.iter().rev().take(Self::MAX_STREAMS - 1);
        let keep = recent
            .take_while(|t| {
                pixels += t.rect.area();
                pixels <= Self::CACHE_PIXELS
            })
            .count();
        self.tracks.drain(..self.tracks.len() - keep);
        self.tracks.push_back(track);
    }

    pub fn encode(
        &mut self,
        frames: &[VideoFrame<'_>],
        limit: usize,
        permits: u16,
        mut write: impl FnMut(Rect, &Stream) -> Result<()>,
    ) -> Result<Picture> {
        let area: usize = frames.iter().map(|f| f.region.rect.area()).sum();
        if frames.len() > Self::MAX_STREAMS || area > Self::CACHE_PIXELS {
            return Ok(Picture::Oversize);
        }
        for frame in frames {
            self.activate(frame.region.rect);
        }
        let Some(first) = self.tracks.len().checked_sub(frames.len()) else {
            return Err(io::Error::other("duplicate video regions"));
        };
        let active = &mut self.tracks.make_contiguous()[first..];
        let mut width = 2;
        for (track, frame) in active.iter().zip(frames) {
            if track.rect != frame.region.rect {
                return Err(io::Error::other("overlapping video tracks"));
            }
            let stream = track.stream.as_ref();
            let threads = stream.map_or(frame.budget.threads, |codec| codec.threads);
            if threads > permits / 2 {
                width = 1;
            }
        }
        if width == 2 && frames.len() > 1 && self.worker.is_none() {
            self.worker = Worker::spawn(self.ceiling).ok();
            if self.worker.is_none() {
                width = 1;
            }
        }
        let groups = active.chunks_mut(width).zip(frames.chunks(width));
        let worker = self.worker.as_ref();
        let result = Self::compress(groups, worker, self.ceiling, limit);
        let result = result.and_then(|picture| {
            if matches!(picture, Picture::Oversize) {
                return Ok(picture);
            }
            for track in active.iter() {
                let codec = track.stream.as_ref().expect("prepared video track");
                write(track.rect, codec)?;
            }
            Ok(picture)
        });
        if !matches!(result, Ok(Picture::Keyframe | Picture::Predicted)) {
            for track in active {
                track.stream = None;
            }
        }
        result
    }

    fn compress<'a>(
        groups: impl Iterator<Item = (&'a mut [Track], &'a [VideoFrame<'a>])>,
        worker: Option<&Worker>,
        ceiling: u8,
        limit: usize,
    ) -> Result<Picture> {
        let mut key = true;
        let mut bytes = 0;
        for (group, inputs) in groups {
            let (primary, rest) = group.split_first_mut().unwrap();
            let mut other = rest.first_mut().zip(worker);
            if let Some((track, worker)) = other.as_mut() {
                worker.submit(track, &inputs[1])?;
            }
            let main = primary.prepare(&inputs[0]);
            let main = main.and_then(|input| primary.compress(input, ceiling));
            if let Some((track, worker)) = other {
                let (size, independent) = worker.collect(track)?;
                key &= independent;
                bytes += size;
            }
            let (size, independent) = main?;
            key &= independent;
            bytes += size;
            if bytes > limit {
                return Ok(Picture::Oversize);
            }
        }
        Ok(if key {
            Picture::Keyframe
        } else {
            Picture::Predicted
        })
    }
}
