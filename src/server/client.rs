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

use bytes::{BufMut, BytesMut};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::auth::VncAuth;
use super::framebuffer::DamageQueue;
use super::protocol::{
    ClientMessage, ENCODING_CONTINUOUS_UPDATES, ENCODING_DESKTOP_SIZE, FrameUpdate,
    PROTOCOL_VERSION,
};
use super::{Framebuffer, ServerEvent};
use crate::encoding::{EncodedRect, Encoder, Image, PixelFormat};
use crate::rect::Rect;

pub(crate) struct ClientConfig {
    pub id: usize,
    pub framebuffer: Framebuffer,
    pub name: Arc<str>,
    pub auth: Option<Arc<VncAuth>>,
    pub events: mpsc::UnboundedSender<ServerEvent>,
}

pub(crate) struct VncClient {
    stream: TcpStream,
    config: ClientConfig,
    clipboard: watch::Receiver<Option<Arc<str>>>,
    damage: Arc<DamageQueue>,
    encoder: Encoder,
    input: BytesMut,
    output: BytesMut,
    pixels: Vec<u8>,
    regions: Vec<Rect>,
    request: Option<Rect>,
    continuous: Option<Rect>,
    supports_continuous: bool,
    supports_resize: bool,
    bounds: Rect,
    deadline: Option<Instant>,
}

impl VncClient {
    pub async fn connect(
        mut stream: TcpStream,
        config: ClientConfig,
        clipboard: watch::Receiver<Option<Arc<str>>>,
    ) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.write_all(PROTOCOL_VERSION).await?;
        let mut version = [0; 12];
        stream.read_exact(&mut version).await?;
        if &version != PROTOCOL_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "RFB version"));
        }
        let security = if config.auth.is_some() { 2 } else { 1 };
        stream.write_all(&[1, security]).await?;
        let selected = stream.read_u8().await?;
        let mut authenticated = selected == security;
        if let Some(auth) = config.auth.as_ref().filter(|_| authenticated) {
            let challenge = VncAuth::challenge();
            stream.write_all(&challenge).await?;
            let mut response = [0; 16];
            stream.read_exact(&mut response).await?;
            authenticated = auth.verify(&response, &challenge);
        }
        if !authenticated {
            let reason = b"Authentication failed";
            stream.write_u32(1).await?;
            stream.write_u32(reason.len() as u32).await?;
            stream.write_all(reason).await?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "authentication failed",
            ));
        }
        stream.write_u32(0).await?;
        stream.read_u8().await?;
        let frame = config.framebuffer.read().await;
        let bounds = frame.bounds;
        let mut output = BytesMut::new();
        output.put_u16(bounds.width);
        output.put_u16(bounds.height);
        PixelFormat::rgba32().write_to(&mut output);
        let name_len = u32::try_from(config.name.len())
            .map_err(|_| io::Error::other("desktop name too long"))?;
        output.put_u32(name_len);
        output.extend_from_slice(config.name.as_bytes());
        let damage = config.framebuffer.subscribe();
        damage.add(bounds);
        drop(frame);
        stream.write_all(&output).await?;
        let client = Self {
            stream,
            config,
            clipboard,
            damage,
            encoder: Encoder::default(),
            input: BytesMut::with_capacity(4096),
            output,
            pixels: Vec::new(),
            regions: Vec::new(),
            request: None,
            continuous: None,
            supports_continuous: false,
            supports_resize: false,
            bounds,
            deadline: None,
        };
        Ok(client)
    }

    pub async fn run(&mut self) -> io::Result<()> {
        loop {
            let deadline = self.deadline;
            tokio::select! {
                result = self.stream.read_buf(&mut self.input) => {
                    if result? == 0 {
                        return Ok(());
                    }
                    while let Some(message) = ClientMessage::decode(&mut self.input)? {
                        self.handle(message).await?;
                    }
                }
                result = self.clipboard.changed() => {
                    if result.is_err() {
                        return Ok(());
                    }
                    let text = self.clipboard.borrow_and_update().clone();
                    if let Some(text) = text {
                        self.send_clipboard(&text).await?;
                    }
                }
                () = self.damage.notify.notified() => self.schedule(),
                () = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.deadline = None;
                    self.send_update().await?;
                }
            }
        }
    }

    fn schedule(&mut self) {
        if self.request.is_some() || self.continuous.is_some() {
            let deadline = Instant::now() + Duration::from_millis(5);
            self.deadline.get_or_insert(deadline);
        }
    }

    async fn handle(&mut self, message: ClientMessage) -> io::Result<()> {
        let client_id = self.config.id;
        let event = match message {
            ClientMessage::SetPixelFormat(format) => {
                self.encoder.set_format(format)?;
                None
            }
            ClientMessage::SetEncodings(encodings) => {
                self.encoder.select(&encodings);
                self.supports_resize = encodings.contains(&ENCODING_DESKTOP_SIZE);
                let continuous = encodings.contains(&ENCODING_CONTINUOUS_UPDATES);
                if continuous && !self.supports_continuous {
                    self.stream.write_all(&[150]).await?;
                }
                self.supports_continuous = continuous;
                if !continuous {
                    self.continuous = None;
                }
                None
            }
            ClientMessage::UpdateRequest {
                incremental,
                region,
            } => {
                let frame = self.config.framebuffer.read().await;
                self.request = Some(region);
                if !incremental && let Some(clipped) = region.intersect(frame.bounds) {
                    self.damage.add(clipped);
                }
                drop(frame);
                self.schedule();
                None
            }
            ClientMessage::ContinuousUpdates { enabled, region } => {
                if !self.supports_continuous {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "continuous updates not negotiated",
                    ));
                }
                self.continuous = enabled.then_some(region);
                if !enabled {
                    self.stream.write_all(&[150]).await?;
                }
                self.schedule();
                None
            }
            ClientMessage::Key { down, key } => Some(ServerEvent::KeyPress {
                client_id,
                down,
                key,
            }),
            ClientMessage::Pointer { buttons, x, y } => {
                let event = ServerEvent::PointerMove {
                    client_id,
                    x,
                    y,
                    button_mask: buttons,
                };
                Some(event)
            }
            ClientMessage::CutText(text) => Some(ServerEvent::CutText { client_id, text }),
        };
        if let Some(event) = event {
            let _ = self.config.events.send(event);
        }
        Ok(())
    }

    async fn send_clipboard(&mut self, text: &str) -> io::Result<()> {
        let len = u32::try_from(text.len()).map_err(|_| io::Error::other("clipboard too large"))?;
        self.output.clear();
        self.output.extend_from_slice(&[3, 0, 0, 0]);
        self.output.put_u32(len);
        self.output.extend_from_slice(text.as_bytes());
        self.stream.write_all(&self.output).await
    }

    async fn send_update(&mut self) -> io::Result<()> {
        let Some(request) = self.continuous.or(self.request) else {
            return Ok(());
        };
        let frame = self.config.framebuffer.read().await;
        if frame.bounds != self.bounds {
            if !self.supports_resize {
                return Err(io::Error::other("desktop resize not negotiated"));
            }
            self.bounds = frame.bounds;
            let encoded = EncodedRect {
                rect: self.bounds,
                encoding: ENCODING_DESKTOP_SIZE,
                data: &[],
            };
            let mut update = FrameUpdate::new(&mut self.output);
            update.push(Rect::default(), encoded);
            update.finish();
            drop(frame);
            self.request = None;
            self.schedule();
            return self.stream.write_all(&self.output).await;
        }
        let Some(request) = request.intersect(frame.bounds) else {
            return Ok(());
        };
        self.damage.take(request, &mut self.regions);
        if self.regions.is_empty() {
            return Ok(());
        }
        let mut update = FrameUpdate::new(&mut self.output);
        for &region in &self.regions {
            frame.copy_rect(region, &mut self.pixels);
            let image = Image::new(&self.pixels, region.width, region.height)?;
            self.encoder
                .encode(image, |encoded| update.push(region, encoded))?;
        }
        update.finish();
        drop(frame);
        self.stream.write_all(&self.output).await?;
        self.request = None;
        Ok(())
    }
}
