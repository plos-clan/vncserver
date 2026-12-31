use bytes::{Buf, BufMut, BytesMut};
use snow::HandshakeState;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::ReadHalf;
use tokio::sync::mpsc;

use super::audit::{Audit, AuditOutput, Timeline};
use super::damage::Interaction;
use super::datagram::{BODY, Command, Hub, Packet};
use super::delivery::{Delivery, Transport};
use super::desktop::{SharedSurface, Subscription};
use super::protocol::{ClientMessage, DisplayCommand, PROTOCOL_VERSION, ServerReply};
use super::render::{Renderer, Scheduler};
use super::sender::UpdateSender;
use super::vnc::{PointerEvent, ServerEvent, Shared};
use crate::encoding::PixelFormat;
use crate::frame::Rect;

pub(super) struct Client {
    shared: Arc<Shared>,
    id: usize,
    audit: Audit,
    hub: Option<Arc<Hub>>,
}

impl Client {
    pub(super) fn accept(
        shared: Arc<Shared>,
        hub: Option<Arc<Hub>>,
        output: AuditOutput,
        (stream, peer): (TcpStream, SocketAddr),
    ) -> impl Future<Output = ()> {
        let id = shared
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("client ID exhausted");
        let local = stream.local_addr().ok();
        let audit = Audit::new(output, id, peer, local, shared.auth.is_some());
        let client = Self {
            shared,
            id,
            hub,
            audit,
        };
        client.run(stream)
    }

    async fn run(mut self, mut stream: TcpStream) {
        let mut buffer = BytesMut::new();
        let init = self.handshake(&mut stream, &mut buffer).await;
        let (scheduler, renderer) = match init {
            Ok(session) => session,
            Err(error) => {
                self.audit.close(Some(&error), "handshake_error");
                return;
            }
        };
        let (reader, writer) = stream.split();
        let clipboard = self.shared.clipboard.subscribe();
        let mut timeline = Timeline::new(&self.audit);
        let sender = UpdateSender::new(writer, &scheduler, clipboard, &mut timeline);
        let (updates, replies) = sender;
        let input = Input {
            reader,
            client: &self,
            control: &scheduler,
            replies,
            route: Route::Waiting,
            reliable: Cursor::default(),
            applied: Cursor::default(),
            motion_serial: 0,
            pointer: None,
            buffer,
        };
        let event = ServerEvent::ClientConnected { client_id: self.id };
        let _ = self.shared.events.send(event);
        let result = tokio::select! {
            result = input.run() => result,
            result = updates.run(renderer) => result,
            stopped = scheduler.pace() => stopped,
        };
        if result.is_err() {
            timeline.report();
        }
        self.audit.close(result.as_ref().err(), "finished");
    }

    async fn handshake(
        &mut self,
        stream: &mut TcpStream,
        buffer: &mut BytesMut,
    ) -> io::Result<(Arc<Scheduler>, Box<Renderer>)> {
        Transport::configure(stream)?;
        self.negotiate(stream).await?;
        self.audit.phase = "client_init";
        let shared = stream.read_u8().await?;
        self.audit.phase = "server_init";
        let desktop = &self.shared;
        let source = &desktop.surface;
        let (bounds, subscription) = Self::subscribe(stream, source, buffer).await?;
        let queued = buffer.len();
        let name_len = u32::try_from(desktop.name.len())
            .map_err(|_| io::Error::other("desktop name too long"))?;
        buffer.reserve(24 + desktop.name.len());
        buffer.put_u16(bounds.width);
        buffer.put_u16(bounds.height);
        PixelFormat::RGBA32.write_to(buffer);
        buffer.put_u32(name_len);
        buffer.extend_from_slice(desktop.name.as_bytes());
        stream.write_all(&buffer[queued..]).await?;
        buffer.truncate(queued);

        let socket = socket2::SockRef::from(&*stream);
        let segment = (socket.tcp_mss()? as usize).max(1);
        let delivery = Delivery::new(segment);
        let scheduler = Scheduler::new(subscription, desktop.workers.clone(), delivery);
        self.audit.connected(shared, bounds);
        Ok((scheduler, Renderer::new(bounds)))
    }

    async fn subscribe(
        stream: &mut TcpStream,
        surface: &SharedSurface,
        buffer: &mut BytesMut,
    ) -> io::Result<(Rect, Subscription)> {
        let ready = Subscription::open(surface);
        tokio::pin!(ready);
        let mut early = stream.take(ClientMessage::MAX_BYTES as u64 + 1);
        buffer.reserve(4096);
        loop {
            let read = tokio::select! {
                biased;
                live = &mut ready => return Ok(live),
                result = early.read_buf(buffer) => result?,
            };
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if early.limit() == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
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

struct Input<'a> {
    reader: ReadHalf<'a>,
    client: &'a Client,
    control: &'a Scheduler,
    replies: mpsc::Sender<ServerReply>,
    route: Route,
    reliable: Cursor,
    applied: Cursor,
    motion_serial: u64,
    pointer: Option<[u16; 2]>,
    buffer: BytesMut,
}

impl Drop for Input<'_> {
    fn drop(&mut self) {
        let client_id = self.client.id;
        let event = ServerEvent::ClientDisconnected { client_id };
        let _ = self.client.shared.events.send(event);
    }
}

impl Input<'_> {
    async fn run(mut self) -> io::Result<()> {
        loop {
            let read = ClientMessage::read(&mut self.reader, &mut self.buffer);
            let message = tokio::select! {
                message = read => message?,
                Some(packet) = self.route.receive() => {
                    self.datagram(packet);
                    continue;
                }
            };
            let Some(message) = message else {
                return Ok(());
            };
            self.dispatch(message).await?;
        }
    }

    async fn dispatch(&mut self, message: ClientMessage) -> io::Result<()> {
        use ClientMessage::*;

        let mut reply = None;
        match message {
            Datagram(answer) => self.register(&answer)?,
            Receipt { sequence, loss } => self.control.receipt(sequence, loss),
            FenceRequest(bytes) => reply = Some(ServerReply::Fence(bytes)),
            FenceResponse(Some(end)) => self.acknowledge(end),
            FenceResponse(None) => {}
            Display(command) => reply = self.display(command)?,
            Key { down, key } => {
                self.reliable.edge += 1;
                self.key(self.reliable.edge, down, key);
            }
            Pointer { buttons, x, y } => self.sample(buttons, [x, y]),
            Motion { serial, point } => self.motion(self.reliable.edge, serial, point),
            CutText(text) => {
                self.reliable.edge += 1;
                self.applied.edge = self.reliable.edge;
                let client_id = self.client.id;
                let event = ServerEvent::CutText { client_id, text };
                let _ = self.client.shared.events.send(event);
            }
        }
        if let Some(reply) = reply {
            self.replies.send(reply).await.map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn display(&mut self, command: DisplayCommand) -> io::Result<Option<ServerReply>> {
        self.client.audit.parameters(&command);
        let waiting = matches!(self.route, Route::Waiting) && self.client.hub.is_some();
        let offer = match &command {
            DisplayCommand::SetEncodings(caps) if waiting && caps.media => {
                let (state, request) = Hub::offer()?;
                self.route = Route::Offered(Box::new(state));
                Some(request)
            }
            _ => None,
        };
        let socket = self.reader.as_ref();
        self.control
            .receive(command, offer, || Transport::sample(socket))
    }

    fn register(&mut self, answer: &[u8]) -> io::Result<()> {
        let route = std::mem::replace(&mut self.route, Route::Waiting);
        let (Route::Offered(state), Some(hub)) = (route, &self.client.hub) else {
            return Err(io::Error::other("unexpected datagram handshake"));
        };
        let remote = self.reader.as_ref().peer_addr()?.ip();
        let (peer, rx) = hub.register(*state, answer, remote)?;
        self.control.media.lock().unwrap().register(peer);
        self.route = Route::Receiving(rx);
        Ok(())
    }

    fn acknowledge(&self, end: u64) {
        let socket = self.reader.as_ref();
        self.control.ack(end, || Transport::sample(socket));
    }

    fn datagram(&mut self, packet: Packet) {
        let mut buf = [0; BODY];
        let command = self.control.media.lock().unwrap().read(packet, &mut buf);
        let Some(command) = command else {
            return;
        };
        if matches!(command, Command::Probe { ready: true }) {
            self.control.credit.notify_one();
        }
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
        media.confirm(self.applied.edge, self.motion_serial);
    }

    fn sample(&mut self, buttons: u8, point: [u16; 2]) {
        if buttons != self.reliable.buttons {
            self.reliable.edge += 1;
            self.reliable.buttons = buttons;
            return self.buttons(self.reliable.edge, buttons, point);
        }
        if self.reliable.edge == self.applied.edge && self.motion_serial == 0 {
            self.pointer(point, buttons);
        }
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
        if !(start..=end).contains(&self.applied.edge) {
            return;
        }
        let skip = self.applied.edge - start;
        let events = bytes.as_chunks::<8>().0;
        for (offset, event) in events.iter().enumerate().skip(skip as usize) {
            let id = start + offset as u64 + 1;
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
        self.pointer(point, buttons);
    }

    fn motion(&mut self, edge: u64, id: u64, point: [u16; 2]) {
        if self.applied.edge != edge || self.motion_serial >= id {
            return;
        }
        self.motion_serial = id;
        self.pointer(point, self.applied.buttons);
    }

    fn pointer(&mut self, point: [u16; 2], buttons: u8) {
        let previous = std::mem::replace(&mut self.applied.buttons, buttons);
        if previous == buttons && self.pointer == Some(point) {
            return;
        }
        let held = previous | buttons;
        if held != 0 && held & PointerEvent::WHEEL == 0 {
            self.control.interact(Interaction::Pointer(point));
        }
        self.pointer = Some(point);
        let pointer = PointerEvent {
            client_id: self.client.id,
            position: point,
            button_mask: buttons,
        };
        let event = ServerEvent::PointerMove(pointer);
        let _ = self.client.shared.events.send(event);
    }
}
