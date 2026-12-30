use std::time::{Duration, Instant};
use yuv::YuvRange;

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

#[derive(Clone, Copy)]
pub(crate) struct VideoBudget {
    pub(crate) target: usize,
    pub(crate) intra: usize,
    pub(crate) threads: u16,
}

impl VideoBudget {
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

#[derive(Default)]
struct Sample {
    bytes: usize,
    work: Duration,
}

#[derive(Default)]
pub(super) struct History {
    intra: Sample,
    near: Sample,
    distant: Sample,
    pub(super) interval: Duration,
    pub(super) captured: Option<Instant>,
}

impl History {
    const NEAR: Duration = Duration::from_millis(100);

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

    pub(super) fn record(&mut self, start: Instant, bytes: usize, key: bool) {
        let last = self.captured.replace(start);
        let gap = last.map(|at| start.duration_since(at));
        if let Some(interval) = gap {
            self.interval = (self.interval + interval.min(Duration::from_secs(1))) / 2;
        }
        let sample = match gap {
            _ if key => &mut self.intra,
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
