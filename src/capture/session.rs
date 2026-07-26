use rustix::event::{PollFd, PollFlags, poll};
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};

use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;

use crate::capture::backend::Backend;
use crate::capture::buffer::ShmBuffer;
use crate::capture::channel::{EventReceiver, EventSender};
use crate::capture::clipboard::Clipboard;
use crate::capture::damage::{Damage, DamageTracker};
use crate::capture::keyboard::Keyboard;
use crate::capture::pointer::Pointer;
use crate::capture::{KeyboardEvent, PointerEvent};

pub struct FrameUpdate {
    pub width: u32,
    pub height: u32,
    pub damage: Damage,
    pub data: Vec<u8>,
}

pub struct CaptureHandle {
    pub frames: mpsc::UnboundedReceiver<FrameUpdate>,
    pub pointer: EventSender<PointerEvent>,
    pub keyboard: EventSender<KeyboardEvent>,
    pub clipboard: EventSender<String>,
    pub clipboard_updates: mpsc::UnboundedReceiver<String>,
    pub initial_size: oneshot::Receiver<(u32, u32)>,
}

struct Receivers {
    pointer: EventReceiver<PointerEvent>,
    keyboard: EventReceiver<KeyboardEvent>,
    clipboard: EventReceiver<String>,
}

pub struct Capture {
    pub(super) queue_handle: QueueHandle<Self>,
    pub(super) shm: WlShm,
    pub(super) backend: Backend,
    pub(super) damage: DamageTracker,
    pub(super) buffer: Option<ShmBuffer>,
    pointer_rx: EventReceiver<PointerEvent>,
    keyboard_rx: EventReceiver<KeyboardEvent>,
    clipboard_rx: EventReceiver<String>,
    pointer: Option<Pointer>,
    keyboard: Option<Keyboard>,
    pub(crate) clipboard: Option<Clipboard>,
    pub(super) width: u32,
    pub(super) height: u32,
    sender: mpsc::UnboundedSender<FrameUpdate>,
}

delegate_noop!(Capture: ignore WlOutput);
delegate_noop!(Capture: ignore WlShm);
delegate_noop!(Capture: ignore WlSeat);

impl Dispatch<WlRegistry, GlobalListContents> for Capture {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Capture {
    pub fn start() -> CaptureHandle {
        let (frame_sender, frame_receiver) = mpsc::unbounded_channel();
        let (clipboard_out_sender, clipboard_out_receiver) = mpsc::unbounded_channel::<String>();
        let (size_sender, size_receiver) = oneshot::channel();

        let (pointer_sender, pointer_receiver) = EventSender::channel();
        let (keyboard_sender, keyboard_receiver) = EventSender::channel();
        let (clipboard_sender, clipboard_receiver) = EventSender::channel();

        std::thread::spawn(move || {
            let receivers = Receivers {
                pointer: pointer_receiver,
                keyboard: keyboard_receiver,
                clipboard: clipboard_receiver,
            };
            Self::run(frame_sender, receivers, clipboard_out_sender, size_sender);
        });

        CaptureHandle {
            frames: frame_receiver,
            pointer: pointer_sender,
            keyboard: keyboard_sender,
            clipboard: clipboard_sender,
            clipboard_updates: clipboard_out_receiver,
            initial_size: size_receiver,
        }
    }

    fn run(
        sender: mpsc::UnboundedSender<FrameUpdate>,
        receivers: Receivers,
        clipboard_sender: mpsc::UnboundedSender<String>,
        size_sender: oneshot::Sender<(u32, u32)>,
    ) {
        let connection = Connection::connect_to_env().unwrap();
        let (globals, mut queue) = registry_queue_init::<Capture>(&connection).unwrap();

        let queue_handle = queue.handle();
        let shm: WlShm = globals.bind(&queue_handle, 1..=1, ()).unwrap();
        let output: WlOutput = globals.bind(&queue_handle, 1..=3, ()).unwrap();
        let seat: WlSeat = globals.bind(&queue_handle, 1..=9, ()).unwrap();

        let pointer = globals
            .bind::<ZwlrVirtualPointerManagerV1, _, _>(&queue_handle, 2..=2, ())
            .ok()
            .map(|manager| {
                Pointer::new(manager.create_virtual_pointer_with_output(
                    None,
                    Some(&output),
                    &queue_handle,
                    (),
                ))
            });

        let keyboard = globals
            .bind::<ZwpVirtualKeyboardManagerV1, _, _>(&queue_handle, 1..=1, ())
            .ok()
            .and_then(|manager| Keyboard::new(&manager, &seat, &queue_handle));

        let clipboard = globals
            .bind::<ExtDataControlManagerV1, _, _>(&queue_handle, 1..=1, ())
            .ok()
            .map(|manager| Clipboard::new(manager, &seat, &queue_handle, clipboard_sender));

        let backend = Backend::new(&globals, &queue_handle, &output);

        let mut capture = Capture {
            queue_handle,
            shm,
            backend,
            damage: DamageTracker::default(),
            buffer: None,
            pointer_rx: receivers.pointer,
            keyboard_rx: receivers.keyboard,
            clipboard_rx: receivers.clipboard,
            pointer,
            keyboard,
            clipboard,
            width: 0,
            height: 0,
            sender,
        };

        queue.roundtrip(&mut capture).expect("initial roundtrip");
        capture.capture_next();
        while capture.width == 0 || capture.height == 0 {
            queue
                .dispatch_pending(&mut capture)
                .expect("wayland dispatch");
            queue.flush().expect("wayland flush");
            capture.wait(&mut queue);
        }
        let _ = size_sender.send((capture.width, capture.height));

        loop {
            capture.drain_inputs();
            queue
                .dispatch_pending(&mut capture)
                .expect("wayland dispatch");
            queue.flush().expect("wayland flush");
            capture.wait(&mut queue);
        }
    }

    fn drain_inputs(&mut self) {
        let Self {
            pointer_rx,
            keyboard_rx,
            clipboard_rx,
            pointer,
            keyboard,
            clipboard,
            width,
            height,
            ..
        } = self;
        pointer_rx.drain(|event| {
            if let Some(pointer) = pointer.as_mut() {
                pointer.handle(event, *width, *height);
            }
        });
        keyboard_rx.drain(|event| {
            if let Some(keyboard) = keyboard.as_mut() {
                keyboard.handle(event);
            }
        });
        clipboard_rx.drain(|text| {
            if let Some(clipboard) = clipboard.as_mut() {
                clipboard.set_selection(text);
            }
        });
    }

    fn wait(&self, queue: &mut wayland_client::EventQueue<Self>) {
        let Some(guard) = queue.prepare_read() else {
            return;
        };

        let mut pollfd = [
            PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(self.pointer_rx.poll_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(self.keyboard_rx.poll_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(self.clipboard_rx.poll_fd(), PollFlags::IN),
        ];
        poll(&mut pollfd, None).expect("poll");

        if !pollfd[0].revents().is_empty() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(err))
                    if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("wayland read: {err}"),
            }
        }
    }

    pub(super) fn capture_next(&mut self) {
        match &mut self.backend {
            Backend::Ext(ext) => {
                if !ext.constraints_ready
                    || ext.frame.is_some()
                    || self.width == 0
                    || self.height == 0
                {
                    return;
                }
                let format = ext.format.expect("ext session without shm format");
                let fresh = !self.buffer.as_ref().is_some_and(|buffer| {
                    buffer.compatible(self.width, self.height, self.width * 4, format)
                });
                if fresh {
                    self.buffer = Some(ShmBuffer::new(
                        &self.shm,
                        &self.queue_handle,
                        self.width,
                        self.height,
                        self.width * 4,
                        format,
                    ));
                }
                let buffer = self.buffer.as_ref().expect("capture buffer").buffer.clone();
                let next = ext.session.create_frame(&self.queue_handle, ());
                next.attach_buffer(&buffer);
                if fresh {
                    next.damage_buffer(0, 0, self.width as i32, self.height as i32);
                }
                next.capture();
                ext.frame = Some(next);
            }
            Backend::Wlr(wlr) => {
                if wlr.frame.is_some() {
                    return;
                }
                wlr.frame =
                    Some(
                        wlr.manager
                            .capture_output(1, &wlr.output, &self.queue_handle, ()),
                    );
            }
        }
    }

    pub(super) fn publish(&mut self) {
        let Some(buffer) = &self.buffer else {
            self.damage.clear();
            return;
        };
        let stride = buffer.stride as usize;
        let src = &buffer.mmap[..buffer.size];
        let y_invert = self.backend.y_invert();

        for damage in self.damage.take(self.width, self.height) {
            let width = damage.width as usize;
            let height = damage.height as usize;
            let mut data = Vec::with_capacity(width * height * 4);
            for row in 0..height {
                let src_y = if y_invert {
                    self.height as usize - 1 - (damage.y as usize + row)
                } else {
                    damage.y as usize + row
                };
                let src_offset = src_y * stride + damage.x as usize * 4;
                data.extend_from_slice(&src[src_offset..src_offset + width * 4]);
            }
            self.sender
                .send(FrameUpdate {
                    width: self.width,
                    height: self.height,
                    damage,
                    data,
                })
                .expect("frame receiver dropped");
        }
    }
}
