use bytes::{BufMut, BytesMut};
use openh264_sys2::source::APILoader;
use openh264_sys2::*;
use std::io::{Error, Result};
use std::ptr::{self, NonNull};
use std::slice;
use yuv::YuvRange;

use super::i420::I420;
use super::{Encoded, VideoBudget};

pub(crate) struct Stream {
    frame: Box<SFrameBSInfo>,
    pub(super) format: I420,
    pub(super) threads: u16,
    handle: NonNull<ISVCEncoder>,
}

unsafe impl Send for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { APILoader::WelsDestroySVCEncoder(self.handle.as_ptr()) }
    }
}

impl Stream {
    pub(super) fn new(format: I420, rate: &VideoBudget, max_qp: u8) -> Result<Self> {
        let mut raw = ptr::null_mut();
        let status = unsafe { APILoader::WelsCreateSVCEncoder(&mut raw) };
        if status != 0 {
            return Err(Error::other("OpenH264 allocation failed"));
        }
        let handle = NonNull::new(raw).ok_or_else(|| Error::other("missing encoder"))?;
        let mut stream = Self {
            handle,
            format,
            frame: Box::default(),
            threads: rate.threads,
        };
        let api = unsafe { &**raw };
        let mut config = SEncParamExt::default();
        let status = unsafe { api.GetDefaultParams.unwrap()(raw, &mut config) };
        if status != 0 {
            return Err(Error::other("OpenH264 defaults failed"));
        }
        let mut level = WELS_LOG_ERROR;
        stream.option(ENCODER_OPTION_TRACE_LEVEL, &mut level)?;
        stream.configure(&mut config, rate, max_qp);
        let status = unsafe { api.InitializeExt.unwrap()(raw, &config) };
        if status != 0 {
            return Err(Error::other("OpenH264 initialization failed"));
        }
        Ok(stream)
    }

    fn configure(&self, config: &mut SEncParamExt, rate: &VideoBudget, ceiling: u8) {
        let width = self.format.pitch as i32;
        let height = self.format.rows as i32;
        let area = f64::from(width * height);
        let density = area / rate.target.max(1) as f64;
        let intra = area / rate.intra.max(1) as f64;
        let floor = 30.0 + 5.0 * (intra / 12.0).log2();
        let predicted = 26.0 + 5.0 * (density / 7.0).log2();
        let minimum = (floor.ceil() as u8).clamp(ceiling - 14, ceiling);
        let maximum = (predicted.round() as u8).clamp(minimum, ceiling);
        config.iUsageType = CAMERA_VIDEO_REAL_TIME;
        config.iPicWidth = width;
        config.iPicHeight = height;
        config.iRCMode = RC_BUFFERBASED_MODE;
        config.iTargetBitrate =
            (rate.target.saturating_mul(8 * 30)).clamp(1, i32::MAX as usize) as i32;
        config.fMaxFrameRate = 30.0;
        config.iMinQp = minimum.into();
        config.iMaxQp = maximum.into();
        config.iMultipleThreadIdc = rate.threads;
        config.iComplexityMode = LOW_COMPLEXITY;
        config.eSpsPpsIdStrategy = CONSTANT_ID;
        config.bEnableFrameSkip = false;
        config.bEnableSceneChangeDetect = false;
        config.bEnableAdaptiveQuant = false;
        config.bEnableBackgroundDetection = false;
        config.bEnableLongTermReference = false;
        config.bEnableDenoise = false;
        config.iLoopFilterDisableIdc = 0;
        config.uiIntraPeriod = 0;
        config.iSpatialLayerNum = 1;
        config.iTemporalLayerNum = 1;
        let layer = &mut config.sSpatialLayers[0];
        layer.uiProfileIdc = PRO_BASELINE;
        layer.iVideoWidth = width;
        layer.iVideoHeight = height;
        layer.fFrameRate = config.fMaxFrameRate;
        layer.iSpatialBitrate = config.iTargetBitrate;
        layer.iMaxSpatialBitrate = config.iTargetBitrate;
        layer.bVideoSignalTypePresent = true;
        layer.bFullRange = self.format.range == YuvRange::Full;
        layer.uiVideoFormat = VF_UNDEF as u8;
        layer.bColorDescriptionPresent = true;
        layer.uiColorPrimaries = CP_SMPTE170M as u8;
        layer.uiTransferCharacteristics = TRC_SMPTE170M as u8;
        layer.uiColorMatrix = CM_SMPTE170M as u8;
        if rate.threads > 1 {
            layer.sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
            layer.sSliceArgument.uiSliceNum = rate.threads.into();
        }
    }

    fn option<T>(&mut self, key: ENCODER_OPTION, value: &mut T) -> Result<()> {
        let raw = self.handle.as_ptr();
        let data = ptr::from_mut(value).cast();
        let status = unsafe { (**raw).SetOption.unwrap()(raw, key, data) };
        if status != 0 {
            return Err(Error::other("OpenH264 rejected encoder option"));
        }
        Ok(())
    }

    pub(super) fn feedback(&mut self, delivered: bool) -> Result<()> {
        let mut feedback = SDeliveryStatus {
            bDeliveryFlag: delivered,
            ..Default::default()
        };
        self.option(ENCODER_OPTION_DELIVERY_STATUS, &mut feedback)
    }

    pub(super) fn encode(&mut self, pixels: &mut [u8]) -> Result<Encoded> {
        let [y, u, v] = self.format.planes(pixels);
        let pitch = self.format.pitch as i32;
        let rows = self.format.rows as i32;
        let planes = [
            y.as_mut_ptr(),
            u.as_mut_ptr(),
            v.as_mut_ptr(),
            ptr::null_mut(),
        ];
        let source = SSourcePicture {
            iColorFormat: videoFormatI420,
            iPicWidth: pitch,
            iPicHeight: rows,
            iStride: [pitch, pitch / 2, pitch / 2, 0],
            pData: planes,
            ..Default::default()
        };
        let raw = self.handle.as_ptr();
        let info = &mut *self.frame;
        let status = unsafe { (**raw).EncodeFrame.unwrap()(raw, &source, info) };
        if status != 0 {
            return Err(Error::other("OpenH264 encoding failed"));
        }
        if info.iFrameSizeInBytes <= 0 || info.eFrameType == videoFrameTypeSkip {
            return Err(Error::other("OpenH264 produced no frame"));
        }
        Ok(Encoded {
            bytes: info.iFrameSizeInBytes as usize,
            independent: info.eFrameType == videoFrameTypeIDR,
        })
    }

    pub(crate) fn write(&self, output: &mut BytesMut) -> Result<()> {
        let info = &self.frame;
        let size = info.iFrameSizeInBytes as usize;
        let key = info.eFrameType == videoFrameTypeIDR;
        output.reserve(size + 8);
        output.put_u32(size as u32);
        output.put_u32(u32::from(key));
        let end = output.len() + size;
        let layers = info
            .sLayerInfo
            .get(..info.iLayerNum as usize)
            .ok_or_else(|| Error::other("invalid H.264 layer count"))?;
        for layer in layers {
            if layer.iNalCount <= 0 {
                continue;
            }
            if layer.pNalLengthInByte.is_null() {
                return Err(Error::other("missing NAL lengths"));
            }
            let count = layer.iNalCount as usize;
            let lengths = unsafe { slice::from_raw_parts(layer.pNalLengthInByte, count) };
            let bytes = lengths.iter().map(|&n| n as usize).sum::<usize>();
            if bytes > end - output.len() || layer.pBsBuf.is_null() {
                return Err(Error::other("invalid H.264 layer"));
            }
            let data = unsafe { slice::from_raw_parts(layer.pBsBuf, bytes) };
            output.extend_from_slice(data);
        }
        if output.len() != end {
            return Err(Error::other("incomplete H.264 frame"));
        }
        Ok(())
    }
}
