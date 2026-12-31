use std::io;

use bytes::{BufMut, BytesMut};
use reed_solomon_simd::ReedSolomonEncoder;

use super::pacing::{Shipment, Timing};
use super::{BODY, Peer};
use crate::encoding::{Level, ZstdFrame};
use crate::server::update::Impact;

const HEADER: usize = 26;
pub(super) const FRAGMENT: usize = BODY - HEADER;

#[derive(Clone, Copy)]
pub(super) struct Protection {
    odds: f64,
    overhead: usize,
    protect: bool,
    loss: f64,
}

impl Protection {
    pub(super) fn new(peer: &Peer, odds: f64, protect: bool) -> Option<Self> {
        let overhead = peer.route.as_ref()?.overhead() + super::MTU - FRAGMENT;
        Some(Self {
            loss: peer.rx.loss().max(odds / (1.0 + odds)),
            odds,
            overhead,
            protect,
        })
    }

    fn redundancy(self, count: usize, key: bool) -> usize {
        if count == 1 {
            let loss = self.loss;
            let repeat = loss > 0.05 || key && loss > 0.0;
            return usize::from(repeat) + usize::from(loss * loss > 0.025);
        }
        let expected = count as f64 * self.odds;
        let deviation = (expected * (1.0 + self.odds)).sqrt();
        let margin = if key { 3.0 } else { 2.0 };
        let extra = (expected + margin * deviation).ceil() as usize;
        extra.clamp(usize::from(key || self.protect), count + 2)
    }

    pub(super) fn layout(self, length: usize, key: bool) -> Layout {
        let count = length.div_ceil(FRAGMENT);
        let width = length.div_ceil(count).next_multiple_of(2);
        let extra = self.redundancy(count, key);
        let wire_size = width + self.overhead;
        let parity = if count == 1 { 0 } else { extra };
        Layout {
            width,
            count: count + parity,
            parity,
            wire_size,
            wire_bytes: (count + extra) * wire_size,
        }
    }

    pub(super) fn payload(self, wire: usize, key: bool) -> usize {
        let packet = FRAGMENT + self.overhead;
        let slots = (wire / packet).min(usize::from(u16::MAX));
        let mut low = 0;
        let mut high = slots + 1;
        while high - low > 1 {
            let count = low.midpoint(high);
            if count + self.redundancy(count, key) <= slots {
                low = count;
            } else {
                high = count;
            }
        }
        let shards = high + self.redundancy(high, key);
        if shards > usize::from(u16::MAX) {
            return low * FRAGMENT;
        }
        let width = (wire / shards).saturating_sub(self.overhead) & !1;
        (low * FRAGMENT).max(high * width)
    }
}

pub(super) struct Layout {
    width: usize,
    pub(super) count: usize,
    pub(super) parity: usize,
    pub(super) wire_size: usize,
    pub(super) wire_bytes: usize,
}

impl Layout {
    pub(super) fn needs_repeat(&self, repairs: usize) -> bool {
        self.count == 1 && self.wire_size + repairs < self.wire_bytes
    }
}

#[derive(Default)]
pub(in crate::server) struct Packetizer {
    encoder: Option<ReedSolomonEncoder>,
    compressor: ZstdFrame,
    packed: BytesMut,
}

impl Packetizer {
    pub(in crate::server) fn split(
        &mut self,
        shipment: Shipment<'_>,
        impact: Impact,
        data: &mut BytesMut,
    ) -> io::Result<Frame> {
        let original = data.len();
        let Shipment {
            plan,
            mut layout,
            mut timing,
        } = shipment;
        if impact.reads.len() > 1 && impact.replayable() {
            self.packed.clear();
            self.compressor.write(data, Level::Fast, &mut self.packed)?;
            let packed = plan.link.protection.layout(self.packed.len(), true);
            if self.packed.len() < data.len() && packed.wire_bytes < layout.wire_bytes {
                std::mem::swap(data, &mut self.packed);
                timing = plan.timing(&packed, &impact);
                layout = packed;
            }
        }
        let length = data.len();
        let Layout {
            count,
            width,
            parity,
            ..
        } = layout;
        let sources = count - parity;
        if count > u16::MAX as usize {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if parity != 0 && !ReedSolomonEncoder::supports(sources, parity) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.reserve(count * width - length);
        data.resize(sources * width, 0);
        if parity != 0 {
            self.protect(data, parity, width)
                .map_err(io::Error::other)?;
        }
        let frame = Frame {
            impact,
            original,
            timing,
            shards: std::mem::take(data),
            length,
            layout,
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

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub(super) enum Order {
    Sequential,
    Independent,
    Feedback,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::server) struct Stamp {
    pub(super) epoch: u64,
    pub(in crate::server) sequence: u64,
    pub(super) order: Order,
}

pub(in crate::server) struct Frame {
    pub(super) impact: Impact,
    pub(super) timing: Timing,
    pub(super) shards: BytesMut,
    pub(super) original: usize,
    pub(in crate::server) length: usize,
    pub(super) layout: Layout,
}

impl Frame {
    pub(super) fn send(&self, index: usize, stamp: Stamp, peer: &mut Peer) -> usize {
        if index >= self.layout.count {
            return 0;
        }
        let mut packet = [0; BODY];
        let mut buf = &mut packet[..];
        buf.put_u8(2);
        buf.put_u64(stamp.epoch);
        buf.put_u64(stamp.sequence);
        buf.put_u8(stamp.order as u8);
        buf.put_u32(self.length as u32);
        buf.put_u16(self.layout.parity as u16);
        buf.put_u16(index as u16);
        let width = self.layout.width;
        let offset = index * width;
        buf.put_slice(&self.shards[offset..offset + width]);
        let len = HEADER + width;
        peer.send(&packet[..len])
    }
}
