use smallvec::{SmallVec, smallvec};

use super::Rect;

pub(crate) const MAX_DAMAGE: usize = 32;

pub(crate) struct Columns {
    pub(crate) occupied: SmallVec<[bool; 64]>,
    width: usize,
}

impl Columns {
    pub(crate) const LANES: usize = 32;

    pub(crate) fn new(width: usize) -> Self {
        let occupied = smallvec![false; width.div_ceil(Self::LANES)];
        Self { occupied, width }
    }

    pub(crate) fn bands(&self, rect: Rect) -> impl Iterator<Item = Rect> + '_ {
        let mut x = 0;
        self.occupied
            .chunk_by(|a, b| a == b)
            .filter_map(move |group| {
                let start = x;
                x = (start + group.len() * Self::LANES).min(self.width);
                let left = rect.x + start as u16;
                let width = (x - start) as u16;
                group[0].then(|| Rect::new(left, rect.y, width, rect.height))
            })
    }
}

pub(crate) trait Merge {
    fn add(&mut self, rect: Rect);
    fn record_damage(&mut self, regions: &[Rect]);
    fn subtract(&mut self, rect: Rect);
    fn overlaps(&self, other: &Self) -> bool;
    fn covers(&self, rect: Rect) -> bool;
}

pub(crate) type Areas = SmallVec<[Rect; 4]>;

impl Merge for Areas {
    fn add(&mut self, mut rect: Rect) {
        let mut index = self.len();
        let mut first = index.saturating_sub(MAX_DAMAGE);
        while index > first {
            index -= 1;
            let old = self[index];
            let bounds = rect.union(old);
            if bounds == old {
                return;
            }
            let overlap = rect.intersect(old).map_or(0, Rect::area);
            if bounds.area() - old.area() != rect.area() - overlap {
                continue;
            }
            self.swap_remove(index);
            rect = bounds;
            index = self.len();
            first = index.saturating_sub(MAX_DAMAGE);
        }
        self.push(rect);
    }

    fn record_damage(&mut self, regions: &[Rect]) {
        for &region in regions {
            self.add(region);
            if self.len() <= MAX_DAMAGE {
                continue;
            }
            let last = self.pop().unwrap();
            let cost = |old: &&mut Rect| old.union(last).area() - old.area();
            let nearest = self.iter_mut().min_by_key(cost).unwrap();
            *nearest = nearest.union(last);
        }
    }

    fn subtract(&mut self, rect: Rect) {
        for index in (0..self.len()).rev() {
            let area = self[index];
            if let Some(overlap) = area.intersect(rect) {
                self.swap_remove(index);
                self.extend(area.without(overlap));
            }
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.iter()
            .any(|&r| other.iter().any(|&w| r.intersect(w).is_some()))
    }

    fn covers(&self, rect: Rect) -> bool {
        if let [only] = self.as_slice() {
            return only.intersect(rect) == Some(rect);
        }
        let mut holes: Areas = smallvec![rect];
        for &area in self {
            holes.subtract(area);
            if holes.is_empty() {
                return true;
            }
        }
        false
    }
}
