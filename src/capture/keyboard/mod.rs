mod layout;
mod uinput;

use smallvec::SmallVec;
use std::collections::HashMap;
use std::io;
use xkbcommon::xkb::{KeyDirection, Keysym};

use layout::{Code, Layout};
use uinput::Uinput;

#[derive(argh::FromArgValue)]
pub enum KeyboardMode {
    Auto,
    Uinput,
    Disabled,
}

impl KeyboardMode {
    pub(super) fn open(self) -> io::Result<Option<Keyboard>> {
        if matches!(self, Self::Disabled) {
            return Ok(None);
        }
        match Keyboard::open() {
            Err(error) if matches!(self, Self::Auto) => {
                eprintln!("Keyboard unavailable ({error}), continuing without it");
                Ok(None)
            }
            result => result.map(Some),
        }
    }
}

type Held = SmallVec<[(Keysym, Code); 4]>;

pub(super) struct Keyboard {
    device: Uinput,
    layout: Layout,
    held: HashMap<usize, Held>,
    owners: Box<[usize]>,
}

impl Keyboard {
    fn open() -> io::Result<Self> {
        let layout = Layout::load()?;
        let device = Uinput::create(layout.codes())?;
        Ok(Self {
            device,
            layout,
            held: HashMap::new(),
            owners: vec![0; libc::KEY_CNT].into_boxed_slice(),
        })
    }

    pub(super) fn transition(
        &mut self,
        client: usize,
        symbol: Keysym,
        down: bool,
    ) -> io::Result<()> {
        if down {
            self.press(client, symbol);
        } else if let Some(keys) = self.held.get_mut(&client)
            && let Some(index) = keys.iter().position(|&(key, _)| key == symbol)
        {
            let (_, code) = keys.remove(index);
            self.release(code);
        }
        self.device.flush()
    }

    fn press(&mut self, client: usize, symbol: Keysym) {
        let keys = self.held.entry(client).or_default();
        if keys.iter().any(|&(key, _)| key == symbol) {
            return;
        }
        let Some(mut stroke) = self.layout.stroke(symbol) else {
            return;
        };
        keys.push((symbol, stroke.code));
        let count = &mut self.owners[usize::from(stroke.code.0)];
        *count += 1;
        if *count != 1 {
            return;
        }
        stroke
            .temporary
            .retain(|code| self.owners[usize::from(code.0)] == 0);
        for &code in &stroke.temporary {
            self.emit(code, KeyDirection::Down);
        }
        self.emit(stroke.code, KeyDirection::Down);
        for &code in stroke.temporary.iter().rev() {
            self.emit(code, KeyDirection::Up);
        }
    }

    fn release(&mut self, code: Code) {
        let count = &mut self.owners[usize::from(code.0)];
        *count -= 1;
        if *count == 0 {
            self.emit(code, KeyDirection::Up);
        }
    }

    fn emit(&mut self, code: Code, direction: KeyDirection) {
        let down = matches!(direction, KeyDirection::Down);
        self.layout.state.update_key(code.into(), direction);
        self.device.key(code, down);
    }

    pub(super) fn disconnect(&mut self, client: usize) -> io::Result<()> {
        let Some(keys) = self.held.remove(&client) else {
            return Ok(());
        };
        for (_, code) in keys.into_iter().rev() {
            self.release(code);
        }
        self.device.flush()
    }
}
