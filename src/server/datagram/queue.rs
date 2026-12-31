use bytes::{BufMut, BytesMut};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::Peer;
use super::flight::Flight;
use super::meter::Meter;
use super::shards::{Frame, Order, Stamp};
use crate::encoding::VideoCost;
use crate::frame::{Areas, Merge};
use crate::server::delivery::{Budget, SEND_INTERVAL};
use crate::server::update::{PageStage, Publication};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::server) enum Interruption {
    ReceiverReset,
    Backlog,
    PathLost,
    Stalled,
    Expired,
    DecoderTimeout,
}

pub(in crate::server) struct Queue {
    epoch: u64,
    pub(super) sequence: u64,
    received: u64,
    pub(in crate::server) decoded: u64,
    sent: VecDeque<Flight>,
    pub(super) meter: Meter,
    pub(super) last_activity: Instant,
    pub(super) due: Instant,
    pub(super) interruption: Option<Interruption>,
    spare: BytesMut,
}

impl Default for Queue {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            epoch: 0,
            sequence: 0,
            received: 0,
            decoded: 0,
            sent: VecDeque::new(),
            meter: Meter::default(),
            last_activity: now,
            due: now,
            interruption: None,
            spare: BytesMut::new(),
        }
    }
}

impl Queue {
    pub(super) fn outstanding(&self) -> Option<usize> {
        self.sent.front()?;
        let pending = self.sent.iter();
        let wire = pending.map(|f| f.frame.layout.wire_bytes + f.wire.repairs);
        Some(wire.sum())
    }

    pub(in crate::server) fn first(&self) -> Option<u64> {
        Some(self.sent.front()?.stamp.sequence)
    }

    pub(super) fn waiting(&self) -> u64 {
        self.sent.back().map_or(0, |flight| flight.stamp.sequence)
    }

    pub(super) fn next_retry(&self) -> Option<(Instant, usize)> {
        let isolated = self.sent.len() == 1;
        let pending = self.sent.iter().enumerate();
        let active = pending.filter(|(_, f)| f.stamp.sequence > self.received);
        active
            .filter_map(|(index, flight)| {
                let at = flight.retry_at(isolated, self.meter.rtt)?;
                Some((at, index))
            })
            .min()
    }

    pub(super) fn timeout(&self, silence: Duration) -> Option<(Instant, Interruption)> {
        let flight = self.sent.front()?;
        let timing = &flight.frame.timing;
        if let Some(reason) = self.interruption {
            return Some((timing.captured, reason));
        }
        let sent = flight.wire.last_source.unwrap_or(timing.captured);
        let complete = flight.next == flight.frame.layout.count;
        let path = complete.then(|| self.last_activity.max(sent) + silence);
        if flight.stamp.sequence <= self.received {
            let limit = timing.captured + super::TIMEOUT;
            let until = path.map_or(limit, |at| at.min(limit));
            return Some((until, Interruption::DecoderTimeout));
        }
        let Some(stalled) = path else {
            return Some((timing.expires, Interruption::Expired));
        };
        let arrival = timing.expires + self.meter.rtt / 2;
        let progress = self.last_activity.min(timing.expires);
        let expires = arrival.max(progress + silence);
        if stalled < expires {
            return Some((stalled, Interruption::Stalled));
        }
        Some((expires, Interruption::Expired))
    }

    pub(super) fn replay(&self, output: &mut BytesMut, limit: usize) -> bool {
        let first = self.decoded + 1;
        let Ok(count) = u16::try_from(self.sent.len()) else {
            return false;
        };
        const MAX_REPLAY: usize = 128 * 1024 * 1024;
        let mut bytes = 19;
        let mut expanded = 0;
        let mut pixels = 0;
        for (i, flight) in self.sent.iter().enumerate() {
            let frame = &flight.frame;
            let stamp = flight.stamp;
            if stamp.epoch != self.epoch || stamp.sequence != first + i as u64 {
                return false;
            }
            bytes += frame.length + 4;
            if !frame.impact.replayable() || bytes > limit {
                return false;
            }
            expanded += frame.original;
            let reads = &frame.impact.reads;
            pixels += reads.iter().map(|rect| rect.area()).sum::<usize>();
            if i != 0 {
                let changed = &frame.impact.changed;
                pixels += changed.iter().map(|rect| rect.area()).sum::<usize>();
            }
            if expanded > MAX_REPLAY || pixels > MAX_REPLAY / 4 {
                return false;
            }
        }
        output.reserve(bytes);
        output.put_u8(251);
        output.put_u64(self.epoch);
        output.put_u64(first);
        output.put_u16(count);
        for flight in &self.sent {
            let frame = &flight.frame;
            output.put_u32(frame.length as u32);
            output.extend_from_slice(&frame.shards[..frame.length]);
        }
        true
    }

    pub(super) fn retry_single(&mut self, peer: &mut Peer, now: Instant, loss: f64) {
        let Some((_, index)) = self.next_retry().filter(|(at, _)| *at <= now) else {
            return;
        };
        let bytes = self.sent[index].repeat(peer, self.meter.rtt, loss);
        self.charge(bytes);
    }

    pub(in crate::server) fn clear(&mut self) {
        self.interruption = None;
        if let Some(last) = self.sent.pop_back() {
            self.spare = last.frame.shards;
            self.spare.clear();
            self.sent.clear();
            self.due = Instant::now();
        }
    }

    pub(in crate::server) fn discard(&mut self) -> Option<Areas> {
        self.sent.front()?;
        let mut lost = Areas::new();
        for flight in &self.sent {
            for &rect in &flight.frame.impact.changed {
                lost.add(rect);
            }
        }
        self.clear();
        Some(lost)
    }

    pub(in crate::server) fn withdraw(&mut self, generation: u32) -> bool {
        let pending = |flight: &Flight| {
            if flight.stamp.sequence <= self.received {
                return false;
            }
            match flight.frame.impact.publication {
                Publication::Page {
                    generation: id,
                    stage,
                    ..
                } => id == generation && !matches!(stage, PageStage::Final),
                _ => false,
            }
        };
        if !self.sent.iter().all(pending) {
            return false;
        }
        self.clear();
        true
    }

    pub(in crate::server) fn desktop(&mut self) -> Option<Areas> {
        self.epoch += 1;
        self.meter.advance();
        self.discard()
    }

    pub(super) fn schedule(
        &mut self,
        frame: Frame,
        reusable: &mut BytesMut,
        now: Instant,
        loss: f64,
    ) -> &mut Flight {
        let covered = |old: &Flight| frame.impact.replaces(&old.frame.impact);
        let feedback = matches!(frame.impact.publication, Publication::Feedback(_));
        if !self.sent.is_empty() && self.sent.iter().all(covered) {
            self.clear();
        }
        *reusable = std::mem::take(&mut self.spare);

        self.sequence += 1;
        let preview = |old: &Flight| old.frame.impact.allows_preview(&frame.impact);
        let order = if self.sent.is_empty() {
            Order::Independent
        } else if feedback && self.sent.iter().all(preview) {
            Order::Feedback
        } else {
            Order::Sequential
        };
        let stamp = Stamp {
            epoch: self.epoch,
            sequence: self.sequence,
            order,
        };
        let priority = frame.layout.count == 1 || feedback;
        let start = if priority {
            self.charge(frame.layout.count * frame.layout.wire_size);
            now
        } else {
            let start = self.due.max(now);
            self.due = start + frame.timing.span;
            start
        };
        let flight = Flight::new(frame, stamp, start, loss);
        self.sent.push_back_mut(flight)
    }

    pub(in crate::server) fn feedback_window(&self) -> usize {
        use Publication::Feedback;
        let pending = |f: &Flight| matches!(f.frame.impact.publication, Feedback(_));
        let busy = self.sent.iter().any(pending);
        if busy { 0 } else { super::shards::FRAGMENT }
    }

    pub(super) fn can_pipeline(&self, cost: VideoCost) -> bool {
        if self.interruption.is_some() || self.sent.len() != 1 {
            return false;
        }
        let flight = &self.sent[0];
        if flight.stamp.sequence <= self.received {
            return false;
        }
        let frame = &flight.frame;
        let video = matches!(frame.impact.publication, Publication::Video(_));
        if !video || flight.wire.repairs > 0 {
            return false;
        }
        if flight.next < frame.layout.count || self.decoded == 0 {
            return false;
        }
        let window = self.meter.rtt + self.meter.processing;
        let queued = self.meter.rtt.saturating_sub(self.meter.baseline);
        let stable = queued < self.meter.rtt / 2 && self.meter.baseline != Duration::MAX;
        let transmission = Duration::from_secs_f64(cost.bytes as f64 / self.meter.rate);
        stable && transmission + cost.work >= window
    }

    pub(super) fn pending(&self, timeout: Duration) -> bool {
        if self.sent.is_empty() {
            return false;
        }
        if self.sent[0].stamp.sequence <= self.received {
            return true;
        }
        let repairing = self.sent.iter().any(|flight| {
            let update = flight.frame.impact.publication;
            matches!(update, Publication::Page { repair: true, .. })
        });
        let lifetime = if repairing {
            self.meter.rtt + SEND_INTERVAL
        } else {
            timeout
        };
        let mut remaining = Budget::from_rate(self.meter.rate, lifetime).capacity;
        let oldest = self.sent[0].frame.timing.captured;
        if oldest.elapsed() >= lifetime {
            return true;
        }
        let mut depth = Duration::ZERO;
        for flight in &self.sent {
            if flight.next < flight.frame.layout.count {
                return true;
            }
            let wire = &flight.wire;
            let sent = wire.source + wire.parity + wire.repairs;
            if sent >= remaining {
                return true;
            }
            remaining -= sent;
            if !flight.frame.impact.reads.is_empty() {
                depth += SEND_INTERVAL;
            }
        }
        depth > lifetime && oldest.elapsed() > self.meter.rtt + SEND_INTERVAL
    }

    pub(super) fn transmit(&mut self, peer: &mut Peer) -> Option<Instant> {
        let now = Instant::now();
        self.sent
            .iter_mut()
            .rev()
            .filter_map(|flight| flight.transmit(now, peer))
            .min()
    }

    pub(super) fn in_flight(&self, sequence: u64) -> Option<usize> {
        let first = self.first()?;
        let index = usize::try_from(sequence.checked_sub(first)?).ok()?;
        (index < self.sent.len()).then_some(index)
    }

    pub(super) fn acknowledge(&mut self, index: usize, now: Instant) {
        self.last_activity = now;

        for flight in self.sent.drain(..=index) {
            self.decoded = flight.stamp.sequence;
            self.meter.retire(self.decoded, flight.wire);
            let frame = flight.frame;
            if flight.next < frame.layout.count {
                let unsent = frame.layout.count - flight.next;
                let saved = flight.pacing.spacing * unsent as u32;
                self.due = self.due.checked_sub(saved).unwrap_or(now).max(now);
            }
            if frame.shards.capacity() >= self.spare.capacity() {
                self.spare = frame.shards;
                self.spare.clear();
            }
        }
        if self.sent.is_empty() {
            self.interruption = None;
        }
    }

    pub(super) fn decoding(&mut self, sequence: u64) {
        if self.in_flight(sequence).is_some() {
            self.received = self.received.max(sequence);
            self.last_activity = Instant::now();
        }
    }

    pub(super) fn progress(&mut self, sequence: u64, spacing: Duration) {
        let Some(flight) = self.sent.front_mut() else {
            return;
        };
        if flight.stamp.sequence != sequence {
            return;
        }
        let now = Instant::now();
        self.last_activity = now;
        let Some(due) = flight.slow_down(spacing, &mut self.meter, now) else {
            return;
        };
        self.due = due;
        if self.due + self.meter.rtt / 2 >= flight.frame.timing.expires {
            self.interruption = Some(Interruption::Backlog);
        }
    }

    pub(super) fn repair(
        &mut self,
        sequence: u64,
        indices: &[[u8; 2]],
        peer: &mut Peer,
        odds: f64,
    ) {
        let Some(index) = self.in_flight(sequence) else {
            return;
        };
        self.last_activity = Instant::now();
        let bytes = self.sent[index].repair(peer, indices, odds, &self.meter);
        self.charge(bytes);
    }

    fn charge(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let now = Instant::now();
        let cost = Duration::from_secs_f64(bytes as f64 / self.meter.rate);
        let limit = self.due.max(now + SEND_INTERVAL);
        self.due = (self.due.max(now) + cost).min(limit);
    }
}
