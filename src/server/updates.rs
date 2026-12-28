use bytes::{BufMut, Bytes};
use std::io;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::WriteHalf;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::mpsc;

use super::datagram::OFFER_BYTES;
use super::delivery::Flow;
use super::protocol::ServerReply;
use super::render::{Renderer, Rendering};

pub(super) struct Updates<'a> {
    writer: WriteHalf<'a>,
    rendering: Arc<Rendering>,
    replies: mpsc::Receiver<ServerReply>,
    clipboard: Receiver<Bytes>,
}

impl<'a> Updates<'a> {
    pub fn new(
        writer: WriteHalf<'a>,
        rendering: Arc<Rendering>,
        clipboard: Receiver<Bytes>,
    ) -> (Self, mpsc::Sender<ServerReply>) {
        let (sender, replies) = mpsc::channel(1);
        let updates = Self {
            writer,
            rendering,
            replies,
            clipboard,
        };
        (updates, sender)
    }

    pub async fn run(mut self, renderer: Box<Renderer>) -> io::Result<()> {
        let rendering = self.rendering.clone();
        tokio::select! {
            result = self.serve(renderer) => result,
            stopped = rendering.pace() => stopped,
        }
    }

    async fn serve(&mut self, mut renderer: Box<Renderer>) -> io::Result<()> {
        loop {
            let changed = self.rendering.changed(&mut renderer);
            tokio::select! {
                Some(reply) = self.replies.recv() => self.write_reply(reply).await?,
                packet = self.clipboard.recv() => self.clipboard(packet).await?,
                () = changed => renderer = self.update(renderer).await?,
            }
        }
    }

    async fn clipboard(&mut self, packet: Result<Bytes, RecvError>) -> io::Result<()> {
        match packet {
            Ok(bytes) => self.writer.write_all(&bytes).await,
            Err(RecvError::Lagged(_)) => Ok(()),
            Err(RecvError::Closed) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    async fn update(&mut self, renderer: Box<Renderer>) -> io::Result<Box<Renderer>> {
        let mut renderer = self.rendering.clone().run(renderer).await?;
        if let Some(frame) = renderer.transmission.take() {
            let mut media = self.rendering.media.lock().unwrap();
            media.enqueue(frame, &mut renderer.output);
            self.rendering.packets.notify_one();
            return Ok(renderer);
        }
        if renderer.output.is_empty() {
            return Ok(renderer);
        }
        self.prepare_write(&mut renderer).await?;
        self.writer.write_all(&renderer.output).await?;
        Ok(renderer)
    }

    async fn next_reply(&mut self, flow: Flow, bytes: usize) -> Option<ServerReply> {
        if flow == Flow::Direct {
            return self.replies.try_recv().ok();
        }
        let size = bytes + ServerReply::PROBE_BYTES;
        let delivery = &self.rendering.delivery;
        loop {
            if size <= delivery.lock().unwrap().credit(flow) {
                return None;
            }
            tokio::select! {
                () = self.rendering.credit.notified() => {}
                Some(reply) = self.replies.recv() => return Some(reply),
            }
        }
    }

    async fn prepare_write(&mut self, renderer: &mut Renderer) -> io::Result<()> {
        let flow = renderer.flow;
        let bytes = renderer.output.len();
        let mut ends = 0;
        while let Some(reply) = self.next_reply(flow, bytes).await {
            if matches!(reply, ServerReply::End) {
                ends += 1;
            } else {
                self.write_reply(reply).await?;
            }
        }
        if flow != Flow::Direct {
            let mut delivery = self.rendering.delivery.lock().unwrap();
            let end = delivery.checkpoint(flow, bytes, Instant::now());
            renderer.output.extend_from_slice(&ServerReply::probe(end));
        }
        renderer.output.put_bytes(150, ends);
        Ok(())
    }

    async fn write_reply(&mut self, reply: ServerReply) -> io::Result<()> {
        let (offer, probe, continuous) = match reply {
            ServerReply::Fence(bytes) => return self.writer.write_all(&bytes).await,
            ServerReply::End => return self.writer.write_all(&[150]).await,
            ServerReply::Announce {
                offer,
                probe,
                continuous,
            } => (offer, probe, continuous),
        };
        let mut packet = [0; OFFER_BYTES + ServerReply::PROBE_BYTES + 1];
        let mut body = &mut packet[..];
        if let Some(offer) = offer {
            body.put_slice(&offer);
        }
        if probe {
            let mut delivery = self.rendering.delivery.lock().unwrap();
            let end = delivery.checkpoint(Flow::Direct, 0, Instant::now());
            body.put_slice(&ServerReply::probe(end));
        }
        if continuous {
            body.put_u8(150);
        }
        let remaining = body.len();
        let length = packet.len() - remaining;
        self.writer.write_all(&packet[..length]).await
    }
}
