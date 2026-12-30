use smallvec::SmallVec;
use std::collections::HashMap;
use std::io;
use xkbcommon::xkb::{self, Keycode, Keysym, LayoutIndex, ModMask};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Code(pub(super) u16);

impl Code {
    const OFFSET: u32 = 8;

    fn mapped(map: &xkb::Keymap) -> impl Iterator<Item = Self> {
        let first = map.min_keycode().raw().saturating_sub(Self::OFFSET);
        let last = map.max_keycode().raw().saturating_sub(Self::OFFSET);
        let end = last.min(u32::from(libc::KEY_MAX));
        (first.max(1)..=end).filter_map(move |raw| {
            let code = Self(raw as u16);
            match map.key_get_name(code.into())? {
                "LVL3" | "LVL5" | "ALT" | "META" | "SUPR" | "HYPR" => None,
                _ => Some(code),
            }
        })
    }
}

impl From<Code> for Keycode {
    fn from(code: Code) -> Self {
        Self::new(u32::from(code.0) + Code::OFFSET)
    }
}

#[derive(Clone, Copy)]
struct Binding {
    code: Code,
    modifiers: ModMask,
}

impl Binding {
    fn rank(self) -> (bool, u32, u16) {
        let code = self.code.0;
        let extended = u32::from(code) + Code::OFFSET > u32::from(u8::MAX);
        (extended, self.modifiers.count_ones(), code)
    }
}

pub(super) struct Stroke {
    pub(super) code: Code,
    pub(super) temporary: SmallVec<[Code; 2]>,
}

#[derive(Default)]
struct Modifiers {
    momentary: ModMask,
    locks: ModMask,
    keys: Vec<(ModMask, Code)>,
}

impl Modifiers {
    fn discover(map: &xkb::Keymap, group: LayoutIndex) -> Self {
        let probe = || {
            let mut state = xkb::State::new(map);
            state.update_mask(0, 0, 0, 0, 0, group);
            state
        };
        let mut state = probe();
        let mut modifiers = Self::default();
        for code in Code::mapped(map) {
            let key = code.into();
            state.update_key(key, xkb::KeyDirection::Down);
            let mask = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_key(key, xkb::KeyDirection::Up);
            let locked = state.serialize_mods(xkb::STATE_MODS_EFFECTIVE);
            let layout = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
            if locked != 0 || layout != group {
                modifiers.locks |= locked;
                state = probe();
                continue;
            }
            if mask.is_power_of_two() && mask & modifiers.momentary == 0 {
                modifiers.momentary |= mask;
                modifiers.keys.push((mask, code));
            }
        }
        modifiers
    }

    fn resolve(&self, masks: &[ModMask]) -> Option<ModMask> {
        let available = self.momentary | self.locks;
        masks
            .iter()
            .copied()
            .filter(|mask| mask & !available == 0)
            .min_by_key(|mask| (mask & self.locks != 0, mask.count_ones()))
            .map(|mask| mask & self.momentary)
    }
}

struct Group {
    routes: HashMap<Keysym, Binding>,
    modifiers: Modifiers,
}

impl Group {
    fn load(map: &xkb::Keymap, group: LayoutIndex) -> Self {
        let mut bindings = Self {
            routes: HashMap::new(),
            modifiers: Modifiers::discover(map, group),
        };
        for code in Code::mapped(map) {
            bindings.register(map, group, code);
        }
        bindings
    }

    fn register(&mut self, map: &xkb::Keymap, group: LayoutIndex, code: Code) {
        let key = code.into();
        let mut masks = [0; ModMask::BITS as usize];
        for level in 0..map.num_levels_for_key(key, group) {
            let n = map.key_get_mods_for_level(key, group, level, &mut masks);
            let Some(modifiers) = self.modifiers.resolve(&masks[..n]) else {
                continue;
            };
            let binding = Binding { code, modifiers };
            let symbols = map.key_get_syms_by_level(key, group, level);
            for &symbol in symbols.iter().filter(|s| s.raw() != 0) {
                let best = self.routes.entry(symbol).or_insert(binding);
                *best = std::cmp::min_by_key(*best, binding, |b| b.rank());
            }
        }
    }
}

pub(super) struct Layout {
    groups: Box<[Group]>,
    pub(super) state: xkb::State,
}

impl Layout {
    pub(super) fn load() -> io::Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let flags = xkb::KEYMAP_COMPILE_NO_FLAGS;
        let map = xkb::Keymap::new_from_names(&context, "", "", "", "", None, flags)
            .ok_or_else(|| io::Error::other("cannot compile the XKB keymap"))?;
        let groups: Box<[_]> = (0..map.num_layouts())
            .map(|group| Group::load(&map, group))
            .collect();
        if groups.iter().all(|group| group.routes.is_empty()) {
            return Err(io::Error::other("XKB has no usable keys"));
        }
        Ok(Self {
            groups,
            state: xkb::State::new(&map),
        })
    }

    pub(super) fn codes(&self) -> impl Iterator<Item = Code> {
        let mut enabled = [false; libc::KEY_CNT];
        for group in &self.groups {
            let keys = group.routes.values().map(|binding| binding.code);
            let modifiers = group.modifiers.keys.iter().map(|&(_, code)| code);
            for Code(code) in keys.chain(modifiers) {
                enabled[usize::from(code)] = true;
            }
        }
        enabled
            .into_iter()
            .enumerate()
            .filter_map(|(code, used)| used.then_some(Code(code as u16)))
    }

    pub(super) fn stroke(&self, symbol: Keysym) -> Option<Stroke> {
        let index = self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        let group = self.groups.get(index as usize)?;
        let &Binding { code, modifiers } = group.routes.get(&symbol)?;
        let mut temporary = SmallVec::new();
        if modifiers != 0 && self.state.key_get_one_sym(code.into()) != symbol {
            let active = self.state.serialize_mods(xkb::STATE_MODS_EFFECTIVE);
            let needed = modifiers & !active;
            let keys = group.modifiers.keys.iter();
            let missing = keys.filter(|&&(mask, _)| needed & mask != 0);
            temporary.extend(missing.map(|&(_, key)| key));
        }
        Some(Stroke { code, temporary })
    }
}
