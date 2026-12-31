use std::time::{Duration, Instant};

use super::Peer;
use super::meter::{Meter, Transmission};
use super::pacing::Pacing;
use super::shards::{Frame, Stamp};
use crate::server::delivery::SEND_INTERVAL;
use crate::server::update::Publication::Feedback;

pub(super) struct Flight {
    pub(super) frame: Frame,
    pub(super) stamp: Stamp,
    pub(super) next: usize,
    pub(super) wire: Transmission,
    pub(super) pacing: Pacing,
    retry: Instant,
}

impl Flight {
    pub(super) fn new(frame: Frame, stamp: Stamp, start: Instant, loss: f64) -> Self {
        let count = frame.layout.count;
        let pacing = Pacing {
            start,
            spacing: frame.timing.span / count as u32,
        };
        let retry = match frame.impact.publication {
            _ if count > 1 => pacing.completion(count),
            Feedback(_) if loss > 0.05 => start + SEND_INTERVAL / 8,
            _ if frame.layout.needs_repeat(0) => start + SEND_INTERVAL / 4,
            _ => start + SEND_INTERVAL / 2,
        };
        Self {
            next: 0,
            wire: Transmission::default(),
            frame,
            stamp,
            pacing,
            retry,
        }
    }

    pub(super) fn transmit(&mut self, now: Instant, peer: &mut Peer) -> Option<Instant> {
        let count = self.frame.layout.count;
        let expires = self.frame.timing.expires;
        if self.next == count || now >= expires {
            return None;
        }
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
        (end < count).then(|| self.pacing.completion(end + 1).min(expires))
    }

    pub(super) fn retry_at(&self, isolated: bool, rtt: Duration) -> Option<Instant> {
        let frame = &self.frame;
        if frame.layout.count != 1 || self.retry >= frame.timing.expires {
            return None;
        }
        let early = self.retry < self.pacing.start + rtt;
        let scheduled = frame.layout.needs_repeat(self.wire.repairs);
        let priority = early && matches!(frame.impact.publication, Feedback(_));
        (isolated || scheduled || priority).then_some(self.retry)
    }

    pub(super) fn repeat(&mut self, peer: &mut Peer, rtt: Duration, loss: f64) -> usize {
        let now = Instant::now();
        if now + rtt / 2 >= self.frame.timing.expires {
            self.retry = self.frame.timing.expires;
            return 0;
        }
        let bytes = self.frame.send(0, self.stamp, peer);
        self.wire.repairs += bytes;
        let age = now.saturating_duration_since(self.pacing.start);
        let repeat = self.frame.layout.needs_repeat(self.wire.repairs);
        let urgent = matches!(self.frame.impact.publication, Feedback(_));
        let wait = if repeat || urgent && loss > 0.05 {
            age.max(SEND_INTERVAL / 8)
        } else {
            age.max(rtt / 2).max(SEND_INTERVAL)
        };
        self.retry = now + wait;
        bytes
    }

    pub(super) fn repair(
        &mut self,
        peer: &mut Peer,
        indices: &[[u8; 2]],
        odds: f64,
        meter: &Meter,
    ) -> usize {
        let now = Instant::now();
        if now < self.retry || self.next < self.frame.layout.count {
            return 0;
        }
        if indices.is_empty()
            && let Some(sent) = self.wire.last_source
            && now < sent + meter.rtt
        {
            return 0;
        }
        let arrival = now + meter.rtt / 2;
        let remaining = self.frame.timing.expires.saturating_duration_since(arrival);
        let available = remaining.min(SEND_INTERVAL);
        let budget = (meter.rate * available.as_secs_f64()) as usize;
        if budget < self.frame.layout.wire_size {
            return 0;
        }
        let extra = (odds * indices.len() as f64).ceil() as usize;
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
        self.retry = Instant::now() + meter.rtt / 2;
        bytes
    }

    pub(super) fn slow_down(
        &mut self,
        spacing: Duration,
        meter: &mut Meter,
        now: Instant,
    ) -> Option<Instant> {
        let count = self.frame.layout.count;
        if self.next == count || self.pacing.spacing * count as u32 <= meter.rtt {
            return None;
        }
        let interval = spacing.min(SEND_INTERVAL);
        if interval <= self.pacing.spacing + self.pacing.spacing / 4 {
            return None;
        }
        let bytes = self.frame.layout.wire_size as f64;
        meter.limit(bytes / interval.as_secs_f64(), now);
        let sent = self.next.saturating_sub(Pacing::BURST);
        self.pacing.start = now.checked_sub(interval * sent as u32)?;
        self.pacing.spacing = interval;
        self.retry = self.pacing.completion(count);
        Some(self.retry)
    }
}
