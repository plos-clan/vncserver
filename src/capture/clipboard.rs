use rustix::fs::{OFlags, fcntl_setfl};
use rustix::pipe::{PipeFlags, pipe_with};
use std::io::Write;
use std::os::fd::AsFd;
use std::sync::{Arc, OnceLock};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use vncserver::server::protocol::CLIPBOARD_BYTES;

use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};

pub(super) use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, EVT_DATA_OFFER_OPCODE},
    ext_data_control_offer_v1, ext_data_control_source_v1,
};

use crate::capture::Capture;

const MIME_UTF8: &str = "text/plain;charset=utf-8";

pub(super) struct Clipboard {
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    reading: Option<JoinHandle<()>>,
    source: Option<ExtDataControlSourceV1>,
    outgoing: mpsc::UnboundedSender<String>,
}

impl Clipboard {
    pub fn bind(
        globals: &GlobalList,
        queue: &QueueHandle<Capture>,
        outgoing: mpsc::UnboundedSender<String>,
    ) -> Option<Self> {
        let manager: ExtDataControlManagerV1 = globals.bind(queue, 1..=1, ()).ok()?;
        let seat: WlSeat = globals.bind(queue, 1..=9, ()).ok()?;
        let device = manager.get_data_device(&seat, queue, ());
        Some(Self {
            manager,
            device,
            reading: None,
            source: None,
            outgoing,
        })
    }

    pub fn set_selection(&mut self, text: String, queue: &QueueHandle<Capture>) {
        self.cancel_read();
        if let Some(old) = &self.source {
            let previous = old.data::<Arc<String>>();
            if previous.is_some_and(|value| **value == text) {
                return;
            }
            old.destroy();
        }
        let source = self.manager.create_data_source(queue, Arc::new(text));
        source.offer(MIME_UTF8.to_string());
        self.device.set_selection(Some(&source));
        self.source = Some(source);
    }

    fn cancel_read(&mut self) {
        if let Some(task) = self.reading.take() {
            task.abort();
        }
    }

    fn selection(&mut self, offer: Option<ExtDataControlOfferV1>) {
        self.cancel_read();
        let Some(offer) = offer else { return };
        let utf8 = offer.data::<OnceLock<()>>().and_then(OnceLock::get);
        if utf8.is_some() && self.source.is_none() {
            self.reading = self.receive(&offer);
        }
        offer.destroy();
    }

    fn receive(&self, offer: &ExtDataControlOfferV1) -> Option<JoinHandle<()>> {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).ok()?;
        let pipe = Receiver::from_owned_fd(read).ok()?;
        offer.receive(MIME_UTF8.to_string(), write.as_fd());
        let sender = self.outgoing.clone();
        let task = tokio::spawn(async move {
            let mut text = String::new();
            let mut input = pipe.take(CLIPBOARD_BYTES as u64 + 1);
            let Ok(size) = input.read_to_string(&mut text).await else {
                return;
            };
            if (1..=CLIPBOARD_BYTES).contains(&size) {
                let _ = sender.send(text);
            }
        });
        Some(task)
    }
}

impl Dispatch<ExtDataControlDeviceV1, (), Capture> for Clipboard {
    fn event(
        capture: &mut Capture,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Capture>,
    ) {
        let Some(cb) = capture.clipboard.as_mut() else {
            return;
        };
        use ext_data_control_device_v1::Event;
        match event {
            Event::Selection { id } => cb.selection(id),
            Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            Event::Finished => cb.cancel_read(),
            _ => {}
        }
    }

    event_created_child!(Capture, ExtDataControlDeviceV1, [
        EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, OnceLock::<()>::new()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, OnceLock<()>, Capture> for Clipboard {
    fn event(
        _: &mut Capture,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        utf8: &OnceLock<()>,
        _: &Connection,
        _: &QueueHandle<Capture>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && mime_type == MIME_UTF8
        {
            let _ = utf8.set(());
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<String>, Capture> for Clipboard {
    fn event(
        capture: &mut Capture,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        text: &Arc<String>,
        _: &Connection,
        _: &QueueHandle<Capture>,
    ) {
        use ext_data_control_source_v1::Event;
        let Some(cb) = capture.clipboard.as_mut() else {
            return;
        };
        if cb.source.as_ref() != Some(source) {
            return;
        }
        let fd = match event {
            Event::Send { mime_type, fd } if mime_type == MIME_UTF8 => fd,
            Event::Cancelled => {
                source.destroy();
                cb.source = None;
                return;
            }
            _ => return,
        };
        let text = text.clone();
        tokio::task::spawn_blocking(move || {
            if fcntl_setfl(&fd, OFlags::empty()).is_ok() {
                let _ = std::fs::File::from(fd).write_all(text.as_bytes());
            }
        });
    }
}
