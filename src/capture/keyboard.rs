use rustix::ioctl::{IntegerSetter, NoArg, Opcode, Setter, ioctl, opcode};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem::{size_of_val, zeroed};
use std::slice;
use xkbcommon::xkb::{self, Keycode};

#[derive(Clone, Copy)]
pub enum KeyboardEvent {
    Key {
        client_id: usize,
        keysym: u32,
        pressed: bool,
    },
    ClientDisconnected {
        client_id: usize,
    },
}

pub struct Keyboard {
    device: UinputDevice,
    keymap: KeyMap,
    pressed_keys: HashMap<usize, HashMap<u32, KeyRoute>>,
    active_keycodes: HashMap<u32, usize>,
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
    fn keycodes(&self) -> impl Iterator<Item = u32> + '_ {
        std::iter::once(self.keycode).chain(self.modifiers.iter().copied())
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

impl Keyboard {
    pub fn new() -> Self {
        let keymap = KeyMap::new();
        let device = UinputDevice::new(keymap.keycodes());

        Self {
            device,
            keymap,
            pressed_keys: HashMap::new(),
            active_keycodes: HashMap::new(),
        }
    }

    pub fn handle(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Key {
                client_id,
                keysym,
                pressed: true,
            } => self.press(client_id, keysym),
            KeyboardEvent::Key {
                client_id,
                keysym,
                pressed: false,
            } => self.release(client_id, keysym),
            KeyboardEvent::ClientDisconnected { client_id } => self.disconnect(client_id),
        }
    }

    fn press(&mut self, client_id: usize, keysym: u32) {
        let Some(route) = self.keymap.route(keysym) else {
            return;
        };
        if self
            .pressed_keys
            .get(&client_id)
            .is_some_and(|keys| keys.contains_key(&keysym))
        {
            return;
        }

        for &modifier in route.modifiers.iter() {
            self.update_keycode(modifier, true);
        }
        self.update_keycode(route.keycode, true);
        self.pressed_keys
            .entry(client_id)
            .or_default()
            .insert(keysym, route);
    }

    fn release(&mut self, client_id: usize, keysym: u32) {
        let route = self
            .pressed_keys
            .get_mut(&client_id)
            .and_then(|keys| keys.remove(&keysym));
        let Some(route) = route else {
            return;
        };

        if self
            .pressed_keys
            .get(&client_id)
            .is_some_and(HashMap::is_empty)
        {
            self.pressed_keys.remove(&client_id);
        }
        self.release_route(route);
    }

    fn disconnect(&mut self, client_id: usize) {
        let Some(keys) = self.pressed_keys.remove(&client_id) else {
            return;
        };
        for route in keys.into_values() {
            self.release_route(route);
        }
    }

    fn release_route(&mut self, route: KeyRoute) {
        self.update_keycode(route.keycode, false);
        for &modifier in route.modifiers.iter().rev() {
            self.update_keycode(modifier, false);
        }
    }

    fn update_keycode(&mut self, keycode: u32, pressed: bool) {
        match self.active_keycodes.entry(keycode) {
            Entry::Occupied(mut entry) => match (pressed, *entry.get()) {
                (true, _) => *entry.get_mut() += 1,
                (false, 1) => {
                    entry.remove();
                    self.device.key(keycode, false);
                }
                (false, _) => *entry.get_mut() -= 1,
            },
            Entry::Vacant(entry) if pressed => {
                entry.insert(1);
                self.device.key(keycode, true);
            }
            _ => {}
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

        let mod_kcs = Self::build_modifier_keycodes(&keymap);
        let mut routes = Self {
            routes: HashMap::new(),
        };
        if keymap.num_layouts() == 0 {
            return routes;
        }

        for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
            let key = Keycode::new(kc);
            for level in 0..keymap.num_levels_for_key(key, 0) {
                if let Some(modifiers) = Self::best_modifiers(&keymap, &mod_kcs, key, level) {
                    let route = KeyRoute {
                        keycode: kc - 8,
                        modifiers,
                    };
                    for &keysym in keymap.key_get_syms_by_level(key, 0, level) {
                        routes.insert(keysym.raw(), &route);
                    }
                }
            }
        }

        routes
    }

    fn route(&self, keysym: u32) -> Option<KeyRoute> {
        self.routes.get(&keysym).cloned()
    }

    fn keycodes(&self) -> HashSet<u32> {
        self.routes.values().flat_map(KeyRoute::keycodes).collect()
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

    fn insert(&mut self, raw: u32, route: &KeyRoute) {
        if raw == 0 {
            return;
        }
        self.routes
            .entry(raw)
            .and_modify(|e| {
                if route.score() < e.score() {
                    *e = route.clone();
                }
            })
            .or_insert_with(|| route.clone());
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
                ioctl(
                    &file,
                    IntegerSetter::<UI_SET_KEYBIT>::new_usize(keycode as usize),
                )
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
        unsafe { ioctl(&file, NoArg::<UI_DEV_CREATE>::new()) }.expect("create uinput keyboard");

        Self { file }
    }

    fn key(&mut self, keycode: u32, pressed: bool) {
        let mut key = unsafe { zeroed::<libc::input_event>() };
        key.type_ = Self::EV_KEY;
        key.code = keycode.try_into().expect("uinput keycode exceeds u16");
        key.value = i32::from(pressed);

        let mut sync = unsafe { zeroed::<libc::input_event>() };
        sync.type_ = Self::EV_SYN;
        sync.code = Self::SYN_REPORT;

        let events = [key, sync];
        let bytes =
            unsafe { slice::from_raw_parts(events.as_ptr().cast::<u8>(), size_of_val(&events)) };
        self.file.write_all(bytes).expect("write uinput key event");
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        let _ = unsafe { ioctl(&self.file, NoArg::<UI_DEV_DESTROY>::new()) };
    }
}
