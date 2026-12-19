use std::io::{self, Result};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep_until;

use super::Renderer;
use crate::encoding::{PixelFormat, Selection};
use crate::rect::Rect;
use crate::server::datagram::{self, DeliveryRoute, Media};
use crate::server::delivery::{Budget, Delivery, Flow, Transport};
use crate::server::framebuffer::{Capture, DamageQueue, Framebuffer, Interaction};
use crate::server::motion::CONTINUITY;
use crate::server::protocol::{Capabilities, DisplayCommand, ServerReply};

#[derive(Clone, Copy, Default)]
enum Continuous {
    #[default]
    Unsupported,
    Paused,
    Active(Rect),
}

#[derive(Default)]
struct Pending {
    format: Option<PixelFormat>,
    encodings: Option<Selection>,
    request: Option<Rect>,
    direct: Option<Budget>,
    refresh: Option<Rect>,
    continuous: Continuous,
    supports_resize: bool,
    fence_announced: bool,
}

impl Pending {
    fn viewport(&self) -> Option<Rect> {
        self.request.or(match self.continuous {
            Continuous::Active(region) => Some(region),
            _ => None,
        })
    }

    fn request(&mut self, region: Rect, incremental: bool) {
        let bounds = Rect::new(0, 0, u16::MAX, u16::MAX);
        let Some(region) = region.intersect(bounds) else {
            return;
        };
        let merge = |old: Option<Rect>| Some(old.map_or(region, |r| r.union(region)));
        self.request = merge(self.request);
        if !incremental {
            self.refresh = merge(self.refresh);
        }
    }

    fn subscribe(
        &mut self,
        enabled: bool,
        region: Rect,
        start: impl FnOnce(),
    ) -> Result<Option<ServerReply>> {
        if matches!(self.continuous, Continuous::Unsupported) {
            let kind = io::ErrorKind::InvalidData;
            return Err(io::Error::new(kind, "continuous updates not negotiated"));
        }
        if !enabled {
            self.continuous = Continuous::Paused;
            return Ok(Some(ServerReply::End));
        }
        self.continuous = Continuous::Active(region);
        start();
        Ok(None)
    }

    fn select(
        &mut self,
        caps: Capabilities,
        offer: Option<[u8; datagram::OFFER_BYTES]>,
    ) -> Option<ServerReply> {
        let probe = caps.fence && !self.fence_announced;
        self.fence_announced |= caps.fence;
        let first = matches!(self.continuous, Continuous::Unsupported);
        let continuous = caps.continuous && first;
        if !caps.continuous {
            self.continuous = Continuous::Unsupported;
        } else if continuous {
            self.continuous = Continuous::Paused;
        }
        self.supports_resize = caps.resize;
        self.encodings = Some(caps.pixels);
        if !probe && !continuous && offer.is_none() {
            return None;
        }
        Some(ServerReply::Announce {
            offer,
            probe,
            continuous,
        })
    }
}

struct Schedule {
    damage: bool,
    deadline: Option<Instant>,
}

pub(in crate::server) struct Rendering {
    framebuffer: Framebuffer,
    pending: Mutex<Pending>,
    pub delivery: Mutex<Delivery>,
    pub media: Mutex<Media>,
    pub credit: Notify,
    pub(super) damage: Arc<DamageQueue>,
    workers: Arc<Semaphore>,
}

impl Rendering {
    pub fn new(
        framebuffer: Framebuffer,
        workers: Arc<Semaphore>,
        damage: Arc<DamageQueue>,
        delivery: Delivery,
    ) -> Arc<Self> {
        let rendering = Self {
            framebuffer,
            pending: Mutex::default(),
            delivery: Mutex::new(delivery),
            media: Mutex::default(),
            credit: Notify::new(),
            damage,
            workers,
        };
        Arc::new(rendering)
    }

    pub fn interact(&self, focus: Interaction) {
        let pending = self.pending.lock().unwrap();
        if !matches!(pending.continuous, Continuous::Active(_)) {
            return;
        }
        let horizon = self.delivery.lock().unwrap().horizon();
        drop(pending);
        self.damage.interact(focus, horizon);
    }

    pub fn receipt(&self, sequence: u64, loss: u8) {
        let wake = self.media.lock().unwrap().receipt(sequence, loss);
        if wake {
            self.credit.notify_one();
        }
    }

    pub fn acknowledge(&self, end: u64, transport: impl FnOnce() -> Transport) {
        let confirmed = self.delivery.lock().unwrap().acknowledge(end, transport);
        if confirmed {
            self.credit.notify_one();
        }
    }

    pub fn receive(
        &self,
        command: DisplayCommand,
        offer: Option<[u8; datagram::OFFER_BYTES]>,
        transport: impl FnOnce() -> Transport,
    ) -> Result<Option<ServerReply>> {
        let mut pending = self.pending.lock().expect("client control");
        use DisplayCommand::*;
        let reply = match command {
            SetPixelFormat(format) => {
                pending.format = Some(format);
                None
            }
            SetEncodings(encodings) => {
                self.damage.cancel_feedback();
                pending.select(encodings, offer)
            }
            UpdateRequest {
                incremental,
                region,
            } => {
                pending.request(region, incremental);
                let direct = !matches!(pending.continuous, Continuous::Active(_));
                let sample = direct.then(transport);
                pending.direct = sample.and_then(|s| Budget::on_demand(s, incremental));
                None
            }
            ContinuousUpdates { enabled, region } => {
                let start = || self.delivery.lock().unwrap().subscribe(transport);
                let reply = pending.subscribe(enabled, region, start)?;
                self.damage.cancel_feedback();
                reply
            }
        };
        drop(pending);
        self.damage.wake.notify_one();
        Ok(reply)
    }

    fn schedule(&self, renderer: &Renderer) -> Schedule {
        let pending = self.pending.lock().unwrap();
        let delivery = self.delivery.lock().unwrap();
        let streaming = matches!(pending.continuous, Continuous::Active(_));
        let interested = if streaming && pending.refresh.is_none() {
            delivery.budget().is_some()
        } else {
            pending.request.is_some()
        };
        let media = self.media.lock().unwrap();
        let route = media.route(
            renderer.encoder.independent() && renderer.encoder.pages,
            delivery.drained(),
        );
        let handoff = match route {
            DeliveryRoute::Draining(until) if interested && pending.request.is_none() => {
                Some(until)
            }
            _ => None,
        };
        let damage = interested && handoff.is_none() && !media.pending();
        let video = renderer.encoder.video.as_ref();
        let viewport = pending.viewport().filter(|_| damage);
        let repair = viewport.and_then(|rect| video?.oldest(rect));
        let repair = repair.map(|at| at + CONTINUITY);
        let deadlines = [media.expiry(), handoff, repair];
        Schedule {
            damage,
            deadline: deadlines.into_iter().flatten().min(),
        }
    }

    pub async fn changed(&self, renderer: &Renderer) {
        loop {
            let next = self.media.lock().unwrap().transmit();
            let Some(due) = next else {
                break;
            };
            tokio::select! {
                () = self.damage.wake.notified() => return,
                () = self.credit.notified() => return,
                () = sleep_until(due.into()) => {}
            }
        }
        let schedule = self.schedule(renderer);
        let deadline = schedule.deadline;
        let timer = sleep_until(deadline.unwrap_or_else(Instant::now).into());
        tokio::select! {
            () = self.damage.wake.notified() => {}
            () = self.credit.notified() => {}
            () = self.damage.notify.notified(), if schedule.damage => {}
            () = timer, if deadline.is_some() => {}
        }
    }

    pub async fn run(self: Arc<Self>, mut job: Box<Renderer>) -> Result<Box<Renderer>> {
        let permit = self.workers.clone().acquire_owned().await.unwrap();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            job.advance(&self)?;
            Ok(job)
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) struct UpdatePlan {
    pub viewport: Rect,
    pub requested: Option<Rect>,
    pub refresh: Option<Rect>,
    pub budget: Option<Budget>,
    pub datagram: Option<datagram::Plan>,
}

impl Renderer {
    pub(super) fn snapshot(&mut self, source: &Rendering) -> Result<()> {
        let frame = source.framebuffer.blocking_read();
        let Some(plan) = self.plan(source, frame.bounds)? else {
            return Ok(());
        };
        if plan.datagram.is_none() {
            let discarded = source.media.lock().unwrap().discard();
            if let Some(region) = discarded {
                self.recover(region, &source.damage);
            }
        }
        let capture = self.capture(&source.damage, &plan);
        if capture != Capture::Page {
            frame.copy_regions(&self.regions, &mut self.pixels);
        }
        drop(frame);
        if !self.regions.is_empty() {
            self.prepare_frame(&plan, capture, &source.damage)?;
        }
        if self.output.is_empty()
            && self.transmission.is_none()
            && let Some(requested) = plan.requested
        {
            source.pending.lock().unwrap().request(requested, true);
        }
        Ok(())
    }

    fn plan(&mut self, source: &Rendering, bounds: Rect) -> Result<Option<UpdatePlan>> {
        let mut pending = source.pending.lock().expect("client control");
        self.configure(&mut pending, &source.damage);
        let Some(region) = pending.viewport() else {
            return Ok(None);
        };
        if self.bounds != bounds {
            if !pending.supports_resize {
                return Err(io::Error::other("desktop resize not negotiated"));
            }
            pending.request = None;
            pending.refresh = None;
            self.resize(bounds);
            return Ok(None);
        }
        let Some(viewport) = region.intersect(bounds) else {
            return Ok(None);
        };
        let mut plan = UpdatePlan {
            viewport,
            requested: pending.request,
            refresh: pending.refresh.and_then(|rect| rect.intersect(bounds)),
            budget: pending.direct,
            datagram: None,
        };
        let streaming = matches!(pending.continuous, Continuous::Active(_));
        if streaming && pending.refresh.is_none() {
            let Some(flow) = self.reserve(source, &mut plan) else {
                return Ok(None);
            };
            self.flow = flow;
        }
        pending.request = None;
        pending.refresh = None;
        Ok(Some(plan))
    }

    fn reserve(&mut self, source: &Rendering, plan: &mut UpdatePlan) -> Option<Flow> {
        let delivery = source.delivery.lock().unwrap();
        let budget = delivery.budget();
        if plan.requested.is_some() {
            plan.budget = budget;
            return budget.map(|_| Flow::Stream);
        }
        let mut media = source.media.lock().unwrap();
        let route = media.route(
            self.encoder.independent() && self.encoder.pages,
            delivery.drained(),
        );
        if matches!(route, DeliveryRoute::Media) {
            plan.datagram = budget.and_then(|link| media.plan(link.bytes));
        }
        plan.budget = plan.datagram.map(|channel| channel.budget).or(budget);
        let feedback = delivery
            .feedback_window()
            .checked_sub(ServerReply::PROBE_BYTES);
        let draining = matches!(route, DeliveryRoute::Draining(_));
        let blocked = draining || media.pending();
        drop(media);
        drop(delivery);
        if !draining
            && let Some(room) = feedback
            && self.select_feedback(&source.damage, plan, room)
        {
            return Some(Flow::Feedback);
        }
        plan.budget.filter(|_| !blocked).map(|_| Flow::Stream)
    }

    fn select_feedback(
        &mut self,
        damage: &DamageQueue,
        plan: &mut UpdatePlan,
        reserve: usize,
    ) -> bool {
        let room = plan.budget.map_or(reserve, |link| link.bytes.min(reserve));
        if !self.encoder.independent() || room < self.encoder.minimum_batch() {
            return false;
        }
        if self
            .page
            .as_ref()
            .is_some_and(|page| page.continues(plan, damage))
        {
            return false;
        }
        let Some(selected) = damage.feedback(plan.viewport, room) else {
            return false;
        };
        self.cancel_page(damage);
        self.regions.clear();
        self.regions.push(selected);
        plan.budget = Some(Budget {
            bytes: room,
            capacity: room,
        });
        true
    }

    fn configure(&mut self, pending: &mut Pending, damage: &DamageQueue) {
        if pending.format.is_none() && pending.encodings.is_none() {
            return;
        }
        self.cancel_page(damage);
        self.delta.invalidate();
        if let Some(video) = &mut self.encoder.video {
            video.restore(Instant::now(), self.bounds, |rect| {
                damage.add(rect);
                true
            });
        }
        let encodings = pending.encodings.take();
        self.encoder.configure(pending.format.take(), encodings);
    }
}
