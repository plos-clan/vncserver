use std::io;

use bytes::{BufMut, BytesMut};
use reed_solomon_simd::ReedSolomonEncoder;

use super::pacing::Timing;
use super::{BODY, Peer, Plan};
use crate::encoding::{Level, ZstdFrame};
use crate::server::areas::Impact;
use crate::server::delivery::Flow;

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
    pub fn new(peer: &Peer, odds: f64, protect: bool) -> Option<Self> {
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

    pub fn payload(self, wire: usize, key: bool) -> usize {
        let packet = FRAGMENT + self.overhead;
        let slots = wire / packet;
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
        let width = (wire / shards).saturating_sub(self.overhead) & !1;
        (low * FRAGMENT).max(high * width)
    }
}

pub(super) struct Layout {
    width: usize,
    pub count: usize,
    pub parity: usize,
    pub wire_size: usize,
    pub wire_bytes: usize,
}

impl Layout {
    pub fn needs_repeat(&self, repairs: usize) -> bool {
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
    pub fn split(
        &mut self,
        plan: Plan,
        impact: Impact,
        data: &mut BytesMut,
        flow: Flow,
    ) -> io::Result<Frame> {
        let mut layout = plan.protection.layout(data.len(), impact.protected());
        if impact.reads.len() > 1 && impact.video.is_none() {
            self.packed.clear();
            self.compressor.write(data, Level::Fast, &mut self.packed)?;
            let packed = plan.protection.layout(self.packed.len(), true);
            if self.packed.len() < data.len() && packed.wire_bytes < layout.wire_bytes {
                std::mem::swap(data, &mut self.packed);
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
        let timing = plan.timing(layout.wire_bytes, &impact);
        let frame = Frame {
            impact,
            timing,
            shards: std::mem::take(data),
            length,
            layout,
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
    pub(super) length: usize,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::areas::Prediction;

    #[test]
    fn oversized_video_only_switches_after_media_drains() {
        use super::super::Path;
        use super::super::pacing::LinkClock;
        use crate::encoding::{FrameKind, VideoCost};
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let clock = LinkClock {
            captured: now,
            rate: 250_000.0,
            burst_rate: 300_000.0,
            window: Duration::from_millis(80),
            recovery: Duration::from_millis(200),
            processing: Duration::ZERO,
        };
        let protection = Protection {
            loss: 0.0,
            odds: 0.0,
            overhead: super::super::MTU - FRAGMENT + 28,
            protect: false,
        };
        let video = Impact {
            video: Some(Prediction::Intra),
            ..Impact::default()
        };
        let busy = clock.plan(now, protection, false);
        let idle = clock.plan(now, protection, true);
        let mut cost = VideoCost::intra(FRAGMENT);
        assert!(busy.admits(cost, 24));
        cost.work = Duration::from_secs(3);
        assert!(!busy.admits(cost, 24));
        cost.work = Duration::ZERO;
        cost.kind = FrameKind::Recovery;
        assert!(!busy.admits(cost, 24));
        assert!(idle.admits(cost, 24));
        let bytes = busy.key_bytes + 1;
        assert!(busy.dispatch(bytes, &video).is_none());
        assert!(matches!(idle.dispatch(bytes, &video), Some(Path::Ordered)));
        assert!(idle.dispatch(bytes, &Impact::default()).is_none());
        assert!(matches!(
            busy.dispatch(FRAGMENT, &video),
            Some(Path::Media(_))
        ));
    }

    #[test]
    fn protection_fits_the_wire_budget_at_fragment_boundaries() {
        let link = Protection {
            loss: 0.2,
            odds: 0.25,
            overhead: super::super::MTU - FRAGMENT + 28,
            protect: true,
        };
        let single = link.layout(FRAGMENT, true);
        assert_eq!(single.parity, 0);
        assert_eq!(single.wire_bytes, single.wire_size * 3);
        assert!(single.needs_repeat(single.wire_size));
        assert!(!single.needs_repeat(2 * single.wire_size));
        let pair = link.layout(FRAGMENT + 1, true);
        assert!(pair.parity > 0);
        for wire in 0..pair.wire_bytes * 3 {
            let bytes = link.payload(wire, true);
            if bytes > 0 {
                assert!(link.layout(bytes, true).wire_bytes <= wire);
            }
        }
    }
}
