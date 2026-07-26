use std::time::Instant;

use wayland_client::delegate_noop;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use crate::capture::Capture;

#[derive(Clone, Copy)]
pub struct PointerEvent {
    pub client_id: usize,
    pub x: u16,
    pub y: u16,
    pub button_mask: u8,
}

pub struct Pointer {
    pointer: ZwlrVirtualPointerV1,
    client_id: Option<usize>,
    mask: u8,
    x: u16,
    y: u16,
    start: Instant,
}

impl Pointer {
    pub fn new(pointer: ZwlrVirtualPointerV1) -> Self {
        pointer.axis_source(AxisSource::Wheel);
        Self {
            pointer,
            client_id: None,
            mask: 0,
            x: u16::MAX,
            y: u16::MAX,
            start: Instant::now(),
        }
    }

    pub fn handle(&mut self, event: PointerEvent, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }

        let time = self.start.elapsed().as_millis() as u32;
        if self.client_id != Some(event.client_id) {
            self.client_id = Some(event.client_id);
            self.x = event.x;
            self.y = event.y;
        } else if self.x != event.x || self.y != event.y {
            let max_x = width.saturating_sub(1);
            let max_y = height.saturating_sub(1);
            self.pointer.motion_absolute(
                time,
                u32::from(event.x).min(max_x),
                u32::from(event.y).min(max_y),
                max_x,
                max_y,
            );
            self.x = event.x;
            self.y = event.y;
        }

        let diff = self.mask ^ event.button_mask;
        for (bit, code) in [(0, 0x110), (1, 0x112), (2, 0x111), (7, 0x116)] {
            if diff & (1 << bit) == 0 {
                continue;
            }
            let state = if event.button_mask & (1 << bit) != 0 {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            self.pointer.button(time, code, state);
        }

        for (bit, axis, value, discrete) in [
            (3, Axis::VerticalScroll, -15.0, -1),
            (4, Axis::VerticalScroll, 15.0, 1),
            (5, Axis::HorizontalScroll, -15.0, -1),
            (6, Axis::HorizontalScroll, 15.0, 1),
        ] {
            if diff & (1 << bit) != 0 && event.button_mask & (1 << bit) == 0 {
                self.pointer.axis_discrete(time, axis, value, discrete);
            }
        }

        self.mask = event.button_mask;
        self.pointer.frame();
    }
}

delegate_noop!(Capture: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Capture: ignore ZwlrVirtualPointerV1);
