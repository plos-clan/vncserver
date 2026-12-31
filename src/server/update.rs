use std::time::Instant;

use super::delta::CopyRect;
use crate::encoding::{Fidelity, FrameKind};
use crate::frame::{Areas, FrameSource, Merge, Rect};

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

#[derive(Clone, Copy)]
pub(super) enum PageStage {
    Exclusive,
    Open(Rect),
    Final,
}

#[derive(Default, Clone, Copy)]
pub(super) enum Publication {
    #[default]
    Direct,
    Video(FrameKind),
    Page {
        generation: u32,
        stage: PageStage,
        repair: bool,
    },
    Feedback(Option<u32>),
}

#[derive(Clone, Copy)]
pub(super) enum Write {
    Copy(CopyRect),
    Paint(FrameSource, Rect, Fidelity),
}

#[derive(Default)]
pub(super) struct Impact {
    pub(super) changed: Areas,
    pub(super) reads: Areas,
    pub(super) linked: bool,
    pub(super) publication: Publication,
}

impl Extend<Write> for Impact {
    fn extend<I: IntoIterator<Item = Write>>(&mut self, writes: I) {
        for write in writes {
            let target = match write {
                Write::Copy(copy) => {
                    self.reads.push(copy.source);
                    copy.target
                }
                Write::Paint(_, target, _) => target,
            };
            self.changed.add(target);
        }
    }
}

impl Impact {
    pub(super) fn protected(&self) -> bool {
        use Publication::*;
        let key = matches!(self.publication, Page { .. } | Video(FrameKind::Intra));
        key || !self.reads.is_empty()
    }

    pub(super) fn dependent(&self) -> bool {
        use FrameKind::Predicted;
        use Publication::*;
        let ordered = matches!(self.publication, Page { .. } | Video(Predicted));
        ordered || self.linked || !self.reads.is_empty()
    }

    pub(super) fn replayable(&self) -> bool {
        matches!(self.publication, Publication::Direct) && !self.reads.is_empty()
    }

    pub(super) fn allows_preview(&self, feedback: &Self) -> bool {
        let writes = &feedback.changed;
        if self.changed.overlaps(writes) || self.reads.overlaps(writes) {
            return false;
        }
        let Publication::Feedback(Some(id)) = feedback.publication else {
            return matches!(self.publication, Publication::Video(_)) || self.replayable();
        };
        match self.publication {
            Publication::Page {
                generation,
                stage: PageStage::Open(region),
                ..
            } if generation == id => writes.iter().all(|r| r.intersect(region).is_none()),
            _ => false,
        }
    }

    pub(super) fn replaces(&self, earlier: &Self) -> bool {
        use Publication::*;
        if self.dependent() || self.changed.is_empty() {
            return false;
        }
        if earlier.linked || !earlier.reads.is_empty() {
            return false;
        }
        match (self.publication, earlier.publication) {
            (Direct | Video(_), Direct | Feedback(None)) => {}
            (Video(FrameKind::Intra), Video(_)) => {}
            _ => return false,
        }
        earlier
            .changed
            .iter()
            .all(|&rect| self.changed.covers(rect))
    }
}
