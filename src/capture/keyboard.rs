use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::io::write;
use std::collections::{HashMap, hash_map::Entry};
use std::os::fd::{AsFd, OwnedFd};
use std::time::Instant;
use xkbcommon::xkb::{self, Keycode};

use wayland_client::delegate_noop;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

use crate::capture::Capture;

#[derive(Clone, Copy)]
pub struct KeyboardEvent {
    pub keysym: u32,
    pub pressed: bool,
}

delegate_noop!(Capture: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Capture: ignore ZwpVirtualKeyboardV1);

pub struct Keyboard {
    keyboard: ZwpVirtualKeyboardV1,
    _keymap_fd: OwnedFd,
    routes: HashMap<u32, KeyRoute>,
    pressed_keys: HashMap<u32, KeyRoute>,
    active_keycodes: HashMap<u32, usize>,
    start: Instant,
}

#[derive(Clone)]
struct KeyRoute {
    keycode: u32,
    modifiers: Box<[u32]>,
}

impl KeyRoute {
    fn score(&self) -> (bool, bool, usize, u32) {
        (
            self.keycode > 247,
            !(2..=58).contains(&self.keycode),
            self.modifiers.len(),
            self.keycode,
        )
    }
}

impl Keyboard {
    pub fn new(
        manager: &ZwpVirtualKeyboardManagerV1,
        seat: &wayland_client::protocol::wl_seat::WlSeat,
        queue_handle: &wayland_client::QueueHandle<crate::capture::Capture>,
    ) -> Option<Self> {
        let keyboard = manager.create_virtual_keyboard(seat, queue_handle, ());

        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;

        let routes = Self::build_routes(&keymap);

        let keymap_str = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let len = keymap_str.len();

        let keymap_fd = memfd_create("keymap", MemfdFlags::CLOEXEC).expect("memfd_create");
        ftruncate(&keymap_fd, len as u64).expect("ftruncate");
        write(&keymap_fd, keymap_str.as_bytes()).expect("write keymap");

        keyboard.keymap(xkb::KEYMAP_FORMAT_TEXT_V1, keymap_fd.as_fd(), len as u32);

        Some(Self {
            keyboard,
            _keymap_fd: keymap_fd,
            routes,
            pressed_keys: HashMap::new(),
            active_keycodes: HashMap::new(),
            start: Instant::now(),
        })
    }

    pub fn handle(&mut self, event: KeyboardEvent) {
        let time = self.start.elapsed().as_millis() as u32;
        if event.pressed {
            let Some(route) = self.routes.get(&event.keysym).cloned() else {
                return;
            };
            if self.pressed_keys.contains_key(&event.keysym) {
                return;
            }
            for &modifier in route.modifiers.iter() {
                self.update_keycode(time, modifier, true);
            }
            self.update_keycode(time, route.keycode, true);
            self.pressed_keys.insert(event.keysym, route);
        } else if let Some(route) = self.pressed_keys.remove(&event.keysym) {
            self.update_keycode(time, route.keycode, false);
            for &modifier in route.modifiers.iter().rev() {
                self.update_keycode(time, modifier, false);
            }
        }
    }

    fn update_keycode(&mut self, time: u32, keycode: u32, pressed: bool) {
        match self.active_keycodes.entry(keycode) {
            Entry::Occupied(mut entry) => match (pressed, *entry.get()) {
                (true, _) => *entry.get_mut() += 1,
                (false, 1) => {
                    entry.remove();
                    self.keyboard.key(time, keycode, 0);
                }
                (false, _) => *entry.get_mut() -= 1,
            },
            Entry::Vacant(entry) if pressed => {
                entry.insert(1);
                self.keyboard.key(time, keycode, 1);
            }
            _ => {}
        }
    }

    fn build_routes(keymap: &xkb::Keymap) -> HashMap<u32, KeyRoute> {
        let mod_kcs = Self::build_modifier_keycodes(keymap);
        let mut routes = HashMap::new();
        if keymap.num_layouts() == 0 {
            return routes;
        }

        for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
            let key = Keycode::new(kc);
            for level in 0..keymap.num_levels_for_key(key, 0) {
                if let Some(modifiers) = Self::best_modifiers(keymap, &mod_kcs, key, level) {
                    let route = KeyRoute {
                        keycode: kc - 8,
                        modifiers,
                    };
                    for &keysym in keymap.key_get_syms_by_level(key, 0, level) {
                        Self::update_route(&mut routes, keysym.raw(), &route);
                    }
                }
            }
        }

        routes
    }

    fn build_modifier_keycodes(keymap: &xkb::Keymap) -> HashMap<xkb::ModIndex, u32> {
        let mut state = xkb::State::new(keymap);
        let mut modifier_keycodes = HashMap::new();

        for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
            let key = Keycode::new(kc);
            let before = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_key(key, xkb::KeyDirection::Down);
            let after = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_key(key, xkb::KeyDirection::Up);

            let added = after & !before;
            if added.count_ones() == 1 {
                modifier_keycodes
                    .entry(added.trailing_zeros())
                    .or_insert(kc - 8);
            }
        }

        modifier_keycodes
    }

    fn best_modifiers(
        keymap: &xkb::Keymap,
        mod_kcs: &HashMap<xkb::ModIndex, u32>,
        key: Keycode,
        level: u32,
    ) -> Option<Box<[u32]>> {
        let mut masks = [xkb::ModMask::default(); 16];
        let num_masks = keymap.key_get_mods_for_level(key, 0, level, &mut masks);

        if num_masks == 0 {
            return Some(Box::default());
        }

        masks[..num_masks]
            .iter()
            .filter_map(|&mask| {
                let mut mods = Vec::new();
                for i in 0..keymap.num_mods() {
                    if mask & 1_u32.checked_shl(i)? != 0 {
                        mods.push(*mod_kcs.get(&i)?);
                    }
                }
                Some(mods.into_boxed_slice())
            })
            .min_by_key(|m| m.len())
    }

    fn update_route(routes: &mut HashMap<u32, KeyRoute>, raw: u32, route: &KeyRoute) {
        if raw == 0 {
            return;
        }
        routes
            .entry(raw)
            .and_modify(|e| {
                if route.score() < e.score() {
                    *e = route.clone();
                }
            })
            .or_insert_with(|| route.clone());
    }
}
