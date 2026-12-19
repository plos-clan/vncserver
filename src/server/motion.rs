use std::time::{Duration, Instant};

use super::areas::MAX_DAMAGE;
use crate::rect::Rect;

pub(super) const CONTINUITY: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct Motion {
    regions: Vec<(Rect, Instant, bool)>,
}

impl Motion {
    pub fn repeating(&self, bounds: Rect) -> bool {
        self.regions.iter().any(|&(rect, at, moving)| {
            moving && at.elapsed() <= CONTINUITY && rect.intersect(bounds).is_some()
        })
    }

    pub fn observe(&mut self, region: Rect) -> bool {
        let now = Instant::now();
        let mut repeated = false;
        self.regions.retain(|&(old, seen, _)| {
            if now - seen > CONTINUITY {
                return false;
            }
            let overlap = region.intersect(old).map_or(0, Rect::area);
            if overlap < region.area().max(old.area()).div_ceil(2) {
                return true;
            }
            repeated = true;
            false
        });
        if self.regions.len() == MAX_DAMAGE {
            self.regions.remove(0);
        }
        self.regions.push((region, now, repeated));
        repeated
    }
}
