use std::time::Instant;

use crate::frame::{Areas, Merge, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Prediction {
    Intra,
    Inter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Update {
    Refresh,
    Incremental {
        active: Option<Rect>,
        since: Instant,
    },
    Repair,
}

#[derive(Clone, Copy)]
pub(super) struct PageScope {
    pub(super) region: Rect,
    pub(super) kind: Update,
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
    pub(super) changed: Areas,
    pub(super) reads: Areas,
    pub(super) video: Option<Prediction>,
    pub(super) linked: bool,
    pub(super) publication: Publication,
}

impl Impact {
    pub(super) fn protected(&self) -> bool {
        matches!(self.publication, Publication::Page { .. })
            || !self.reads.is_empty()
            || self.video == Some(Prediction::Intra)
    }

    pub(super) fn dependent(&self) -> bool {
        let predictive = self.video == Some(Prediction::Inter);
        let ordered = matches!(self.publication, Publication::Page { .. });
        predictive || self.linked || !self.reads.is_empty() || ordered
    }

    pub(super) fn replayable(&self) -> bool {
        let direct = matches!(self.publication, Publication::Direct);
        direct && !self.reads.is_empty() && self.video.is_none()
    }

    pub(super) fn allows_preview(&self, feedback: &Self) -> bool {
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
        if scope.kind == Update::Refresh {
            return false;
        }
        writes.iter().all(|r| r.intersect(scope.region).is_none())
    }

    pub(super) fn replaces(&self, earlier: &Self) -> bool {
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
