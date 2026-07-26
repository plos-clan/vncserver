use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_shm::Format;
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

use crate::capture::Capture;
use crate::capture::buffer::ShmBuffer;

pub enum Backend {
    Ext(ExtBackend),
    Wlr(WlrBackend),
}

pub struct ExtBackend {
    _manager: ExtImageCopyCaptureManagerV1,
    _source_manager: ExtOutputImageCaptureSourceManagerV1,
    _source: ExtImageCaptureSourceV1,
    pub(super) session: ExtImageCopyCaptureSessionV1,
    pub(super) frame: Option<ExtImageCopyCaptureFrameV1>,
    pub(super) format: Option<Format>,
    pub(super) constraints_ready: bool,
}

pub struct WlrBackend {
    pub(super) manager: ZwlrScreencopyManagerV1,
    pub(super) output: WlOutput,
    pub(super) frame: Option<ZwlrScreencopyFrameV1>,
    pub(super) y_invert: bool,
}

impl Backend {
    pub fn new(
        globals: &wayland_client::globals::GlobalList,
        queue_handle: &QueueHandle<Capture>,
        output: &WlOutput,
    ) -> Self {
        if let (Ok(manager), Ok(source_manager)) = (
            globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(queue_handle, 1..=1, ()),
            globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(queue_handle, 1..=1, ()),
        ) {
            let source = source_manager.create_source(output, queue_handle, ());
            let session =
                manager.create_session(&source, ExtCaptureOptions::PaintCursors, queue_handle, ());
            Backend::Ext(ExtBackend {
                _manager: manager,
                _source_manager: source_manager,
                _source: source,
                session,
                frame: None,
                format: None,
                constraints_ready: false,
            })
        } else if let Ok(manager) =
            globals.bind::<ZwlrScreencopyManagerV1, _, _>(queue_handle, 3..=3, ())
        {
            Backend::Wlr(WlrBackend {
                manager,
                output: output.clone(),
                frame: None,
                y_invert: false,
            })
        } else {
            panic!(
                "no supported screen capture protocol (need ext-image-copy-capture-v1 or zwlr-screencopy-v3)"
            );
        }
    }

    pub(super) fn y_invert(&self) -> bool {
        match self {
            Backend::Ext(_) => false,
            Backend::Wlr(wlr) => wlr.y_invert,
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
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                capture.width = width;
                capture.height = height;
                capture.buffer = None;
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                if let Backend::Ext(ext) = &mut capture.backend
                    && ext.format.is_none()
                {
                    ext.format = match format {
                        WEnum::Value(Format::Argb8888) => Some(Format::Argb8888),
                        WEnum::Value(Format::Xrgb8888) => Some(Format::Xrgb8888),
                        _ => None,
                    };
                }
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                if let Backend::Ext(ext) = &mut capture.backend {
                    ext.constraints_ready = true;
                }
                capture.capture_next();
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                panic!("ext image capture session stopped")
            }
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
        match event {
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                capture
                    .damage
                    .add(x as u32, y as u32, width as u32, height as u32);
            }
            ext_image_copy_capture_frame_v1::Event::Transform { .. }
            | ext_image_copy_capture_frame_v1::Event::PresentationTime { .. } => {}
            ext_image_copy_capture_frame_v1::Event::Ready => {
                frame.destroy();
                if let Backend::Ext(ext) = &mut capture.backend {
                    ext.frame = None;
                }
                capture.publish();
                capture.capture_next();
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                frame.destroy();
                capture.damage.clear();
                capture.buffer = None;
                if let Backend::Ext(ext) = &mut capture.backend {
                    ext.frame = None;
                    if matches!(reason, WEnum::Value(FailureReason::BufferConstraints)) {
                        ext.constraints_ready = false;
                    }
                }
                capture.capture_next();
            }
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
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let format = match format {
                    WEnum::Value(Format::Argb8888) => Format::Argb8888,
                    WEnum::Value(Format::Xrgb8888) => Format::Xrgb8888,
                    _ => panic!("unsupported wl_shm format"),
                };
                capture.width = width;
                capture.height = height;
                if !capture
                    .buffer
                    .as_ref()
                    .is_some_and(|buffer| buffer.compatible(width, height, stride, format))
                {
                    capture.buffer = Some(ShmBuffer::new(
                        &capture.shm,
                        &capture.queue_handle,
                        width,
                        height,
                        stride,
                        format,
                    ));
                }
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                if let Backend::Wlr(wlr) = &mut capture.backend {
                    let flags = match flags {
                        WEnum::Value(flags) => flags,
                        _ => WlrFrameFlags::empty(),
                    };
                    wlr.y_invert = flags.contains(WlrFrameFlags::YInvert);
                }
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                capture.damage.add(x, y, width, height);
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                let buffer = capture
                    .buffer
                    .as_ref()
                    .expect("capture buffer")
                    .buffer
                    .clone();
                if let Backend::Wlr(WlrBackend {
                    frame: Some(frame), ..
                }) = &capture.backend
                {
                    frame.copy_with_damage(&buffer);
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                frame.destroy();
                if let Backend::Wlr(wlr) = &mut capture.backend {
                    wlr.frame = None;
                }
                capture.publish();
                capture.capture_next();
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                frame.destroy();
                capture.damage.clear();
                if let Backend::Wlr(wlr) = &mut capture.backend {
                    wlr.frame = None;
                }
                capture.capture_next();
            }
            _ => {}
        }
    }
}
