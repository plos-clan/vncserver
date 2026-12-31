use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, Semaphore};
use tokio::time::sleep_until;

use super::plan::Job;
use super::{Channel, Feedback, FrameUpdate, FrameWriter, Path, Plan, Renderer};
use crate::encoding::{PixelFormat, Progress, Selection, VideoBudget};
use crate::frame::Rect;
use crate::server::damage::{DamageQueue, Interaction};
use crate::server::datagram::{self, DeliveryRoute, Media, Traffic};
use crate::server::delivery::{Budget, Delivery, Flow, Transport};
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
    fn configure(&mut self, renderer: &mut Renderer, damage: &DamageQueue) -> bool {
        if self.format.is_none() && self.encodings.is_none() {
            return false;
        }
        let bounds = renderer.scene.delta.bounds;
        renderer.reset(bounds);
        damage.restore(&[bounds]);
        renderer
            .writer
            .encoder
            .configure(self.format.take(), self.encodings.take());
        true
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

    fn on_demand(&mut self, view: Rect, bounds: Rect, writer: &FrameWriter) -> Job {
        let direct = self.direct.take();
        let native = direct.as_ref().is_some_and(Transport::responsive);
        let incremental = self.refresh.is_none();
        let budget = direct
            .filter(|_| incremental || writer.encoder.pages)
            .and_then(|sample| Budget::on_demand(sample, incremental));
        let plan = Plan {
            viewport: view,
            requested: self.request,
            refresh: self.refresh.and_then(|rect| rect.intersect(bounds)),
            path: Path::Direct(budget),
            progress: None,
            native,
            resume: None,
        };
        Job::Render(plan)
    }

    fn resize(&mut self, renderer: &mut Renderer, bounds: Rect) -> io::Result<()> {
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
    ) -> io::Result<Option<ServerReply>> {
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
    ) -> io::Result<Option<ServerReply>> {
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

    pub(in crate::server) fn changed<'a>(
        &'a self,
        renderer: &Renderer,
    ) -> impl Future<Output = ()> + 'a {
        let page = renderer.writer.page.is_some();
        let wait = renderer.wait;
        let due = match wait {
            Wait::Changes(view) if !page => renderer.scene.delta.deadline(view),
            Wait::Credit(until) => until,
            _ => None,
        };
        self.wait(wait, page, due)
    }

    async fn wait(&self, wait: Wait, page: bool, due: Option<Instant>) {
        let damage = &self.source.damage;
        let changes = match wait {
            Wait::Screen => return damage.notify.notified().await,
            Wait::Changes(view) if page || damage.pending(view) => return,
            Wait::Changes(_) => true,
            Wait::Media => page,
            _ => false,
        };
        let blocked = matches!(wait, Wait::Credit(_) | Wait::Media);
        loop {
            let deadline = {
                let media = self.media.lock().unwrap();
                if matches!(wait, Wait::Media) && !media.blocked(None) {
                    return;
                }
                due.into_iter().chain(media.expiry()).min()
            };
            let timer = async {
                match deadline {
                    Some(at) => sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = damage.wake.notified() => return,
                () = damage.notify.notified(), if changes => return,
                () = timer => return,
                () = self.credit.notified() => if blocked { return },
            }
        }
    }

    pub(in crate::server) async fn run(
        self: Arc<Self>,
        mut job: Box<Renderer>,
    ) -> io::Result<Box<Renderer>> {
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

    fn advance(&self, renderer: &mut Renderer) -> io::Result<()> {
        renderer.writer.output.clear();
        let start = Instant::now();
        self.snapshot(renderer)?;
        let stages = &mut renderer.stages;
        stages.encode = start.elapsed().saturating_sub(stages.capture);
        if matches!(renderer.writer.emission, Some(Channel::Ordered(_))) {
            let lost = self.media.lock().unwrap().queue.desktop();
            if let Some(lost) = lost {
                renderer.recover(lost, &self.source.damage);
            }
        }
        Ok(())
    }

    fn expire(&self, renderer: &mut Renderer, pending: &Pending) -> bool {
        let credit = || {
            let active = matches!(pending.continuous, Continuous::Active(_));
            let streaming = active && pending.request.is_none();
            streaming.then(|| self.delivery.lock().unwrap().increment_limit())
        };
        let mut media = self.media.lock().unwrap();
        let expired = media.expire(&mut renderer.writer.output, credit);
        drop(media);
        let Some(recovery) = expired else {
            return false;
        };
        renderer.stages.recovery = Some((recovery.sequence, recovery.reason));
        if let Some(lost) = recovery.lost {
            renderer.recover(lost, &self.source.damage);
            return false;
        }
        renderer.writer.emission = Some(Channel::Ordered(Flow::Stream));
        true
    }

    fn snapshot(&self, renderer: &mut Renderer) -> io::Result<()> {
        let damage = &self.source.damage;
        let screen = self.source.surface.blocking_read();
        let bounds = screen.frame.as_ref().map(|frame| frame.bounds);
        if damage.take_reset(bounds) {
            self.media.lock().unwrap().queue.clear();
            renderer.reset(renderer.scene.delta.bounds);
        }
        let Some(frame) = &screen.frame else {
            renderer.wait = Wait::Screen;
            return Ok(());
        };
        let Some(job) = self.plan(renderer, frame.bounds)? else {
            return Ok(());
        };
        let start = Instant::now();
        let plan = match job {
            Job::Render(plan) => plan,
            Job::Feedback(feedback) => {
                renderer.feedback.clear();
                frame.append_regions(&[feedback.rect], &mut renderer.feedback);
                renderer.stages.capture = start.elapsed();
                drop(screen);
                return renderer.respond(feedback, damage);
            }
        };
        let capture = match plan.resume {
            Some(update) => update,
            None => {
                let update = renderer.capture(damage, &plan);
                let scene = &mut renderer.scene;
                frame.snapshot(update, &scene.regions, &mut scene.pixels);
                renderer.stages.capture = start.elapsed();
                update
            }
        };
        drop(screen);
        if !renderer.scene.regions.is_empty() {
            renderer.render(&plan, capture, damage)?;
        }
        if renderer.writer.page.is_none() {
            renderer.scene.pixels.reset();
        }
        if renderer.writer.emission.is_none()
            && let Some(requested) = plan.requested
        {
            self.pending.lock().unwrap().request(requested, true);
            renderer.wait = Wait::Changes(plan.viewport);
        }
        Ok(())
    }

    fn plan(&self, renderer: &mut Renderer, bounds: Rect) -> io::Result<Option<Job>> {
        let mut pending = self.pending.lock().expect("client control");
        if pending.configure(renderer, &self.source.damage) {
            self.media.lock().unwrap().queue.clear();
        } else if self.expire(renderer, &pending) {
            return Ok(None);
        }
        renderer.wait = Wait::Request;
        let Some(region) = pending.viewport() else {
            return Ok(None);
        };
        if renderer.scene.delta.bounds != bounds {
            pending.resize(renderer, bounds)?;
            return Ok(None);
        }
        let Some(viewport) = region.intersect(bounds) else {
            return Ok(None);
        };
        let active = matches!(pending.continuous, Continuous::Active(_));
        if active {
            renderer.wait = Wait::Changes(viewport);
        }
        let mut job = if active && pending.refresh.is_none() {
            pending.direct = None;
            match self.admit(renderer, viewport, pending.request) {
                Ok(job) => job,
                Err(wait) => {
                    renderer.wait = wait;
                    return Ok(None);
                }
            }
        } else {
            pending.on_demand(viewport, bounds, &renderer.writer)
        };
        let damage = &self.source.damage;
        if !job.uses_media() {
            let lost = self.media.lock().unwrap().queue.discard();
            if let Some(lost) = lost {
                renderer.recover(lost, damage);
            }
            if let Job::Render(plan) = &mut job {
                plan.resume = plan.resume(&renderer.scene, &renderer.writer, damage);
            }
        }
        pending.request = None;
        pending.refresh = None;
        Ok(Some(job))
    }

    fn admit(
        &self,
        renderer: &Renderer,
        viewport: Rect,
        requested: Option<Rect>,
    ) -> Result<Job, Wait> {
        let damage = &self.source.damage;
        let writer = &renderer.writer;
        let independent = writer.encoder.independent() && requested.is_none();
        let scope = writer.page.as_ref().map(|page| page.scope);
        let changes = damage.inspect(viewport, scope.map(|s| s.kind));
        let traffic = renderer.traffic(viewport, changes.region);
        let video = match traffic {
            Traffic::Video(cost) => Some(cost),
            _ => None,
        };
        let mut media = self.media.lock().unwrap();
        let delivery = self.delivery.lock().unwrap();
        let route = if independent && writer.encoder.pages {
            media.route(&delivery, traffic)
        } else {
            DeliveryRoute::Ordered(None)
        };
        let mut native = delivery.low_delay();
        let (path, blocked) = match route {
            DeliveryRoute::Draining(until) => return Err(Wait::Credit(Some(until))),
            DeliveryRoute::Media(link) => {
                native &= media.responsive();
                (Some(Path::Media(link)), media.blocked(video))
            }
            DeliveryRoute::Ordered(ceiling) => {
                let grant = delivery.admit(writer.stream(), video, ceiling);
                (grant.map(Path::Ordered), false)
            }
        };
        let priority = changes.priority && independent && writer.encoder.planar_enabled();
        let room = match &path {
            _ if !priority => 0,
            Some(Path::Media(_)) => media.queue.feedback_window(),
            _ => delivery
                .feedback_window()
                .saturating_sub(ServerReply::PROBE_BYTES),
        };
        let settled = delivery.drained() && media.queue.first().is_none();
        let progress = settled.then_some(Progress {
            ordered: delivery.confirmed,
            media: media.queue.decoded,
        });
        drop(delivery);
        drop(media);
        let budget = path.as_ref().and_then(Path::budget);
        let limit = budget.map_or(room, |b| b.bytes.min(room));
        if limit >= FrameUpdate::MIN_BYTES + 4
            && let Some(rect) = damage.take_feedback(viewport, limit, scope)
        {
            let media = match path {
                Some(Path::Media(link)) => Some(link),
                _ => None,
            };
            let feedback = Feedback { rect, limit, media };
            return Ok(Job::Feedback(feedback));
        }
        let mut plan = Plan {
            viewport,
            requested,
            progress,
            path: path.ok_or(Wait::Credit(None))?,
            native,
            refresh: None,
            resume: None,
        };
        if matches!(plan.path, Path::Media(_)) && writer.page.is_some() {
            plan.resume = plan.resume(&renderer.scene, writer, damage);
            if plan.resume.is_none() {
                let mut media = self.media.lock().unwrap();
                if media.queue.withdraw(writer.generation) {
                    return Ok(Job::Render(plan));
                }
            }
        }
        if blocked {
            return Err(Wait::Media);
        }
        Ok(Job::Render(plan))
    }
}
