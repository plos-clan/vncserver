use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::feedback::Report;
use super::{MTU, TIMEOUT};
use crate::server::delivery::{Budget, INITIAL_SEGMENTS, SEND_INTERVAL};

#[derive(Default)]
pub(super) struct Transmission {
    first: Option<Instant>,
    pub(super) last_source: Option<Instant>,
    pub(super) source: usize,
    pub(super) parity: usize,
    pub(super) repairs: usize,
}

impl Transmission {
    pub(super) fn record(&mut self, bytes: usize) {
        let now = Instant::now();
        self.first.get_or_insert(now);
        self.last_source = Some(now);
        self.source += bytes;
    }
}

struct Probe {
    sequence: u64,
    sent: Instant,
    span: Duration,
    bytes: usize,
}

struct Sample {
    sent: Instant,
    elapsed: Duration,
    rate: f64,
    capacity: Option<f64>,
    stretched: bool,
}

pub(super) struct Meter {
    pub(super) rate: f64,
    pub(super) rtt: Duration,
    pub(super) baseline: Duration,
    pub(super) probe_after: Option<Instant>,
    pub(super) demand: usize,
    pub(super) processing: Duration,
    recent: [Duration; 2],
    retired: VecDeque<Probe>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            rate: Self::INITIAL_RATE,
            rtt: SEND_INTERVAL,
            baseline: Duration::MAX,
            probe_after: None,
            demand: 0,
            processing: Duration::ZERO,
            recent: [Duration::ZERO; 2],
            retired: VecDeque::new(),
        }
    }
}

impl Meter {
    pub(super) const INITIAL_WINDOW: usize = INITIAL_SEGMENTS * MTU;
    pub(super) const INITIAL_RATE: f64 = Self::FLOOR * INITIAL_SEGMENTS as f64;
    pub(super) const FLOOR: f64 = MTU as f64 / SEND_INTERVAL.as_secs_f64();

    pub(super) fn responsive(&self) -> bool {
        self.baseline != Duration::MAX
            && self.rtt <= self.baseline + SEND_INTERVAL / 4
            && self.rate >= Self::INITIAL_RATE * 2.0
    }

    pub(super) fn seed(&mut self, rate: f64, rtt: Option<Duration>) {
        let sample = rtt.unwrap_or(SEND_INTERVAL);
        self.rtt = sample.clamp(SEND_INTERVAL, SEND_INTERVAL * 3);
        self.rate = rate.clamp(Self::INITIAL_RATE, Self::INITIAL_RATE * 3.0);
    }

    pub(super) fn limit(&mut self, capacity: f64, now: Instant) {
        if capacity >= self.rate {
            return;
        }
        let hold = if capacity * 1.25 < self.rate {
            self.rtt.max(SEND_INTERVAL) * 3
        } else {
            Duration::ZERO
        };
        self.rate = capacity.max(Self::FLOOR);
        let after = self.probe_after.get_or_insert(now);
        *after = (*after).max(now + hold);
    }

    pub(super) fn advance(&mut self) {
        self.retired.clear();
    }

    pub(super) fn retire(&mut self, sequence: u64, wire: Transmission) {
        self.demand = self.demand.midpoint(wire.source);
        let (Some(first), Some(sent)) = (wire.first, wire.last_source) else {
            return;
        };
        if wire.repairs != 0 {
            return;
        }
        let limit = TIMEOUT.as_millis() / SEND_INTERVAL.as_millis();
        if self.retired.len() >= limit as usize {
            self.retired.pop_front();
        }
        self.retired.push_back(Probe {
            sequence,
            sent,
            span: sent - first,
            bytes: wire.source,
        });
    }

    fn sample(&mut self, report: &Report<'_>) -> Option<Sample> {
        let skipped = self.retired.partition_point(|p| p.sequence < report.ack);
        self.retired.drain(..skipped);
        if self.retired.front()?.sequence != report.ack {
            return None;
        }
        let probe = self.retired.pop_front()?;
        let elapsed = probe.sent.elapsed().checked_sub(report.delay)?;
        if elapsed > TIMEOUT {
            return None;
        }
        let span = probe.span.max(report.span);
        let loaded = probe.bytes >= Self::INITIAL_WINDOW / 2;
        let throughput = |time: Duration| probe.bytes as f64 / time.as_secs_f64();
        let capacity = loaded.then(|| {
            self.probe_after.get_or_insert(probe.sent);
            throughput(span.max(SEND_INTERVAL / 4))
        });
        Some(Sample {
            sent: probe.sent,
            elapsed,
            rate: throughput(span.max(SEND_INTERVAL)),
            capacity,
            stretched: report.span > probe.span + SEND_INTERVAL / 4,
        })
    }

    fn filter_rtt(&mut self, elapsed: Duration) -> Option<Duration> {
        let current = elapsed.clamp(Duration::from_millis(1), SEND_INTERVAL * 6);
        let [older, previous] = self.recent;
        self.recent = [previous, current];
        if older.is_zero() {
            self.rtt = previous.max(current);
            return None;
        }
        Some(current.clamp(older.min(previous), older.max(previous)))
    }

    fn probe_rate(&self, timing: &Sample, queued: Duration) -> f64 {
        let gain = self.rate / 3.0;
        let measured = (timing.rate - self.rate).clamp(0.0, gain);
        let Some(capacity) = timing.capacity else {
            return measured;
        };
        if queued > SEND_INTERVAL / 4 || capacity < self.rate * 0.9 {
            return measured;
        }
        let probe = (capacity * 1.15 - self.rate).min(gain);
        probe.max(measured)
    }

    pub(super) fn observe(&mut self, report: &Report<'_>, drained: bool, loss: f64) {
        let Some(timing) = self.sample(report) else {
            return;
        };
        if timing.stretched
            && report.loss == 0.0
            && let Some(capacity) = timing.capacity
        {
            self.limit(capacity, Instant::now());
        }
        let Some(sample) = self.filter_rtt(timing.elapsed) else {
            return;
        };
        let delay = report.delay.min(SEND_INTERVAL);
        self.processing = (self.processing * 3 + delay) / 4;
        let rate = timing.rate;
        let loaded = timing.capacity.unwrap_or(rate) > self.rate / 2.0;
        let idle = drained && !loaded;
        if idle && sample.saturating_sub(self.baseline) > SEND_INTERVAL {
            self.baseline = sample;
            self.rtt = sample;
            return;
        }
        self.baseline = Budget::baseline(self.baseline, sample);
        let clear = sample <= self.baseline + SEND_INTERVAL;
        let rising = sample > self.rtt + SEND_INTERVAL / 4;
        let threshold = self.baseline + SEND_INTERVAL / 4;
        let settled = self.recent.iter().all(|&rtt| rtt <= threshold);
        let clean = loss == 0.0 && !timing.stretched;
        self.rtt = if clean && settled && sample < self.rtt {
            sample
        } else {
            (self.rtt * 7 + sample) / 8
        };
        let queued = self.rtt.saturating_sub(self.baseline);
        if !loaded || self.probe_after.is_some_and(|until| timing.sent < until) {
            return;
        }
        if queued > SEND_INTERVAL && rising {
            let delivered = timing.capacity.unwrap_or_default().min(self.rate);
            self.rate = (self.rate * 0.85).max(delivered).max(Self::FLOOR);
        } else if clear {
            let headroom = 1.0 - queued.div_duration_f64(SEND_INTERVAL);
            let step = MTU as f64 / self.rtt.max(sample).as_secs_f64();
            let quiet = loss <= 1.0 / 255.0 && !rising && !timing.stretched;
            let growth = if quiet {
                self.probe_rate(&timing, queued).max(step)
            } else {
                step
            };
            self.rate += headroom.max(0.0) * growth;
        } else {
            return;
        }
        self.probe_after = Some(Instant::now());
    }
}
