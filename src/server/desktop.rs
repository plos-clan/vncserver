use bytes::{BufMut, Bytes, BytesMut};
use smallvec::{SmallVec, smallvec};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, broadcast, mpsc};

use super::damage::{Activity, DamageQueue, FrameChanges};
use super::update::Update;
use super::{CLIPBOARD_BYTES, ServerEvent};
use crate::frame::{Areas, BgraImage, Columns, MAX_DAMAGE, Merge, Rect, Rgba, Snapshot};

pub(super) type SharedSurface = Arc<RwLock<Surface>>;

#[derive(Default)]
pub(super) struct Surface {
    pub(super) frame: Option<Frame>,
    subscribers: Subscribers,
}

#[derive(Default)]
struct Subscribers(Vec<Weak<DamageQueue>>);

impl Subscribers {
    fn register(&mut self) -> Arc<DamageQueue> {
        self.0.retain(|slot| slot.strong_count() > 0);
        let queue = Arc::new(DamageQueue::default());
        self.0.push(Arc::downgrade(&queue));
        queue
    }

    fn broadcast(&mut self, send: impl Fn(&DamageQueue)) {
        self.0.retain(|slot| {
            let Some(queue) = slot.upgrade() else {
                return false;
            };
            send(&queue);
            true
        });
    }

    fn waiting_for_feedback(&self, now: Instant) -> bool {
        self.0
            .iter()
            .filter_map(Weak::upgrade)
            .any(|queue| queue.waiting_for_feedback(now))
    }
}

pub struct Desktop {
    pub events: mpsc::UnboundedReceiver<ServerEvent>,
    pub clipboard: ClipboardSender,
    pub(super) surface: SharedSurface,
}

impl Desktop {
    pub fn suspend(&mut self) {
        let mut surface = self.surface.blocking_write();
        if surface.frame.take().is_some() {
            surface.subscribers.broadcast(DamageQueue::reset);
        }
    }

    pub fn publish(&mut self, image: BgraImage<'_>, damage: &[Rect]) {
        let mut surface = self.surface.blocking_write();
        let Surface { frame, subscribers } = &mut *surface;
        let Some(current) = frame.as_mut().filter(|f| f.bounds == image.bounds) else {
            *frame = Some(Frame::new(image));
            subscribers.broadcast(DamageQueue::reset);
            return;
        };
        let now = Instant::now();
        let interactive = subscribers.waiting_for_feedback(now);
        if let Some(change) = current.update(image, damage, interactive, now) {
            subscribers.broadcast(|queue| queue.publish(change));
        }
    }
}

#[derive(Clone)]
pub struct ClipboardSender(pub(super) broadcast::Sender<Bytes>);

impl ClipboardSender {
    pub fn send(&self, text: &str) {
        if self.0.receiver_count() == 0 || text.len() > CLIPBOARD_BYTES {
            return;
        }
        let mut packet = BytesMut::with_capacity(8 + text.len());
        packet.extend_from_slice(&[3, 0, 0, 0]);
        packet.put_u32(text.len() as u32);
        packet.extend_from_slice(text.as_bytes());
        let _ = self.0.send(packet.freeze());
    }
}

pub(super) struct Subscription {
    pub(super) surface: SharedSurface,
    pub(super) damage: Arc<DamageQueue>,
}

impl Subscription {
    pub(super) async fn open(source: &SharedSurface) -> (Rect, Self) {
        let mut screen = source.write().await;
        let damage = screen.subscribers.register();
        let bounds = loop {
            if let Some(frame) = &screen.frame {
                break frame.bounds;
            }
            drop(screen);
            damage.notify.notified().await;
            screen = source.write().await;
        };
        damage.restore(&[bounds]);
        let surface = source.clone();
        (bounds, Self { surface, damage })
    }
}

pub(super) struct Frame {
    pixels: Arc<Vec<Rgba>>,
    spare: Option<Arc<Vec<Rgba>>>,
    stale: Areas,
    pub(super) bounds: Rect,
    changes: Vec<Rect>,
    last_change: Option<(Instant, Rect)>,
}

impl Frame {
    const MOTION_GAP: Duration = Duration::from_millis(160);

    fn new(image: BgraImage<'_>) -> Self {
        let bounds = image.bounds;
        Self {
            pixels: Arc::new(image.into_rgba()),
            spare: None,
            stale: Areas::new(),
            bounds,
            changes: Vec::new(),
            last_change: None,
        }
    }

    fn rotate(&mut self, region: Rect) {
        let current = match self.spare.as_mut().and_then(Arc::get_mut) {
            Some(pixels) => pixels,
            None => {
                self.stale.clear();
                self.stale.push(self.bounds);
                let next = Arc::new(vec![[0; 4]; self.bounds.area()]);
                Arc::get_mut(self.spare.insert(next)).unwrap()
            }
        };
        let pitch = usize::from(self.bounds.width);
        let mut restore = |area: Rect| {
            let start = usize::from(area.y) * pitch + usize::from(area.x);
            let width = usize::from(area.width);
            if width == pitch {
                let range = start..start + area.area();
                current[range.clone()].copy_from_slice(&self.pixels[range]);
                return;
            }
            let rows = current[start..].chunks_mut(pitch);
            let source = self.pixels[start..].chunks(pitch);
            for (dst, src) in rows.zip(source).take(usize::from(area.height)) {
                dst[..width].copy_from_slice(&src[..width]);
            }
        };
        for area in self.stale.drain(..) {
            if let Some(overlap) = area.intersect(region) {
                area.without(overlap).for_each(&mut restore);
            } else {
                restore(area);
            }
        }
        std::mem::swap(&mut self.pixels, self.spare.as_mut().unwrap());
    }

    fn copy_region(&mut self, image: &BgraImage<'_>, rect: Rect, interactive: bool) {
        let (pixels, reference) = match Arc::get_mut(&mut self.pixels) {
            Some(current) => (current, None),
            None => {
                self.rotate(rect);
                let current = Arc::get_mut(&mut self.pixels).unwrap();
                (current, self.spare.as_ref().map(|v| v.as_slice()))
            }
        };
        let rows = image.rows(rect, pixels, reference);
        let width = usize::from(rect.width);
        if interactive && width > Columns::LANES {
            let count = width.div_ceil(Columns::LANES);
            let mut bands: SmallVec<[Option<Rect>; 128]> = smallvec![None; count];
            for row in rows {
                row.columns(&mut bands);
            }
            for group in bands.split(Option::is_none) {
                let bounds = group.iter().flatten().copied().reduce(Rect::union);
                self.changes.extend(bounds);
            }
            return;
        }
        let mut changed: Option<Rect> = None;
        for row in rows {
            if let Some(line) = row.copy() {
                changed = Some(changed.map_or(line, |rect| rect.union(line)));
            } else if self.changes.len() < MAX_DAMAGE {
                self.changes.extend(changed.take());
            }
        }
        self.changes.extend(changed);
    }

    fn update(
        &mut self,
        image: BgraImage<'_>,
        damage: &[Rect],
        interactive: bool,
        now: Instant,
    ) -> Option<FrameChanges<'_>> {
        self.changes.clear();
        let bounds = self.bounds;
        for rect in damage.iter().filter_map(|r| r.intersect(bounds)) {
            self.copy_region(&image, rect, interactive);
        }
        let bounds = self.changes.iter().copied().reduce(Rect::union)?;
        if self.spare.is_some() {
            self.stale.record_damage(&self.changes);
        }
        let last = self.last_change.replace((now, bounds));
        let previous = last.filter(|(time, _)| now - *time <= Self::MOTION_GAP);
        let previous = previous.map(|(_, rect)| rect);
        Some(FrameChanges {
            changes: &self.changes,
            activity: Activity { at: now, previous },
        })
    }

    pub(super) fn snapshot(&self, kind: Update, regions: &[Rect], output: &mut Snapshot) {
        if kind != Update::Repair
            && let [area] = regions
            && area.area() >= self.bounds.area().div_ceil(2)
        {
            output.share(&self.pixels, self.bounds.width);
            return;
        }
        self.append_regions(regions, output.reset());
    }

    pub(super) fn append_regions(&self, regions: &[Rect], output: &mut Vec<Rgba>) {
        let size: usize = regions.iter().map(|rect| rect.area()).sum();
        output.reserve(size);
        let bounds = self.bounds;
        let stride = usize::from(bounds.width);
        for &rect in regions {
            debug_assert_eq!(rect.intersect(bounds), Some(rect));
            let width = usize::from(rect.width);
            let start = usize::from(rect.y) * stride + usize::from(rect.x);
            let source = &self.pixels[start..];
            if width == stride {
                output.extend_from_slice(&source[..rect.area()]);
                continue;
            }
            for row in source.chunks(stride).take(usize::from(rect.height)) {
                output.extend_from_slice(&row[..width]);
            }
        }
    }
}
