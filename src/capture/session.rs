use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{Interest, Ready, unix::AsyncFd};
use tokio::sync::mpsc;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy};
use wayland_client::{delegate_dispatch, delegate_noop};
use xkbcommon::xkb::Keysym;

use super::Queue;
use super::backend::{self, Backend, ExtSession, Session, WlrFrame};
use super::buffer::ShmBuffer;
use super::clipboard::{
    Clipboard, ExtDataControlDeviceV1, ExtDataControlManagerV1, ExtDataControlOfferV1,
    ExtDataControlSourceV1,
};
use super::keyboard::{Keyboard, KeyboardMode};
use super::pointer::{Pointer, PointerManager, ZwlrVirtualPointerV1};
use crate::frame::RowOrder;
use crate::server::{Desktop, PointerEvent, ServerEvent};

struct EventLoop<'a> {
    queue: EventQueue<Capture>,
    socket: AsyncFd<BorrowedFd<'a>>,
}

impl EventLoop<'_> {
    fn run(&mut self, mut session: Capture) -> io::Result<()> {
        let queue = self.queue.handle();
        let runtime = tokio::runtime::Handle::current();
        let mut batch = Vec::with_capacity(32);
        loop {
            let pending = self.queue.dispatch_pending(&mut session);
            pending.map_err(io::Error::other)?;
            let deadline = session.advance(&queue);
            let receive = self.receive(&mut session.desktop.events, &mut batch, deadline);
            if !runtime.block_on(receive)? {
                return Ok(());
            }
            for event in batch.drain(..) {
                session.input(event, &queue);
            }
        }
    }

    async fn receive(
        &mut self,
        events: &mut mpsc::UnboundedReceiver<ServerEvent>,
        batch: &mut Vec<ServerEvent>,
        deadline: Option<Instant>,
    ) -> io::Result<bool> {
        let interest = match self.queue.flush() {
            Ok(()) => Interest::READABLE,
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                Interest::READABLE | Interest::WRITABLE
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        let wait = Self::wait(&self.queue, &self.socket, interest, deadline);
        let limit = batch.capacity();
        tokio::select! {
            result = wait => result.map(|_| true),
            count = events.recv_many(batch, limit) => Ok(count != 0),
        }
    }

    async fn wait(
        queue: &EventQueue<Capture>,
        socket: &AsyncFd<BorrowedFd<'_>>,
        interest: Interest,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        let Some(guard) = queue.prepare_read() else {
            return Ok(());
        };
        let wait = socket.ready(interest);
        let mut ready = if let Some(at) = deadline {
            let Ok(result) = tokio::time::timeout_at(at.into(), wait).await else {
                return Ok(());
            };
            result?
        } else {
            wait.await?
        };
        if ready.ready().is_writable() {
            ready.clear_ready_matching(Ready::WRITABLE);
        }
        if !ready.ready().is_readable() {
            return Ok(());
        }
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                ready.clear_ready_matching(Ready::READABLE);
            }
            Err(error) => return Err(io::Error::other(error)),
        }
        Ok(())
    }
}

struct Retry {
    at: Instant,
    delay: Duration,
}

struct Output {
    name: u32,
    proxy: WlOutput,
    retry: Option<Retry>,
}

impl Drop for Output {
    fn drop(&mut self) {
        if self.proxy.version() >= 3 {
            self.proxy.release();
        } else if let Some(backend) = self.proxy.backend().upgrade() {
            let _ = backend.destroy_object(&self.proxy.id());
        }
    }
}

pub(super) struct ActiveOutput {
    pub(super) session: Option<Session>,
    pub(super) buffer: Option<ShmBuffer>,
    pointer: Option<Pointer>,
    output: Output,
}

impl ActiveOutput {
    pub(super) fn damage<T: Into<i64>>(&mut self, region: [T; 4]) {
        if let Some(buffer) = &mut self.buffer {
            buffer.damage(region.map(Into::into));
        }
    }
}

pub struct Capture {
    pub(super) shm: WlShm,
    backend: Backend,
    outputs: Vec<Output>,
    pub(super) active: Option<ActiveOutput>,
    keyboard: Option<Keyboard>,
    pointers: Option<PointerManager>,
    clients: usize,
    pub(super) clipboard: Option<Clipboard>,
    desktop: Desktop,
}

impl Capture {
    pub fn run(desktop: Desktop, mode: KeyboardMode) -> io::Result<()> {
        let keyboard = mode.open()?;
        let connection = Connection::connect_to_env().map_err(io::Error::other)?;
        let registry = registry_queue_init::<Self>(&connection);
        let (globals, queue) = registry.map_err(io::Error::other)?;
        let qh = queue.handle();
        let mut session = Self {
            shm: globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?,
            backend: Backend::bind(&globals, &qh)?,
            outputs: Vec::new(),
            active: None,
            pointers: globals.bind(&qh, 2..=2, ()).ok(),
            clients: 0,
            clipboard: Clipboard::bind(&globals, &qh, desktop.clipboard.clone()),
            keyboard,
            desktop,
        };
        session.discover(&globals, &qh);
        let socket = unsafe { AsyncFd::register(connection.as_fd())? };
        let mut pump = EventLoop { queue, socket };
        pump.run(session)
    }

    fn discover(&mut self, globals: &GlobalList, queue: &Queue) {
        let registry = globals.registry();
        globals.contents().with_list(|list| {
            let interface = WlOutput::interface().name;
            for global in list.iter().filter(|g| g.interface == interface) {
                self.add_output(registry, global.name, global.version, queue);
            }
        });
    }

    fn remove_output(&mut self, name: u32) {
        if self.active.as_ref().is_some_and(|a| a.output.name == name) {
            self.active = None;
            self.desktop.suspend();
        }
        self.outputs.retain(|output| output.name != name);
    }

    fn add_output(&mut self, wl: &WlRegistry, name: u32, version: u32, queue: &Queue) {
        if self.outputs.iter().any(|output| output.name == name) {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.output.name == name)
        {
            return;
        }
        let proxy = wl.bind(name, version.min(3), queue, ());
        let output = Output {
            name,
            proxy,
            retry: None,
        };
        self.outputs.push(output);
    }

    pub(super) fn retry_output(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        self.desktop.suspend();
        let mut output = active.output;
        let delay = match &output.retry {
            Some(retry) => (retry.delay * 2).min(Duration::from_secs(5)),
            None => Duration::from_millis(100),
        };
        output.retry = Some(Retry {
            at: Instant::now() + delay,
            delay,
        });
        self.outputs.push(output);
    }

    fn select_output(&mut self, queue: &Queue) -> Option<Instant> {
        let deadlines = self
            .outputs
            .iter()
            .map(|output| output.retry.as_ref().map(|retry| retry.at));
        let (index, deadline) = deadlines.enumerate().min_by_key(|(_, at)| *at)?;
        if let Some(at) = deadline
            && at > Instant::now()
        {
            return Some(at);
        }
        let output = self.outputs.remove(index);
        let active = ActiveOutput {
            session: None,
            output,
            buffer: None,
            pointer: None,
        };
        self.active = Some(active);
        if self.clients != 0 {
            self.attach_pointer(queue);
        }
        None
    }

    fn advance(&mut self, queue: &Queue) -> Option<Instant> {
        loop {
            if self.active.is_none()
                && let Some(at) = self.select_output(queue)
            {
                return Some(at);
            }
            let active = self.active.as_mut()?;
            let open = || self.backend.open(&active.output.proxy, queue);
            let Session::Ext(ext) = active.session.get_or_insert_with(open) else {
                return None;
            };
            let Err(error) = ext.request(&mut active.buffer, &self.shm, queue) else {
                return None;
            };
            eprintln!("Cannot prepare capture: {error}");
            self.retry_output();
        }
    }

    fn input(&mut self, event: ServerEvent, queue: &Queue) {
        use ServerEvent::*;
        let result = match event {
            ClientConnected { .. } => {
                self.clients += 1;
                return self.attach_pointer(queue);
            }
            ClientDisconnected { client_id } => self.disconnect(client_id),
            PointerMove(event) => return self.pointer(event),
            CutText { text, .. } if let Some(clipboard) = &mut self.clipboard => {
                return clipboard.set_selection(text, queue);
            }
            KeyPress {
                client_id,
                key,
                down,
            } if let Some(input) = &mut self.keyboard => {
                input.transition(client_id, Keysym::new(key), down)
            }
            CutText { .. } | KeyPress { .. } => return,
        };
        if let Err(error) = result {
            self.keyboard = None;
            eprintln!("Keyboard disabled after uinput write failed: {error}");
        }
    }

    fn attach_pointer(&mut self, queue: &Queue) {
        let (Some(active), Some(manager)) = (&mut self.active, &self.pointers) else {
            return;
        };
        let output = &active.output.proxy;
        active
            .pointer
            .get_or_insert_with(|| Pointer::new(manager, output, queue));
    }

    fn disconnect(&mut self, client: usize) -> io::Result<()> {
        self.clients -= 1;
        if let Some(active) = &mut self.active {
            if self.clients == 0 {
                active.pointer = None;
            } else if let Some(pointer) = &mut active.pointer {
                pointer.disconnect(client);
            }
        }
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.disconnect(client)?;
        }
        Ok(())
    }

    fn pointer(&mut self, event: PointerEvent) {
        let Some(active) = &mut self.active else {
            return;
        };
        let Some(pointer) = &mut active.pointer else {
            return;
        };
        let buffer = active.buffer.as_ref().filter(|b| b.order.is_some());
        let Some(buffer) = buffer else { return };
        let bounds = buffer.layout.bounds;
        pointer.handle(event, [bounds.width, bounds.height]);
    }

    pub(super) fn publish(&mut self, order: RowOrder) {
        let Some(active) = &mut self.active else {
            return;
        };
        let Some(buffer) = &mut active.buffer else {
            return;
        };
        if let Err(error) = buffer.publish(&mut self.desktop, order) {
            eprintln!("Invalid captured frame: {error}");
            return self.retry_output();
        }
        active.output.retry = None;
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Capture {
    fn event(
        capture: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        queue: &Queue,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                capture.add_output(registry, name, version, queue);
            }
            wl_registry::Event::GlobalRemove { name } => capture.remove_output(name),
            _ => {}
        }
    }
}

delegate_noop!(Capture: ignore WlOutput);
delegate_noop!(Capture: ignore WlShm);
delegate_noop!(Capture: ignore WlShmPool);
delegate_noop!(Capture: ignore WlBuffer);
delegate_noop!(Capture: ignore PointerManager);
delegate_noop!(Capture: ignore ZwlrVirtualPointerV1);

delegate_noop!(Capture: ignore backend::ExtImageCopyCaptureManagerV1);
delegate_noop!(Capture: ignore backend::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Capture: ignore backend::ExtImageCaptureSourceV1);
delegate_noop!(Capture: ignore backend::WlrManager);
delegate_dispatch!(Capture: [backend::ExtImageCopyCaptureSessionV1: ()] => ExtSession);
delegate_dispatch!(Capture: [backend::ExtImageCopyCaptureFrameV1: ()] => ExtSession);
delegate_dispatch!(Capture: [backend::ZwlrScreencopyFrameV1: ()] => WlrFrame);

delegate_noop!(Capture: ignore WlSeat);
delegate_noop!(Capture: ignore ExtDataControlManagerV1);
delegate_dispatch!(Capture: [ExtDataControlDeviceV1: ()] => Clipboard);
delegate_dispatch!(Capture: [ExtDataControlOfferV1: OnceLock<()>] => Clipboard);
delegate_dispatch!(Capture: [ExtDataControlSourceV1: Arc<String>] => Clipboard);
