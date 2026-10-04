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

use super::common::{Subrects, get_background_color, rgba_to_rgb24_pixels};
use super::{Image, PixelFormat};
use bytes::BufMut;
use bytes::BytesMut;

pub(crate) struct CorRreEncoding;

impl CorRreEncoding {
    pub fn encode(image: Image<'_>, format: &PixelFormat, output: &mut BytesMut) {
        assert!(image.width <= 255 && image.height <= 255);
        let pixels = rgba_to_rgb24_pixels(image.data);
        let background = get_background_color(&pixels);
        let subrects: Vec<_> = Subrects::new(
            &pixels,
            usize::from(image.width),
            usize::from(image.height),
            background,
        )
        .collect();
        output.put_u32(u32::try_from(subrects.len()).expect("subrect count"));
        format.write_rgb(output, background);
        for rect in subrects {
            format.write_rgb(output, rect.color);
            output.put_u8(u8::try_from(rect.x).expect("CoRRE x"));
            output.put_u8(u8::try_from(rect.y).expect("CoRRE y"));
            output.put_u8(u8::try_from(rect.w).expect("CoRRE width"));
            output.put_u8(u8::try_from(rect.h).expect("CoRRE height"));
        }
    }
}
