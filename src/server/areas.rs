use smallvec::{SmallVec, smallvec};

use crate::rect::Rect;

pub(super) const MAX_DAMAGE: usize = 32;

pub(super) type Areas = SmallVec<[Rect; 4]>;

pub(super) struct Columns {
    pub occupied: SmallVec<[bool; 64]>,
    width: usize,
}

impl Columns {
    pub const LANES: usize = 32;

    pub fn new(width: usize) -> Self {
        let occupied = smallvec![false; width.div_ceil(Self::LANES)];
        Self { occupied, width }
    }

    pub fn bands(&self, rect: Rect) -> impl Iterator<Item = Rect> + '_ {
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

pub(super) trait Merge {
    fn add(&mut self, rect: Rect);
    fn subtract(&mut self, rect: Rect);
    fn overlaps(&self, other: &Self) -> bool;
    fn covers(&self, rect: Rect, tolerance: usize) -> bool;
}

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

    fn covers(&self, rect: Rect, tolerance: usize) -> bool {
        if let [only] = self.as_slice() {
            return only
                .intersect(rect)
                .is_some_and(|r| r.area() >= rect.area() - tolerance);
        }
        let mut holes: Areas = smallvec![rect];
        for &area in self {
            holes.subtract(area);
            let remaining: usize = holes.iter().map(|r| r.area()).sum();
            if remaining <= tolerance {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Content {
    #[default]
    Still,
    Copy,
    Video {
        key: bool,
    },
    Page {
        generation: u32,
        last: bool,
    },
}

#[derive(Default)]
pub(super) struct Impact {
    pub changed: Areas,
    pub content: Content,
}

impl Impact {
    pub fn dependent(&self) -> bool {
        !matches!(self.content, Content::Still | Content::Video { key: true })
    }

    pub fn replaces(&self, earlier: &Self) -> bool {
        use Content::*;
        match earlier.content {
            Page { generation, last } => {
                let same = matches!(self.content, Page { generation: id, .. } if id == generation);
                return !last && !same;
            }
            Video { .. } => {
                let restart = matches!(self.content, Video { key: true });
                return restart && self.changed == earlier.changed;
            }
            Still | Copy => {}
        }
        if self.changed.is_empty() || self.dependent() {
            return false;
        }
        earlier
            .changed
            .iter()
            .all(|&rect| self.changed.covers(rect, 0))
    }
}
