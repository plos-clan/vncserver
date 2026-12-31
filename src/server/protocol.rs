use bytes::{Buf, BufMut, Bytes, BytesMut};
use smallvec::SmallVec;
use std::io::{self, Error, ErrorKind::InvalidData};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::datagram;
use crate::encoding::{PixelFormat, Selection};
use crate::frame::Rect;

pub(crate) const CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;
pub(super) const PROTOCOL_VERSION: &[u8; 12] = b"RFB 003.008\n";
pub(super) const ENCODING_DESKTOP_SIZE: i32 = -223;
pub(super) const ENCODING_FENCE: i32 = -312;
pub(super) const ENCODING_CONTINUOUS_UPDATES: i32 = -313;

pub(super) enum ServerReply {
    Fence(Bytes),
    End,
    Announce {
        offer: Option<[u8; datagram::OFFER_BYTES]>,
        probe: bool,
        continuous: bool,
    },
}

impl ServerReply {
    pub(super) const PROBE_BYTES: usize = 17;
    pub(super) const END_CONTINUOUS: u8 = 150;

    pub(super) fn probe(end: u64) -> [u8; Self::PROBE_BYTES] {
        let mut packet = [0; Self::PROBE_BYTES];
        packet[..9].copy_from_slice(&[248, 0, 0, 0, 0x80, 0, 0, 1, 8]);
        packet[9..].copy_from_slice(&end.to_be_bytes());
        packet
    }
}

#[derive(Default)]
pub(super) struct Capabilities {
    pub(super) pixels: Selection,
    pub(super) fence: bool,
    pub(super) continuous: bool,
    pub(super) resize: bool,
    pub(super) media: bool,
    pub(super) count: usize,
    pub(super) sample: SmallVec<[i32; 16]>,
}

impl Capabilities {
    fn read(bytes: &[u8]) -> Self {
        let ids = bytes.as_chunks::<4>().0;
        let mut caps = Self {
            count: ids.len(),
            ..Self::default()
        };
        let encodings = ids.iter().copied().map(i32::from_be_bytes);
        let offered = encodings.inspect(|&id| {
            if caps.sample.len() < 64 {
                caps.sample.push(id);
            }
            match id {
                ENCODING_FENCE => caps.fence = true,
                ENCODING_CONTINUOUS_UPDATES => caps.continuous = true,
                ENCODING_DESKTOP_SIZE => caps.resize = true,
                datagram::ENCODING => caps.media = true,
                _ => {}
            }
        });
        caps.pixels = offered.collect();
        caps.continuous &= caps.fence;
        caps
    }
}

pub(super) enum DisplayCommand {
    SetPixelFormat(PixelFormat),
    SetEncodings(Capabilities),
    UpdateRequest { incremental: bool, region: Rect },
    ContinuousUpdates { enabled: bool, region: Rect },
}

impl DisplayCommand {
    fn region(kind: u8, mut data: &[u8]) -> Self {
        let enabled = data.get_u8() != 0;
        let x = data.get_u16();
        let y = data.get_u16();
        let width = data.get_u16().min(u16::MAX - x);
        let height = data.get_u16().min(u16::MAX - y);
        let region = Rect::new(x, y, width, height);
        if kind == 150 {
            return Self::ContinuousUpdates { enabled, region };
        }
        Self::UpdateRequest {
            incremental: enabled,
            region,
        }
    }
}

pub(super) enum ClientMessage {
    Display(DisplayCommand),
    Datagram([u8; 48]),
    Receipt { loss: u8, sequence: u64 },
    Motion { serial: u64, point: [u16; 2] },
    Key { down: bool, key: u32 },
    Pointer { buttons: u8, x: u16, y: u16 },
    CutText(String),
    FenceRequest(Bytes),
    FenceResponse(Option<u64>),
}

impl ClientMessage {
    pub(super) const MAX_BYTES: usize = CLIPBOARD_BYTES + 8;

    pub(super) async fn read(
        stream: &mut (impl AsyncRead + Unpin),
        input: &mut BytesMut,
    ) -> io::Result<Option<Self>> {
        loop {
            if let Some(message) = Self::decode(input)? {
                return Ok(Some(message));
            }
            if stream.read_buf(input).await? == 0 {
                return Ok(None);
            }
        }
    }

    fn decode(input: &mut BytesMut) -> io::Result<Option<Self>> {
        let Some(&kind) = input.first() else {
            return Ok(None);
        };
        let size = match kind {
            250 => 49,
            251 => 13,
            252 => 10,
            0 => 20,
            2 if input.len() < 4 => return Ok(None),
            2 => 4 + usize::from(u16::from_be_bytes([input[2], input[3]])) * 4,
            3 | 150 => 10,
            4 => 8,
            5 => 6,
            248 if input.len() < 9 => return Ok(None),
            248 if input[8] > 64 => return Err(Error::new(InvalidData, "fence payload")),
            248 => 9 + usize::from(input[8]),
            6 if input.len() < 8 => return Ok(None),
            6 => Self::clipboard_size(&input[4..8])?,
            _ => return Err(Error::new(InvalidData, "unknown client message")),
        };
        if input.len() < size {
            return Ok(None);
        }
        if kind == 248 && input[4] & 0x80 != 0 {
            let mut packet = input.split_to(size);
            packet[4..8].fill(0);
            let reply = packet.freeze();
            return Ok(Some(Self::FenceRequest(reply)));
        }
        let decoded = Self::parse(kind, &input[1..size])?;
        input.advance(size);
        Ok(Some(decoded))
    }

    fn clipboard_size(mut header: &[u8]) -> io::Result<usize> {
        let length = header.get_u32() as usize;
        if length > CLIPBOARD_BYTES {
            return Err(Error::new(InvalidData, "clipboard too large"));
        }
        Ok(length + 8)
    }

    fn parse(kind: u8, mut message: &[u8]) -> io::Result<Self> {
        let decoded = match kind {
            250 => Self::Datagram(message.try_into().unwrap()),
            252 => Self::Receipt {
                loss: message.get_u8(),
                sequence: message.get_u64(),
            },
            251 => Self::Motion {
                serial: message.get_u64(),
                point: [message.get_u16(), message.get_u16()],
            },
            0 => {
                message.advance(3);
                let format = PixelFormat::from_bytes(&mut message)?;
                Self::Display(DisplayCommand::SetPixelFormat(format))
            }
            2 => {
                let capabilities = Capabilities::read(&message[3..]);
                Self::Display(DisplayCommand::SetEncodings(capabilities))
            }
            3 | 150 => Self::Display(DisplayCommand::region(kind, message)),
            4 => {
                let down = message.get_u8() != 0;
                message.advance(2);
                let key = message.get_u32();
                Self::Key { down, key }
            }
            5 => Self::Pointer {
                buttons: message.get_u8(),
                x: message.get_u16(),
                y: message.get_u16(),
            },
            6 => {
                message.advance(7);
                let utf8 = String::from_utf8(message.to_vec());
                let text = utf8.map_err(|err| Error::new(InvalidData, err))?;
                Self::CutText(text)
            }
            248 => {
                let id = message[8..].try_into().ok().map(u64::from_be_bytes);
                Self::FenceResponse(id)
            }
            _ => unreachable!("validated message type"),
        };
        Ok(decoded)
    }
}

pub(super) struct FrameUpdate;

impl FrameUpdate {
    pub(super) const RECTANGLE_HEADER_BYTES: usize = 12;
    pub(super) const MIN_BYTES: usize = 4 + Self::RECTANGLE_HEADER_BYTES + 4;
    pub(super) const VIDEO_HEADER: usize = Self::RECTANGLE_HEADER_BYTES + 8;

    pub(super) fn header(output: &mut BytesMut, count: u16) {
        output.put_u16(0);
        output.put_u16(count);
    }

    pub(super) fn coordinates(output: &mut BytesMut, rect: Rect) {
        output.put_u16(rect.x);
        output.put_u16(rect.y);
        output.put_u16(rect.width);
        output.put_u16(rect.height);
    }

    pub(super) fn rectangle(output: &mut BytesMut, rect: Rect, encoding: i32) {
        Self::coordinates(output, rect);
        output.put_i32(encoding);
    }
}
