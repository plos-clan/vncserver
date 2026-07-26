use rustix::fs::{OFlags, fcntl_setfl};
use rustix::pipe::{PipeFlags, pipe_with};
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::{AsFd, FromRawFd, IntoRawFd};
use tokio::sync::mpsc;

use wayland_client::delegate_noop;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};

use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, EVT_DATA_OFFER_OPCODE, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};

use crate::capture::Capture;

const MIME_UTF8: &str = "text/plain;charset=utf-8";

pub struct Clipboard {
    manager: ExtDataControlManagerV1,
    device: ExtDataControlDeviceV1,
    queue_handle: QueueHandle<Capture>,
    pending_offer: Option<ExtDataControlOfferV1>,
    pending_has_utf8: bool,
    source: Option<ExtDataControlSourceV1>,
    source_text: Option<String>,
    outgoing: mpsc::UnboundedSender<String>,
}

impl Clipboard {
    pub fn new(
        manager: ExtDataControlManagerV1,
        seat: &WlSeat,
        queue_handle: &QueueHandle<Capture>,
        outgoing: mpsc::UnboundedSender<String>,
    ) -> Self {
        let device = manager.get_data_device(seat, queue_handle, ());
        Self {
            manager,
            device,
            queue_handle: queue_handle.clone(),
            pending_offer: None,
            pending_has_utf8: false,
            source: None,
            source_text: None,
            outgoing,
        }
    }

    pub fn set_selection(&mut self, text: String) {
        if self.source_text.as_ref() == Some(&text) {
            return;
        }
        if let Some(old) = self.source.take() {
            old.destroy();
        }
        let source = self.manager.create_data_source(&self.queue_handle, ());
        source.offer(MIME_UTF8.to_string());
        self.device.set_selection(Some(&source));
        self.source = Some(source);
        self.source_text = Some(text);
    }

    fn handle_selection(&mut self, offer: Option<ExtDataControlOfferV1>) {
        let Some(offer) = offer else {
            return;
        };
        if self.source.is_some() {
            offer.destroy();
            return;
        }
        let (read_fd, write_fd) = pipe_with(PipeFlags::CLOEXEC).expect("pipe");
        offer.receive(MIME_UTF8.to_string(), write_fd.as_fd());
        offer.destroy();
        drop(write_fd);

        let sender = self.outgoing.clone();
        std::thread::spawn(move || {
            let mut file = unsafe { std::fs::File::from_raw_fd(read_fd.into_raw_fd()) };
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_err() {
                return;
            }
            match String::from_utf8(buf) {
                Ok(text) if !text.is_empty() => {
                    let _ = sender.send(text);
                }
                Ok(_) | Err(_) => {}
            }
        });
    }
}

delegate_noop!(Capture: ignore ExtDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(cb) = capture.clipboard.as_mut() else {
            return;
        };
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                if let Some(old) = cb.pending_offer.take() {
                    old.destroy();
                }
                cb.pending_offer = Some(id);
                cb.pending_has_utf8 = false;
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                let offer = cb.pending_offer.take();
                let has_utf8 = cb.pending_has_utf8;
                cb.pending_has_utf8 = false;
                if id.is_some() && has_utf8 {
                    cb.handle_selection(offer);
                } else if let Some(o) = offer {
                    o.destroy();
                }
            }
            ext_data_control_device_v1::Event::Finished => {}
            ext_data_control_device_v1::Event::PrimarySelection { .. } => {}
            _ => {}
        }
    }

    event_created_child!(Capture, ExtDataControlDeviceV1, [
        EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && mime_type == MIME_UTF8
            && let Some(cb) = capture.clipboard.as_mut()
        {
            cb.pending_has_utf8 = true;
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(cb) = capture.clipboard.as_mut() else {
            return;
        };
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if mime_type == MIME_UTF8
                    && let Some(text) = &cb.source_text
                    && fcntl_setfl(&fd, OFlags::empty()).is_ok()
                {
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(text.as_bytes());
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                source.destroy();
                if cb.source.as_ref().is_some_and(|s| s.id() == source.id()) {
                    cb.source = None;
                    cb.source_text = None;
                }
            }
            _ => {}
        }
    }
}
