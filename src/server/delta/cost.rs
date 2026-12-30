use std::time::Duration;

use crate::encoding::Effort;
use crate::server::delivery::{Budget, SEND_INTERVAL};

#[derive(Default)]
pub(in crate::server) struct Cost {
    pixels: f64,
    bytes: f64,
    seconds: f64,
    effort: Effort,
}

impl Cost {
    pub(in crate::server) fn record(
        &mut self,
        pixels: usize,
        bytes: Option<usize>,
        elapsed: Duration,
    ) {
        let elapsed = elapsed.as_secs_f64();
        let Some(bytes) = bytes.filter(|_| pixels > 0) else {
            self.seconds += elapsed;
            return;
        };
        let pixels = pixels as f64;
        let retain = 1.0 - (pixels / self.pixels.max(pixels)).min(0.5);
        self.pixels = self.pixels * retain + pixels;
        self.bytes = self.bytes * retain + bytes as f64;
        self.seconds = self.seconds * retain + elapsed;
    }

    pub(super) fn merge(&self, pixels: usize, headers: usize) -> bool {
        if self.pixels == 0.0 {
            return pixels * 4 <= headers;
        }
        pixels as f64 * self.bytes <= headers as f64 * self.pixels
    }

    pub(in crate::server) fn predict(&self, area: usize) -> (usize, Duration) {
        if self.pixels == 0.0 {
            return (area / 8, Duration::ZERO);
        }
        let scale = area as f64 / self.pixels;
        let bytes = (self.bytes * scale) as usize;
        let work = Duration::from_secs_f64(self.seconds * scale);
        (bytes, work)
    }

    pub(in crate::server) fn capacity(&self, budget: usize) -> usize {
        if self.bytes == 0.0 {
            return budget.max(1);
        }
        let pixels = budget as f64 * self.pixels / self.bytes;
        (pixels as usize).max(1)
    }

    pub(in crate::server) fn fits(&self, area: usize, bytes: usize, room: usize) -> bool {
        let recent = self.bytes * area as f64 / self.pixels.max(1.0);
        bytes.max(recent as usize) <= room / 2
    }

    pub(in crate::server) fn photo(&self, area: usize, budget: Option<Budget>) -> Effort {
        let Some(link) = budget else {
            return Effort::Fast;
        };
        let fits = self.fits(area, area / 2, link.bytes);
        let rate = link.bytes as f64 / SEND_INTERVAL.as_secs_f64();
        let transfer = self.bytes / rate;
        if fits || self.seconds * 5.0 > transfer {
            Effort::Fastest
        } else {
            Effort::Fast
        }
    }

    pub(in crate::server) fn choose(
        &mut self,
        area: usize,
        link: Option<Budget>,
        limit: usize,
    ) -> Effort {
        use Effort::*;

        let Some(link) = link else {
            return Balanced;
        };
        if self.pixels == 0.0 || self.bytes == 0.0 {
            return Balanced;
        }
        let scale = (area as f64 / self.pixels).min(limit as f64 / self.bytes);
        let cpu = scale * self.seconds / SEND_INTERVAL.as_secs_f64();
        let transfer = scale * self.bytes / link.bytes as f64;
        if transfer < 0.25 && cpu < 0.25 {
            return self.effort;
        }
        let load = cpu / (transfer / 6.0).clamp(0.5, 1.0);
        self.effort = match self.effort {
            _ if load >= 1.5 => Fastest,
            Fast if load >= 1.0 => Fastest,
            Compact | Balanced if load >= 1.0 => Fast,
            Compact if load >= 0.75 => Balanced,
            Fastest if load < 0.625 => Fast,
            Fast if load < 0.5 => Balanced,
            Balanced if load < 0.25 && transfer > 2.0 => Compact,
            current => current,
        };
        self.effort
    }
}
