use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use tokio::sync::{mpsc, oneshot};
use vncserver::server::Framebuffer;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1 as data_control;

use super::backend::{Backend, Session};
use super::buffer::ShmBuffer;
use super::channel::{EventReceiver, EventSender};
use super::clipboard::Clipboard;
use super::pointer::{Pointer, PointerInput, PointerManager};

pub struct CaptureHandle {
    pub framebuffer: Framebuffer,
    pub pointer: EventSender<PointerInput>,
    pub clipboard: EventSender<String>,
    pub clipboard_updates: mpsc::UnboundedReceiver<String>,
    pub ready: oneshot::Receiver<()>,
}

struct Receivers {
    pointer: EventReceiver<PointerInput>,
    clipboard: EventReceiver<String>,
}

struct Retry {
    at: Instant,
    delay: Duration,
}

pub(super) struct Output {
    name: u32,
    pub proxy: WlOutput,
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
    pub session: Session,
    pub buffer: Option<ShmBuffer>,
    pointer: Option<Pointer>,
    pub output: Output,
}

impl ActiveOutput {
    fn pointer_input(
        &mut self,
        input: PointerInput,
        manager: &PointerManager,
        queue: &QueueHandle<Capture>,
    ) {
        let event = match (input, &mut self.pointer) {
            (PointerInput::Disconnect(id), Some(pointer)) => return pointer.disconnect(id),
            (PointerInput::Disconnect(_), None) => return,
            (PointerInput::Sample(event), _) => event,
        };
        let Some(buffer) = &self.buffer else { return };
        if buffer.orientation.is_none() {
            return;
        }
        let pointer = self.pointer.get_or_insert_with(|| {
            let output = Some(&self.output.proxy);
            let proxy = manager.create_virtual_pointer_with_output(None, output, queue, ());
            Pointer::new(proxy)
        });
        let bounds = buffer.layout.bounds;
        pointer.handle(event, [bounds.width, bounds.height]);
    }

    pub fn damage<T: Into<i64>>(&mut self, region: [T; 4]) {
        if let Some(buffer) = &mut self.buffer {
            buffer
                .damage
                .add(buffer.layout.bounds, region.map(Into::into));
        }
    }
}

pub struct Capture {
    pub(super) shm: WlShm,
    backend: Backend,
    outputs: Vec<Output>,
    pub(super) active: Option<ActiveOutput>,
    inputs: Receivers,
    pointers: Option<PointerManager>,
    pub(crate) clipboard: Option<Clipboard>,
    framebuffer: Framebuffer,
    ready: Option<oneshot::Sender<()>>,
}

delegate_noop!(Capture: ignore WlOutput);
delegate_noop!(Capture: ignore WlShm);
delegate_noop!(Capture: ignore WlSeat);

impl Dispatch<WlRegistry, GlobalListContents> for Capture {
    fn event(
        capture: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        queue: &QueueHandle<Self>,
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

impl Capture {
    pub fn start() -> CaptureHandle {
        let framebuffer = Framebuffer::new(1, 1);
        let captured = framebuffer.clone();
        let (clipboard_out_sender, clipboard_out_receiver) = mpsc::unbounded_channel::<String>();
        let (ready_sender, ready_receiver) = oneshot::channel();

        let (pointer_sender, pointer_receiver) = EventSender::channel();
        let (clipboard_sender, clipboard_receiver) = EventSender::channel();

        let runtime = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _guard = runtime.enter();
            let receivers = Receivers {
                pointer: pointer_receiver,
                clipboard: clipboard_receiver,
            };
            Self::run(captured, receivers, clipboard_out_sender, ready_sender);
        });

        CaptureHandle {
            framebuffer,
            pointer: pointer_sender,
            clipboard: clipboard_sender,
            clipboard_updates: clipboard_out_receiver,
            ready: ready_receiver,
        }
    }

    fn run(
        framebuffer: Framebuffer,
        inputs: Receivers,
        clipboard_sender: mpsc::UnboundedSender<String>,
        ready: oneshot::Sender<()>,
    ) {
        let connection = Connection::connect_to_env().expect("Wayland connection");
        let (globals, mut queue) =
            registry_queue_init::<Self>(&connection).expect("Wayland registry");
        let qh = queue.handle();
        let shm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let pointers = globals.bind(&qh, 2..=2, ()).ok();
        let clipboard = globals
            .bind::<data_control::ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())
            .ok()
            .and_then(|manager| {
                let seat: WlSeat = globals.bind(&qh, 1..=9, ()).ok()?;
                Some(Clipboard::new(manager, &seat, &qh, clipboard_sender))
            });
        let mut capture = Self {
            shm,
            backend: Backend::bind(&globals, &qh),
            outputs: Vec::new(),
            active: None,
            inputs,
            pointers,
            clipboard,
            framebuffer,
            ready: Some(ready),
        };
        globals.contents().with_list(|list| {
            for global in list
                .iter()
                .filter(|g| g.interface == WlOutput::interface().name)
            {
                capture.add_output(globals.registry(), global.name, global.version, &qh);
            }
        });
        loop {
            queue
                .dispatch_pending(&mut capture)
                .expect("Wayland dispatch");
            capture.drain_inputs(&qh);
            let deadline = capture.advance(&qh);
            capture.wait(&queue, deadline);
        }
    }

    fn remove_output(&mut self, name: u32) {
        if self.active.as_ref().is_some_and(|a| a.output.name == name) {
            self.active = None;
        }
        self.outputs.retain(|output| output.name != name);
    }

    fn add_output(
        &mut self,
        registry: &WlRegistry,
        name: u32,
        version: u32,
        queue: &QueueHandle<Self>,
    ) {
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
        let proxy = registry.bind(name, version.min(3), queue, ());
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

    fn select_output(&mut self, queue: &QueueHandle<Self>) -> Option<Instant> {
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
        let session = self.backend.open(&output.proxy, queue);
        let active = ActiveOutput {
            session,
            output,
            buffer: None,
            pointer: None,
        };
        self.active = Some(active);
        None
    }

    fn advance(&mut self, queue: &QueueHandle<Self>) -> Option<Instant> {
        let deadline = if self.active.is_none() {
            self.select_output(queue)
        } else {
            None
        };
        if let Some(active) = &mut self.active {
            active.request(&self.shm, queue);
        } else if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
        deadline
    }

    fn drain_inputs(&mut self, queue: &QueueHandle<Self>) {
        self.inputs.pointer.drain(|input| {
            if let (Some(active), Some(manager)) = (&mut self.active, &self.pointers) {
                active.pointer_input(input, manager, queue);
            }
        });
        self.inputs.clipboard.drain(|text| {
            if let Some(clipboard) = &mut self.clipboard {
                clipboard.set_selection(text, queue);
            }
        });
    }

    fn wait(&self, queue: &EventQueue<Self>, deadline: Option<Instant>) {
        use std::io::ErrorKind;
        use wayland_client::backend::WaylandError;
        let events = match queue.flush() {
            Ok(()) => PollFlags::IN,
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                PollFlags::IN | PollFlags::OUT
            }
            Err(error) => panic!("Wayland flush: {error}"),
        };
        let Some(guard) = queue.prepare_read() else {
            return;
        };
        let mut fds = [
            PollFd::from_borrowed_fd(guard.connection_fd(), events),
            PollFd::from_borrowed_fd(self.inputs.pointer.poll_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(self.inputs.clipboard.poll_fd(), PollFlags::IN),
        ];
        let timeout = deadline.map(|at| {
            at.saturating_duration_since(Instant::now())
                .try_into()
                .unwrap()
        });
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(Errno::INTR) => return,
            Err(error) => panic!("Wayland poll: {error}"),
        }
        if fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP)
        {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(error) => panic!("Wayland read: {error}"),
            }
        }
    }

    pub(super) fn publish(&mut self, inverted: bool) {
        let Some(active) = &mut self.active else {
            return;
        };
        let Some(buffer) = &mut active.buffer else {
            return;
        };
        buffer.publish(&self.framebuffer, inverted);
        active.output.retry = None;
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
    }
}
