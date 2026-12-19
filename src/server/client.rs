use bytes::{Buf, BufMut, Bytes, BytesMut};
use snow::HandshakeState;
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::ReadHalf;
use tokio::sync::{broadcast, mpsc};

use super::datagram::{BODY, Command, ENCODING, Hub, Packet};
use super::delivery::{Delivery, Transport};
use super::framebuffer::Interaction;
use super::protocol::{ClientMessage, DisplayCommand, PROTOCOL_VERSION, ServerFence};
use super::render::{Renderer, Rendering};
use super::updates::Updates;
use super::vnc::{Client, ServerEvent};
use crate::encoding::PixelFormat;

impl Client {
    pub async fn run(mut self, mut stream: TcpStream, clipboard: broadcast::Receiver<Bytes>) {
        let mut buffer = BytesMut::new();
        let init = self.handshake(&mut stream, &mut buffer).await;
        let (rendering, renderer) = match init {
            Ok(session) => session,
            Err(error) => {
                self.audit.close(Some(&error), "handshake_error");
                return;
            }
        };
        let (reader, writer) = stream.split();
        let (updates, fences) = Updates::new(writer, rendering.clone(), clipboard);
        let mut input = Input {
            reader,
            client: &self,
            control: &rendering,
            fences,
            route: Route::Waiting,
            reliable: Cursor::default(),
            applied: Cursor::default(),
            pointer: None,
            buffer,
        };
        let result = tokio::select! {
            result = input.run() => result,
            result = updates.run(renderer) => result,
        };
        self.audit.close(result.as_ref().err(), "finished");
    }

    async fn handshake(
        &mut self,
        stream: &mut TcpStream,
        buffer: &mut BytesMut,
    ) -> io::Result<(Arc<Rendering>, Box<Renderer>)> {
        Transport::configure(stream)?;
        self.negotiate(stream).await?;
        self.audit.phase = "client_init";
        let shared = stream.read_u8().await?;
        self.audit.phase = "server_init";
        let desktop = &self.shared;
        let (bounds, damage) = desktop.framebuffer.subscribe().await;
        let name_len = u32::try_from(desktop.name.len())
            .map_err(|_| io::Error::other("desktop name too long"))?;
        buffer.reserve(4096.max(24 + desktop.name.len()));
        buffer.put_u16(bounds.width);
        buffer.put_u16(bounds.height);
        PixelFormat::RGBA32.write_to(buffer);
        buffer.put_u32(name_len);
        buffer.extend_from_slice(desktop.name.as_bytes());
        stream.write_all(buffer).await?;
        buffer.clear();

        let socket = socket2::SockRef::from(&*stream);
        let segment = (socket.tcp_mss()? as usize).max(1);
        let delivery = Delivery::new(segment);
        let rendering = Rendering::new(
            desktop.framebuffer.clone(),
            desktop.workers.clone(),
            damage,
            delivery,
        );
        self.connected(shared, bounds);
        Ok((rendering, Renderer::new(bounds)))
    }

    async fn negotiate(&mut self, stream: &mut TcpStream) -> io::Result<()> {
        self.audit.phase = "version";
        stream.write_all(PROTOCOL_VERSION).await?;
        let mut version = [0; PROTOCOL_VERSION.len()];
        stream.read_exact(&mut version).await?;
        self.audit.record(
            "rfb_version",
            format_args!("value=\"{}\"", version.escape_ascii()),
        );
        if &version != PROTOCOL_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "RFB version"));
        }

        self.audit.phase = "security";
        let security = if self.shared.auth.is_some() { 2 } else { 1 };
        stream.write_all(&[1, security]).await?;
        let selected = stream.read_u8().await?;
        self.audit.record(
            "security_selection",
            format_args!("offered={security} selected={selected}"),
        );
        let result = match &self.shared.auth {
            _ if selected != security => Err("security_type_mismatch"),
            None => Ok("not_required"),
            Some(auth) => {
                self.audit.phase = "authentication";
                let verified = auth.authenticate(stream).await?;
                verified.then_some("verified").ok_or("invalid_credentials")
            }
        };
        self.audit.authentication(result);
        if result.is_ok() {
            return stream.write_u32(0).await;
        }
        let reason = b"Authentication failed";
        stream.write_u32(1).await?;
        stream.write_u32(reason.len() as u32).await?;
        stream.write_all(reason).await?;
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "authentication failed",
        ))
    }
}

#[derive(Default)]
struct Cursor {
    edge: u64,
    motion: u64,
    buttons: u8,
}

enum Route {
    Waiting,
    Offered(Box<HandshakeState>),
    Receiving(mpsc::Receiver<Packet>),
}

impl Route {
    async fn receive(&mut self) -> Option<Packet> {
        match self {
            Self::Receiving(packets) => packets.recv().await,
            _ => std::future::pending().await,
        }
    }
}

enum Incoming {
    Reliable(Option<ClientMessage>),
    Datagram(Packet),
}

struct Input<'a> {
    reader: ReadHalf<'a>,
    client: &'a Client,
    control: &'a Rendering,
    fences: mpsc::Sender<ServerFence>,
    route: Route,
    reliable: Cursor,
    applied: Cursor,
    pointer: Option<[u16; 2]>,
    buffer: BytesMut,
}

impl Input<'_> {
    async fn run(&mut self) -> io::Result<()> {
        loop {
            let read = ClientMessage::read(&mut self.reader, &mut self.buffer);
            let event = tokio::select! {
                message = read => Incoming::Reliable(message?),
                Some(packet) = self.route.receive() => Incoming::Datagram(packet),
            };
            match event {
                Incoming::Reliable(Some(message)) => self.dispatch(message).await?,
                Incoming::Reliable(None) => return Ok(()),
                Incoming::Datagram(packet) => self.datagram(packet),
            }
        }
    }

    async fn dispatch(&mut self, message: ClientMessage) -> io::Result<()> {
        let mut fence = None;
        match message {
            ClientMessage::Datagram(answer) => self.register(&answer)?,
            ClientMessage::Receipt { sequence, loss } => {
                let mut media = self.control.media.lock().unwrap();
                if media.receipt(sequence, loss) {
                    self.control.credit.notify_one();
                }
            }
            ClientMessage::FenceRequest { reply } => fence = Some(ServerFence::Write(reply)),
            ClientMessage::FenceResponse(Some(end)) => self.acknowledge(end),
            ClientMessage::FenceResponse(None) => {}
            ClientMessage::Display(command) => fence = self.display(command).await?,
            ClientMessage::Key { down, key } => {
                self.reliable.edge += 1;
                self.key(self.reliable.edge, down, key);
            }
            ClientMessage::Pointer { buttons, x, y } => self.sample(buttons, [x, y]),
            ClientMessage::Motion { serial, point } => {
                self.motion(self.reliable.edge, serial, point)
            }
            ClientMessage::CutText(text) => {
                self.reliable.edge += 1;
                self.applied.edge = self.reliable.edge;
                let client_id = self.client.id;
                let event = ServerEvent::CutText { client_id, text };
                let _ = self.client.shared.events.send(event);
            }
        }
        if let Some(fence) = fence {
            self.fences.send(fence).await.map_err(io::Error::other)?;
        }
        Ok(())
    }

    async fn display(&mut self, command: DisplayCommand) -> io::Result<Option<ServerFence>> {
        self.client.audit.parameters(&command);
        if let DisplayCommand::SetEncodings(ids) = &command {
            self.negotiate(ids).await?;
        }
        let socket = self.reader.as_ref();
        self.control.receive(command, || Transport::sample(socket))
    }

    async fn negotiate(&mut self, encodings: &[i32]) -> io::Result<()> {
        if !matches!(self.route, Route::Waiting) || self.client.hub.is_none() {
            return Ok(());
        }
        if !encodings.contains(&ENCODING) {
            return Ok(());
        }
        let (state, request) = Hub::offer()?;
        self.route = Route::Offered(Box::new(state));
        let offer = ServerFence::Write(request);
        self.fences.send(offer).await.map_err(io::Error::other)
    }

    fn register(&mut self, answer: &[u8]) -> io::Result<()> {
        let route = std::mem::replace(&mut self.route, Route::Waiting);
        let (Route::Offered(state), Some(hub)) = (route, &self.client.hub) else {
            return Err(io::Error::other("unexpected datagram handshake"));
        };
        let remote = self.reader.as_ref().peer_addr()?.ip();
        let (peer, rx) = hub.register(*state, answer, remote)?;
        self.control.media.lock().unwrap().peer = Some(peer);
        self.route = Route::Receiving(rx);
        Ok(())
    }

    fn acknowledge(&self, end: u64) {
        let socket = self.reader.as_ref();
        self.control.acknowledge(end, || Transport::sample(socket));
    }

    fn datagram(&mut self, packet: Packet) {
        let mut buf = [0; BODY];
        let command = self.control.media.lock().unwrap().receive(packet, &mut buf);
        let Some(command) = command else {
            return;
        };
        if let Command::Status {
            history,
            fence,
            wake,
        } = command
        {
            if fence != 0 {
                self.acknowledge(fence);
            }
            if wake {
                self.control.credit.notify_one();
            }
            if history.is_empty() {
                return;
            }
            self.history(history);
        }
        let mut media = self.control.media.lock().unwrap();
        media.confirm(self.applied.edge, self.applied.motion);
    }

    fn sample(&mut self, buttons: u8, point: [u16; 2]) {
        if buttons == self.reliable.buttons {
            let current = self.reliable.edge == self.applied.edge && self.applied.motion == 0;
            if current && self.pointer != Some(point) {
                self.pointer(point);
            }
            return;
        }
        self.reliable.edge += 1;
        self.reliable.buttons = buttons;
        self.buttons(self.reliable.edge, buttons, point);
    }

    fn history(&mut self, mut bytes: &[u8]) {
        if bytes.len() < 20 || (bytes.len() - 20) % 8 != 0 {
            return;
        }
        let end = bytes.get_u64();
        let motion = bytes.get_u64();
        let point = [bytes.get_u16(), bytes.get_u16()];
        let count = bytes.len() as u64 / 8;
        let Some(start) = end.checked_sub(count) else {
            return;
        };
        if start > self.applied.edge {
            return;
        }
        for (offset, event) in bytes.as_chunks::<8>().0.iter().enumerate() {
            let id = start + offset as u64 + 1;
            if id <= self.applied.edge {
                continue;
            }
            let mut payload = &event[2..];
            match event[0] {
                4 => self.key(id, event[1] != 0, (&event[4..]).get_u32()),
                5 => self.buttons(id, event[1], [payload.get_u16(), payload.get_u16()]),
                _ => return,
            }
        }
        self.motion(end, motion, point);
    }

    fn key(&mut self, id: u64, down: bool, key: u32) {
        if id <= self.applied.edge {
            return;
        }
        self.applied.edge = id;
        self.control.interact(Interaction::Key);
        let event = ServerEvent::KeyPress {
            client_id: self.client.id,
            down,
            key,
        };
        let _ = self.client.shared.events.send(event);
    }

    fn buttons(&mut self, id: u64, buttons: u8, point: [u16; 2]) {
        if id <= self.applied.edge {
            return;
        }
        self.applied.edge = id;
        let wheel = (self.applied.buttons | buttons) & 0x78 != 0;
        self.applied.buttons = buttons;
        let focus = if wheel {
            Interaction::Scroll
        } else {
            Interaction::Pointer(point)
        };
        self.control.interact(focus);
        self.pointer(point);
    }

    fn motion(&mut self, edge: u64, id: u64, point: [u16; 2]) {
        if self.applied.edge != edge || self.applied.motion >= id {
            return;
        }
        self.applied.motion = id;
        if self.pointer == Some(point) {
            return;
        }
        if self.applied.buttons & !0x78 != 0 {
            self.control.interact(Interaction::Pointer(point));
        }
        self.pointer(point);
    }

    fn pointer(&mut self, [x, y]: [u16; 2]) {
        self.pointer = Some([x, y]);
        let event = ServerEvent::PointerMove {
            client_id: self.client.id,
            button_mask: self.applied.buttons,
            x,
            y,
        };
        let _ = self.client.shared.events.send(event);
    }
}
