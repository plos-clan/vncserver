use std::time::{Duration, Instant};

use super::shards::{Layout, Protection};
use crate::encoding::{FrameKind, VideoCost};
use crate::server::delivery::{Budget, Estimate, Flow, SEND_INTERVAL, TRANSFER_WINDOW};
use crate::server::update::{Impact, Publication};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::server) enum Traffic<V = VideoCost> {
    Interactive,
    Video(V),
    Repair,
    Bulk,
}

pub(in crate::server) enum Channel<T> {
    Ordered(Flow),
    Media(T),
}

pub(in crate::server) struct Shipment<'a> {
    pub(super) plan: &'a Plan,
    pub(super) layout: Layout,
    pub(super) timing: Timing,
}

impl Shipment<'_> {
    fn prefer_ordered(&self, tcp: &Alternative, bytes: usize, now: Instant) -> bool {
        let plan = self.plan;
        if bytes > plan.page_bytes {
            let paged = plan.completion(bytes, Duration::ZERO);
            if paged > TRANSFER_WINDOW {
                return true;
            }
        }
        let Some(cost) = &tcp.startup else {
            return false;
        };
        if bytes <= plan.budget.capacity {
            return false;
        }
        let elapsed = now.saturating_duration_since(self.timing.captured);
        let media = plan.link.arrival(self.timing.span, elapsed) - elapsed;
        cost.completion(bytes, Duration::ZERO) + SEND_INTERVAL / 4 < media
    }
}

pub(in crate::server) struct Alternative {
    pub(in crate::server) limit: usize,
    pub(super) startup: Option<Estimate>,
}

pub(super) struct Timing {
    pub(super) captured: Instant,
    pub(super) span: Duration,
    pub(super) expires: Instant,
}

pub(super) struct Link {
    pub(super) captured: Instant,
    pub(super) rate: f64,
    pub(super) rtt: Duration,
    pub(super) burst_rate: f64,
    pub(super) recovery: Duration,
    pub(super) processing: Duration,
    pub(super) queued: Duration,
    pub(super) protection: Protection,
}

impl Link {
    fn window(&self) -> Duration {
        self.rtt.clamp(SEND_INTERVAL, SEND_INTERVAL * 3)
    }

    pub(super) fn eta(
        &self,
        payload: Traffic<FrameKind>,
        bytes: usize,
        work: Duration,
    ) -> Duration {
        use Traffic::*;
        let protected = matches!(payload, Video(FrameKind::Intra) | Bulk | Repair);
        let layout = self.protection.layout(bytes, protected);
        let (span, _) = self.transfer(layout.wire_bytes, payload);
        self.arrival(span, work)
    }

    fn arrival(&self, transfer: Duration, preparation: Duration) -> Duration {
        preparation.max(self.queued) + transfer + self.rtt / 2
    }

    fn transfer(&self, wire: usize, kind: Traffic<FrameKind>) -> (Duration, Duration) {
        let bytes = wire as f64;
        let window = self.window();
        let burst = match kind {
            Traffic::Interactive => false,
            Traffic::Video(FrameKind::Intra) => true,
            _ => bytes > self.rate * window.as_secs_f64(),
        };
        let (rate, allowance) = if burst {
            (self.burst_rate, self.burst_window())
        } else {
            (self.rate, window)
        };
        (Duration::from_secs_f64(bytes / rate), allowance)
    }

    fn burst_window(&self) -> Duration {
        let transfer = self.recovery.max(TRANSFER_WINDOW);
        transfer + self.window() * 2 + self.recovery
    }

    pub(super) fn plan(self, ordered: Option<Alternative>, outstanding: usize) -> Plan {
        let fec = self.protection;
        let horizon = self.window().saturating_sub(self.queued).max(SEND_INTERVAL);
        let burst = self.burst_rate * self.burst_window().as_secs_f64();
        let available = (burst as usize).saturating_sub(outstanding);
        let key_bytes = fec.payload(available, true);
        let wire = Budget::from_rate(self.rate, horizon);
        let page_bytes = fec.payload(wire.burst(), true).min(key_bytes);
        let budget = Budget {
            bytes: fec.payload(wire.bytes, false).max(1),
            capacity: fec.payload(wire.capacity, false).max(1),
        };
        Plan {
            budget,
            ordered,
            key_bytes,
            page_bytes,
            link: self,
        }
    }
}

pub(in crate::server) struct Plan {
    pub(in crate::server) budget: Budget,
    pub(in crate::server) key_bytes: usize,
    pub(in crate::server) page_bytes: usize,
    pub(in crate::server) ordered: Option<Alternative>,
    pub(super) link: Link,
}

impl Plan {
    pub(in crate::server) fn completion(&self, bytes: usize, work: Duration) -> Duration {
        if bytes == 0 {
            return work.max(self.link.queued);
        }
        let count = bytes.div_ceil(self.page_bytes.max(1));
        let chunk = bytes.div_ceil(count).max(1);
        let layout = self.link.protection.layout(chunk, true);
        let (span, _) = self.link.transfer(layout.wire_bytes, Traffic::Bulk);
        let delivery = span + self.link.processing;
        work.max(self.link.queued) + delivery.saturating_mul(count as u32)
    }

    fn slot(&self, bytes: usize, at: Instant, frame: &Impact) -> Option<Shipment<'_>> {
        if bytes > self.key_bytes {
            return None;
        }
        let layout = self.link.protection.layout(bytes, frame.protected());
        let timing = self.timing(&layout, frame);
        let start = at.max(timing.captured + self.link.queued);
        let delay = timing.span + self.link.window() / 2;
        if start + delay >= timing.expires {
            return None;
        }
        Some(Shipment {
            plan: self,
            layout,
            timing,
        })
    }

    pub(in crate::server) fn admits(&self, cost: VideoCost, headers: usize) -> bool {
        let bytes = cost.bytes.saturating_add(headers);
        if self.ordered.as_ref().is_some_and(|tcp| bytes <= tcp.limit) {
            return true;
        }
        if cost.kind == FrameKind::Recovery {
            return false;
        }
        let impact = Impact {
            publication: Publication::Video(cost.kind),
            ..Impact::default()
        };
        let ready = Instant::now() + cost.work;
        self.slot(bytes, ready, &impact).is_some()
    }

    pub(in crate::server) fn route(
        &self,
        bytes: usize,
        frame: &Impact,
        flow: Flow,
    ) -> Option<Channel<Shipment<'_>>> {
        let tcp = self.ordered.as_ref().filter(|path| bytes <= path.limit);
        let update = frame.publication;
        if matches!(update, Publication::Video(FrameKind::Recovery)) {
            return tcp.map(|_| Channel::Ordered(flow));
        }
        let now = Instant::now();
        let Some(shipment) = self.slot(bytes, now, frame) else {
            let video = matches!(update, Publication::Video(_));
            let fallback = tcp.is_some() && (video || frame.replayable());
            return fallback.then_some(Channel::Ordered(flow));
        };
        if let Some(path) = tcp
            && frame.replayable()
            && shipment.prefer_ordered(path, bytes, now)
        {
            return Some(Channel::Ordered(flow));
        }
        Some(Channel::Media(shipment))
    }

    pub(super) fn timing(&self, layout: &Layout, impact: &Impact) -> Timing {
        let link = &self.link;
        let payload = match impact.publication {
            Publication::Video(kind) => Traffic::Video(kind),
            Publication::Page { .. } => Traffic::Bulk,
            _ if layout.wire_bytes > self.page_bytes => Traffic::Bulk,
            _ => Traffic::Interactive,
        };
        let (span, allowance) = link.transfer(layout.wire_bytes, payload);
        let mut recovery = link.recovery;
        if impact.dependent() {
            recovery += link.window();
        }
        if impact.replayable() && span < link.window() {
            recovery += link.recovery.saturating_sub(span);
        }
        let captured = link.captured;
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
    pub(super) start: Instant,
    pub(super) spacing: Duration,
}

impl Pacing {
    pub(super) const BURST: usize = 2;

    pub(super) fn completion(self, count: usize) -> Instant {
        let intervals = count.saturating_sub(Self::BURST);
        self.start + self.spacing * intervals as u32
    }

    pub(super) fn ready(self, now: Instant, count: usize) -> usize {
        if now < self.start {
            return 0;
        }
        let elapsed = (now - self.start).as_nanos();
        let intervals = elapsed / self.spacing.as_nanos().max(1);
        (intervals as usize + Self::BURST).min(count)
    }
}
