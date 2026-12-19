use smallvec::{SmallVec, smallvec};

use crate::rect::Rect;

pub(super) const MAX_DAMAGE: usize = 32;

pub(super) type Areas = SmallVec<[Rect; 4]>;

pub(super) trait Merge {
    fn add(&mut self, rect: Rect);
    fn subtract(&mut self, rect: Rect);
    fn overlaps(&self, other: &Self) -> bool;
    fn covers_motion(&self, rect: Rect) -> bool;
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

    fn covers_motion(&self, rect: Rect) -> bool {
        let threshold = rect.area() / 2;
        if let [only] = self.as_slice() {
            return only
                .intersect(rect)
                .is_some_and(|r| r.area() >= rect.area() - threshold);
        }
        let mut holes: Areas = smallvec![rect];
        for &area in self {
            holes.subtract(area);
            let remaining: usize = holes.iter().map(|r| r.area()).sum();
            if remaining <= threshold {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy)]
pub(super) struct VideoReference {
    pub rect: Rect,
    pub key: bool,
}

pub(super) struct PagePart {
    pub generation: u32,
    pub last: bool,
}

#[derive(Default)]
pub(super) struct Impact {
    pub changed: Areas,
    pub video: SmallVec<[VideoReference; 2]>,
    pub reads: Areas,
    pub page: Option<PagePart>,
}

impl Impact {
    pub fn has_keyframe(&self) -> bool {
        self.video.iter().any(|frame| frame.key)
    }

    pub fn dependent(&self) -> bool {
        self.page.is_some() || !self.reads.is_empty() || self.video.iter().any(|frame| !frame.key)
    }

    pub fn replaces(&self, earlier: &Self) -> bool {
        if let Some(page) = &earlier.page {
            let replacement = self
                .page
                .as_ref()
                .is_none_or(|next| next.generation != page.generation);
            return !page.last && replacement;
        }
        let [region] = self.changed.as_slice() else {
            return false;
        };
        if self.dependent() {
            return false;
        }
        let resets = |old: &VideoReference| self.video.iter().any(|new| new.rect == old.rect);
        if !earlier.video.iter().all(resets) {
            return false;
        }
        earlier
            .changed
            .iter()
            .all(|&rect| region.intersect(rect) == Some(rect))
    }

    pub fn absorb(&mut self, other: Self) {
        for rect in other.changed {
            self.changed.add(rect);
        }
        for stream in other.video {
            if !self.video.iter().any(|old| old.rect == stream.rect) {
                self.video.push(stream);
            }
        }
    }
}
