use std::time::{Duration, Instant};

use super::shards::Protection;
use crate::encoding::{FrameKind, VideoCost};
use crate::server::areas::{Impact, Prediction, Publication};
use crate::server::delivery::{Budget, SEND_INTERVAL};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::server) enum Traffic {
    Interactive,
    Video(VideoCost),
    Repair,
    Bulk,
    Keyframe,
}

pub(super) struct Timing {
    pub captured: Instant,
    pub span: Duration,
    pub expires: Instant,
}

#[derive(Clone, Copy)]
pub(super) struct LinkClock {
    pub captured: Instant,
    pub rate: f64,
    pub window: Duration,
    pub burst_rate: f64,
    pub recovery: Duration,
    pub processing: Duration,
}

impl LinkClock {
    pub fn transfer(self, bytes: usize, traffic: Traffic) -> (Duration, Duration) {
        let capacity = self.rate * self.window.as_secs_f64();
        let burst = match traffic {
            Traffic::Interactive => false,
            Traffic::Keyframe => true,
            _ => bytes as f64 > capacity,
        };
        let (rate, allowance) = if burst {
            (self.burst_rate, self.burst_window())
        } else {
            (self.rate, self.window)
        };
        (Duration::from_secs_f64(bytes as f64 / rate), allowance)
    }

    fn burst_window(self) -> Duration {
        let transfer = self.recovery.max(Duration::from_millis(400));
        transfer + self.window * 2 + self.recovery
    }

    pub fn plan(self, due: Instant, protection: Protection, ordered: bool) -> Plan {
        let queued = due.saturating_duration_since(self.captured);
        let horizon = self.window.saturating_sub(queued).max(SEND_INTERVAL);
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
            ordered,
            key_bytes,
            page_bytes,
            clock: self,
            queued,
            protection,
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::server) struct Plan {
    pub budget: Budget,
    pub key_bytes: usize,
    pub page_bytes: usize,
    pub ordered: bool,
    clock: LinkClock,
    queued: Duration,
    pub(super) protection: Protection,
}

impl Plan {
    pub fn completion(self, bytes: usize, work: Duration) -> Duration {
        if bytes == 0 {
            return work.max(self.queued);
        }
        let count = bytes.div_ceil(self.page_bytes.max(1));
        let chunk = bytes.div_ceil(count).max(1);
        let wire = self.protection.layout(chunk, true).wire_bytes;
        let (span, _) = self.clock.transfer(wire, Traffic::Bulk);
        let delivery = span + self.clock.processing;
        work.max(self.queued) + delivery.saturating_mul(count as u32)
    }

    fn fits(self, bytes: usize, ready: Instant, impact: &Impact) -> bool {
        if bytes > self.key_bytes {
            return false;
        }
        let layout = self.protection.layout(bytes, impact.protected());
        let timing = self.timing(layout.wire_bytes, impact);
        let start = ready.max(timing.captured + self.queued);
        let arrival = start + timing.span + self.clock.window / 2;
        arrival < timing.expires
    }

    pub fn admits(self, cost: VideoCost, headers: usize) -> bool {
        if self.ordered {
            return true;
        }
        let prediction = match cost.kind {
            FrameKind::Recovery => return false,
            FrameKind::Intra => Prediction::Intra,
            FrameKind::Predicted => Prediction::Inter,
        };
        let impact = Impact {
            video: Some(prediction),
            ..Impact::default()
        };
        let ready = Instant::now() + cost.work;
        self.fits(cost.bytes + headers, ready, &impact)
    }

    pub fn dispatch(self, bytes: usize, impact: &Impact) -> Option<super::Path> {
        if self.fits(bytes, Instant::now(), impact) {
            return Some(super::Path::Media(self));
        }
        if self.ordered && impact.video.is_some() {
            return Some(super::Path::Ordered);
        }
        None
    }

    pub(super) fn timing(self, wire: usize, impact: &Impact) -> Timing {
        let clock = self.clock;
        let paged = matches!(impact.publication, Publication::Page { .. });
        let traffic = if impact.video == Some(Prediction::Intra) {
            Traffic::Keyframe
        } else if paged || impact.video.is_some() || wire > self.page_bytes {
            Traffic::Bulk
        } else {
            Traffic::Interactive
        };
        let (span, allowance) = clock.transfer(wire, traffic);
        let mut recovery = clock.recovery;
        if impact.dependent() {
            recovery += clock.window;
        }
        if impact.replayable() && span < clock.window {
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
pub(super) struct Pacing {
    pub start: Instant,
    pub spacing: Duration,
}

impl Pacing {
    pub const BURST: usize = 2;

    pub fn completion(self, count: usize) -> Instant {
        let intervals = count.saturating_sub(Self::BURST);
        self.start + self.spacing * intervals as u32
    }

    pub fn ready(self, now: Instant, count: usize) -> usize {
        if now < self.start {
            return 0;
        }
        let elapsed = (now - self.start).as_nanos();
        let intervals = elapsed / self.spacing.as_nanos().max(1);
        (intervals as usize + Self::BURST).min(count)
    }
}
