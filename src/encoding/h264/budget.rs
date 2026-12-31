use std::time::{Duration, Instant};
use yuv::YuvRange;

use super::{Encoded, Prepared};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FrameKind {
    Predicted,
    Intra,
    Recovery,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct VideoCost {
    pub(crate) bytes: usize,
    pub(crate) work: Duration,
    pub(crate) kind: FrameKind,
}

impl VideoCost {
    pub(crate) fn intra(area: usize) -> Self {
        Self {
            bytes: area.div_ceil(24),
            work: Duration::ZERO,
            kind: FrameKind::Intra,
        }
    }

    pub(crate) fn combine(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            work: self.work + other.work,
            kind: self.kind.max(other.kind),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Progress {
    pub(crate) ordered: u64,
    pub(crate) media: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct VideoBudget {
    pub(crate) progress: Option<Progress>,
    pub(crate) target: usize,
    pub(crate) intra: usize,
    pub(crate) threads: u16,
}

impl VideoBudget {
    fn floor(self, area: f64, ceiling: u8) -> u8 {
        let density = area / self.intra.max(1) as f64;
        let qp = 30.0 + 5.0 * (density / 12.0).log2();
        (qp.ceil() as u8).clamp(ceiling - 14, ceiling)
    }

    pub(super) fn range(self, estimate: usize) -> YuvRange {
        const LIMITED_LUMA: usize = 235 - 16;
        let room = self.target.min(self.intra);
        let required = estimate.saturating_mul(usize::from(u8::MAX));
        if required.div_ceil(LIMITED_LUMA) <= room {
            YuvRange::Full
        } else {
            YuvRange::Limited
        }
    }

    pub(crate) fn parallelism(area: usize, available: usize) -> u16 {
        let threads = area.div_ceil(1 << 21).clamp(1, 4);
        threads.min(available) as u16
    }
}

pub(super) struct Quantizer {
    pub(super) value: u8,
    minimum: u8,
    maximum: u8,
    stable: Duration,
}

impl Quantizer {
    pub(super) fn new(area: usize, budget: VideoBudget, ceiling: u8) -> Self {
        let density = area as f64 / budget.target.max(1) as f64;
        let predicted = 26.0 + 5.0 * (density / 7.0).log2();
        let minimum = budget.floor(area as f64, ceiling);
        let maximum = (predicted.round() as u8).clamp(minimum, ceiling);
        Self {
            value: 25u8.clamp(minimum, maximum),
            minimum,
            maximum,
            stable: Duration::ZERO,
        }
    }

    pub(super) fn update(&mut self, input: &Prepared, log: &History, cap: u8) -> bool {
        let before = self.value;
        let budget = input.budget;
        if input.estimate > budget.target {
            self.stable = Duration::ZERO;
            let limit = if input.estimate > budget.target.saturating_mul(2) {
                cap
            } else {
                self.maximum.max(before)
            };
            self.value = (before + 2).min(limit);
        } else {
            let interval = log.spare(input);
            self.stable = match interval {
                Some(gap) => self.stable + gap.min(History::NEAR / 5),
                None => Duration::ZERO,
            };
            let floor = if self.stable >= History::NEAR {
                let area = input.format.pitch * input.format.rows;
                budget.floor(area as f64, cap)
            } else {
                self.minimum
            };
            self.value = (before - 1).max(floor.min(before));
        }
        self.value != before
    }
}

#[derive(Default)]
struct Sample {
    bytes: usize,
    work: Duration,
}

#[derive(Default)]
pub(super) struct History {
    previous: Option<Progress>,
    intra: Sample,
    near: Sample,
    distant: Sample,
    pub(super) interval: Duration,
    pub(super) captured: Option<Instant>,
}

impl History {
    const NEAR: Duration = Duration::from_millis(100);
    pub(super) const ACTIVE: Duration = Duration::from_secs(1);

    fn spare(&self, input: &Prepared) -> Option<Duration> {
        let gap = input.start.saturating_duration_since(self.captured?);
        let budget = input.budget;
        if gap > Self::ACTIVE || budget.progress? == self.previous? {
            return None;
        }
        let predicted = self.near.bytes.max(self.distant.bytes);
        let peak = self.intra.bytes.max(predicted);
        let limit = budget.target.min(budget.intra);
        let safe = predicted <= budget.target / 2 && peak <= limit / 3 * 2;
        safe.then_some(gap)
    }

    pub(super) fn estimate(&self, area: usize, density: f64, active: bool) -> VideoCost {
        let mut cost = VideoCost::intra(area);
        cost.bytes = cost.bytes.max(self.intra.bytes);
        cost.work = self.intra.work;
        if !active {
            return cost;
        }
        let near = self.captured.is_some_and(|at| at.elapsed() <= Self::NEAR);
        let sample = if near { &self.near } else { &self.distant };
        if sample.bytes != 0 {
            cost.bytes = sample.bytes;
            cost.work = sample.work;
        } else if near {
            cost.bytes /= 2;
        }
        cost.kind = FrameKind::Predicted;
        cost.bytes = (cost.bytes as f64 * density.sqrt()).ceil() as usize;
        cost
    }

    pub(super) fn record(&mut self, input: Prepared, packet: &Encoded) {
        self.previous = input.budget.progress;
        let start = input.start;
        let bytes = packet.bytes;
        let last = self.captured.replace(start);
        let gap = last.map(|at| start.duration_since(at));
        if let Some(interval) = gap {
            self.interval = (self.interval + interval.min(Self::ACTIVE)) / 2;
        }
        let sample = match gap {
            _ if packet.independent => &mut self.intra,
            Some(span) if span <= Self::NEAR => &mut self.near,
            _ => &mut self.distant,
        };
        let work = start.elapsed();
        sample.work = if sample.bytes == 0 {
            work
        } else {
            (sample.work + work) / 2
        };
        sample.bytes = bytes.max(sample.bytes.midpoint(bytes));
    }
}
