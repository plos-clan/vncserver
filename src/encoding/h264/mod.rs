mod budget;
mod i420;
mod stream;
mod worker;

use std::collections::VecDeque;
use std::io::{self, Result};
use std::time::{Duration, Instant};
use worker::Worker;

use budget::History;
pub(crate) use budget::{FrameKind, VideoBudget, VideoCost};
use i420::I420;
use stream::Stream;

use crate::frame::{Image, ImageRegion, Rect, Rgba};

#[derive(Clone, Copy)]
pub(crate) struct VideoRegion {
    pub(crate) rect: Rect,
    crop: Rect,
    pub(crate) estimate: VideoCost,
}

pub(crate) struct VideoFrame<'a> {
    pub(crate) image: Image<'a>,
    pub(crate) region: VideoRegion,
    pub(crate) budget: VideoBudget,
}

pub(crate) enum Picture {
    Keyframe,
    Predicted,
    Oversize,
}

struct Encoded {
    bytes: usize,
    independent: bool,
}

impl std::ops::AddAssign for Encoded {
    fn add_assign(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.independent &= other.independent;
    }
}

struct Prepared {
    start: Instant,
    format: I420,
    budget: VideoBudget,
    fits: bool,
}

struct Track {
    rect: Rect,
    stream: Option<Stream>,
    history: History,
    pixels: Vec<u8>,
}

impl Track {
    fn prepare(&mut self, frame: &VideoFrame<'_>) -> Result<Prepared> {
        let start = Instant::now();
        let source = ImageRegion {
            image: frame.image,
            rect: frame.region.crop,
        };
        let budget = frame.budget;
        let estimate = frame.region.estimate.bytes;
        let range = match &self.stream {
            Some(stream) => stream.format.range,
            None => budget.range(estimate),
        };
        let format = I420::convert(source, range, &mut self.pixels)?;
        Ok(Prepared {
            start,
            format,
            budget,
            fits: estimate <= budget.target,
        })
    }

    fn compress(&mut self, input: Prepared, ceiling: u8) -> Result<Encoded> {
        let stream = match self.stream.as_mut() {
            Some(stream) => {
                stream.feedback(input.fits)?;
                stream
            }
            None => {
                let stream = Stream::new(input.format, &input.budget, ceiling)?;
                self.stream.insert(stream)
            }
        };
        let packet = stream.encode(&mut self.pixels)?;
        self.history
            .record(input.start, packet.bytes, packet.independent);
        Ok(packet)
    }
}

pub(crate) struct Video {
    tracks: VecDeque<Track>,
    worker: Option<Worker>,
    ceiling: u8,
}

impl Video {
    const MAX_STREAMS: usize = 64;
    const CACHE_PIXELS: usize = 128 * 1024 * 1024 / size_of::<Rgba>();
    const LONG: u16 = 3840;
    const SHORT: u16 = 2160;

    pub(crate) fn new(quality: u8) -> Self {
        Self {
            tracks: VecDeque::new(),
            worker: None,
            ceiling: 40 - quality.clamp(2, 9),
        }
    }

    pub(crate) fn invalidate(&mut self, region: Rect) {
        for track in &mut self.tracks {
            if track.rect.intersect(region).is_some() {
                track.stream = None;
            }
        }
    }

    pub(crate) fn stable(&self, bounds: Rect) -> Option<Rect> {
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

    pub(crate) fn quiet_period(&self, regions: &[Rect]) -> Duration {
        let intersects =
            |track: &&Track| regions.iter().any(|&r| track.rect.intersect(r).is_some());
        self.tracks
            .iter()
            .filter(intersects)
            .map(|track| track.history.interval)
            .max()
            .unwrap_or_default()
    }

    pub(crate) fn demand(&self, viewport: Rect) -> Option<VideoCost> {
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

    pub(crate) fn regions(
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
                stream: None,
                pixels: Vec::new(),
                history: History::default(),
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

    pub(crate) fn encode(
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
        let encoded = self.compress(first, frames, permits, limit);
        let result = encoded.and_then(|picture| {
            if matches!(picture, Picture::Oversize) {
                return Ok(picture);
            }
            for track in self.tracks.range(first..) {
                let codec = track.stream.as_ref().ok_or(io::ErrorKind::InvalidData)?;
                write(track.rect, codec)?;
            }
            Ok(picture)
        });
        if !matches!(result, Ok(Picture::Keyframe | Picture::Predicted)) {
            for track in self.tracks.range_mut(first..) {
                track.stream = None;
            }
        }
        result
    }

    fn compress(
        &mut self,
        first: usize,
        frames: &[VideoFrame<'_>],
        permits: u16,
        limit: usize,
    ) -> Result<Picture> {
        let mut parallel = frames.len() > 1;
        for (track, frame) in self.tracks.range(first..).zip(frames) {
            if track.rect != frame.region.rect {
                return Err(io::Error::other("overlapping video tracks"));
            }
            let stream = track.stream.as_ref();
            let threads = stream.map_or(frame.budget.threads, |codec| codec.threads);
            parallel &= threads <= permits / 2;
        }
        if parallel && self.worker.is_none() {
            self.worker = Worker::spawn(self.ceiling).ok();
        }
        let worker = self.worker.as_ref().filter(|_| parallel);
        let width = if worker.is_some() { 2 } else { 1 };
        let mut total = Encoded {
            bytes: 0,
            independent: true,
        };
        for (group, inputs) in frames.chunks(width).enumerate() {
            let index = first + group * width;
            let encode = |track: &mut Track| {
                let input = track.prepare(&inputs[0])?;
                track.compress(input, self.ceiling)
            };
            if let (Some(worker), Some(frame)) = (worker, inputs.get(1)) {
                let partner = self.tracks.remove(index + 1).unwrap();
                let primary = || encode(&mut self.tracks[index]);
                let (track, packets) = worker.pair(partner, frame, primary)?;
                self.tracks.insert(index + 1, track);
                total += packets;
            } else {
                total += encode(&mut self.tracks[index])?;
            }
            if total.bytes > limit {
                return Ok(Picture::Oversize);
            }
        }
        if total.independent {
            Ok(Picture::Keyframe)
        } else {
            Ok(Picture::Predicted)
        }
    }
}
