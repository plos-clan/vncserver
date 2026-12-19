use super::media::Timing;
use std::io;

use bytes::{BufMut, BytesMut};
use reed_solomon_simd::ReedSolomonEncoder;

use super::{BODY, Peer, Plan};
use crate::server::areas::{Content, Impact};
use crate::server::delivery::Flow;

const HEADER: usize = 26;
const FRAGMENT: usize = BODY - HEADER;

#[derive(Clone, Copy)]
pub(super) struct Protection {
    odds: f64,
    overhead: usize,
    protect: bool,
}

impl Protection {
    pub fn new(peer: &Peer, odds: f64, protect: bool) -> Option<Self> {
        let overhead = peer.route.as_ref()?.overhead() + super::MTU - FRAGMENT;
        Some(Self {
            odds,
            overhead,
            protect,
        })
    }

    fn parity(self, count: usize, key: bool) -> usize {
        if count <= 1 {
            return 0;
        }
        let expected = count as f64 * self.odds;
        let deviation = (expected * (1.0 + self.odds)).sqrt();
        let margin = if key { 3.0 } else { 2.0 };
        let extra = (expected + margin * deviation).ceil() as usize;
        extra.clamp(usize::from(key || self.protect), count + 2)
    }

    pub fn payload(self, wire: usize, key: bool) -> usize {
        let packet = FRAGMENT + self.overhead;
        let slots = wire / packet;
        let mut low = 0;
        let mut high = slots + 1;
        while high - low > 1 {
            let count = low.midpoint(high);
            if count + self.parity(count, key) <= slots {
                low = count;
            } else {
                high = count;
            }
        }
        let shards = high + self.parity(high, key);
        let width = (wire / shards).saturating_sub(self.overhead) & !1;
        (low * FRAGMENT).max(high * width)
    }
}

#[derive(Default)]
pub(in crate::server) struct Packetizer {
    encoder: Option<ReedSolomonEncoder>,
}

impl Packetizer {
    pub fn split(
        &mut self,
        plan: Plan,
        impact: Impact,
        data: &mut BytesMut,
        flow: Flow,
    ) -> io::Result<Frame> {
        let length = data.len();
        let count = length.div_ceil(FRAGMENT);
        let width = length.div_ceil(count).next_multiple_of(2);
        let key = !matches!(
            impact.content,
            Content::Still | Content::Video { key: false }
        );
        let parity = plan.protection.parity(count, key);
        let wire_size = width + plan.protection.overhead;
        if count + parity > u16::MAX as usize {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if parity != 0 && !ReedSolomonEncoder::supports(count, parity) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.reserve((count + parity) * width - length);
        data.resize(count * width, 0);
        if parity != 0 {
            self.protect(data, parity, width)
                .map_err(io::Error::other)?;
        }
        let timing = plan.timing((count + parity) * wire_size, &impact);
        let frame = Frame {
            impact,
            timing,
            shards: std::mem::take(data),
            length,
            width,
            wire_size,
            parity,
            flow,
        };
        Ok(frame)
    }

    fn protect(
        &mut self,
        data: &mut BytesMut,
        parity: usize,
        width: usize,
    ) -> Result<(), reed_solomon_simd::Error> {
        let count = data.len() / width;
        let encoder = match self.encoder.as_mut() {
            Some(encoder) => {
                encoder.reset(count, parity, width)?;
                encoder
            }
            None => self
                .encoder
                .insert(ReedSolomonEncoder::new(count, parity, width)?),
        };
        for shard in data.chunks_exact(width) {
            encoder.add_original_shard(shard)?;
        }
        for shard in encoder.encode()?.recovery_iter() {
            data.extend_from_slice(shard);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Order {
    Sequential,
    Independent,
    Feedback,
}

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub epoch: u64,
    pub sequence: u64,
    pub order: Order,
}

pub(in crate::server) struct Frame {
    pub(super) impact: Impact,
    pub(super) timing: Timing,
    pub(super) flow: Flow,
    pub(super) shards: BytesMut,
    length: usize,
    width: usize,
    pub(super) wire_size: usize,
    pub(super) parity: usize,
}

impl Frame {
    pub fn count(&self) -> usize {
        self.shards.len() / self.width
    }

    pub(super) fn send(&self, index: usize, stamp: Stamp, peer: &mut Peer) -> usize {
        if index >= self.count() {
            return 0;
        }
        let mut packet = [0; BODY];
        let mut buf = &mut packet[..];
        buf.put_u8(2);
        buf.put_u64(stamp.epoch);
        buf.put_u64(stamp.sequence);
        buf.put_u8(stamp.order as u8);
        buf.put_u32(self.length as u32);
        buf.put_u16(self.parity as u16);
        buf.put_u16(index as u16);
        let offset = index * self.width;
        buf.put_slice(&self.shards[offset..offset + self.width]);
        let len = HEADER + self.width;
        peer.send(&packet[..len])
    }
}
