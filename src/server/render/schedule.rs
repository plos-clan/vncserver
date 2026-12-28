use std::io::{self, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep_until;

use super::{Capture, Renderer};
use crate::encoding::{PixelFormat, Selection, VideoBudget, VideoCost};
use crate::rect::Rect;
use crate::server::datagram::{self, DeliveryRoute, Media, Path, Traffic};
use crate::server::delivery::{Budget, Delivery, Flow, SEND_INTERVAL, Transport};
use crate::server::framebuffer::{DamageQueue, Framebuffer, Interaction};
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
    direct: Option<Transport>,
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

#[derive(Clone, Copy, Default)]
pub(super) enum Wait {
    #[default]
    Request,
    Changes(Rect),
    Credit(Option<Instant>),
    Media,
}

impl Wait {
    fn deadline(self, media: &Media, renderer: &Renderer) -> Option<Instant> {
        let due = match self {
            Wait::Changes(viewport) => renderer.delta.deadline(viewport),
            Wait::Credit(until) => until,
            _ => None,
        };
        due.into_iter().chain(media.expiry()).min()
    }
}

pub(in crate::server) struct Rendering {
    framebuffer: Framebuffer,
    pending: Mutex<Pending>,
    pub delivery: Mutex<Delivery>,
    pub media: Mutex<Media>,
    pub credit: Notify,
    pub packets: Notify,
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
            packets: Notify::new(),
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
                pending.direct = direct.then(transport);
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

    pub async fn pace(&self) -> ! {
        loop {
            let due = self.media.lock().unwrap().transmit();
            if let Some(due) = due {
                tokio::select! {
                    () = sleep_until(due.into()) => {}
                    () = self.packets.notified() => {}
                }
                continue;
            }
            self.credit.notify_one();
            self.packets.notified().await;
        }
    }

    pub async fn changed(&self, renderer: &mut Renderer) {
        let changes = matches!(renderer.wait, Wait::Changes(_));
        if changes && renderer.page.is_some() {
            return;
        }
        let deadline = {
            let media = self.media.lock().unwrap();
            if matches!(renderer.wait, Wait::Media) && !media.pending() {
                return;
            }
            renderer.wait.deadline(&media, renderer)
        };
        let timer = sleep_until(deadline.unwrap_or_else(Instant::now).into());
        tokio::select! {
            () = self.damage.wake.notified() => {}
            () = self.credit.notified() => {}
            () = self.damage.notify.notified(), if changes => {}
            () = timer, if deadline.is_some() => {}
        }
    }

    pub async fn run(self: Arc<Self>, mut job: Box<Renderer>) -> Result<Box<Renderer>> {
        let permits = VideoBudget::parallelism(job.bounds.area(), *super::WORKERS);
        let workers = self.workers.clone();
        let permit = workers.acquire_many_owned(permits.into()).await.unwrap();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            job.advance(&self)?;
            Ok(job)
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) struct Plan {
    pub viewport: Rect,
    pub requested: Option<Rect>,
    pub refresh: Option<Rect>,
    pub budget: Option<Budget>,
    pub path: Path,
    pub native: bool,
    pub feedback: Option<Rect>,
}

pub(super) struct Limits {
    pub motion: usize,
    pub page: usize,
}

impl Plan {
    pub(super) fn limits(&self, refresh: usize) -> Limits {
        let Some(link) = self.budget else {
            return Limits {
                motion: refresh,
                page: refresh,
            };
        };
        match self.path {
            Path::Ordered => Limits {
                motion: refresh,
                page: refresh.min(link.burst()),
            },
            Path::Media(channel) => Limits {
                motion: refresh.min(channel.key_bytes),
                page: refresh.min(channel.page_bytes),
            },
            Path::Limited(credit) => {
                let bytes = credit.min(refresh);
                Limits {
                    motion: bytes,
                    page: bytes,
                }
            }
        }
    }

    pub(super) fn video_limit(&self, demand: VideoCost, page: usize) -> usize {
        let burst = self.budget.map_or(page, |link| link.burst());
        let reserve = demand.bytes.saturating_add(page.min(demand.bytes));
        let allowance = page.max(reserve).max(burst);
        match self.path {
            Path::Limited(credit) => credit.min(allowance),
            Path::Media(channel) if channel.ordered => allowance,
            Path::Media(channel) => channel.key_bytes.min(allowance),
            Path::Ordered => allowance,
        }
    }

    pub(super) fn horizon(&self) -> Duration {
        let Some(budget) = self.budget else {
            return SEND_INTERVAL;
        };
        let frames = budget.capacity as f64 / budget.bytes.max(1) as f64;
        SEND_INTERVAL.mul_f64(frames.clamp(1.0, 4.0))
    }

    pub(super) fn completion(&self, bytes: usize, work: Duration) -> Duration {
        if let Path::Media(link) = self.path {
            return link.completion(bytes, work);
        }
        let Some(budget) = self.budget else {
            return work;
        };
        let frames = bytes as f64 / budget.bytes.max(1) as f64;
        work + SEND_INTERVAL.mul_f64(frames)
    }
}

impl Renderer {
    pub(super) fn snapshot(&mut self, source: &Rendering) -> Result<()> {
        let frame = source.framebuffer.blocking_read();
        let Some(plan) = self.plan(source, frame.bounds)? else {
            return Ok(());
        };
        if !matches!(plan.path, Path::Media(_)) {
            let discarded = source.media.lock().unwrap().discard();
            if let Some(region) = discarded {
                self.recover(region, &source.damage);
            }
        }
        if let Some(rect) = plan.feedback {
            frame.copy_regions(&[rect], &mut self.feedback);
            drop(frame);
            return self.respond(rect, &plan, &source.damage);
        }
        let capture = if let Some(page) = self
            .page
            .as_ref()
            .filter(|p| self.keep(p, &plan, &source.damage))
        {
            page.scope.capture
        } else {
            let job = self.capture(&source.damage, &plan);
            if job == Capture::Repair {
                self.pixels.shared = None;
                frame.copy_regions(&self.regions, &mut self.pixels.packed);
            } else {
                frame.snapshot(&self.regions, &mut self.pixels);
            }
            job
        };
        drop(frame);
        if !self.regions.is_empty() {
            self.render(&plan, capture, &source.damage)?;
        }
        if self.page.is_none() {
            self.pixels.shared = None;
        }
        if self.output.is_empty()
            && self.transmission.is_none()
            && let Some(requested) = plan.requested
        {
            source.pending.lock().unwrap().request(requested, true);
            self.wait = Wait::Changes(plan.viewport);
        }
        Ok(())
    }

    fn plan(&mut self, source: &Rendering, bounds: Rect) -> Result<Option<Plan>> {
        self.wait = Wait::Request;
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
        let direct = pending.direct.take();
        let native = direct.as_ref().is_some_and(Transport::responsive);
        let incremental = pending.refresh.is_none();
        let budget = direct
            .filter(|_| incremental || self.encoder.pages)
            .and_then(|sample| Budget::on_demand(sample, incremental));
        let mut plan = Plan {
            viewport,
            requested: pending.request,
            refresh: pending.refresh.and_then(|rect| rect.intersect(bounds)),
            budget,
            path: Path::Ordered,
            feedback: None,
            native,
        };
        if matches!(pending.continuous, Continuous::Active(_)) {
            self.wait = Wait::Changes(viewport);
            if incremental && !self.admit(source, &mut plan) {
                return Ok(None);
            }
        }
        pending.request = None;
        pending.refresh = None;
        Ok(Some(plan))
    }

    fn admit(&mut self, source: &Rendering, plan: &mut Plan) -> bool {
        let changes = source.damage.pending(plan.viewport);
        let video = self
            .encoder
            .video
            .as_ref()
            .zip(changes)
            .filter(|_| self.page.is_none())
            .and_then(|(codec, region)| codec.demand(region));
        let delivery = source.delivery.lock().unwrap();
        let mut media = source.media.lock().unwrap();
        let independent = self.encoder.independent() && plan.requested.is_none();
        if independent && self.encoder.pages {
            let repair = self.delta.deadline(plan.viewport);
            let traffic = if repair.is_some() && changes.is_none() {
                Traffic::Repair
            } else if let Some(cost) = video {
                Traffic::Video(cost)
            } else if self.page.is_some() {
                Traffic::Bulk
            } else {
                Traffic::Interactive
            };
            match media.route(&delivery, traffic) {
                DeliveryRoute::Draining(until) => {
                    self.wait = Wait::Credit(Some(until));
                    return false;
                }
                DeliveryRoute::Ready(path) => plan.path = path,
            }
        }
        let (blocked, room) = match plan.path {
            Path::Media(channel) => {
                plan.native = delivery.low_delay() && media.responsive();
                plan.budget = Some(channel.budget);
                let overlap = video.is_some_and(|cost| media.can_pipeline(cost));
                let blocked = (media.pending() && !overlap).then_some(Wait::Media);
                (blocked, media.feedback_window())
            }
            Path::Ordered | Path::Limited(_) => {
                plan.native = delivery.low_delay();
                plan.budget = delivery.budget(video);
                let blocked = plan.budget.is_none().then_some(Wait::Credit(None));
                let room = delivery
                    .feedback_window()
                    .saturating_sub(ServerReply::PROBE_BYTES);
                (blocked, room)
            }
        };
        drop(media);
        drop(delivery);
        if independent {
            self.prioritize(&source.damage, plan, room);
        }
        if plan.feedback.is_some() {
            self.flow = Flow::Feedback;
        } else if let Some(reason) = blocked {
            self.wait = reason;
            return false;
        } else {
            self.flow = Flow::Stream;
        }
        true
    }

    fn configure(&mut self, pending: &mut Pending, damage: &DamageQueue) {
        if pending.format.is_none() && pending.encodings.is_none() {
            return;
        }
        self.cancel_page(damage);
        self.encoder.invalidate(self.bounds);
        self.delta.invalidate();
        damage.add(self.bounds);
        let encodings = pending.encodings.take();
        self.encoder.configure(pending.format.take(), encodings);
    }
}
