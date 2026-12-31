use bytes::{BufMut, BytesMut};
use std::time::{Duration, Instant};

use super::feedback::{Command, Recovery, Report};
use super::meter::Meter;
use super::pacing::{Alternative, Link, Plan, Traffic};
use super::queue::{Interruption, Queue};
use super::shards::Protection;
use super::{Frame, Packet, Peer, Stamp};
use crate::encoding::VideoCost;
use crate::frame::Areas;
use crate::server::delivery::{Delivery, Estimate, INITIAL_SEGMENTS, SEND_INTERVAL};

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

pub(in crate::server) enum Route {
    Ordered(Option<usize>),
    Media(Plan),
    Draining(Instant),
}

pub(in crate::server) struct RecoveryPlan {
    pub(in crate::server) reason: Interruption,
    pub(in crate::server) sequence: u64,
    pub(in crate::server) lost: Option<Areas>,
}

#[derive(Default)]
pub(in crate::server) struct Media {
    peer: Option<Peer>,
    loss: Loss,
    pub(in crate::server) queue: Queue,
}

impl Media {
    pub(in crate::server) fn register(&mut self, peer: Peer) {
        self.peer = Some(peer);
        self.queue.last_activity = Instant::now();
    }

    pub(in crate::server) fn route(&mut self, tcp: &Delivery, traffic: Traffic) -> Route {
        let Some(peer) = &self.peer else {
            return Route::Ordered(None);
        };
        let Some(until) = peer.deadline() else {
            return self.handover(tcp);
        };
        let cold = self.queue.meter.probe_after.is_none() && self.loss.rate == 0.0;
        let seed = cold.then(|| tcp.startup_rate().unwrap_or_default());
        if let Some(rate) = seed
            && self.queue.sequence == 0
        {
            self.queue.meter.seed(rate, tcp.base_rtt);
        }
        let Some(link) = self.link(peer) else {
            return Route::Ordered(None);
        };
        let pending = self.queue.outstanding();
        let mut startup = None;
        if pending.is_none() {
            let estimate = tcp.estimate();
            if self.select_ordered(tcp, traffic, estimate.as_ref(), &link) {
                return Route::Ordered(None);
            }
            if let (Some(rate), Some(mut cost)) = (seed, estimate)
                && peer.rx.loss() == 0.0
            {
                cost.rate = cost.rate.max(rate);
                startup = Some(cost);
            }
        }
        if !tcp.drained() {
            return Route::Draining(until);
        }
        let ordered = pending.is_none().then(|| Alternative {
            limit: tcp.increment_limit(),
            startup,
        });
        Route::Media(link.plan(ordered, pending.unwrap_or_default()))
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
        if self.queue.sequence == 0 {
            let until = self.queue.last_activity + timeout;
            if now >= until {
                return Route::Ordered(None);
            }
            return match delivery.opening_window() {
                Some(window) => Route::Ordered(Some(window)),
                None => Route::Draining(until),
            };
        }
        let risk = self.risk(Meter::INITIAL_WINDOW);
        if risk < 0.5 || delivery.low_delay() {
            return Route::Ordered(None);
        }
        let grace = timeout.mul_f64(1.0 + 3.0 * risk);
        let until = self.queue.last_activity + grace;
        if now < until {
            return Route::Draining(until);
        }
        Route::Ordered(Some(Meter::INITIAL_WINDOW))
    }

    fn select_ordered(
        &self,
        delivery: &Delivery,
        traffic: Traffic,
        estimate: Option<&Estimate>,
        link: &Link,
    ) -> bool {
        let meter = &self.queue.meter;
        let spare = delivery.headroom();
        let local = delivery.low_delay();
        if local && spare.is_some() {
            return true;
        }
        if traffic == Traffic::Repair && !local {
            let recent = self
                .loss
                .confirmed
                .is_some_and(|at| at.elapsed() < super::TIMEOUT);
            let measured = meter.baseline != Duration::MAX;
            let stable = self.loss.rate == 0.0 && meter.rate >= Meter::INITIAL_RATE;
            if recent && measured && stable {
                return false;
            }
        }
        use Traffic::*;
        let (kind, payload, work) = match traffic {
            Video(cost) if spare.is_some_and(|room| cost.bytes <= room) => {
                return true;
            }
            Video(cost) => (Video(cost.kind), cost.bytes, cost.work),
            Interactive => (Interactive, Meter::INITIAL_WINDOW, Duration::ZERO),
            Repair | Bulk => {
                let bytes = meter.demand.max(Meter::INITIAL_WINDOW);
                (Bulk, bytes, Duration::ZERO)
            }
        };
        let Some(estimate) = estimate else {
            return false;
        };
        let ordered = estimate.completion(payload, work);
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
            .is_some_and(|at| link.captured < at + link.recovery);
        if meter.baseline == Duration::MAX {
            return !active;
        }
        let media = link.eta(kind, payload, work);
        let retry = link.rtt.mul_f64(risk);
        let margin = SEND_INTERVAL / 4;
        if active {
            ordered + retry + margin < media
        } else {
            ordered + retry <= media + margin
        }
    }

    fn link(&self, peer: &Peer) -> Option<Link> {
        let meter = &self.queue.meter;
        let captured = Instant::now();
        let protection = self.loss.protection(peer, meter.rtt, captured)?;
        let probe = meter.baseline.max(SEND_INTERVAL);
        let base = Meter::INITIAL_WINDOW as f64 / probe.as_secs_f64();
        let rate = meter.rate;
        let queued = meter.rtt.saturating_sub(meter.baseline);
        let held = meter.probe_after.is_some_and(|until| captured < until);
        let burst = if held || queued > SEND_INTERVAL {
            rate
        } else if meter.baseline == Duration::MAX {
            rate * 1.5
        } else {
            rate * 1.25
        };
        Some(Link {
            captured,
            protection,
            queued: self.queue.due.saturating_duration_since(captured),
            rate,
            rtt: meter.rtt,
            burst_rate: burst.max(base),
            recovery: self.deadline(),
            processing: meter.processing,
        })
    }

    fn deadline(&self) -> Duration {
        let loss = self.peer.as_ref().map_or(0.0, |peer| peer.rx.loss());
        let meter = &self.queue.meter;
        let rtt = meter.rtt.max(meter.baseline.min(SEND_INTERVAL * 2));
        let reply = rtt.div_f64((1.0 - loss).max(0.25));
        let timeout = rtt + reply + Duration::from_millis(80);
        timeout.min(Duration::from_millis(480))
    }

    pub(in crate::server) fn expiry(&self) -> Option<Instant> {
        let timeout = self.queue.timeout(self.deadline())?.0;
        let retry = self.queue.next_retry().map(|(at, _)| at);
        let validation = self.peer.as_ref().and_then(Peer::deadline);
        Some(
            retry
                .into_iter()
                .chain(validation)
                .fold(timeout, Instant::min),
        )
    }

    pub(in crate::server) fn expire(
        &mut self,
        output: &mut BytesMut,
        credit: impl FnOnce() -> Option<usize>,
    ) -> Option<RecoveryPlan> {
        let now = Instant::now();
        let (until, reason) = self.queue.timeout(self.deadline())?;
        if now < until {
            if let Some(peer) = &mut self.peer {
                self.queue.retry_single(peer, now, self.loss.rate);
            }
            return None;
        }
        let sequence = self.queue.first()?;
        use Interruption::*;
        if reason == Stalled {
            self.revalidate(now);
        }
        let replay = match reason {
            Stalled | Expired | PathLost => {
                credit().is_some_and(|room| self.queue.replay(output, room))
            }
            _ => false,
        };
        if reason == Expired && !replay && self.loss.rate > 0.0 {
            self.queue.meter.limit(self.queue.meter.rate * 0.75, now);
        }
        let lost = if replay {
            self.queue.clear();
            None
        } else {
            self.queue.discard()
        };
        Some(RecoveryPlan {
            reason,
            sequence,
            lost,
        })
    }

    fn revalidate(&mut self, now: Instant) {
        self.queue.last_activity = now;
        let Some(peer) = &mut self.peer else { return };
        if let Some(route) = &peer.route {
            peer.challenge(route.remote, None);
        }
    }

    pub(in crate::server) fn responsive(&self) -> bool {
        let idle = self.loss.rate == 0.0 && self.queue.due <= Instant::now();
        idle && self.queue.meter.responsive()
    }

    pub(in crate::server) fn blocked(&self, video: Option<VideoCost>) -> bool {
        if self.loss.rate == 0.0
            && let Some(cost) = video
            && self.queue.can_pipeline(cost)
        {
            return false;
        }
        self.queue.pending(self.deadline())
    }

    pub(in crate::server) fn enqueue(
        &mut self,
        frame: Frame,
        reusable: &mut BytesMut,
    ) -> (Stamp, Duration) {
        let now = Instant::now();
        let transit = self.queue.meter.rtt / 2;
        let flight = self.queue.schedule(frame, reusable, now, self.loss.rate);
        let stamp = flight.stamp;
        let completion = flight.pacing.completion(flight.frame.layout.count);
        if completion + transit >= flight.frame.timing.expires {
            self.queue.interruption = Some(Interruption::Backlog);
        } else if let Some(peer) = &mut self.peer {
            flight.transmit(now, peer);
        }
        (stamp, completion.saturating_duration_since(now))
    }

    pub(in crate::server) fn transmit(&mut self) -> Option<Instant> {
        let peer = self.peer.as_mut()?;
        if self.queue.interruption.is_some() || self.queue.first().is_none() {
            return None;
        }
        if peer.deadline().is_none() {
            self.queue.interruption = Some(Interruption::PathLost);
            return None;
        }
        self.queue.transmit(peer)
    }

    pub(in crate::server) fn read<'a>(
        &mut self,
        packet: Packet,
        buf: &'a mut [u8],
    ) -> Option<Command<'a>> {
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
        let blocked = self.blocked(None);
        if verified {
            self.report(&report, newest);
        }
        let wake = self.queue.interruption.is_some() || (blocked && !self.blocked(None));
        Some(Command::Status {
            history: report.history,
            fence: if verified { report.fence } else { 0 },
            wake,
        })
    }

    pub(in crate::server) fn confirm(&mut self, edge: u64, motion: u64) {
        if let Some(peer) = self.peer.as_mut().filter(|peer| peer.deadline().is_some()) {
            let mut response = [0; 25];
            let mut buf = &mut response[..];
            buf.put_u8(1);
            buf.put_u64(edge);
            buf.put_u64(motion);
            let waiting = self.queue.waiting();
            buf.put_u64(waiting);
            peer.send(&response);
        }
    }

    pub(in crate::server) fn receipt(&mut self, sequence: u64, loss: u8) -> bool {
        let Some(index) = self.queue.in_flight(sequence) else {
            return false;
        };
        let blocked = self.blocked(None);
        self.loss.observe(f64::from(loss) / 255.0, true);
        self.acknowledge(index);
        blocked && !self.blocked(None)
    }

    fn report(&mut self, report: &Report<'_>, newest: bool) {
        let delivered = self.queue.in_flight(report.ack);
        if newest {
            self.loss.observe(report.loss, delivered.is_some());
        }
        if let Some(index) = delivered {
            self.acknowledge(index);
        }
        if report.ack == self.queue.decoded {
            self.queue
                .meter
                .observe(report, self.queue.first().is_none(), self.loss.rate);
        }
        match report.recovery {
            Recovery::Receiving { sequence, spacing } if newest => {
                self.queue.progress(sequence, spacing);
            }
            Recovery::Decoding(sequence) if newest => self.queue.decoding(sequence),
            Recovery::Reset(failed) if self.queue.in_flight(failed).is_some() => {
                self.queue.interruption = Some(Interruption::ReceiverReset);
            }
            Recovery::Missing { sequence, indices } => {
                if let Some(peer) = &mut self.peer {
                    self.queue.repair(sequence, indices, peer, self.loss.odds());
                }
            }
            _ => {}
        }
    }

    fn acknowledge(&mut self, index: usize) {
        let now = Instant::now();
        self.loss.confirmed = Some(now);
        if let Some(peer) = &mut self.peer
            && let Some(route) = &mut peer.route
            && route.valid_until.is_some_and(|expiry| now < expiry)
        {
            route.valid_until = Some(now + super::TIMEOUT);
        }

        self.queue.acknowledge(index, now);
    }
}
