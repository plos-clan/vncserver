use smallvec::SmallVec;
use std::time::Instant;

use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
pub(super) use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 as PointerManager,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::Queue;
use crate::server::PointerEvent;

pub(super) struct Pointer {
    pointer: ZwlrVirtualPointerV1,
    position: Option<[u16; 2]>,
    held: SmallVec<[(usize, u8); 2]>,
    start: Instant,
}

impl Pointer {
    pub(super) fn new(manager: &PointerManager, output: &WlOutput, qh: &Queue) -> Self {
        let output = Some(output);
        let pointer = manager.create_virtual_pointer_with_output(None, output, qh, ());
        Self {
            pointer,
            position: None,
            held: SmallVec::new(),
            start: Instant::now(),
        }
    }

    pub(super) fn handle(&mut self, event: PointerEvent, size: [u16; 2]) {
        let moved = self.position.replace(event.position) != Some(event.position);
        let (buttons, scroll) = self.transition(event.client_id, event.button_mask);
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

    fn held_mask(&self) -> u8 {
        let held = self.held.iter().fold(0, |mask, &(_, bits)| mask | bits);
        held & !PointerEvent::WHEEL
    }

    fn transition(&mut self, client: usize, mask: u8) -> (u8, u8) {
        let index = self.held.iter().position(|&(id, _)| id == client);
        let previous = index.map_or(0, |i| self.held[i].1);
        if previous == mask {
            return (0, 0);
        }
        if let Some(index) = index {
            self.held.swap_remove(index);
        }
        let buttons = (previous ^ mask) & !PointerEvent::WHEEL & !self.held_mask();
        let scroll = mask & !previous & PointerEvent::WHEEL;
        if mask != 0 {
            self.held.push((client, mask));
        }
        (buttons, scroll)
    }

    pub(super) fn disconnect(&mut self, client: usize) {
        self.position = None;
        let (buttons, _) = self.transition(client, 0);
        self.release(buttons);
    }

    fn release(&self, buttons: u8) {
        if buttons == 0 {
            return;
        }
        let time = self.start.elapsed().as_millis() as u32;
        self.set_buttons(time, 0, buttons);
        self.pointer.frame();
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
        self.release(self.held_mask());
        self.pointer.destroy();
    }
}
