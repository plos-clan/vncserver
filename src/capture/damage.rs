const MAX_DAMAGE_RECTS: usize = 16;
const MERGE_SLACK: i128 = 4096;

#[derive(Clone, Copy, Default)]
pub struct Damage {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Damage {
    fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn full(width: u32, height: u32) -> Self {
        Self::new(0, 0, width, height)
    }

    fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    fn area(self) -> i128 {
        i128::from(self.width) * i128::from(self.height)
    }

    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.x.saturating_add(self.width);
        let bottom = self.y.saturating_add(self.height);
        let other_right = other.x.saturating_add(other.width);
        let other_bottom = other.y.saturating_add(other.height);
        let x2 = right.max(other_right);
        let y2 = bottom.max(other_bottom);
        Self::new(x, y, x2 - x, y2 - y)
    }

    fn merge_cost(self, other: Self) -> i128 {
        self.union(other).area() - self.area() - other.area()
    }

    fn clamp(self, width: u32, height: u32) -> Self {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let x2 = self.x.saturating_add(self.width).min(width);
        let y2 = self.y.saturating_add(self.height).min(height);
        Self::new(x, y, x2.saturating_sub(x), y2.saturating_sub(y))
    }
}

#[derive(Default)]
pub(super) struct DamageTracker {
    rects: Vec<Damage>,
}

impl DamageTracker {
    pub(super) fn clear(&mut self) {
        self.rects.clear();
    }

    pub(super) fn take(&mut self, width: u32, height: u32) -> Vec<Damage> {
        if self.rects.is_empty() {
            self.rects.push(Damage::full(width, height));
        }

        self.rects
            .drain(..)
            .map(|rect| rect.clamp(width, height))
            .filter(|rect| !rect.is_empty())
            .collect()
    }

    pub(super) fn add(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let damage = Damage::new(x, y, width, height);
        if damage.is_empty() {
            return;
        }

        let must_merge = self.rects.len() >= MAX_DAMAGE_RECTS;
        if let Some(existing) = self
            .rects
            .iter_mut()
            .min_by_key(|existing| existing.merge_cost(damage))
            && (must_merge || existing.merge_cost(damage) <= MERGE_SLACK)
        {
            *existing = existing.union(damage);
        } else {
            self.rects.push(damage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    #[test]
    fn empty_damage_primes_the_full_buffer() {
        let damage = DamageTracker::default().take(10, 20);
        assert_eq!(damage.len(), 1);
        assert_eq!(damage[0].area(), 200);
    }

    #[test]
    fn overflowing_coordinates_are_clipped_without_wrapping() {
        let mut tracker = DamageTracker::default();
        tracker.add(u32::MAX - 1, u32::MAX - 1, 10, 10);
        assert!(tracker.take(100, 100).is_empty());
    }

    #[test]
    fn randomized_damage_covers_every_reported_pixel() {
        let mut tracker = DamageTracker::default();
        let mut rng = StdRng::seed_from_u64(6);
        let mut expected = [false; 64 * 64];
        for _ in 0..1000 {
            let x = rng.random_range(0..64);
            let y = rng.random_range(0..64);
            let width = rng.random_range(1..=64 - x);
            let height = rng.random_range(1..=64 - y);
            tracker.add(x, y, width, height);
            assert!(tracker.rects.len() <= MAX_DAMAGE_RECTS);
            for (index, dirty) in expected.iter_mut().enumerate() {
                let px = (index % 64) as u32;
                let py = (index / 64) as u32;
                *dirty |= (x..x + width).contains(&px) && (y..y + height).contains(&py);
            }
        }
        let damage = tracker.take(64, 64);
        for (index, dirty) in expected.into_iter().enumerate() {
            let x = (index % 64) as u32;
            let y = (index / 64) as u32;
            let covered = damage.iter().any(|rect| {
                (rect.x..rect.x + rect.width).contains(&x)
                    && (rect.y..rect.y + rect.height).contains(&y)
            });
            assert!(!dirty || covered);
        }
    }
}
