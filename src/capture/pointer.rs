use std::time::Instant;

use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::{QueueHandle, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::capture::Capture;

pub(super) type PointerManager = ZwlrVirtualPointerManagerV1;

#[derive(Clone, Copy)]
pub struct PointerEvent {
    client_id: usize,
    position: [u16; 2],
    button_mask: u8,
}

impl PointerEvent {
    pub fn new(client_id: usize, position: [u16; 2], button_mask: u8) -> Self {
        Self {
            client_id,
            position,
            button_mask,
        }
    }
}

pub enum PointerInput {
    Sample(PointerEvent),
    Disconnect(usize),
}

pub struct Pointer {
    pointer: ZwlrVirtualPointerV1,
    last: Option<PointerEvent>,
    start: Instant,
}

impl Pointer {
    const WHEEL: u8 = 0b0111_1000;

    pub fn for_output(
        manager: &PointerManager,
        output: &WlOutput,
        queue: &QueueHandle<Capture>,
    ) -> Self {
        let output = Some(output);
        let pointer = manager.create_virtual_pointer_with_output(None, output, queue, ());
        Self {
            pointer,
            last: None,
            start: Instant::now(),
        }
    }

    pub fn handle(&mut self, event: PointerEvent, size: [u16; 2]) {
        let last = self.last.replace(event);
        let moved = last.map(|last| last.position) != Some(event.position);
        let changed = last.map_or(0, |last| last.button_mask) ^ event.button_mask;
        let scroll = changed & !event.button_mask & Self::WHEEL;
        let buttons = changed & !Self::WHEEL;
        if !moved && buttons == 0 && scroll == 0 {
            return;
        }

        let time = self.start.elapsed().as_millis() as u32;
        if moved {
            let [width, height] = size.map(u32::from);
            let [x, y] = event.position.map(u32::from);
            let max_x = width.saturating_sub(1);
            let max_y = height.saturating_sub(1);
            self.pointer
                .motion_absolute(time, x.min(max_x), y.min(max_y), width, height);
        }

        if buttons != 0 {
            self.set_buttons(time, event.button_mask, buttons);
        }
        if scroll != 0 {
            self.scroll(time, scroll);
        }
        self.pointer.frame();
    }

    fn scroll(&self, time: u32, mask: u8) {
        self.pointer.axis_source(AxisSource::Wheel);
        let axes = [
            (3, Axis::VerticalScroll, -1),
            (4, Axis::VerticalScroll, 1),
            (5, Axis::HorizontalScroll, -1),
            (6, Axis::HorizontalScroll, 1),
        ];
        for (bit, axis, steps) in axes {
            if mask & (1 << bit) != 0 {
                let distance = f64::from(steps) * 15.0;
                self.pointer.axis_discrete(time, axis, distance, steps);
            }
        }
    }

    pub fn disconnect(&mut self, client_id: usize) {
        if self.last.is_some_and(|last| last.client_id == client_id) {
            self.release();
        }
    }

    fn release(&mut self) {
        let Some(last) = self.last.take() else { return };
        let buttons = last.button_mask & !Self::WHEEL;
        if buttons != 0 {
            let time = self.start.elapsed().as_millis() as u32;
            self.set_buttons(time, 0, buttons);
            self.pointer.frame();
        }
    }

    fn set_buttons(&self, time: u32, mask: u8, diff: u8) {
        for (bit, code) in [(0, 0x110), (1, 0x112), (2, 0x111), (7, 0x116)] {
            if diff & (1 << bit) == 0 {
                continue;
            }
            let state = if mask & (1 << bit) != 0 {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            self.pointer.button(time, code, state);
        }
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.release();
        self.pointer.destroy();
    }
}

delegate_noop!(Capture: ignore PointerManager);
delegate_noop!(Capture: ignore ZwlrVirtualPointerV1);
