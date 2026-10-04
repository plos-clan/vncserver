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

use super::{Image, PixelFormat};
use bytes::BytesMut;

pub(crate) struct RawEncoding;

impl RawEncoding {
    pub fn encode(image: Image<'_>, format: &PixelFormat, output: &mut BytesMut) {
        format.translate_into(image.data, output);
    }
}
