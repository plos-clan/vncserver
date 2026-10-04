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

use crate::encoding::{EncodedRect, PixelFormat};
use crate::rect::Rect;
use bytes::{Buf, BufMut, BytesMut};
use std::io;

pub const PROTOCOL_VERSION: &[u8; 12] = b"RFB 003.008\n";
pub const ENCODING_DESKTOP_SIZE: i32 = -223;
pub const ENCODING_CONTINUOUS_UPDATES: i32 = -313;

#[derive(Debug, PartialEq, Eq)]
pub enum ClientMessage {
    SetPixelFormat(PixelFormat),
    SetEncodings(Vec<i32>),
    UpdateRequest { incremental: bool, region: Rect },
    Key { down: bool, key: u32 },
    Pointer { buttons: u8, x: u16, y: u16 },
    CutText(String),
    ContinuousUpdates { enabled: bool, region: Rect },
}

impl ClientMessage {
    pub fn decode(input: &mut BytesMut) -> io::Result<Option<Self>> {
        let Some(&kind) = input.first() else {
            return Ok(None);
        };
        let size = match kind {
            0 => 20,
            2 if input.len() < 4 => return Ok(None),
            2 => 4 + usize::from(u16::from_be_bytes([input[2], input[3]])) * 4,
            3 | 150 => 10,
            4 => 8,
            5 => 6,
            6 if input.len() < 8 => return Ok(None),
            6 => {
                let size = u32::from_be_bytes(input[4..8].try_into().unwrap());
                if size > 10 * 1024 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard too large",
                    ));
                }
                size as usize + 8
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown client message",
                ));
            }
        };
        if input.len() < size {
            return Ok(None);
        }
        let mut message = input.split_to(size);
        message.advance(1);
        let decoded = match kind {
            0 => {
                message.advance(3);
                let format = PixelFormat::from_bytes(&mut message)?;
                if !format.is_valid() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid pixel format",
                    ));
                }
                Self::SetPixelFormat(format)
            }
            2 => {
                message.advance(1);
                let count = message.get_u16();
                let encodings = (0..count).map(|_| message.get_i32()).collect();
                Self::SetEncodings(encodings)
            }
            3 | 150 => {
                let enabled = message.get_u8() != 0;
                let x = message.get_u16();
                let y = message.get_u16();
                let width = message.get_u16();
                let height = message.get_u16();
                let region = Rect::new(x, y, width, height);
                if kind == 3 {
                    Self::UpdateRequest {
                        incremental: enabled,
                        region,
                    }
                } else {
                    Self::ContinuousUpdates { enabled, region }
                }
            }
            4 => {
                let down = message.get_u8() != 0;
                message.advance(2);
                Self::Key {
                    down,
                    key: message.get_u32(),
                }
            }
            5 => Self::Pointer {
                buttons: message.get_u8(),
                x: message.get_u16(),
                y: message.get_u16(),
            },
            6 => {
                message.advance(7);
                let text = String::from_utf8(message.to_vec())
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                Self::CutText(text)
            }
            _ => unreachable!("validated message type"),
        };
        Ok(Some(decoded))
    }
}

pub(crate) struct FrameUpdate<'a> {
    output: &'a mut BytesMut,
    header: usize,
    count: u16,
}

impl<'a> FrameUpdate<'a> {
    pub fn new(output: &'a mut BytesMut) -> Self {
        output.clear();
        output.extend_from_slice(&[0; 4]);
        Self {
            output,
            header: 0,
            count: 0,
        }
    }

    pub fn push(&mut self, origin: Rect, encoded: EncodedRect<'_>) {
        if self.count == u16::MAX {
            self.finish();
            self.header = self.output.len();
            self.output.extend_from_slice(&[0; 4]);
            self.count = 0;
        }
        self.output.put_u16(origin.x + encoded.rect.x);
        self.output.put_u16(origin.y + encoded.rect.y);
        self.output.put_u16(encoded.rect.width);
        self.output.put_u16(encoded.rect.height);
        self.output.put_i32(encoded.encoding);
        self.output.extend_from_slice(encoded.data);
        self.count += 1;
    }

    pub fn finish(&mut self) {
        let header = self.header + 2;
        self.output[header..header + 2].copy_from_slice(&self.count.to_be_bytes());
    }
}
