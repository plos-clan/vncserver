use smallvec::{SmallVec, smallvec};
use std::time::Instant;

use crate::rect::Rect;

pub(super) const MAX_DAMAGE: usize = 32;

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
    fn covers(&self, rect: Rect) -> bool;
}

pub(super) type Areas = SmallVec<[Rect; 4]>;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Prediction {
    Intra,
    Inter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Capture {
    Refresh,
    Update {
        active: Option<Rect>,
        since: Instant,
    },
    Repair,
}

#[derive(Clone, Copy)]
pub(super) struct PageScope {
    pub region: Rect,
    pub capture: Capture,
}

#[derive(Default, Clone, Copy)]
pub(super) enum Publication {
    #[default]
    Direct,
    Page {
        generation: u32,
        part: u32,
        last: bool,
        scope: PageScope,
    },
    Overlay(u32),
}

#[derive(Default)]
pub(super) struct Impact {
    pub changed: Areas,
    pub reads: Areas,
    pub video: Option<Prediction>,
    pub linked: bool,
    pub publication: Publication,
}

impl Impact {
    pub fn protected(&self) -> bool {
        matches!(self.publication, Publication::Page { .. })
            || !self.reads.is_empty()
            || self.video == Some(Prediction::Intra)
    }

    pub fn dependent(&self) -> bool {
        let predictive = self.video == Some(Prediction::Inter);
        let ordered = matches!(self.publication, Publication::Page { .. });
        predictive || self.linked || !self.reads.is_empty() || ordered
    }

    pub fn replayable(&self) -> bool {
        let direct = matches!(self.publication, Publication::Direct);
        direct && !self.reads.is_empty() && self.video.is_none()
    }

    pub fn allows_preview(&self, feedback: &Self) -> bool {
        let writes = &feedback.changed;
        if self.changed.overlaps(writes) || self.reads.overlaps(writes) {
            return false;
        }
        let Publication::Overlay(id) = feedback.publication else {
            return self.video.is_some() || self.replayable();
        };
        let Publication::Page {
            generation,
            part,
            last,
            scope,
        } = self.publication
        else {
            return false;
        };
        if generation != id || last || part == 0 {
            return false;
        }
        scope.capture != Capture::Refresh
            && writes.iter().all(|r| r.intersect(scope.region).is_none())
    }

    pub fn replaces(&self, earlier: &Self) -> bool {
        use Publication::*;
        if let Page {
            generation, last, ..
        } = earlier.publication
        {
            let Page {
                generation: new,
                part,
                ..
            } = self.publication
            else {
                return false;
            };
            return !last && part == 0 && generation != new;
        }
        if !matches!((self.publication, earlier.publication), (Direct, Direct)) {
            return false;
        }
        if self.dependent() || self.changed.is_empty() {
            return false;
        }
        if earlier.linked || !earlier.reads.is_empty() {
            return false;
        }
        if earlier.video.is_some() && self.video != Some(Prediction::Intra) {
            return false;
        }
        earlier
            .changed
            .iter()
            .all(|&rect| self.changed.covers(rect))
    }
}
