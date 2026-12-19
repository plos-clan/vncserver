use rustix::ioctl::{IntegerSetter, NoArg, Opcode, Setter, ioctl, opcode};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem::{size_of_val, zeroed};
use std::slice;
use tokio::sync::mpsc;
use vncserver::server::ServerEvent;
use xkbcommon::xkb::{self, Keycode};

use crate::capture::{EventSender, PointerEvent, PointerInput};

pub struct Input {
    pub pointer: EventSender<PointerInput>,
    pub clipboard: EventSender<String>,
}

impl Input {
    pub fn run(self, mut events: mpsc::UnboundedReceiver<ServerEvent>) {
        let keymap = KeyMap::new();
        let codes = keymap.keycodes();
        let capacity = codes.iter().max().copied().unwrap_or_default() as usize + 1;
        let mut keyboard = Keyboard {
            device: UinputDevice::new(codes),
            keymap: &keymap,
            pressed_keys: HashMap::new(),
            active_keycodes: vec![0; capacity],
        };
        while let Some(event) = events.blocking_recv() {
            self.dispatch(&mut keyboard, event);
        }
    }

    fn dispatch(&self, keyboard: &mut Keyboard<'_>, event: ServerEvent) {
        match event {
            ServerEvent::PointerMove {
                client_id,
                x,
                y,
                button_mask,
            } => {
                let point = PointerEvent::new(client_id, [x, y], button_mask);
                self.pointer.send(PointerInput::Sample(point));
            }
            ServerEvent::KeyPress {
                client_id,
                key,
                down,
            } => keyboard.transition(client_id, key, down),
            ServerEvent::ClientDisconnected { client_id } => {
                self.pointer.send(PointerInput::Disconnect(client_id));
                keyboard.disconnect(client_id);
            }
            ServerEvent::CutText { text, .. } => {
                self.clipboard.send(text);
            }
            ServerEvent::ClientConnected { .. } => {}
        }
    }
}

struct Keyboard<'a> {
    device: UinputDevice,
    keymap: &'a KeyMap,
    pressed_keys: HashMap<usize, HashMap<u32, &'a KeyRoute>>,
    active_keycodes: Vec<usize>,
}

struct KeyMap {
    routes: HashMap<u32, KeyRoute>,
}

#[derive(Clone)]
struct KeyRoute {
    keycode: u32,
    modifiers: Box<[u32]>,
}

impl KeyRoute {
    fn keycodes(&self) -> impl DoubleEndedIterator<Item = u32> + '_ {
        self.modifiers
            .iter()
            .copied()
            .chain(std::iter::once(self.keycode))
    }

    fn score(&self) -> (bool, bool, usize, u32) {
        (
            self.keycode > 247,
            !(2..=58).contains(&self.keycode),
            self.modifiers.len(),
            self.keycode,
        )
    }
}

impl Keyboard<'_> {
    fn transition(&mut self, client_id: usize, keysym: u32, down: bool) {
        let Some(route) = self.keymap.routes.get(&keysym) else {
            return;
        };
        let keys = self.pressed_keys.entry(client_id).or_default();
        if down && keys.insert(keysym, route).is_none() {
            for code in route.keycodes() {
                self.update_keycode(code, true);
            }
        } else if !down && keys.remove(&keysym).is_some() {
            self.release_route(route);
        }
        self.device.flush();
    }

    fn disconnect(&mut self, client_id: usize) {
        let Some(keys) = self.pressed_keys.remove(&client_id) else {
            return;
        };
        for route in keys.into_values() {
            self.release_route(route);
        }
        self.device.flush();
    }

    fn release_route(&mut self, route: &KeyRoute) {
        for code in route.keycodes().rev() {
            self.update_keycode(code, false);
        }
    }

    fn update_keycode(&mut self, code: u32, pressed: bool) {
        let count = &mut self.active_keycodes[code as usize];
        let changed = if pressed {
            *count += 1;
            *count == 1
        } else {
            *count -= 1;
            *count == 0
        };
        if changed {
            self.device.key(code, pressed);
        }
    }
}

impl KeyMap {
    fn new() -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("default xkb keymap");

        let modifiers = Modifiers::discover(&keymap);
        let mut routes = Self {
            routes: HashMap::new(),
        };
        if keymap.num_layouts() == 0 {
            return routes;
        }

        let codes = keymap.min_keycode().raw()..=keymap.max_keycode().raw();
        for key in codes.map(Keycode::new) {
            routes.register(&keymap, &modifiers, key);
        }
        routes
    }

    fn register(&mut self, keymap: &xkb::Keymap, mods: &Modifiers, key: Keycode) {
        let keycode = key.raw() - 8;
        for level in 0..keymap.num_levels_for_key(key, 0) {
            let Some(modifiers) = mods.best(keymap, key, level) else {
                continue;
            };
            let route = KeyRoute { keycode, modifiers };
            for &symbol in keymap.key_get_syms_by_level(key, 0, level) {
                self.insert(symbol.raw(), &route);
            }
        }
    }

    fn keycodes(&self) -> HashSet<u32> {
        self.routes
            .values()
            .flat_map(|route| route.keycodes())
            .collect()
    }

    fn insert(&mut self, raw: u32, route: &KeyRoute) {
        if raw == 0 {
            return;
        }
        match self.routes.entry(raw) {
            Entry::Occupied(mut slot) if route.score() < slot.get().score() => {
                slot.get_mut().clone_from(route);
            }
            Entry::Vacant(slot) => {
                slot.insert(route.clone());
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Modifiers {
    available: xkb::ModMask,
    codes: [u32; xkb::ModMask::BITS as usize],
}

impl Modifiers {
    fn discover(keymap: &xkb::Keymap) -> Self {
        let mut state = xkb::State::new(keymap);
        let mut modifiers = Self::default();
        let codes = keymap.min_keycode().raw()..=keymap.max_keycode().raw();
        for key in codes.map(Keycode::new) {
            let before = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_key(key, xkb::KeyDirection::Down);
            let after = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_key(key, xkb::KeyDirection::Up);
            let added = after & !before;
            if added.count_ones() != 1 || modifiers.available & added != 0 {
                continue;
            }
            modifiers.available |= added;
            modifiers.codes[added.trailing_zeros() as usize] = key.raw() - 8;
        }
        modifiers
    }

    fn best(&self, keymap: &xkb::Keymap, key: Keycode, level: u32) -> Option<Box<[u32]>> {
        let mut masks = [0; xkb::ModMask::BITS as usize];
        let count = keymap.key_get_mods_for_level(key, 0, level, &mut masks);
        if count == 0 {
            return Some(Box::default());
        }
        let mut bits = masks[..count]
            .iter()
            .copied()
            .filter(|mask| mask & !self.available == 0)
            .min_by_key(|mask| mask.count_ones())?;
        let mut codes = Vec::with_capacity(bits.count_ones() as usize);
        while bits != 0 {
            let index = bits.trailing_zeros() as usize;
            codes.push(self.codes[index]);
            bits &= bits - 1;
        }
        Some(codes.into_boxed_slice())
    }
}

const UINPUT_IOCTL_BASE: u8 = b'U';
const UI_DEV_CREATE: Opcode = opcode::none(UINPUT_IOCTL_BASE, 1);
const UI_DEV_DESTROY: Opcode = opcode::none(UINPUT_IOCTL_BASE, 2);
const UI_DEV_SETUP: Opcode = opcode::write::<libc::uinput_setup>(UINPUT_IOCTL_BASE, 3);
const UI_SET_EVBIT: Opcode = opcode::write::<libc::c_int>(UINPUT_IOCTL_BASE, 100);
const UI_SET_KEYBIT: Opcode = opcode::write::<libc::c_int>(UINPUT_IOCTL_BASE, 101);

struct UinputDevice {
    file: File,
    events: Vec<libc::input_event>,
}

impl UinputDevice {
    const NAME: &[u8] = b"vncserver keyboard";
    const BUS_VIRTUAL: u16 = 0x06;
    const EV_SYN: u16 = 0;
    const EV_KEY: u16 = 1;
    const SYN_REPORT: u16 = 0;

    fn new(keycodes: impl IntoIterator<Item = u32>) -> Self {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .expect("open /dev/uinput");

        unsafe {
            ioctl(
                &file,
                IntegerSetter::<UI_SET_EVBIT>::new_usize(Self::EV_KEY.into()),
            )
        }
        .expect("enable uinput key events");

        for keycode in keycodes {
            unsafe {
                let enable = IntegerSetter::<UI_SET_KEYBIT>::new_usize(keycode as usize);
                ioctl(&file, enable)
            }
            .expect("enable uinput keycode");
        }

        let mut setup = unsafe { zeroed::<libc::uinput_setup>() };
        setup.id.bustype = Self::BUS_VIRTUAL;
        for (target, source) in setup.name.iter_mut().zip(Self::NAME) {
            *target = *source as libc::c_char;
        }
        unsafe { ioctl(&file, Setter::<UI_DEV_SETUP, _>::new(setup)) }
            .expect("configure uinput keyboard");
        let created = unsafe { ioctl(&file, NoArg::<UI_DEV_CREATE>::new()) };
        created.expect("create uinput keyboard");

        Self {
            file,
            events: Vec::new(),
        }
    }

    fn key(&mut self, keycode: u32, pressed: bool) {
        let mut key = unsafe { zeroed::<libc::input_event>() };
        key.type_ = Self::EV_KEY;
        key.code = keycode.try_into().expect("uinput keycode exceeds u16");
        key.value = i32::from(pressed);

        self.events.push(key);
    }

    fn flush(&mut self) {
        if self.events.is_empty() {
            return;
        }
        let mut sync = unsafe { zeroed::<libc::input_event>() };
        sync.type_ = Self::EV_SYN;
        sync.code = Self::SYN_REPORT;

        self.events.push(sync);
        let events = self.events.as_slice();
        let length = size_of_val(events);
        let bytes = unsafe { slice::from_raw_parts(events.as_ptr().cast(), length) };
        self.file.write_all(bytes).expect("write uinput key frame");
        self.events.clear();
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        let _ = unsafe { ioctl(&self.file, NoArg::<UI_DEV_DESTROY>::new()) };
    }
}
