use bytes::Bytes;
use std::io;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::WriteHalf;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::mpsc;

use super::delivery::Flow;
use super::protocol::ServerFence;
use super::render::{Renderer, Rendering};

pub(super) struct Updates<'a> {
    writer: WriteHalf<'a>,
    rendering: Arc<Rendering>,
    fences: mpsc::Receiver<ServerFence>,
    clipboard: Receiver<Bytes>,
}

impl<'a> Updates<'a> {
    pub fn new(
        writer: WriteHalf<'a>,
        rendering: Arc<Rendering>,
        clipboard: Receiver<Bytes>,
    ) -> (Self, mpsc::Sender<ServerFence>) {
        let (sender, fences) = mpsc::channel(1);
        let updates = Self {
            writer,
            rendering,
            fences,
            clipboard,
        };
        (updates, sender)
    }

    pub async fn run(mut self, mut renderer: Box<Renderer>) -> io::Result<()> {
        loop {
            tokio::select! {
                Some(fence) = self.fences.recv() => self.write_fence(fence).await?,
                packet = self.clipboard.recv() => self.write_clipboard(packet).await?,
                () = self.rendering.changed(&renderer) => renderer = self.update(renderer).await?,
            }
        }
    }

    async fn write_clipboard(&mut self, packet: Result<Bytes, RecvError>) -> io::Result<()> {
        match packet {
            Ok(bytes) => self.writer.write_all(&bytes).await,
            Err(RecvError::Lagged(_)) => Ok(()),
            Err(RecvError::Closed) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    async fn update(&mut self, renderer: Box<Renderer>) -> io::Result<Box<Renderer>> {
        let mut renderer = self.rendering.run(renderer).await?;
        for _ in 0..renderer.end_updates {
            self.writer.write_all(&[150]).await?;
        }
        if let Some(frame) = renderer.transmission.take() {
            let mut media = self.rendering.media.lock().unwrap();
            media.enqueue(frame, &mut renderer.output);
            return Ok(renderer);
        }
        if renderer.output.is_empty() {
            return Ok(renderer);
        }
        if renderer.flow != Flow::Direct {
            self.await_credit(&renderer).await?;
            let bytes = renderer.output.len();
            let mut delivery = self.rendering.delivery.lock().unwrap();
            let end = delivery.checkpoint(renderer.flow, bytes, Instant::now());
            renderer.output.extend_from_slice(&ServerFence::probe(end));
        }
        self.writer.write_all(&renderer.output).await?;
        Ok(renderer)
    }

    async fn await_credit(&mut self, renderer: &Renderer) -> io::Result<()> {
        let size = renderer.output.len() + ServerFence::PROBE_BYTES;
        loop {
            let control = &self.rendering;
            let permitted = control
                .delivery
                .lock()
                .unwrap()
                .permits(renderer.flow, size);
            if permitted {
                return Ok(());
            }
            tokio::select! {
                () = control.credit.notified() => {}
                Some(fence) = self.fences.recv() => self.write_fence(fence).await?,
            }
        }
    }

    async fn write_fence(&mut self, fence: ServerFence) -> io::Result<()> {
        if let ServerFence::Write(reply) = fence {
            return self.writer.write_all(&reply).await;
        }
        let end = {
            let mut delivery = self.rendering.delivery.lock().unwrap();
            delivery.checkpoint(Flow::Direct, 0, Instant::now())
        };
        self.writer.write_all(&ServerFence::probe(end)).await
    }
}
