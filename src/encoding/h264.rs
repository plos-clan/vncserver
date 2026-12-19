use bytes::{BufMut, BytesMut};
use std::collections::VecDeque;
use std::io;
use std::ops::Range;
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
        let bounds = Rect::new(0, 0, image.width, image.height);
        if bounds.intersect(crop) != Some(crop) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let width = usize::from(crop.width);
        let height = usize::from(crop.height);
        let pitch = width.next_multiple_of(2);
        let rows = height.next_multiple_of(2);
        let luma = pitch * rows;
        let length = luma + luma / 2;
        let stride = usize::from(image.width) * 4;
        let offset = usize::from(crop.y) * stride + usize::from(crop.x) * 4;
        let rgba = &image.data[offset..];
        let incomplete = height.is_multiple_of(2) && rgba.len() < height * stride;
        let extra = if incomplete { width * 8 } else { 0 };
        if self.0.len() < length + extra {
            self.0.resize(length + extra, 0);
        }
        let (planes, tail) = self.0.split_at_mut(length);
        let (y, chroma) = planes.split_at_mut(luma);
        let (u, v) = chroma.split_at_mut(luma / 4);
        let mut convert = |lines: Range<usize>, data: &[u8], step: usize| {
            let Range { start, end } = lines;
            let uv = start / 2 * (pitch / 2)..end.div_ceil(2) * (pitch / 2);
            let mut output = YuvPlanarImageMut {
                width: crop.width.into(),
                height: (end - start) as u32,
                y_stride: pitch as u32,
                u_stride: (pitch / 2) as u32,
                v_stride: (pitch / 2) as u32,
                y_plane: BufferStoreMut::Borrowed(&mut y[start * pitch..end * pitch]),
                u_plane: BufferStoreMut::Borrowed(&mut u[uv.clone()]),
                v_plane: BufferStoreMut::Borrowed(&mut v[uv]),
            };
            rgba_to_yuv420(
                &mut output,
                data,
                step as u32,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )
            .map_err(io::Error::other)
        };
        let direct = if incomplete { height - 2 } else { height };
        if direct > 0 {
            let end = (direct * stride).min(rgba.len());
            convert(0..direct, &rgba[..end], stride)?;
        }
        if incomplete {
            let pair = &rgba[direct * stride..];
            let row = width * 4;
            tail[..row].copy_from_slice(&pair[..row]);
            tail[row..extra].copy_from_slice(&pair[stride..stride + row]);
            convert(direct..height, &tail[..extra], row)?;
        }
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

pub(crate) struct VideoRegion {
    pub rect: Rect,
    pub crop: Rect,
}

pub(crate) struct VideoBudget {
    pub target: usize,
    pub limit: usize,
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
            for piece in prior.rect.without(overlap) {
                let remaining = Repair {
                    rect: piece,
                    updated: prior.updated,
                };
                self.repairs.insert(index, remaining);
            }
        }
        self.repairs.push_back(Repair { rect, updated });
    }

    pub fn region(&self, detected: Rect, viewport: Rect) -> Option<VideoRegion> {
        if detected.width < 16 || detected.height < 16 {
            return None;
        }
        let mut tracks = self.tracks.iter().map(|track| track.rect);
        let similar = tracks.find(|&old| {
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
        let fresh = cached.is_none();
        let samples = self.samples.convert(image, crop)?;
        let surface = || Surface::sample(image, crop);
        let mut stream = match cached {
            Some(mut stream) => {
                stream.feedback(budget.target)?;
                stream
            }
            None => {
                let qp = budget.quantization(rect.area(), self.ceiling);
                Box::new(Stream::new(qp, surface())?)
            }
        };
        let mut picture = stream.encode(&samples, budget.limit, output)?;
        if matches!(picture, Picture::Oversize) {
            let room = budget.limit.saturating_sub(output.len() + 8);
            if !fresh || stream.previous > room.saturating_mul(2) {
                return Ok(Picture::Oversize);
            }
            let qp = QpRange::new(self.ceiling, self.ceiling);
            *stream = Stream::new(qp, surface())?;
            picture = stream.encode(&samples, budget.limit, output)?;
        }
        if !matches!(picture, Picture::Oversize) {
            self.invalidate(rect);
            if self.tracks.len() == Self::MAX_STREAMS {
                self.tracks.pop_front();
            }
            self.tracks.push_back(Track { rect, stream });
            self.schedule_repair(rect);
        }
        Ok(picture)
    }
}
