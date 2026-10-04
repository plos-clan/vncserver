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

//! FFI bindings to libjpeg-turbo's `TurboJPEG` API.
//!
//! This module provides a safe Rust wrapper around the `TurboJPEG` C API
//! for high-performance JPEG compression.

use std::ffi::c_void;
use std::os::raw::{c_char, c_int, c_uchar, c_ulong};

// TurboJPEG pixel format constants
/// RGB pixel format (red, green, blue)
pub const TJPF_RGB: c_int = 0;

// TurboJPEG chrominance subsampling constants
/// 4:2:2 chrominance subsampling (2x1 subsampling)
pub const TJSAMP_422: c_int = 1;

// Opaque TurboJPEG handle
type TjHandle = *mut c_void;

// External C functions from libjpeg-turbo
#[link(name = "turbojpeg")]
unsafe extern "C" {
    fn tjInitCompress() -> TjHandle;
    fn tjDestroy(handle: TjHandle) -> c_int;
    fn tjCompress2(
        handle: TjHandle,
        src_buf: *const c_uchar,
        width: c_int,
        pitch: c_int,
        height: c_int,
        pixel_format: c_int,
        jpeg_buf: *mut *mut c_uchar,
        jpeg_size: *mut c_ulong,
        jpeg_subsamp: c_int,
        jpeg_qual: c_int,
        flags: c_int,
    ) -> c_int;
    fn tjFree(buffer: *mut c_uchar);
    fn tjGetErrorStr2(handle: TjHandle) -> *const c_char;
}

#[derive(Default)]
struct JpegBuffer {
    data: *mut c_uchar,
}

impl Drop for JpegBuffer {
    fn drop(&mut self) {
        if !self.data.is_null() {
            unsafe { tjFree(self.data) };
        }
    }
}

/// Safe Rust wrapper for `TurboJPEG` compression.
pub struct TurboJpegEncoder {
    handle: TjHandle,
}

impl TurboJpegEncoder {
    /// Creates a new `TurboJPEG` encoder.
    ///
    /// # Errors
    ///
    /// Returns an error if `TurboJPEG` initialization fails
    pub fn new() -> Result<Self, String> {
        let handle = unsafe { tjInitCompress() };
        if handle.is_null() {
            return Err("Failed to initialize TurboJPEG compressor".to_string());
        }
        Ok(Self { handle })
    }

    /// Compresses RGB image data to JPEG format.
    ///
    /// # Arguments
    /// * `rgb_data` - RGB pixel data (3 bytes per pixel)
    /// * `width` - Image width in pixels
    /// * `height` - Image height in pixels
    /// * `quality` - JPEG quality (1-100, where 100 is best quality)
    ///
    /// # Returns
    ///
    /// JPEG-compressed data as a `Vec<u8>`
    ///
    /// # Errors
    ///
    /// Returns an error if the data size is invalid or JPEG compression fails
    #[allow(clippy::cast_possible_truncation)] // JPEG dimensions limited to u16 range
    pub fn compress_rgb(
        &mut self,
        rgb_data: &[u8],
        width: u16,
        height: u16,
        quality: u8,
    ) -> Result<Vec<u8>, String> {
        if width == 0 || height == 0 || !(1..=100).contains(&quality) {
            return Err("Invalid JPEG dimensions or quality".into());
        }
        let expected_size = (width as usize) * (height as usize) * 3;
        if rgb_data.len() != expected_size {
            return Err(format!(
                "Invalid RGB data size: expected {}, got {}",
                expected_size,
                rgb_data.len()
            ));
        }

        let mut jpeg_buf = JpegBuffer::default();
        let mut jpeg_size: c_ulong = 0;

        let result = unsafe {
            tjCompress2(
                self.handle,
                rgb_data.as_ptr(),
                c_int::from(width),
                0, // pitch = 0 means width * pixel_size
                c_int::from(height),
                TJPF_RGB,
                &raw mut jpeg_buf.data,
                &raw mut jpeg_size,
                TJSAMP_422, // 4:2:2 subsampling for good quality/size balance
                c_int::from(quality),
                0, // flags
            )
        };

        if result != 0 {
            let error_msg = self.get_error_string();
            return Err(format!("TurboJPEG compression failed: {error_msg}"));
        }

        if jpeg_buf.data.is_null() {
            return Err("TurboJPEG returned null buffer".to_string());
        }

        // Copy JPEG data to Rust Vec
        let jpeg_data =
            unsafe { std::slice::from_raw_parts(jpeg_buf.data, jpeg_size as usize).to_vec() };

        Ok(jpeg_data)
    }

    /// Gets the last error message from `TurboJPEG`.
    fn get_error_string(&self) -> String {
        unsafe {
            let c_str = tjGetErrorStr2(self.handle);
            if c_str.is_null() {
                return "Unknown error".to_string();
            }
            std::ffi::CStr::from_ptr(c_str)
                .to_string_lossy()
                .into_owned()
        }
    }
}

impl Drop for TurboJpegEncoder {
    fn drop(&mut self) {
        unsafe {
            tjDestroy(self.handle);
        }
    }
}

unsafe impl Send for TurboJpegEncoder {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encoder_creation() {
        let encoder = TurboJpegEncoder::new();
        assert!(encoder.is_ok());
    }

    #[test]
    fn test_compress_rgb() {
        let mut encoder = TurboJpegEncoder::new().unwrap();

        // Create a simple 2x2 red image
        let rgb_data = vec![255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0];

        let result = encoder.compress_rgb(&rgb_data, 2, 2, 90);
        assert!(result.is_ok());

        let jpeg_data = result.unwrap();
        // JPEG files start with 0xFF 0xD8
        assert_eq!(jpeg_data[0], 0xFF);
        assert_eq!(jpeg_data[1], 0xD8);
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;

    #[test]
    fn invalid_input_does_not_prevent_encoder_reuse() {
        let mut encoder = TurboJpegEncoder::new().unwrap();
        assert!(encoder.compress_rgb(&[], 1, 1, 90).is_err());
        assert!(encoder.compress_rgb(&[], 0, 0, 90).is_err());
        assert!(encoder.compress_rgb(&[0; 3], 1, 1, 0).is_err());
        let red = encoder.compress_rgb(&[255, 0, 0], 1, 1, 90).unwrap();
        let blue = encoder.compress_rgb(&[0, 0, 255], 1, 1, 90).unwrap();
        assert_eq!(&red[..2], &[0xff, 0xd8]);
        assert_eq!(&blue[..2], &[0xff, 0xd8]);
        assert_ne!(red, blue);
    }
}
