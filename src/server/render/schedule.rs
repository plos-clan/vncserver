use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, Semaphore};

use super::Renderer;
use crate::encoding::PixelFormat;
use crate::rect::Rect;
use crate::server::datagram::{self, DeliveryRoute, Media};
use crate::server::delivery::{Budget, Delivery, Flow, Transport};
use crate::server::framebuffer::{Capture, DamageQueue, Framebuffer, Interaction};
use crate::server::motion::CONTINUITY;
use crate::server::protocol::{
    DisplayCommand, ENCODING_CONTINUOUS_UPDATES, ENCODING_DESKTOP_SIZE, ENCODING_FENCE, ServerFence,
};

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
    encodings: Option<Vec<i32>>,
    request: Option<Rect>,
    direct: Option<Budget>,
    refresh: Option<Rect>,
    continuous: Continuous,
    supports_resize: bool,
    fence_announced: bool,
    end_updates: u64,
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

    fn subscribe(&mut self, enabled: bool, region: Rect) -> io::Result<()> {
        if matches!(self.continuous, Continuous::Unsupported) {
            let kind = io::ErrorKind::InvalidData;
            return Err(io::Error::new(kind, "continuous updates not negotiated"));
        }
        self.continuous = if enabled {
            Continuous::Active(region)
        } else {
            self.end_updates += 1;
            Continuous::Paused
        };
        Ok(())
    }

    fn select(&mut self, encodings: Vec<i32>) -> bool {
        let fence = encodings.contains(&ENCODING_FENCE);
        let announce = fence && !self.fence_announced;
        self.fence_announced |= fence;
        let continuous = fence && encodings.contains(&ENCODING_CONTINUOUS_UPDATES);
        if !continuous {
            self.continuous = Continuous::Unsupported;
        } else if matches!(self.continuous, Continuous::Unsupported) {
            self.continuous = Continuous::Paused;
            self.end_updates += 1;
        }
        self.supports_resize = encodings.contains(&ENCODING_DESKTOP_SIZE);
        self.encodings = Some(encodings);
        announce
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

    pub fn acknowledge(&self, end: u64, transport: impl FnOnce() -> Transport) {
        let confirmed = self.delivery.lock().unwrap().acknowledge(end, transport);
        if confirmed {
            self.credit.notify_one();
        }
    }

    pub fn receive(
        &self,
        command: DisplayCommand,
        transport: impl FnOnce() -> Transport,
    ) -> io::Result<Option<ServerFence>> {
        let mut pending = self.pending.lock().expect("client control");
        let mut announce_fence = false;
        match command {
            DisplayCommand::SetPixelFormat(format) => {
                pending.format = Some(format);
            }
            DisplayCommand::SetEncodings(encodings) => {
                self.damage.cancel_feedback();
                announce_fence = pending.select(encodings);
            }
            DisplayCommand::UpdateRequest {
                incremental,
                region,
            } => {
                pending.request(region, incremental);
                let direct = !matches!(pending.continuous, Continuous::Active(_));
                pending.direct = direct
                    .then(transport)
                    .and_then(|sample| Budget::on_demand(sample, incremental));
            }
            DisplayCommand::ContinuousUpdates { enabled, region } => {
                pending.subscribe(enabled, region)?;
                if enabled {
                    self.delivery.lock().unwrap().subscribe(transport);
                }
                self.damage.cancel_feedback();
            }
        }
        drop(pending);
        self.damage.wake.notify_one();
        Ok(announce_fence.then_some(ServerFence::Advertise))
    }

    fn schedule(&self, renderer: &Renderer) -> Schedule {
        let pending = self.pending.lock().unwrap();
        let delivery = self.delivery.lock().unwrap();
        let interested = match pending.continuous {
            Continuous::Active(_) if pending.refresh.is_none() => delivery.budget().is_some(),
            _ => pending.request.is_some(),
        };
        let media = self.media.lock().unwrap();
        let route = media.route(renderer.encoder.independent(), delivery.drained());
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
                () = tokio::time::sleep_until(due.into()) => {}
            }
        }
        let schedule = self.schedule(renderer);
        let timer = schedule.deadline.unwrap_or_else(Instant::now);
        tokio::select! {
            () = self.damage.wake.notified() => {}
            () = self.credit.notified() => {}
            () = self.damage.notify.notified(), if schedule.damage => {}
            () = tokio::time::sleep_until(timer.into()), if schedule.deadline.is_some() => {}
        }
    }

    pub async fn run(self: &Arc<Self>, mut renderer: Box<Renderer>) -> io::Result<Box<Renderer>> {
        let permit = self.workers.clone().acquire_owned().await.unwrap();
        let source = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            renderer.advance(&source)?;
            Ok(renderer)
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
    pub(super) fn snapshot(&mut self, source: &Rendering) -> io::Result<()> {
        let frame = source.framebuffer.blocking_read();
        let Some(plan) = self.take_plan(source, frame.bounds)? else {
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

    fn take_plan(&mut self, source: &Rendering, bounds: Rect) -> io::Result<Option<UpdatePlan>> {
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
        let route = media.route(self.encoder.independent(), delivery.drained());
        if matches!(route, DeliveryRoute::Media) {
            plan.datagram = budget.and_then(|link| media.plan(link.bytes));
        }
        plan.budget = plan.datagram.map(|channel| channel.budget).or(budget);
        let feedback = delivery.feedback_available();
        let blocked = matches!(route, DeliveryRoute::Draining(_)) || media.pending();
        drop(media);
        drop(delivery);
        if feedback && self.select_feedback(&source.damage, plan) {
            return Some(Flow::Feedback);
        }
        plan.budget.filter(|_| !blocked).map(|_| Flow::Stream)
    }

    fn select_feedback(&mut self, damage: &DamageQueue, plan: &mut UpdatePlan) -> bool {
        let active = self.encoder.video.iter().flat_map(|video| video.active());
        let minimum = self.encoder.minimum_batch();
        let room = plan.budget.map_or(minimum, |link| link.bytes);
        let selected = damage.feedback(plan.viewport, active, room);
        if selected.is_empty() {
            return false;
        }
        self.regions.clear();
        self.regions.extend(selected);
        plan.budget.get_or_insert(Budget {
            bytes: room,
            capacity: room,
        });
        true
    }

    fn configure(&mut self, pending: &mut Pending, damage: &DamageQueue) {
        self.end_updates = std::mem::take(&mut pending.end_updates);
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
        self.encoder
            .configure(pending.format.take(), encodings.as_deref());
    }
}
