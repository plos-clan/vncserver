use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};

use super::feedback::{Command, Recovery, Report};
use super::shards::{Frame, Order, Protection, Stamp};
use super::{MTU, Packet, Peer};
use crate::server::areas::{Areas, Content, Impact, Merge};
use crate::server::delivery::{Budget, FRAME_BUDGET, Flow, INITIAL_SEGMENTS};
use crate::server::motion::CONTINUITY;

#[derive(Default)]
struct Loss(f64);

impl Loss {
    fn observe(&mut self, sample: f64, delivered: bool) {
        if delivered {
            self.0 = self.0.midpoint(sample);
        }
        self.0 = self.0.max(sample);
    }

    fn odds(&self) -> f64 {
        self.0 / (1.0 - self.0).max(0.5)
    }

    fn repeats(&mut self, frame: &Frame, holes: usize) -> usize {
        let count = frame.count();
        if holes != 0 {
            let missing = (holes + frame.parity).min(count);
            self.0 = self.0.max(missing as f64 / count as f64);
        }
        (self.odds() * holes as f64).ceil() as usize
    }
}

pub(in crate::server) enum Route {
    Ordered,
    Draining(Instant),
    Media,
}

#[derive(Clone, Copy)]
pub(in crate::server) struct Plan {
    pub budget: Budget,
    pub key_bytes: usize,
    pub page_bytes: usize,
    clock: LinkClock,
    pub(super) protection: Protection,
}

#[derive(Clone, Copy)]
struct LinkClock {
    captured: Instant,
    rate: f64,
    window: Duration,
    burst_rate: f64,
    recovery: Duration,
}

pub(super) struct Timing {
    pub captured: Instant,
    pub span: Duration,
    pub expires: Instant,
}

impl LinkClock {
    fn burst_window(self) -> Duration {
        CONTINUITY + self.window * 2
    }

    fn plan(self, due: Instant, protection: Protection) -> Plan {
        let queued = due.saturating_duration_since(self.captured);
        let horizon = self.window.saturating_sub(queued).max(FRAME_BUDGET);
        let burst = self.burst_window().saturating_sub(queued);
        let available = self.burst_rate * burst.as_secs_f64();
        let key_bytes = protection.payload(available as usize, true);
        let wire = Budget::from_rate(self.rate, horizon);
        let page_bytes = protection.payload(wire.burst(), true).min(key_bytes);
        let budget = Budget {
            bytes: protection.payload(wire.bytes, false).max(1),
            capacity: protection.payload(wire.capacity, false).max(1),
        };
        Plan {
            budget,
            key_bytes,
            page_bytes,
            clock: self,
            protection,
        }
    }
}

impl Plan {
    pub fn expired(self) -> bool {
        let elapsed = self.clock.captured.elapsed();
        elapsed >= self.clock.window + self.clock.recovery
    }

    pub(super) fn timing(self, wire: usize, impact: &Impact) -> Timing {
        let clock = self.clock;
        let bulk = matches!(impact.content, Content::Page { .. } | Content::Video { .. });
        let key = matches!(impact.content, Content::Video { key: true });
        let large = wire as f64 > clock.rate * clock.window.as_secs_f64();
        let (rate, allowance) = if key || bulk && large {
            (clock.burst_rate, clock.burst_window())
        } else {
            (clock.rate, clock.window)
        };
        let span = Duration::from_secs_f64(wire as f64 / rate);
        let mut recovery = clock.recovery;
        if impact.dependent() {
            recovery += clock.window;
        }
        if impact.content == Content::Copy && span < clock.window {
            recovery += clock.recovery.saturating_sub(span);
        }
        let captured = clock.captured;
        let expires = captured + allowance + recovery;
        Timing {
            captured,
            span,
            expires,
        }
    }
}

#[derive(Clone, Copy)]
struct Pacing {
    start: Instant,
    spacing: Duration,
}

impl Pacing {
    const BURST: usize = 2;

    fn completion(self, count: usize) -> Instant {
        let intervals = count.saturating_sub(Self::BURST);
        self.start + self.spacing * intervals as u32
    }

    fn ready(self, now: Instant, count: usize) -> usize {
        if now < self.start {
            return 0;
        }
        let elapsed = (now - self.start).as_nanos();
        let intervals = elapsed / self.spacing.as_nanos().max(1);
        (intervals as usize + Self::BURST).min(count)
    }
}

#[derive(Default)]
struct Transmission {
    first: Option<Instant>,
    last_source: Option<Instant>,
    source: usize,
    parity: usize,
    repairs: usize,
}

impl Transmission {
    fn sample(&self, now: Instant, delay: Duration) -> Option<Sample> {
        if self.repairs != 0 {
            return None;
        }
        let sent = self.last_source?;
        let elapsed = now.checked_duration_since(sent)?.checked_sub(delay)?;
        let span = (sent - self.first?).max(FRAME_BUDGET);
        Some(Sample {
            sent,
            elapsed,
            rate: self.source as f64 / span.as_secs_f64(),
        })
    }
}

struct Sample {
    sent: Instant,
    elapsed: Duration,
    rate: f64,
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
    fn start(&mut self, now: Instant, peer: &mut Peer, loss: f64) -> usize {
        self.transmit(now, peer);
        if self.frame.count() != 1 || loss <= 0.05 {
            return 0;
        }
        let copies = 1 + usize::from(loss * loss > 0.025);
        let bytes = (0..copies)
            .map(|_| self.frame.send(0, self.stamp, peer))
            .sum();
        self.wire.repairs += bytes;
        bytes
    }

    fn retransmit(
        &mut self,
        peer: &mut Peer,
        indices: &[[u8; 2]],
        extra: usize,
        budget: usize,
    ) -> usize {
        let all = indices.is_empty().then_some(0..self.frame.count());
        let holes = indices.iter().map(|&i| usize::from(u16::from_be_bytes(i)));
        let repeated = holes.clone().take(extra);
        let requested = all.into_iter().flatten().chain(holes).chain(repeated);
        let mut bytes = 0;
        for index in requested {
            if bytes + self.frame.wire_size > budget {
                break;
            }
            bytes += self.frame.send(index, self.stamp, peer);
        }
        self.wire.repairs += bytes;
        bytes
    }

    fn transmit(&mut self, now: Instant, peer: &mut Peer) -> Option<Instant> {
        let count = self.frame.count();
        let ready = self.pacing.ready(now, count);
        let end = ready.clamp(self.next, self.next + Pacing::BURST * 4);
        let sources = count - self.frame.parity;
        for index in self.next..end {
            let bytes = self.frame.send(index, self.stamp, peer);
            if bytes == 0 {
                continue;
            }
            if index >= sources {
                self.wire.parity += bytes;
                continue;
            }
            let sent = Instant::now();
            self.wire.first.get_or_insert(sent);
            self.wire.last_source = Some(sent);
            self.wire.source += bytes;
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
    rtt: Duration,
    baseline: Duration,
    loss: Loss,
    rate: f64,
    adjusted: Instant,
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
            rtt: FRAME_BUDGET,
            baseline: Duration::MAX,
            loss: Loss::default(),
            rate: 0.0,
            adjusted: now,
            last_activity: now,
            due: now,
            resync: false,
            spare: BytesMut::new(),
        }
    }
}

impl Media {
    const INITIAL_WINDOW: usize = INITIAL_SEGMENTS * MTU;

    pub fn register(&mut self, peer: Peer) {
        self.peer = Some(peer);
        self.last_activity = Instant::now();
    }

    pub fn route(&self, independent: bool, drained: bool) -> Route {
        let Some(peer) = self.peer.as_ref().filter(|_| independent) else {
            return Route::Ordered;
        };
        match peer.deadline() {
            Some(_) if drained => return Route::Media,
            Some(until) => return Route::Draining(until),
            None => {}
        }
        let validated = peer.route.as_ref().and_then(|r| r.valid_until);
        let probing = self.sequence == 0 && validated.is_none();
        let until = self.last_activity + self.deadline();
        if probing && Instant::now() < until {
            Route::Draining(until)
        } else {
            Route::Ordered
        }
    }

    pub fn plan(&mut self, bytes: usize) -> Option<Plan> {
        let peer = self.peer.as_ref()?;
        if self.rate == 0.0 {
            let initial = bytes.clamp(Self::INITIAL_WINDOW, Self::INITIAL_WINDOW * 2);
            self.rate = initial as f64 / FRAME_BUDGET.as_secs_f64();
        }
        let protect = self.rtt > FRAME_BUDGET && peer.rx.loss() > 0.0;
        let protection = Protection::new(peer, self.loss.odds(), protect)?;
        let window = self.rtt.clamp(FRAME_BUDGET, FRAME_BUDGET * 3);
        let probe = self.baseline.max(FRAME_BUDGET);
        let base = Self::INITIAL_WINDOW as f64 / probe.as_secs_f64();
        let clock = LinkClock {
            captured: Instant::now(),
            rate: self.rate,
            window,
            burst_rate: (self.rate * 1.5).max(base),
            recovery: self.deadline(),
        };
        Some(clock.plan(self.due, protection))
    }

    fn minimum_rate() -> f64 {
        MTU as f64 / FRAME_BUDGET.as_secs_f64()
    }

    fn deadline(&self) -> Duration {
        let loss = self.peer.as_ref().map_or(0.0, |peer| peer.rx.loss());
        let rtt = self.rtt.max(self.baseline.min(FRAME_BUDGET * 2));
        let reply = rtt.div_f64((1.0 - loss).max(0.25));
        let timeout = rtt + reply + FRAME_BUDGET * 2;
        timeout.min(FRAME_BUDGET * 12)
    }

    fn retry_index(&self) -> Option<usize> {
        let isolated = self.sent.len() == 1;
        let eligible = |flight: &Flight| {
            let frame = &flight.frame;
            if frame.count() != 1 || flight.retry >= frame.timing.expires {
                return false;
            }
            let early = flight.retry < flight.pacing.start + self.rtt;
            isolated || frame.flow == Flow::Feedback && early
        };
        self.sent
            .iter()
            .enumerate()
            .filter(|(_, flight)| eligible(flight))
            .min_by_key(|(_, flight)| flight.retry)
            .map(|(index, _)| index)
    }

    fn path_deadline(&self, flight: &Flight) -> Option<Instant> {
        if flight.next < flight.frame.count() {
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

    pub fn expire(&mut self) -> Option<Areas> {
        let now = Instant::now();
        let oldest = self.sent.front()?;
        let stalled = self.path_deadline(oldest).is_some_and(|until| now >= until);
        if stalled && !self.resync {
            let grace = now + self.deadline();
            let peer = self.peer.as_mut()?;
            let route = peer.route.as_ref()?;
            let until = route.valid_until.map(|expiry| expiry.min(grace));
            peer.challenge(route.remote, until);
            self.last_activity = now;
        }
        if !self.resync && now < oldest.frame.timing.expires {
            self.retry_single(now);
            return None;
        }
        self.rate = (self.rate * 0.75).max(Self::minimum_rate());
        self.adjusted = now;
        self.discard()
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
        if now + self.rtt / 2 >= flight.frame.timing.expires {
            flight.retry = flight.frame.timing.expires;
            return;
        }
        let age = now.saturating_duration_since(flight.pacing.start);
        let wait = if flight.frame.flow == Flow::Feedback && self.loss.0 > 0.05 {
            age.max(FRAME_BUDGET / 8)
        } else {
            age.max(self.rtt / 2).max(FRAME_BUDGET)
        };
        flight.retry = now + wait;
        let bytes = flight.frame.send(0, flight.stamp, peer);
        flight.wire.repairs += bytes;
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
        self.discard()
    }

    pub fn enqueue(&mut self, frame: Frame, next: &mut BytesMut) {
        let covered = |old: &Flight| frame.impact.replaces(&old.frame.impact);
        if !self.sent.is_empty() && self.sent.iter().all(covered) {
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
        let completion = flight.pacing.completion(flight.frame.count());
        if completion + self.rtt / 2 >= flight.frame.timing.expires {
            self.resync = true;
        } else if let Some(peer) = &mut self.peer {
            let loss = match flight.frame.flow {
                Flow::Feedback => self.loss.0.max(peer.rx.loss()),
                _ => self.loss.0,
            };
            let repeated = flight.start(now, peer, loss);
            if repeated > 0 {
                self.charge(repeated);
            }
        }
        self.sent.push_back(flight);
    }

    fn feedback_order(&self, impact: &Impact) -> Order {
        let conflicts = self.sent.iter().any(|flight| {
            let prior = &flight.frame.impact;
            !matches!(prior.content, Content::Video { .. })
                || prior.changed.overlaps(&impact.changed)
        });
        if impact.content != Content::Still || conflicts {
            Order::Sequential
        } else {
            Order::Feedback
        }
    }

    fn schedule(&mut self, frame: Frame, stamp: Stamp, now: Instant) -> Flight {
        let count = frame.count();
        let bytes = count * frame.wire_size;
        let priority = count == 1 || frame.flow == Flow::Feedback;
        let start = if priority { now } else { self.due.max(now) };
        let span = frame.timing.span;
        if priority {
            self.charge(bytes);
        } else {
            self.due = start + span;
        }
        let pacing = Pacing {
            start,
            spacing: span / count as u32,
        };
        let retry = match frame.flow {
            _ if count > 1 => pacing.completion(count),
            Flow::Feedback if self.loss.0 > 0.05 => now + FRAME_BUDGET / 8,
            _ => now + FRAME_BUDGET / 2,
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

    pub fn pending(&self) -> bool {
        if self.sent.is_empty() {
            return false;
        }
        let lifetime = self.deadline();
        let mut remaining = Budget::from_rate(self.rate, lifetime).capacity;
        let oldest = self.sent[0].frame.timing.captured;
        let mut depth = Duration::ZERO;
        for flight in &self.sent {
            if flight.next < flight.frame.count() {
                return true;
            }
            let wire = &flight.wire;
            let sent = wire.source + wire.parity + wire.repairs;
            if sent >= remaining {
                return true;
            }
            remaining -= sent;
            if flight.frame.impact.content == Content::Copy {
                depth += FRAME_BUDGET;
            }
        }
        depth > lifetime && oldest.elapsed() > self.rtt + FRAME_BUDGET
    }

    pub fn transmit(&mut self) -> Option<Instant> {
        let expiry = self.expiry()?;
        let peer = self.peer.as_mut()?;
        if peer.deadline().is_none() {
            self.resync = true;
            return None;
        }
        let now = Instant::now();
        if now >= expiry {
            return None;
        }
        self.sent
            .iter_mut()
            .rev()
            .filter(|f| f.next < f.frame.count())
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
        self.acknowledge(index, None);
        blocked && !self.pending()
    }

    fn report(&mut self, report: &Report<'_>, newest: bool) {
        let delivered = self.in_flight(report.ack);
        if newest {
            self.loss.observe(report.loss, delivered.is_some());
        }
        if let Some(index) = delivered {
            let timing = (index == 0 && newest).then_some(report.delay);
            self.acknowledge(index, timing);
        }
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

    fn acknowledge(&mut self, index: usize, delay: Option<Duration>) {
        let now = Instant::now();
        self.last_activity = now;
        if let Some(peer) = &mut self.peer
            && let Some(route) = &mut peer.route
            && route.valid_until.is_some_and(|expiry| now < expiry)
        {
            route.valid_until = Some(now + super::TIMEOUT);
        }
        let sample = delay.and_then(|wait| self.sent[index].wire.sample(now, wait));
        for flight in self.sent.drain(..=index) {
            let frame = flight.frame;
            if flight.next < frame.count() {
                let saved = flight.pacing.spacing * (frame.count() - flight.next) as u32;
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
        if let Some(sample) = sample {
            self.measure(sample);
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
        let count = flight.frame.count();
        let pacing = &mut flight.pacing;
        if flight.next == count || pacing.spacing * count as u32 <= self.rtt {
            return;
        }
        let bytes = flight.frame.wire_size as f64;
        let interval = spacing.min(FRAME_BUDGET).max(pacing.spacing);
        let sample = bytes / interval.as_secs_f64().max(f64::EPSILON);
        self.rate = self.rate.min(sample).max(Self::minimum_rate());
        if interval <= pacing.spacing + pacing.spacing / 4 {
            return;
        }
        self.adjusted = now;
        let sent = flight.next.saturating_sub(Pacing::BURST);
        pacing.start = now - interval * sent as u32;
        pacing.spacing = interval;
        self.due = pacing.completion(count);
        flight.retry = self.due;
        self.resync |= self.due + self.rtt / 2 >= flight.frame.timing.expires;
    }

    fn measure(&mut self, timing: Sample) {
        let Sample {
            sent,
            elapsed,
            rate,
        } = timing;
        let sample = elapsed.clamp(Duration::from_millis(1), FRAME_BUDGET * 6);
        let loaded = rate > self.rate / 2.0;
        let idle = self.sent.is_empty() && !loaded;
        if idle && sample.saturating_sub(self.baseline) > FRAME_BUDGET {
            self.baseline = sample;
            self.rtt = sample;
            return;
        }
        self.baseline = Budget::baseline(self.baseline, sample);
        let queued = self.rtt.saturating_sub(self.baseline);
        let clear = sample <= self.baseline + FRAME_BUDGET;
        let rising = sample > self.rtt + FRAME_BUDGET / 4;
        self.rtt = (self.rtt * 7 + sample) / 8;
        if sent < self.adjusted || !loaded {
            return;
        }
        if queued > FRAME_BUDGET && rising {
            self.rate = (self.rate * 0.85).max(Self::minimum_rate());
        } else if clear {
            let headroom = 1.0 - queued.div_duration_f64(FRAME_BUDGET);
            self.rate += headroom.max(0.0) * MTU as f64 / sample.as_secs_f64();
        } else {
            return;
        }
        self.adjusted = Instant::now();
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
        if now < flight.retry || flight.next < flight.frame.count() {
            return;
        }
        let arrival = now + self.rtt / 2;
        let remaining = flight
            .frame
            .timing
            .expires
            .saturating_duration_since(arrival);
        let available = remaining.min(FRAME_BUDGET);
        let budget = (self.rate * available.as_secs_f64()) as usize;
        if budget < flight.frame.wire_size {
            return;
        }
        let extra = self.loss.repeats(&flight.frame, indices.len());
        let bytes = flight.retransmit(peer, indices, extra, budget);
        flight.retry = Instant::now() + self.rtt / 2;
        self.charge(bytes);
    }

    fn charge(&mut self, bytes: usize) {
        let now = Instant::now();
        let cost = Duration::from_secs_f64(bytes as f64 / self.rate);
        let limit = self.due.max(now + FRAME_BUDGET);
        self.due = (self.due.max(now) + cost).min(limit);
    }
}
