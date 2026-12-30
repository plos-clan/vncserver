use std::io::{self, Result};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep_until;

use super::{Plan, Renderer};
use crate::encoding::{PixelFormat, Selection, VideoBudget};
use crate::frame::Rect;
use crate::server::damage::{DamageQueue, Interaction};
use crate::server::datagram::{self, DeliveryRoute, Media, Path, Traffic};
use crate::server::delivery::{Budget, Delivery, Flow, Transport};
use crate::server::delta::Delta;
use crate::server::desktop::Subscription;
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
    fn configure(&mut self, renderer: &mut Renderer, damage: &DamageQueue) {
        if self.format.is_none() && self.encodings.is_none() {
            return;
        }
        let bounds = renderer.scene.delta.bounds;
        renderer.reset(bounds);
        damage.restore(&[bounds]);
        renderer
            .writer
            .encoder
            .configure(self.format.take(), self.encodings.take());
    }

    fn viewport(&self) -> Option<Rect> {
        self.request.or(match self.continuous {
            Continuous::Active(region) => Some(region),
            _ => None,
        })
    }

    fn request(&mut self, region: Rect, incremental: bool) {
        if region.area() == 0 {
            return;
        }
        let merge = |old: Option<Rect>| Some(old.map_or(region, |r| r.union(region)));
        self.request = merge(self.request);
        if !incremental {
            self.refresh = merge(self.refresh);
        }
    }

    fn resize(&mut self, renderer: &mut Renderer, bounds: Rect) -> Result<()> {
        if !self.supports_resize {
            return Err(io::Error::other("desktop resize not negotiated"));
        }
        self.request = None;
        self.refresh = None;
        self.direct = None;
        renderer.resize(bounds);
        if matches!(self.continuous, Continuous::Active(_)) {
            self.continuous = Continuous::Paused;
            let end = ServerReply::END_CONTINUOUS;
            renderer.writer.output.extend_from_slice(&[end]);
        }
        Ok(())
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
    Screen,
    Changes(Rect),
    Credit(Option<Instant>),
    Media,
}

impl Wait {
    fn deadline(self, media: &Media, delta: &Delta) -> Option<Instant> {
        let due = match self {
            Wait::Changes(viewport) => delta.deadline(viewport),
            Wait::Credit(until) => until,
            _ => None,
        };
        due.into_iter().chain(media.expiry()).min()
    }
}

pub(in crate::server) struct Scheduler {
    source: Subscription,
    pending: Mutex<Pending>,
    pub(in crate::server) delivery: Mutex<Delivery>,
    pub(in crate::server) media: Mutex<Media>,
    pub(in crate::server) credit: Notify,
    pub(in crate::server) packets: Notify,
    workers: Arc<Semaphore>,
}

impl Scheduler {
    pub(in crate::server) fn new(
        source: Subscription,
        workers: Arc<Semaphore>,
        delivery: Delivery,
    ) -> Arc<Self> {
        let scheduler = Self {
            source,
            pending: Mutex::default(),
            delivery: Mutex::new(delivery),
            media: Mutex::default(),
            credit: Notify::new(),
            packets: Notify::new(),
            workers,
        };
        Arc::new(scheduler)
    }

    pub(in crate::server) fn interact(&self, focus: Interaction) {
        let pending = self.pending.lock().unwrap();
        if !matches!(pending.continuous, Continuous::Active(_)) {
            return;
        }
        let horizon = self.delivery.lock().unwrap().horizon();
        drop(pending);
        self.source.damage.interact(focus, horizon);
    }

    pub(in crate::server) fn receipt(&self, sequence: u64, loss: u8) {
        let wake = self.media.lock().unwrap().receipt(sequence, loss);
        if wake {
            self.credit.notify_one();
        }
    }

    pub(in crate::server) fn ack(&self, end: u64, sample: impl FnOnce() -> Transport) {
        let confirmed = self.delivery.lock().unwrap().ack(end, sample);
        if confirmed {
            self.credit.notify_one();
        }
    }

    pub(in crate::server) fn receive(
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
                self.source.damage.cancel_feedback();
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
                self.source.damage.cancel_feedback();
                reply
            }
        };
        drop(pending);
        self.source.damage.wake.notify_one();
        Ok(reply)
    }

    pub(in crate::server) async fn pace(&self) -> ! {
        loop {
            let due = self.media.lock().unwrap().transmit();
            let Some(due) = due else {
                self.credit.notify_one();
                self.packets.notified().await;
                continue;
            };
            tokio::select! {
                () = sleep_until(due.into()) => {}
                () = self.packets.notified() => {}
            }
        }
    }

    pub(in crate::server) async fn changed(&self, renderer: &mut Renderer) {
        if matches!(renderer.wait, Wait::Screen) {
            self.source.damage.notify.notified().await;
            return;
        }
        let changes = matches!(renderer.wait, Wait::Changes(_));
        if changes && renderer.writer.page.is_some() {
            return;
        }
        let deadline = {
            let media = self.media.lock().unwrap();
            if matches!(renderer.wait, Wait::Media) && !media.pending() {
                return;
            }
            renderer.wait.deadline(&media, &renderer.scene.delta)
        };
        let timer = async {
            match deadline {
                Some(at) => sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = self.source.damage.wake.notified() => {}
            () = self.credit.notified() => {}
            () = self.source.damage.notify.notified(), if changes => {}
            () = timer => {}
        }
    }

    pub(in crate::server) async fn run(
        self: Arc<Self>,
        mut job: Box<Renderer>,
    ) -> Result<Box<Renderer>> {
        let area = job.scene.delta.bounds.area();
        let permits = VideoBudget::parallelism(area, *super::WORKERS);
        let workers = self.workers.clone();
        let permit = workers.acquire_many_owned(permits.into()).await.unwrap();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.advance(&mut job)?;
            Ok(job)
        })
        .await
        .map_err(io::Error::other)?
    }

    fn advance(&self, renderer: &mut Renderer) -> Result<()> {
        renderer.writer.output.clear();
        renderer.writer.flow = Flow::Direct;
        self.snapshot(renderer)?;
        if !renderer.writer.output.is_empty() {
            let lost = self.media.lock().unwrap().desktop();
            if let Some(lost) = lost {
                renderer.recover(lost, &self.source.damage);
            }
        }
        Ok(())
    }

    fn expire(&self, renderer: &mut Renderer) -> bool {
        let mut media = self.media.lock().unwrap();
        let writer = &mut renderer.writer;
        let expired = media.expire(&mut writer.output, writer.encoder.tile_limit());
        drop(media);
        if let Some(lost) = expired {
            renderer.recover(lost, &self.source.damage);
        }
        if renderer.writer.output.is_empty() {
            return false;
        }
        renderer.writer.flow = Flow::Stream;
        true
    }

    fn snapshot(&self, renderer: &mut Renderer) -> Result<()> {
        let damage = &self.source.damage;
        let screen = self.source.surface.blocking_read();
        let bounds = screen.frame.as_ref().map(|frame| frame.bounds);
        if damage.take_reset(bounds) {
            self.media.lock().unwrap().discard();
            renderer.reset(renderer.scene.delta.bounds);
        } else if self.expire(renderer) {
            return Ok(());
        }
        let Some(frame) = &screen.frame else {
            renderer.wait = Wait::Screen;
            return Ok(());
        };
        let Some(plan) = self.plan(renderer, frame.bounds)? else {
            return Ok(());
        };
        if !matches!(plan.path, Path::Media(_)) {
            let discarded = self.media.lock().unwrap().discard();
            if let Some(region) = discarded {
                renderer.recover(region, damage);
            }
        }
        if let Some(rect) = plan.feedback {
            renderer.feedback.clear();
            frame.append_regions(&[rect], &mut renderer.feedback);
            drop(screen);
            return renderer.respond(rect, &plan, damage);
        }
        let resume = plan.resume(&renderer.scene, &renderer.writer, damage);
        let capture = if let Some(capture) = resume {
            capture
        } else {
            let job = renderer.capture(damage, &plan);
            let scene = &mut renderer.scene;
            frame.snapshot(job, &scene.regions, &mut scene.pixels);
            job
        };
        drop(screen);
        if !renderer.scene.regions.is_empty() {
            renderer.render(&plan, capture, damage)?;
        }
        if renderer.writer.page.is_none() {
            renderer.scene.pixels.reset();
        }
        if renderer.writer.output.is_empty()
            && renderer.transmission.is_none()
            && let Some(requested) = plan.requested
        {
            self.pending.lock().unwrap().request(requested, true);
            renderer.wait = Wait::Changes(plan.viewport);
        }
        Ok(())
    }

    fn plan(&self, renderer: &mut Renderer, bounds: Rect) -> Result<Option<Plan>> {
        renderer.wait = Wait::Request;
        let mut pending = self.pending.lock().expect("client control");
        let Some(region) = pending.viewport() else {
            return Ok(None);
        };
        if renderer.scene.delta.bounds != bounds {
            pending.resize(renderer, bounds)?;
            return Ok(None);
        }
        pending.configure(renderer, &self.source.damage);
        let Some(viewport) = region.intersect(bounds) else {
            return Ok(None);
        };
        let direct = pending.direct.take();
        let native = direct.as_ref().is_some_and(Transport::responsive);
        let incremental = pending.refresh.is_none();
        let budget = direct
            .filter(|_| incremental || renderer.writer.encoder.pages)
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
            renderer.wait = Wait::Changes(viewport);
            if incremental && !self.admit(renderer, &mut plan) {
                return Ok(None);
            }
        }
        pending.request = None;
        pending.refresh = None;
        Ok(Some(plan))
    }

    fn admit(&self, renderer: &mut Renderer, plan: &mut Plan) -> bool {
        let viewport = plan.viewport;
        let changes = self.source.damage.pending(viewport);
        let writer = &mut renderer.writer;
        let video = writer
            .encoder
            .video
            .as_ref()
            .zip(changes)
            .filter(|_| writer.page.is_none())
            .and_then(|(codec, region)| codec.demand(region));
        let independent = writer.encoder.independent() && plan.requested.is_none();
        let switch = independent && writer.encoder.pages;
        let traffic = if !switch {
            None
        } else if let Some(cost) = video {
            Some(Traffic::Video(cost))
        } else if changes.is_none() && renderer.scene.delta.deadline(viewport).is_some() {
            Some(Traffic::Repair)
        } else if writer.page.is_some() {
            Some(Traffic::Bulk)
        } else {
            Some(Traffic::Interactive)
        };
        let delivery = self.delivery.lock().unwrap();
        let mut media = self.media.lock().unwrap();
        let route = match traffic {
            Some(traffic) => media.route(&delivery, traffic),
            None => DeliveryRoute::Ready(Path::Ordered),
        };
        plan.path = match route {
            DeliveryRoute::Ready(path) => path,
            DeliveryRoute::Draining(until) => {
                renderer.wait = Wait::Credit(Some(until));
                return false;
            }
        };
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
                let credit = delivery.feedback_window();
                (blocked, credit.saturating_sub(ServerReply::PROBE_BYTES))
            }
        };
        drop(media);
        drop(delivery);
        if independent {
            plan.prioritize_feedback(writer, &self.source.damage, room);
        }
        if plan.feedback.is_some() {
            writer.flow = Flow::Feedback;
        } else if let Some(reason) = blocked {
            renderer.wait = reason;
            return false;
        } else {
            writer.flow = Flow::Stream;
        }
        true
    }
}
