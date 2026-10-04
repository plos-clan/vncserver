// Copyright 2025 Dustin McAfee
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! JPEG encoding support for Tight encoding.
//!
//! This module provides JPEG compression functionality for VNC Tight encoding.
//! `TurboJPEG` support is optional and can be enabled with the `turbojpeg` feature.

#[cfg(feature = "turbojpeg")]
pub mod turbojpeg;

#[cfg(feature = "turbojpeg")]
pub use turbojpeg::TurboJpegEncoder;

#[derive(Default)]
pub(crate) struct JpegEncoder {
    #[cfg(feature = "turbojpeg")]
    encoder: Option<TurboJpegEncoder>,
    #[cfg(feature = "turbojpeg")]
    rgb: Vec<u8>,
}

impl JpegEncoder {
    #[cfg(feature = "turbojpeg")]
    pub fn encode(
        &mut self,
        pixels: &[u8],
        width: u16,
        height: u16,
        quality: u8,
    ) -> Result<Vec<u8>, String> {
        if self.encoder.is_none() {
            self.encoder = Some(TurboJpegEncoder::new()?);
        }
        self.rgb.clear();
        self.rgb.reserve(pixels.len() / 4 * 3);
        for pixel in pixels.as_chunks::<4>().0 {
            self.rgb.extend_from_slice(&pixel[..3]);
        }
        self.encoder
            .as_mut()
            .expect("JPEG encoder")
            .compress_rgb(&self.rgb, width, height, quality)
    }

    #[cfg(not(feature = "turbojpeg"))]
    pub fn encode(
        &mut self,
        _pixels: &[u8],
        _width: u16,
        _height: u16,
        _quality: u8,
    ) -> Result<Vec<u8>, String> {
        Err("JPEG support is disabled".into())
    }
}
