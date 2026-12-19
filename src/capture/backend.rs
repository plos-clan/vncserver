use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};

use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{
        ExtImageCopyCaptureManagerV1, Options as ExtCaptureOptions,
    },
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, Flags as WlrFrameFlags, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::Capture;
use super::buffer::{Layout, ShmBuffer};
use super::session::ActiveOutput;

pub(super) enum Backend {
    Ext(
        ExtImageCopyCaptureManagerV1,
        ExtOutputImageCaptureSourceManagerV1,
    ),
    Wlr(ZwlrScreencopyManagerV1),
}

pub(super) enum Session {
    Ext(ExtSession),
    Wlr(WlrSession),
}

#[derive(Default)]
struct Constraints {
    size: [u32; 2],
    format: Option<Format>,
}

impl Constraints {
    fn layout(self) -> Option<Layout> {
        let stride = self.size[0].checked_mul(4)?;
        Layout::new(self.size, stride, self.format?)
    }
}

pub(super) struct ExtSession {
    proxy: ExtImageCopyCaptureSessionV1,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    pending: Constraints,
    layout: Option<Layout>,
    rejected: Option<Layout>,
}

pub(super) struct WlrSession {
    manager: ZwlrScreencopyManagerV1,
    frame: Option<ZwlrScreencopyFrameV1>,
    offer: Option<Layout>,
    inverted: bool,
}

impl Backend {
    pub fn bind(globals: &GlobalList, queue: &QueueHandle<Capture>) -> Self {
        if let Ok(sources) = globals.bind(queue, 1..=1, ())
            && let Ok(manager) = globals.bind(queue, 1..=1, ())
        {
            return Self::Ext(manager, sources);
        }
        let manager = globals
            .bind(queue, 3..=3, ())
            .expect("no supported screen capture protocol");
        Self::Wlr(manager)
    }

    pub fn open(&self, output: &WlOutput, queue: &QueueHandle<Capture>) -> Session {
        let (manager, sources) = match self {
            Self::Ext(manager, sources) => (manager, sources),
            Self::Wlr(manager) => return Session::Wlr(WlrSession::new(manager.clone())),
        };
        let source = sources.create_source(output, queue, ());
        let options = ExtCaptureOptions::PaintCursors;
        let proxy = manager.create_session(&source, options, queue, ());
        source.destroy();
        let session = ExtSession {
            proxy,
            frame: None,
            pending: Constraints::default(),
            layout: None,
            rejected: None,
        };
        Session::Ext(session)
    }
}

impl ExtSession {
    fn request(
        &mut self,
        buffer: &mut Option<ShmBuffer>,
        shm: &WlShm,
        queue: &QueueHandle<Capture>,
    ) {
        let (None, Some(layout)) = (&self.frame, self.layout) else {
            return;
        };
        let buffer = ShmBuffer::prepare(buffer, layout, shm, queue);
        let frame = self.proxy.create_frame(queue, ());
        frame.attach_buffer(&buffer.proxy);
        if buffer.orientation.is_none() {
            let bounds = layout.bounds;
            frame.damage_buffer(0, 0, i32::from(bounds.width), i32::from(bounds.height));
        }
        frame.capture();
        self.frame = Some(frame);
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

impl WlrSession {
    fn new(manager: ZwlrScreencopyManagerV1) -> Self {
        Self {
            manager,
            frame: None,
            offer: None,
            inverted: false,
        }
    }

    fn copy(
        &mut self,
        buffer: &mut Option<ShmBuffer>,
        shm: &WlShm,
        queue: &QueueHandle<Capture>,
    ) -> bool {
        let (Some(frame), Some(layout)) = (&self.frame, self.offer.take()) else {
            return false;
        };
        let buffer = ShmBuffer::prepare(buffer, layout, shm, queue);
        if buffer.orientation.is_some() {
            frame.copy_with_damage(&buffer.proxy);
        } else {
            frame.copy(&buffer.proxy);
        }
        true
    }
}

impl Drop for WlrSession {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
    }
}

impl ActiveOutput {
    pub fn request(&mut self, shm: &WlShm, queue: &QueueHandle<Capture>) {
        match &mut self.session {
            Session::Ext(ext) => ext.request(&mut self.buffer, shm, queue),
            Session::Wlr(wlr) if wlr.frame.is_none() => {
                wlr.offer = None;
                wlr.inverted = false;
                let frame = wlr.manager.capture_output(1, &self.output.proxy, queue, ());
                wlr.frame = Some(frame);
            }
            _ => {}
        }
    }
}

delegate_noop!(Capture: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(Capture: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(Capture: ignore ExtImageCaptureSourceV1);
delegate_noop!(Capture: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let Some(active) = &mut capture.active else {
            return;
        };
        let Session::Ext(ext) = &mut active.session else {
            return;
        };
        if *proxy != ext.proxy {
            return;
        }
        if matches!(event, Event::Done) {
            ext.layout = std::mem::take(&mut ext.pending).layout();
            if ext.layout.is_none() {
                capture.retry_output();
            }
            return;
        }
        match event {
            Event::BufferSize { width, height } => {
                ext.pending.size = [width, height];
                ext.layout = None;
            }
            Event::ShmFormat {
                format: WEnum::Value(format @ (Format::Argb8888 | Format::Xrgb8888)),
            } => {
                ext.pending.format.get_or_insert(format);
                ext.layout = None;
            }
            Event::Stopped => capture.retry_output(),
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let Some(active) = &mut capture.active else {
            return;
        };
        let Session::Ext(ext) = &mut active.session else {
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
                capture.publish(false);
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

impl Dispatch<ZwlrScreencopyFrameV1, ()> for Capture {
    fn event(
        capture: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let Some(active) = &mut capture.active else {
            return;
        };
        let Session::Wlr(wlr) = &mut active.session else {
            return;
        };
        if wlr.frame.as_ref() != Some(frame) {
            return;
        }
        if matches!(event, Event::BufferDone) {
            let submitted = wlr.copy(&mut active.buffer, &capture.shm, queue);
            if !submitted {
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
                wlr.offer = Layout::new([width, height], stride, format);
            }
            Event::Flags {
                flags: WEnum::Value(flags),
            } => wlr.inverted = flags.contains(WlrFrameFlags::YInvert),
            Event::Damage {
                x,
                y,
                width,
                height,
            } => active.damage([x, y, width, height]),
            Event::Ready { .. } => {
                frame.destroy();
                wlr.frame = None;
                let inverted = wlr.inverted;
                capture.publish(inverted);
            }
            Event::Failed => capture.retry_output(),
            _ => {}
        }
    }
}
