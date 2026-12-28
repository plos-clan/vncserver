use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};

use super::feedback::{Command, Recovery, Report};
use super::meter::{Meter, Transmission};
use super::pacing::{LinkClock, Pacing, Plan, Traffic};
use super::shards::{Frame, Order, Protection, Stamp};
use super::{Packet, Peer};
use crate::encoding::VideoCost;
use crate::server::areas::{Areas, Capture, Impact, Merge, Publication};
use crate::server::delivery::{Budget, Delivery, Flow, INITIAL_SEGMENTS, SEND_INTERVAL};

#[derive(Default)]
struct Loss {
    rate: f64,
    confirmed: Option<Instant>,
}

impl Loss {
    fn observe(&mut self, sample: f64, delivered: bool) {
        if delivered {
            self.rate = self.rate.midpoint(sample);
        }
        self.rate = self.rate.max(sample);
        if delivered && self.rate < 1.0 / 255.0 {
            self.rate = 0.0;
        }
    }

    fn odds(&self) -> f64 {
        self.rate / (1.0 - self.rate).max(0.5)
    }

    fn protection(&self, peer: &Peer, rtt: Duration, now: Instant) -> Option<Protection> {
        let reverse = peer.rx.loss();
        let protect = rtt > SEND_INTERVAL && reverse > 0.0;
        let recent = self.confirmed.is_some_and(|at| now < at + rtt * 2);
        let odds = if protect && !recent && self.rate == 0.0 {
            reverse.min(0.25)
        } else {
            self.odds()
        };
        Protection::new(peer, odds, protect)
    }
}

#[derive(Default, Clone, Copy)]
pub(in crate::server) enum Path {
    #[default]
    Ordered,
    Limited(usize),
    Media(Plan),
}

pub(in crate::server) enum Route {
    Ready(Path),
    Draining(Instant),
}

struct Flight {
    frame: Frame,
    stamp: Stamp,
    pacing: Pacing,
    next: usize,
    wire: Transmission,
    retry: Instant,
}

impl Flight {
    fn retransmit(
        &mut self,
        peer: &mut Peer,
        indices: &[[u8; 2]],
        extra: usize,
        budget: usize,
    ) -> usize {
        let all = indices.is_empty().then_some(0..self.frame.layout.count);
        let holes = indices.iter().map(|&i| usize::from(u16::from_be_bytes(i)));
        let repeated = holes.clone().take(extra);
        let requested = all.into_iter().flatten().chain(holes).chain(repeated);
        let mut bytes = 0;
        for index in requested {
            if bytes + self.frame.layout.wire_size > budget {
                break;
            }
            bytes += self.frame.send(index, self.stamp, peer);
        }
        self.wire.repairs += bytes;
        bytes
    }

    fn transmit(&mut self, now: Instant, peer: &mut Peer) -> Option<Instant> {
        let count = self.frame.layout.count;
        let ready = self.pacing.ready(now, count);
        let end = ready.clamp(self.next, self.next + Pacing::BURST * 4);
        let sources = count - self.frame.layout.parity;
        for index in self.next..end {
            let bytes = self.frame.send(index, self.stamp, peer);
            if bytes == 0 {
                continue;
            }
            if index >= sources {
                self.wire.parity += bytes;
                continue;
            }
            self.wire.record(bytes);
        }
        self.next = end;
        (end < count).then(|| self.pacing.completion(end + 1))
    }
}

pub(in crate::server) struct Media {
    peer: Option<Peer>,
    epoch: u64,
    sequence: u64,
    sent: VecDeque<Flight>,
    meter: Meter,
    loss: Loss,
    last_activity: Instant,
    due: Instant,
    resync: bool,
    spare: BytesMut,
}

impl Default for Media {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            peer: None,
            epoch: 0,
            sequence: 0,
            sent: VecDeque::new(),
            meter: Meter::default(),
            loss: Loss::default(),
            last_activity: now,
            due: now,
            resync: false,
            spare: BytesMut::new(),
        }
    }
}

impl Media {
    pub fn register(&mut self, peer: Peer) {
        self.peer = Some(peer);
        self.last_activity = Instant::now();
    }

    pub fn route(&mut self, delivery: &Delivery, traffic: Traffic) -> Route {
        let Some(peer) = &self.peer else {
            return Route::Ready(Path::Ordered);
        };
        let Some(until) = peer.deadline() else {
            return self.handover(delivery);
        };
        if self.sent.is_empty() && self.prefer_ordered(delivery, peer, traffic) {
            return Route::Ready(Path::Ordered);
        }
        if !delivery.drained() {
            return Route::Draining(until);
        }
        let now = Instant::now();
        let Some(protection) = self.loss.protection(peer, self.meter.rtt, now) else {
            return Route::Ready(Path::Ordered);
        };
        if self.sequence == 0 && self.loss.rate == 0.0 {
            self.meter.seed(delivery.startup_rate().unwrap_or_default());
        }
        let ordered = self.sent.is_empty();
        let plan = self.clock(now).plan(self.due, protection, ordered);
        Route::Ready(Path::Media(plan))
    }

    fn risk(&self, bytes: usize) -> f64 {
        let reverse = self.peer.as_ref().map_or(0.0, |peer| peer.rx.loss());
        let loss = reverse.max(self.loss.rate);
        let packets = bytes.div_ceil(super::MTU).max(INITIAL_SEGMENTS);
        1.0 - (1.0 - loss).powf(packets as f64)
    }

    fn handover(&self, delivery: &Delivery) -> Route {
        let now = Instant::now();
        let timeout = self.deadline();
        if self.sequence == 0 {
            let until = self.last_activity + timeout;
            if now >= until {
                return Route::Ready(Path::Ordered);
            }
            return match delivery.opening_window() {
                Some(window) => Route::Ready(Path::Limited(window)),
                None => Route::Draining(until),
            };
        }
        let risk = self.risk(Meter::INITIAL_WINDOW);
        if risk < 0.5 || delivery.low_delay() {
            return Route::Ready(Path::Ordered);
        }
        let grace = timeout.mul_f64(1.0 + 3.0 * risk);
        let until = self.last_activity + grace;
        if now < until {
            return Route::Draining(until);
        }
        Route::Ready(Path::Limited(Meter::INITIAL_WINDOW))
    }

    fn prefer_ordered(&self, delivery: &Delivery, peer: &Peer, traffic: Traffic) -> bool {
        let (payload, work) = match traffic {
            Traffic::Video(cost) => {
                if delivery.headroom().is_some_and(|room| cost.bytes <= room) {
                    return true;
                }
                (cost.bytes, cost.work)
            }
            Traffic::Interactive => (Meter::INITIAL_WINDOW, Duration::ZERO),
            _ => (self.meter.demand.max(Meter::INITIAL_WINDOW), Duration::ZERO),
        };
        if traffic == Traffic::Repair && !delivery.low_delay() {
            let recent = self
                .loss
                .confirmed
                .is_some_and(|at| at.elapsed() < super::TIMEOUT);
            let measured = self.meter.baseline != Duration::MAX;
            let stable = self.loss.rate == 0.0 && self.meter.rate >= Meter::INITIAL_RATE;
            if recent && measured && stable {
                return false;
            }
        }
        let Some(ordered) = delivery.completion(payload, work) else {
            return false;
        };
        if traffic == Traffic::Interactive && ordered > SEND_INTERVAL {
            return false;
        }
        let risk = self.risk(payload);
        if risk >= 0.5 {
            return false;
        }
        let active = self
            .loss
            .confirmed
            .is_some_and(|at| at.elapsed() < self.deadline());
        if self.meter.baseline == Duration::MAX {
            return !active;
        }
        let now = Instant::now();
        let Some(protection) = self.loss.protection(peer, self.meter.rtt, now) else {
            return true;
        };
        let bulk = traffic != Traffic::Interactive;
        let bytes = protection.layout(payload, bulk).wire_bytes;
        let link = self.clock(now);
        let (pacing, _) = link.transfer(bytes, traffic);
        let queued = self.due.saturating_duration_since(now);
        let media = self.meter.rtt / 2 + pacing + work.max(queued);
        let retry = self.meter.rtt.mul_f64(risk);
        let margin = SEND_INTERVAL / 4;
        if active {
            ordered + retry + margin < media
        } else {
            ordered + retry <= media + margin
        }
    }

    fn clock(&self, captured: Instant) -> LinkClock {
        let window = self.meter.rtt.clamp(SEND_INTERVAL, SEND_INTERVAL * 3);
        let probe = self.meter.baseline.max(SEND_INTERVAL);
        let base = Meter::INITIAL_WINDOW as f64 / probe.as_secs_f64();
        let rate = self.meter.rate;
        let queued = self.meter.rtt.saturating_sub(self.meter.baseline);
        let burst = if captured < self.meter.probe_after || queued > SEND_INTERVAL {
            rate
        } else {
            rate * 1.5
        };
        LinkClock {
            captured,
            rate,
            window,
            burst_rate: burst.max(base),
            recovery: self.deadline(),
            processing: self.meter.processing,
        }
    }

    fn deadline(&self) -> Duration {
        let loss = self.peer.as_ref().map_or(0.0, |peer| peer.rx.loss());
        let rtt = self
            .meter
            .rtt
            .max(self.meter.baseline.min(SEND_INTERVAL * 2));
        let reply = rtt.div_f64((1.0 - loss).max(0.25));
        let timeout = rtt + reply + Duration::from_millis(80);
        timeout.min(Duration::from_millis(480))
    }

    fn retry_index(&self) -> Option<usize> {
        let isolated = self.sent.len() == 1;
        let eligible = |flight: &Flight| {
            let frame = &flight.frame;
            if frame.layout.count != 1 || flight.retry >= frame.timing.expires {
                return false;
            }
            let early = flight.retry < flight.pacing.start + self.meter.rtt;
            let scheduled = frame.layout.needs_repeat(flight.wire.repairs);
            isolated || scheduled || frame.flow == Flow::Feedback && early
        };
        self.sent
            .iter()
            .enumerate()
            .filter(|(_, flight)| eligible(flight))
            .min_by_key(|(_, flight)| flight.retry)
            .map(|(index, _)| index)
    }

    fn path_deadline(&self, flight: &Flight) -> Option<Instant> {
        if flight.next < flight.frame.layout.count {
            return None;
        }
        let sent = flight
            .wire
            .last_source
            .unwrap_or(flight.frame.timing.captured);
        Some(self.last_activity.max(sent) + self.deadline())
    }

    pub fn expiry(&self) -> Option<Instant> {
        let oldest = self.sent.front()?;
        if self.resync {
            return Some(oldest.frame.timing.captured);
        }
        let retry = self.retry_index().map(|index| self.sent[index].retry);
        let validation = self.peer.as_ref().and_then(Peer::deadline);
        let deadlines = [
            Some(oldest.frame.timing.expires),
            self.path_deadline(oldest),
            validation,
            retry,
        ];
        deadlines.into_iter().flatten().min()
    }

    pub fn expire(&mut self, output: &mut BytesMut, limit: usize) -> Option<Areas> {
        let now = Instant::now();
        let oldest = self.sent.front()?;
        let stalled = self.path_deadline(oldest).is_some_and(|until| now >= until);
        let expired = now >= oldest.frame.timing.expires;
        if !self.resync && !stalled && !expired {
            self.retry_single(now);
            return None;
        }
        if stalled && !self.resync {
            self.revalidate(now);
            self.meter.limit(Meter::INITIAL_RATE, now);
        }
        if !self.resync && self.replay(output, limit) {
            self.discard();
            return None;
        }
        self.meter.limit(self.meter.rate * 0.75, now);
        self.discard()
    }

    fn revalidate(&mut self, now: Instant) {
        self.last_activity = now;
        let Some(peer) = &mut self.peer else { return };
        if let Some(route) = &peer.route {
            peer.challenge(route.remote, None);
        }
    }

    fn replay(&self, output: &mut BytesMut, limit: usize) -> bool {
        let first = self.meter.confirmed + 1;
        let Ok(count) = u16::try_from(self.sent.len()) else {
            return false;
        };
        let mut bytes = 19;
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

    fn retry_single(&mut self, now: Instant) {
        let Some(index) = self.retry_index() else {
            return;
        };
        let Some(peer) = &mut self.peer else {
            return;
        };
        let flight = &mut self.sent[index];
        if flight.retry > now {
            return;
        }
        if now + self.meter.rtt / 2 >= flight.frame.timing.expires {
            flight.retry = flight.frame.timing.expires;
            return;
        }
        let bytes = flight.frame.send(0, flight.stamp, peer);
        flight.wire.repairs += bytes;
        let age = now.saturating_duration_since(flight.pacing.start);
        let repeat = flight.frame.layout.needs_repeat(flight.wire.repairs);
        let feedback = flight.frame.flow == Flow::Feedback && self.loss.rate > 0.05;
        let wait = if repeat || feedback {
            age.max(SEND_INTERVAL / 8)
        } else {
            age.max(self.meter.rtt / 2).max(SEND_INTERVAL)
        };
        flight.retry = now + wait;
        self.charge(bytes);
    }

    pub fn discard(&mut self) -> Option<Areas> {
        self.resync = false;
        if self.sent.is_empty() {
            return None;
        }
        let mut lost = Areas::new();
        for flight in self.sent.drain(..) {
            for rect in flight.frame.impact.changed {
                lost.add(rect);
            }
            self.spare = flight.frame.shards;
        }
        self.spare.clear();
        self.due = Instant::now();
        Some(lost)
    }

    pub fn desktop(&mut self) -> Option<Areas> {
        self.epoch += 1;
        self.meter.advance();
        self.discard()
    }

    pub fn enqueue(&mut self, frame: Frame, next: &mut BytesMut) {
        let covered = |old: &Flight| frame.impact.replaces(&old.frame.impact);
        let replace = frame.flow != Flow::Feedback && !self.sent.is_empty();
        if replace && self.sent.iter().all(covered) {
            self.discard();
        }
        *next = std::mem::take(&mut self.spare);

        self.sequence += 1;
        let order = match frame.flow {
            _ if self.sent.is_empty() => Order::Independent,
            Flow::Feedback => self.feedback_order(&frame.impact),
            _ => Order::Sequential,
        };
        let stamp = Stamp {
            epoch: self.epoch,
            sequence: self.sequence,
            order,
        };
        let now = Instant::now();
        let mut flight = self.schedule(frame, stamp, now);
        let completion = flight.pacing.completion(flight.frame.layout.count);
        if completion + self.meter.rtt / 2 >= flight.frame.timing.expires {
            self.resync = true;
        } else if let Some(peer) = &mut self.peer {
            flight.transmit(now, peer);
        }
        self.sent.push_back(flight);
    }

    fn feedback_order(&self, impact: &Impact) -> Order {
        let conflicts = self
            .sent
            .iter()
            .any(|flight| !flight.frame.impact.allows_preview(impact));
        if impact.dependent() || impact.video.is_some() || conflicts {
            Order::Sequential
        } else {
            Order::Feedback
        }
    }

    fn schedule(&mut self, frame: Frame, stamp: Stamp, now: Instant) -> Flight {
        let count = frame.layout.count;
        let priority = count == 1 || frame.flow == Flow::Feedback;
        let start = if priority { now } else { self.due.max(now) };
        let span = frame.timing.span;
        if priority {
            self.charge(count * frame.layout.wire_size);
        } else {
            self.due = start + span;
        }
        let pacing = Pacing {
            start,
            spacing: span / count as u32,
        };
        let retry = match frame.flow {
            _ if count > 1 => pacing.completion(count),
            Flow::Feedback if self.loss.rate > 0.05 => now + SEND_INTERVAL / 8,
            _ if frame.layout.needs_repeat(0) => now + SEND_INTERVAL / 4,
            _ => now + SEND_INTERVAL / 2,
        };
        Flight {
            next: 0,
            wire: Transmission::default(),
            frame,
            stamp,
            pacing,
            retry,
        }
    }

    pub fn responsive(&self) -> bool {
        self.loss.rate == 0.0 && self.due <= Instant::now() && self.meter.responsive()
    }

    pub fn feedback_window(&self) -> usize {
        let busy = self.sent.iter().any(|f| f.frame.flow == Flow::Feedback);
        if busy { 0 } else { super::shards::FRAGMENT }
    }

    pub fn can_pipeline(&self, cost: VideoCost) -> bool {
        if self.resync || self.sent.len() != 1 || self.loss.rate > 0.0 {
            return false;
        }
        let flight = &self.sent[0];
        let frame = &flight.frame;
        if frame.impact.video.is_none() || flight.wire.repairs > 0 {
            return false;
        }
        if flight.next < frame.layout.count || self.meter.confirmed == 0 {
            return false;
        }
        let window = self.meter.rtt + self.meter.processing;
        let queued = self.meter.rtt.saturating_sub(self.meter.baseline);
        let stable = queued < self.meter.rtt / 2 && self.meter.baseline != Duration::MAX;
        let transmission = Duration::from_secs_f64(cost.bytes as f64 / self.meter.rate);
        stable && transmission + cost.work >= window
    }

    pub fn pending(&self) -> bool {
        if self.sent.is_empty() {
            return false;
        }
        let repairing = self.sent.iter().any(|flight| {
            let update = flight.frame.impact.publication;
            match update {
                Publication::Page { scope, .. } => scope.capture == Capture::Repair,
                _ => false,
            }
        });
        let lifetime = if repairing {
            self.meter.rtt + SEND_INTERVAL
        } else {
            self.deadline()
        };
        let mut remaining = Budget::from_rate(self.meter.rate, lifetime).capacity;
        let oldest = self.sent[0].frame.timing.captured;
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

    pub fn transmit(&mut self) -> Option<Instant> {
        let expiry = self.sent.front()?.frame.timing.expires;
        let peer = self.peer.as_mut()?;
        if peer.deadline().is_none() {
            self.resync = true;
            return None;
        }
        let now = Instant::now();
        if self.resync || now >= expiry {
            return None;
        }
        self.sent
            .iter_mut()
            .rev()
            .filter(|f| f.next < f.frame.layout.count)
            .filter_map(|f| f.transmit(now, peer))
            .min()
            .map(|due| due.min(expiry))
    }

    pub fn read<'a>(&mut self, packet: Packet, buf: &'a mut [u8]) -> Option<Command<'a>> {
        let peer = self.peer.as_mut()?;
        let pending = peer.deadline().is_none();
        let (size, newest) = peer.receive(packet, buf)?;
        match buf[0] {
            0 => return Some(Command::Probe { ready: pending }),
            1 => {}
            _ => return None,
        }
        let report = Report::read(&buf[1..size])?;
        let verified = peer.deadline().is_some();
        let blocked = self.pending();
        if verified {
            self.report(&report, newest);
        }
        let wake = self.resync || (blocked && !self.pending());
        Some(Command::Status {
            history: report.history,
            fence: if verified { report.fence } else { 0 },
            wake,
        })
    }

    pub fn confirm(&mut self, edge: u64, motion: u64) {
        if let Some(peer) = self.peer.as_mut().filter(|peer| peer.deadline().is_some()) {
            let mut response = [0; 25];
            let mut buf = &mut response[..];
            buf.put_u8(1);
            buf.put_u64(edge);
            buf.put_u64(motion);
            let waiting = self.sent.back().map_or(0, |flight| flight.stamp.sequence);
            buf.put_u64(waiting);
            peer.send(&response);
        }
    }

    fn in_flight(&self, sequence: u64) -> Option<usize> {
        let first = self.sent.front()?.stamp.sequence;
        let index = usize::try_from(sequence.checked_sub(first)?).ok()?;
        (index < self.sent.len()).then_some(index)
    }

    pub fn receipt(&mut self, sequence: u64, loss: u8) -> bool {
        let Some(index) = self.in_flight(sequence) else {
            return false;
        };
        let blocked = self.pending();
        self.loss.observe(f64::from(loss) / 255.0, true);
        self.acknowledge(index);
        blocked && !self.pending()
    }

    fn report(&mut self, report: &Report<'_>, newest: bool) {
        let delivered = self.in_flight(report.ack);
        if newest {
            self.loss.observe(report.loss, delivered.is_some());
        }
        if let Some(index) = delivered {
            self.acknowledge(index);
        }
        self.meter
            .observe(report, self.sent.is_empty(), self.loss.rate);
        match report.recovery {
            Recovery::Receiving { sequence, spacing } if newest => {
                self.progress(sequence, spacing);
            }
            Recovery::Complete | Recovery::Receiving { .. } => {}
            Recovery::Reset(failed) => {
                let oldest = self.sent.front().map(|flight| flight.stamp.sequence);
                self.resync |= oldest.is_some_and(|id| id <= failed);
            }
            Recovery::Missing { sequence, indices } => self.repair(sequence, indices),
        }
    }

    fn acknowledge(&mut self, index: usize) {
        let now = Instant::now();
        self.last_activity = now;
        self.loss.confirmed = Some(now);
        if let Some(peer) = &mut self.peer
            && let Some(route) = &mut peer.route
            && route.valid_until.is_some_and(|expiry| now < expiry)
        {
            route.valid_until = Some(now + super::TIMEOUT);
        }

        for flight in self.sent.drain(..=index) {
            self.meter.retire(flight.stamp.sequence, flight.wire);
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
            self.resync = false;
        }
    }

    fn progress(&mut self, sequence: u64, spacing: Duration) {
        let Some(flight) = self.sent.front_mut() else {
            return;
        };
        if flight.stamp.sequence != sequence {
            return;
        }
        let now = Instant::now();
        self.last_activity = now;
        let count = flight.frame.layout.count;
        let pacing = &mut flight.pacing;
        if flight.next == count || pacing.spacing * count as u32 <= self.meter.rtt {
            return;
        }
        let interval = spacing.min(SEND_INTERVAL);
        if interval <= pacing.spacing + pacing.spacing / 4 {
            return;
        }
        let bytes = flight.frame.layout.wire_size as f64;
        self.meter.limit(bytes / interval.as_secs_f64(), now);
        let sent = flight.next.saturating_sub(Pacing::BURST);
        pacing.start = now - interval * sent as u32;
        pacing.spacing = interval;
        self.due = pacing.completion(count);
        flight.retry = self.due;
        self.resync |= self.due + self.meter.rtt / 2 >= flight.frame.timing.expires;
    }

    fn repair(&mut self, sequence: u64, indices: &[[u8; 2]]) {
        let Some(index) = self.in_flight(sequence) else {
            return;
        };
        let Some(peer) = &mut self.peer else {
            return;
        };
        let flight = &mut self.sent[index];
        let now = Instant::now();
        self.last_activity = now;
        if now < flight.retry || flight.next < flight.frame.layout.count {
            return;
        }
        let arrival = now + self.meter.rtt / 2;
        let remaining = flight
            .frame
            .timing
            .expires
            .saturating_duration_since(arrival);
        let available = remaining.min(SEND_INTERVAL);
        let budget = (self.meter.rate * available.as_secs_f64()) as usize;
        if budget < flight.frame.layout.wire_size {
            return;
        }
        let extra = (self.loss.odds() * indices.len() as f64).ceil() as usize;
        let bytes = flight.retransmit(peer, indices, extra, budget);
        flight.retry = Instant::now() + self.meter.rtt / 2;
        self.charge(bytes);
    }

    fn charge(&mut self, bytes: usize) {
        let now = Instant::now();
        let cost = Duration::from_secs_f64(bytes as f64 / self.meter.rate);
        let limit = self.due.max(now + SEND_INTERVAL);
        self.due = (self.due.max(now) + cost).min(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::delivery::Transport;

    #[test]
    fn unverified_media_never_caps_the_established_tcp_path() {
        let mut media = Media::default();
        let mut delivery = Delivery::new(1400);
        let route = media.handover(&delivery);
        assert!(matches!(route, Route::Draining(_)));
        let end = delivery.checkpoint(Flow::Direct, 0, Instant::now());
        delivery.acknowledge(end, Transport::default);
        media.last_activity = Instant::now() - media.deadline();
        let route = media.handover(&delivery);
        assert!(matches!(route, Route::Ready(Path::Ordered)));
    }
}
