use bytes::{BufMut, BytesMut};
use std::collections::VecDeque;
use std::io;
use std::time::Instant;

use openh264::OpenH264API;
use openh264::encoder::{
    Complexity, Encoder, EncoderConfig, FrameType, Profile, QpRange, RateControlMode, UsageType,
    VuiConfig,
};
use openh264::formats::YUVSlices;
use openh264_sys2::{ENCODER_OPTION_DELIVERY_STATUS, SDeliveryStatus};
use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    rgba_to_yuv420,
};

use super::{Image, Surface};
use crate::rect::Rect;

#[derive(Default)]
struct I420(Vec<u8>);

impl I420 {
    fn convert(&mut self, image: Image<'_>, crop: Rect) -> io::Result<YUVSlices<'_>> {
        let width = usize::from(crop.width);
        let height = usize::from(crop.height);
        let pitch = width.next_multiple_of(2);
        let rows = height.next_multiple_of(2);
        let luma = pitch * rows;
        let length = luma + luma / 2;
        if self.0.len() < length {
            self.0.resize(length, 0);
        }
        let (y, chroma) = self.0[..length].split_at_mut(luma);
        let (u, v) = chroma.split_at_mut(luma / 4);
        let mut planes = YuvPlanarImageMut {
            width: crop.width.into(),
            height: crop.height.into(),
            y_stride: pitch as u32,
            u_stride: (pitch / 2) as u32,
            v_stride: (pitch / 2) as u32,
            y_plane: BufferStoreMut::Borrowed(&mut y[..pitch * height]),
            u_plane: BufferStoreMut::Borrowed(u),
            v_plane: BufferStoreMut::Borrowed(v),
        };
        let stride = u32::from(image.width) * 4;
        let offset = usize::from(crop.y) * stride as usize + usize::from(crop.x) * 4;
        rgba_to_yuv420(
            &mut planes,
            &image.data[offset..],
            stride,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(io::Error::other)?;
        if width < pitch {
            for row in y.chunks_exact_mut(pitch).take(height) {
                row[width] = row[width - 1];
            }
        }
        if height < rows {
            let last = (height - 1) * pitch;
            y.copy_within(last..last + pitch, last + pitch);
        }
        let strides = (pitch, pitch / 2, pitch / 2);
        Ok(YUVSlices::new((y, u, v), (pitch, rows), strides))
    }
}

pub(crate) struct VideoBudget {
    pub target: usize,
    pub limit: usize,
    pub allow_key: bool,
    pub surface: Surface,
}

impl VideoBudget {
    fn quantization(&self, area: usize, ceiling: u8) -> QpRange {
        let density = area as f64 / self.target.max(1) as f64;
        let predicted = 22.0 + 5.0 * (density / 7.0).log2();
        let intra = area as f64 / self.limit.max(1) as f64;
        let first = 30.0 + 5.0 * (intra / 12.0).log2();
        let minimum = (first.ceil() as u8).clamp(ceiling - 14, ceiling);
        let maximum = (predicted.round() as u8 + 4).clamp(minimum, ceiling);
        QpRange::new(minimum, maximum)
    }
}

pub(crate) enum Picture {
    Keyframe,
    Predicted,
    Oversize,
    Deferred,
}

struct Stream {
    codec: Encoder,
    previous: usize,
}

impl Stream {
    fn new(qp: QpRange, surface: Surface) -> io::Result<Self> {
        let screen = surface != Surface::Photo;
        let usage = if screen {
            UsageType::ScreenContentRealTime
        } else {
            UsageType::CameraVideoRealTime
        };
        let config = EncoderConfig::new()
            .usage_type(usage)
            .profile(Profile::Baseline)
            .complexity(Complexity::Low)
            .scene_change_detect(screen)
            .adaptive_quantization(false)
            .background_detection(false)
            .rate_control_mode(RateControlMode::Bufferbased)
            .skip_frames(false)
            .qp(qp)
            .num_threads(1)
            .vui(VuiConfig::bt601());
        let codec = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(io::Error::other)?;
        Ok(Self { codec, previous: 0 })
    }

    fn encode(
        &mut self,
        samples: &YUVSlices<'_>,
        limit: usize,
        output: &mut BytesMut,
    ) -> io::Result<Picture> {
        let frame = self.codec.encode(samples).map_err(io::Error::other)?;
        let size = frame.raw_info().iFrameSizeInBytes;
        if frame.frame_type() == FrameType::Skip || size <= 0 {
            return Err(io::Error::other("OpenH264 returned an empty frame"));
        }
        self.previous = size as usize;
        if self.previous + 8 + output.len() > limit {
            return Ok(Picture::Oversize);
        }
        let key = frame.frame_type() == FrameType::IDR;
        output.reserve(self.previous + 8);
        output.put_u32(size as u32);
        output.put_u32(u32::from(key));
        frame
            .write(&mut output.writer())
            .map_err(io::Error::other)?;
        Ok(if key {
            Picture::Keyframe
        } else {
            Picture::Predicted
        })
    }

    fn feedback(&mut self, bytes: usize) -> io::Result<()> {
        let mut status = SDeliveryStatus {
            bDeliveryFlag: self.previous <= bytes,
            ..Default::default()
        };
        let option = ENCODER_OPTION_DELIVERY_STATUS;
        let value = (&raw mut status).cast();
        let result = unsafe { self.codec.raw_api().set_option(option, value) };
        if result != 0 {
            return Err(io::Error::other("OpenH264 delivery feedback failed"));
        }
        Ok(())
    }
}

struct Track {
    rect: Rect,
    stream: Option<Box<Stream>>,
    updated: Instant,
}

pub(crate) struct Video {
    tracks: VecDeque<Track>,
    samples: I420,
    ceiling: u8,
}

impl Video {
    const MAX_STREAMS: usize = 64;

    pub fn new(quality: u8) -> Self {
        Self {
            tracks: VecDeque::new(),
            samples: I420::default(),
            ceiling: 40 - quality.clamp(2, 9),
        }
    }

    pub fn active(&self) -> impl Iterator<Item = Rect> + Clone + '_ {
        self.tracks
            .iter()
            .filter(|t| t.stream.is_some())
            .map(|t| t.rect)
    }

    pub fn oldest(&self, viewport: Rect) -> Option<Instant> {
        self.tracks
            .iter()
            .find(|t| t.rect.intersect(viewport).is_some())
            .map(|t| t.updated)
    }

    pub fn restore(
        &mut self,
        cutoff: Instant,
        viewport: Rect,
        mut repair: impl FnMut(Rect) -> bool,
    ) {
        self.tracks.retain(|track| {
            if track.updated > cutoff || track.rect.intersect(viewport).is_none() {
                return true;
            }
            !repair(track.rect)
        });
    }

    pub fn copied(&mut self, rect: Rect) {
        let covers = self
            .tracks
            .iter()
            .position(|track| track.rect.intersect(rect) == Some(rect));
        if let Some(index) = covers {
            let mut track = self.tracks.remove(index).unwrap();
            track.updated = Instant::now();
            self.tracks.push_back(track);
        } else {
            self.commit(rect, None);
        }
    }

    pub fn region(&self, detected: Rect, viewport: Rect) -> Option<Rect> {
        if detected.width < 16 || detected.height < 16 {
            return None;
        }
        let similar = self.active().find(|&old| {
            let overlap = old.intersect(detected).map_or(0, Rect::area);
            let covered = old.area().max(detected.area());
            overlap >= covered - covered / 4
        });
        let region = match similar {
            Some(old) if old.intersect(detected) == Some(detected) => old.intersect(viewport)?,
            Some(old) => Self::aligned(old.union(detected), viewport),
            None => Self::aligned(detected, viewport),
        };
        let (width, height) = if region.width >= region.height {
            (3840, 2160)
        } else {
            (2160, 3840)
        };
        (region.width <= width && region.height <= height).then_some(region)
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

    pub fn discard(&mut self, lost: impl Iterator<Item = Rect> + Clone) {
        self.tracks
            .retain(|track| !lost.clone().any(|r| r == track.rect));
    }

    pub fn invalidate(&mut self, region: Rect) {
        for track in &mut self.tracks {
            if track.rect.intersect(region).is_some() {
                track.stream = None;
            }
        }
    }

    pub fn encode(
        &mut self,
        rect: Rect,
        image: Image<'_>,
        crop: Rect,
        budget: VideoBudget,
        output: &mut BytesMut,
    ) -> io::Result<Picture> {
        let slot = self.tracks.iter_mut().find(|track| track.rect == rect);
        let cached = slot.and_then(|track| track.stream.take());
        let fresh = cached.is_none();
        if fresh && !budget.allow_key {
            return Ok(Picture::Deferred);
        }
        let samples = self.samples.convert(image, crop)?;
        let mut stream = match cached {
            Some(mut stream) => {
                stream.feedback(budget.target)?;
                stream
            }
            None => {
                let qp = budget.quantization(rect.area(), self.ceiling);
                Box::new(Stream::new(qp, budget.surface)?)
            }
        };
        let mut picture = stream.encode(&samples, budget.limit, output)?;
        if matches!(picture, Picture::Oversize) {
            let room = budget.limit.saturating_sub(output.len() + 8);
            if !fresh || stream.previous > room.saturating_mul(2) {
                return Ok(Picture::Oversize);
            }
            let qp = QpRange::new(self.ceiling, self.ceiling);
            *stream = Stream::new(qp, budget.surface)?;
            picture = stream.encode(&samples, budget.limit, output)?;
        }
        if !matches!(picture, Picture::Oversize) {
            self.commit(rect, Some(stream));
        }
        Ok(picture)
    }

    fn commit(&mut self, rect: Rect, stream: Option<Box<Stream>>) {
        for index in (0..self.tracks.len()).rev() {
            let track = &self.tracks[index];
            let Some(overlap) = track.rect.intersect(rect) else {
                continue;
            };
            let old = self.tracks.remove(index).unwrap();
            for piece in old.rect.without(overlap) {
                let residual = Track {
                    rect: piece,
                    stream: None,
                    updated: old.updated,
                };
                self.tracks.insert(index, residual);
            }
        }
        if stream.is_some() && self.active().count() >= Self::MAX_STREAMS {
            let oldest = self.tracks.iter_mut().find(|t| t.stream.is_some());
            if let Some(track) = oldest {
                track.stream = None;
            }
        }
        let track = Track {
            rect,
            stream,
            updated: Instant::now(),
        };
        self.tracks.push_back(track);
    }
}
