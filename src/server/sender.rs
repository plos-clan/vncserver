use bytes::{BufMut, Bytes, BytesMut};
use std::io;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::WriteHalf;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::mpsc;

use super::audit::Timeline;
use super::datagram::{Channel, OFFER_BYTES};
use super::delivery::Flow;
use super::protocol::ServerReply;
use super::render::{Renderer, Scheduler};

pub(super) struct UpdateSender<'a, 'session> {
    writer: WriteHalf<'a>,
    scheduler: &'a Arc<Scheduler>,
    replies: mpsc::Receiver<ServerReply>,
    clipboard: Receiver<Bytes>,
    timeline: &'a mut Timeline<'session>,
}

impl<'a, 'session> UpdateSender<'a, 'session> {
    pub(super) fn new(
        writer: WriteHalf<'a>,
        scheduler: &'a Arc<Scheduler>,
        clipboard: Receiver<Bytes>,
        timeline: &'a mut Timeline<'session>,
    ) -> (Self, mpsc::Sender<ServerReply>) {
        let (sender, replies) = mpsc::channel(1);
        let updates = Self {
            writer,
            scheduler,
            replies,
            clipboard,
            timeline,
        };
        (updates, sender)
    }

    pub(super) async fn run(mut self, mut renderer: Box<Renderer>) -> io::Result<()> {
        loop {
            let changed = self.scheduler.changed(&renderer);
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
        let start = Instant::now();
        let mut renderer = self.scheduler.clone().run(renderer).await?;
        let mut stages = std::mem::take(&mut renderer.stages);
        let work = stages.capture + stages.encode;
        stages.queue = start.elapsed().saturating_sub(work);
        let start = Instant::now();
        let output = &mut renderer.writer.output;
        let sent = match renderer.writer.emission.take() {
            None => Ok(()),
            Some(Channel::Media(data)) => {
                stages.bytes = data.length;
                let mut media = self.scheduler.media.lock().unwrap();
                let (stamp, pacing) = media.enqueue(data, output);
                stages.media = Some(stamp);
                stages.pacing = pacing;
                self.scheduler.packets.notify_one();
                Ok(())
            }
            Some(Channel::Ordered(flow)) => {
                self.prepare(flow, output).await?;
                stages.bytes = output.len();
                self.writer.write_all(output).await
            }
        };
        stages.send = start.elapsed();
        self.timeline.observe(stages);
        sent.map(|_| renderer)
    }

    async fn next_reply(&mut self, flow: Flow, bytes: usize) -> Option<ServerReply> {
        if flow == Flow::Direct {
            return self.replies.try_recv().ok();
        }
        let size = bytes + ServerReply::PROBE_BYTES;
        let delivery = &self.scheduler.delivery;
        loop {
            if size <= delivery.lock().unwrap().credit(flow) {
                return None;
            }
            tokio::select! {
                () = self.scheduler.credit.notified() => {}
                Some(reply) = self.replies.recv() => return Some(reply),
            }
        }
    }

    async fn prepare(&mut self, flow: Flow, output: &mut BytesMut) -> io::Result<()> {
        let bytes = output.len();
        let mut ends = 0;
        while let Some(reply) = self.next_reply(flow, bytes).await {
            if matches!(reply, ServerReply::End) {
                ends += 1;
            } else {
                self.write_reply(reply).await?;
            }
        }
        if flow != Flow::Direct {
            let mut delivery = self.scheduler.delivery.lock().unwrap();
            let end = delivery.checkpoint(flow, bytes, Instant::now());
            output.extend_from_slice(&ServerReply::probe(end));
        }
        output.put_bytes(ServerReply::END_CONTINUOUS, ends);
        Ok(())
    }

    async fn write_reply(&mut self, reply: ServerReply) -> io::Result<()> {
        let (offer, probe, continuous) = match reply {
            ServerReply::Fence(bytes) => return self.writer.write_all(&bytes).await,
            ServerReply::End => {
                let end = [ServerReply::END_CONTINUOUS];
                return self.writer.write_all(&end).await;
            }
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
            let mut delivery = self.scheduler.delivery.lock().unwrap();
            let end = delivery.checkpoint(Flow::Direct, 0, Instant::now());
            body.put_slice(&ServerReply::probe(end));
        }
        if continuous {
            body.put_u8(ServerReply::END_CONTINUOUS);
        }
        let remaining = body.len();
        let length = packet.len() - remaining;
        self.writer.write_all(&packet[..length]).await
    }
}
