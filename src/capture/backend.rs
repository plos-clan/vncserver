use std::io::{self, Result};

use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::{Connection, Dispatch, WEnum};

pub(super) use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
pub(super) use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, FailureReason},
    ext_image_copy_capture_manager_v1::Options as ExtCaptureOptions,
    ext_image_copy_capture_session_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, Flags as WlrFrameFlags,
};
pub(super) use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as WlrManager,
};

use super::buffer::{Layout, ShmBuffer};
use super::{Capture, Queue};
use crate::frame::RowOrder;

pub(super) enum Backend {
    Ext(
        ExtImageCopyCaptureManagerV1,
        ExtOutputImageCaptureSourceManagerV1,
    ),
    Wlr(WlrManager),
}

impl Backend {
    pub(super) fn bind(globals: &GlobalList, queue: &Queue) -> Result<Self> {
        if let Ok(sources) = globals.bind(queue, 1..=1, ())
            && let Ok(manager) = globals.bind(queue, 1..=1, ())
        {
            return Ok(Self::Ext(manager, sources));
        }
        globals.bind(queue, 3..=3, ()).map(Self::Wlr).map_err(|_| {
            io::Error::new(io::ErrorKind::Unsupported, "no supported capture protocol")
        })
    }

    pub(super) fn open(&self, output: &WlOutput, queue: &Queue) -> Session {
        let (manager, sources) = match self {
            Self::Ext(manager, sources) => (manager, sources),
            Self::Wlr(manager) => {
                let frame = WlrFrame::capture(manager, output, queue);
                return Session::Wlr(frame);
            }
        };
        let source = sources.create_source(output, queue, ());
        let options = ExtCaptureOptions::PaintCursors;
        let proxy = manager.create_session(&source, options, queue, ());
        source.destroy();
        let session = ExtSession {
            proxy,
            frame: None,
            constraints: Constraints::Pending {
                size: None,
                format: None,
            },
            rejected: None,
        };
        Session::Ext(session)
    }
}

pub(super) enum Session {
    Ext(ExtSession),
    Wlr(WlrFrame),
}

#[derive(Clone, Copy)]
enum Constraints {
    Pending {
        size: Option<[u32; 2]>,
        format: Option<Format>,
    },
    Ready(Layout),
}

impl Constraints {
    fn receive(self, event: ext_image_copy_capture_session_v1::Event) -> Option<Self> {
        use ext_image_copy_capture_session_v1::Event;
        let (mut size, mut format) = match self {
            Self::Pending { size, format } => (size, format),
            Self::Ready(_) => (None, None),
        };
        match event {
            Event::BufferSize { width, height } => size = Some([width, height]),
            Event::ShmFormat {
                format: WEnum::Value(choice @ (Format::Argb8888 | Format::Xrgb8888)),
            } => {
                format.get_or_insert(choice);
            }
            Event::Done => {
                let size = size?;
                let stride = size[0].checked_mul(4)?;
                let layout = Layout::new(size, stride, format?)?;
                return Some(Self::Ready(layout));
            }
            Event::Stopped => return None,
            _ => {}
        }
        Some(Self::Pending { size, format })
    }
}

pub(super) struct ExtSession {
    proxy: ExtImageCopyCaptureSessionV1,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    constraints: Constraints,
    rejected: Option<Layout>,
}

impl ExtSession {
    pub(super) fn request(
        &mut self,
        slot: &mut Option<ShmBuffer>,
        shm: &WlShm,
        queue: &Queue,
    ) -> Result<()> {
        let (None, Constraints::Ready(layout)) = (&self.frame, self.constraints) else {
            return Ok(());
        };
        let buffer = ShmBuffer::prepare(slot, layout, shm, queue)?;
        let frame = self.proxy.create_frame(queue, ());
        frame.attach_buffer(&buffer.proxy);
        if buffer.order.is_none() {
            let bounds = layout.bounds;
            frame.damage_buffer(0, 0, i32::from(bounds.width), i32::from(bounds.height));
        }
        frame.capture();
        self.frame = Some(frame);
        Ok(())
    }
}

impl Drop for ExtSession {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.proxy.destroy();
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, (), Capture> for ExtSession {
    fn event(
        capture: &mut Capture,
        proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &Queue,
    ) {
        let Some(active) = &mut capture.active else {
            return;
        };
        let Some(Session::Ext(ext)) = &mut active.session else {
            return;
        };
        if *proxy != ext.proxy {
            return;
        }
        match ext.constraints.receive(event) {
            Some(constraints) => ext.constraints = constraints,
            None => capture.retry_output(),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, (), Capture> for ExtSession {
    fn event(
        capture: &mut Capture,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &Queue,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let Some(active) = &mut capture.active else {
            return;
        };
        let Some(Session::Ext(ext)) = &mut active.session else {
            return;
        };
        if ext.frame.as_ref() != Some(frame) {
            return;
        }
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => active.damage([x, y, width, height]),
            Event::Ready => {
                frame.destroy();
                ext.frame = None;
                ext.rejected = None;
                capture.publish(RowOrder::TopDown);
            }
            Event::Failed {
                reason: WEnum::Value(FailureReason::BufferConstraints),
            } if ext.rejected != active.buffer.as_ref().map(|b| b.layout) => {
                frame.destroy();
                ext.frame = None;
                ext.rejected = active.buffer.take().map(|b| b.layout);
            }
            Event::Failed { .. } => capture.retry_output(),
            _ => {}
        }
    }
}

pub(super) struct WlrFrame {
    proxy: ZwlrScreencopyFrameV1,
    offer: Option<Layout>,
    order: RowOrder,
}

impl WlrFrame {
    fn capture(manager: &WlrManager, output: &WlOutput, queue: &Queue) -> Self {
        Self {
            proxy: manager.capture_output(1, output, queue, ()),
            offer: None,
            order: RowOrder::TopDown,
        }
    }

    fn copy(&self, slot: &mut Option<ShmBuffer>, shm: &WlShm, qh: &Queue) -> Result<()> {
        let layout = self.offer.ok_or(io::ErrorKind::Unsupported)?;
        let buffer = ShmBuffer::prepare(slot, layout, shm, qh)?;
        if buffer.order.is_some() {
            self.proxy.copy_with_damage(&buffer.proxy);
        } else {
            self.proxy.copy(&buffer.proxy);
        }
        Ok(())
    }
}

impl Drop for WlrFrame {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, (), Capture> for WlrFrame {
    fn event(
        capture: &mut Capture,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        queue: &Queue,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let Some(active) = &mut capture.active else {
            return;
        };
        let Some(Session::Wlr(current)) = &mut active.session else {
            return;
        };
        if *frame != current.proxy {
            return;
        }
        if matches!(event, Event::BufferDone) {
            if let Err(error) = current.copy(&mut active.buffer, &capture.shm, queue) {
                eprintln!("Cannot prepare screencopy: {error}");
                capture.retry_output();
            }
            return;
        }
        match event {
            Event::Buffer {
                format: WEnum::Value(format @ (Format::Argb8888 | Format::Xrgb8888)),
                width,
                height,
                stride,
            } => {
                current.offer = Layout::new([width, height], stride, format);
            }
            Event::Flags {
                flags: WEnum::Value(flags),
            } if flags.contains(WlrFrameFlags::YInvert) => {
                current.order = RowOrder::BottomUp;
            }
            Event::Damage {
                x,
                y,
                width,
                height,
            } => active.damage([x, y, width, height]),
            Event::Ready { .. } => {
                let order = current.order;
                active.session = None;
                capture.publish(order);
            }
            Event::Failed => capture.retry_output(),
            _ => {}
        }
    }
}
