use bytes::{BufMut, BytesMut};
use openh264_sys2::source::APILoader;
use openh264_sys2::*;
use std::io::{Error, Result};
use std::ptr::{self, NonNull};
use std::slice;
use yuv::YuvRange;

use super::budget::Quantizer;
use super::i420::I420;
use super::{Encoded, History, Prepared, VideoBudget};

pub(crate) struct Stream {
    frame: Box<SFrameBSInfo>,
    pub(super) format: I420,
    pub(super) threads: u16,
    quantizer: Quantizer,
    handle: NonNull<ISVCEncoder>,
}

unsafe impl Send for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { APILoader::WelsDestroySVCEncoder(self.handle.as_ptr()) }
    }
}

impl Stream {
    const FRAME_RATE: usize = 30;
    const BASELINE_LEVEL_5_2_BITRATE: usize = 240_000 * 1_200;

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
            quantizer: Quantizer::new(format.pitch * format.rows, *rate, max_qp),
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
        stream.configure(&mut config, rate);
        let status = unsafe { api.InitializeExt.unwrap()(raw, &config) };
        if status != 0 {
            return Err(Error::other("OpenH264 initialization failed"));
        }
        Ok(stream)
    }

    fn configure(&self, config: &mut SEncParamExt, rate: &VideoBudget) {
        let width = self.format.pitch as i32;
        let height = self.format.rows as i32;
        let bitrate = rate.target.max(1).saturating_mul(8 * Self::FRAME_RATE);
        config.iUsageType = CAMERA_VIDEO_REAL_TIME;
        config.iPicWidth = width;
        config.iPicHeight = height;
        config.iRCMode = RC_OFF_MODE;
        config.iTargetBitrate = bitrate.min(Self::BASELINE_LEVEL_5_2_BITRATE) as i32;
        config.fMaxFrameRate = Self::FRAME_RATE as f32;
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
        layer.iDLayerQp = self.quantizer.value.into();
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

    pub(super) fn adjust(
        &mut self,
        input: &Prepared,
        history: &History,
        ceiling: u8,
    ) -> Result<()> {
        if !self.quantizer.update(input, history, ceiling) {
            return Ok(());
        }
        let raw = self.handle.as_ptr();
        let key = ENCODER_OPTION_SVC_ENCODE_PARAM_EXT;
        let mut config = SEncParamExt::default();
        let out = ptr::from_mut(&mut config).cast();
        let status = unsafe { (**raw).GetOption.unwrap()(raw, key, out) };
        if status != 0 {
            return Err(Error::other("OpenH264 configuration unavailable"));
        }
        config.sSpatialLayers[0].iDLayerQp = self.quantizer.value.into();
        self.option(key, &mut config)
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
