use std::io::{self, Result};

use bytes::{BufMut, BytesMut};
use openh264::OpenH264API;
use openh264::encoder::{Complexity, Encoder, EncoderConfig, FrameType, Profile, QpRange};
use openh264::encoder::{RateControlMode, UsageType, VuiConfig};
use openh264::formats::YUVSlices;
use openh264_sys2::{ENCODER_OPTION_DELIVERY_STATUS, SDeliveryStatus};

use crate::encoding::Surface;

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

pub(super) struct Stream {
    codec: Encoder,
    previous: usize,
}

impl Stream {
    fn new(qp: QpRange, surface: Surface) -> Result<Self> {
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
}

pub(super) struct Frame<'a> {
    pub samples: YUVSlices<'a>,
    pub budget: VideoBudget,
    pub output: &'a mut BytesMut,
}

impl Frame<'_> {
    pub fn start(
        mut self,
        area: usize,
        surface: Surface,
        ceiling: u8,
    ) -> Result<(Box<Stream>, Picture)> {
        let qp = self.budget.quantization(area, ceiling);
        let mut stream = Box::new(Stream::new(qp, surface)?);
        let mut picture = self.write(&mut stream)?;
        if !matches!(picture, Picture::Oversize) {
            return Ok((stream, picture));
        }
        let room = self.budget.limit.saturating_sub(self.output.len() + 8);
        if stream.previous <= room.saturating_mul(2) {
            *stream = Stream::new(QpRange::new(ceiling, ceiling), surface)?;
            picture = self.write(&mut stream)?;
        }
        Ok((stream, picture))
    }

    pub fn resume(mut self, mut stream: Box<Stream>) -> Result<(Box<Stream>, Picture)> {
        let mut status = SDeliveryStatus {
            bDeliveryFlag: stream.previous <= self.budget.target,
            ..Default::default()
        };
        let option = ENCODER_OPTION_DELIVERY_STATUS;
        let value = (&raw mut status).cast();
        let result = unsafe { stream.codec.raw_api().set_option(option, value) };
        if result != 0 {
            return Err(io::Error::other("OpenH264 delivery feedback failed"));
        }
        let picture = self.write(&mut stream)?;
        Ok((stream, picture))
    }

    fn write(&mut self, stream: &mut Stream) -> Result<Picture> {
        let frame = stream
            .codec
            .encode(&self.samples)
            .map_err(io::Error::other)?;
        let size = frame.raw_info().iFrameSizeInBytes;
        if frame.frame_type() == FrameType::Skip || size <= 0 {
            return Err(io::Error::other("OpenH264 returned an empty frame"));
        }
        stream.previous = size as usize;
        let output = &mut *self.output;
        if stream.previous + 8 + output.len() > self.budget.limit {
            return Ok(Picture::Oversize);
        }
        let key = frame.frame_type() == FrameType::IDR;
        output.reserve(stream.previous + 8);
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
}
