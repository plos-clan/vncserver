const MAX_DAMAGE_RECTS: usize = 16;
const MERGE_SLACK: i64 = 4096;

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

    fn area(self) -> i64 {
        i64::from(self.width) * i64::from(self.height)
    }

    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let x2 = (self.x + self.width).max(other.x + other.width);
        let y2 = (self.y + self.height).max(other.y + other.height);
        Self::new(x, y, x2 - x, y2 - y)
    }

    fn merge_cost(self, other: Self) -> i64 {
        self.union(other).area() - self.area() - other.area()
    }

    fn clamp(self, width: u32, height: u32) -> Self {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let x2 = (self.x + self.width).min(width);
        let y2 = (self.y + self.height).min(height);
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
