use std::time::Duration;

use crate::encoding::Effort;
use crate::server::delivery::{Budget, FRAME_BUDGET};

#[derive(Default)]
pub(in crate::server) struct Cost {
    pixels: f64,
    bytes: f64,
    frames: f64,
    effort: Effort,
}

impl Cost {
    const TRANSFER_RATIO: f64 = 8.0;

    pub fn record(&mut self, pixels: usize, bytes: usize, elapsed: Duration) {
        let pixels = pixels as f64;
        let retain = 1.0 - (pixels / self.pixels.max(pixels)).min(0.5);
        self.pixels = self.pixels * retain + pixels;
        self.bytes = self.bytes * retain + bytes as f64;
        self.frames = self.frames * retain + elapsed.div_duration_f64(FRAME_BUDGET);
    }

    pub(super) fn merge(&self, pixels: usize, headers: usize) -> bool {
        if self.pixels == 0.0 {
            return pixels * 4 <= headers;
        }
        pixels as f64 * self.bytes <= headers as f64 * self.pixels
    }

    pub fn fits(&self, area: usize, estimate: usize, room: usize) -> bool {
        let recent = self.bytes * area as f64 / self.pixels.max(1.0);
        estimate.max(recent as usize) <= room / 2
    }

    pub fn photo_effort(&self, area: usize, budget: Option<Budget>) -> Effort {
        let Some(link) = budget else {
            return Effort::Fast;
        };
        let fits = self.fits(area, area / 2, link.bytes);
        let transfer = self.bytes / link.bytes as f64;
        if fits || self.frames * 5.0 > transfer {
            Effort::Fastest
        } else {
            Effort::Fast
        }
    }

    pub fn choose(&mut self, pixels: usize, budget: Option<Budget>, limit: usize) -> Effort {
        use Effort::*;

        if self.pixels == 0.0 {
            return Compact;
        }
        let scale = (pixels as f64 / self.pixels).min(limit as f64 / self.bytes);
        let cpu = scale * self.frames;
        if cpu <= 0.125 {
            return Compact;
        }
        let allowance = budget.map_or(1.0, |link| {
            let transfer = scale * self.bytes / link.bytes as f64;
            (transfer / Self::TRANSFER_RATIO).clamp(0.5, 1.0)
        });
        let load = cpu / allowance;
        self.effort = match self.effort {
            _ if load >= 1.5 => Fastest,
            Fast if load >= 1.0 => Fastest,
            Compact | Balanced if load >= 1.0 => Fast,
            Compact if load >= 0.875 => Balanced,
            Fastest if load < 0.625 => Fast,
            Fast if load < 0.5 => Balanced,
            Balanced if load < 0.5 => Compact,
            current => current,
        };
        self.effort
    }
}
