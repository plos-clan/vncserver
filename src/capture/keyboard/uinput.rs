use linux_raw_sys::ioctl::{UI_DEV_CREATE, UI_DEV_SETUP, UI_SET_EVBIT, UI_SET_KEYBIT};
use rustix::ioctl::{IntegerSetter, NoArg, Setter, ioctl};
use smallvec::SmallVec;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::{size_of_val, zeroed};
use std::slice;

use super::layout::Code;

pub(super) struct Uinput {
    file: File,
    events: SmallVec<[libc::input_event; 4]>,
}

impl Uinput {
    const EV_KEY: u16 = 1;
    const BUS_VIRTUAL: u16 = 0x06;

    pub(super) fn create(codes: impl Iterator<Item = Code>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .map_err(|err| io::Error::new(err.kind(), format!("/dev/uinput: {err}")))?;
        unsafe {
            let keys = IntegerSetter::<UI_SET_EVBIT>::new_usize(Self::EV_KEY.into());
            ioctl(&file, keys)?;
        }
        for Code(code) in codes {
            unsafe {
                let enable = IntegerSetter::<UI_SET_KEYBIT>::new_usize(code.into());
                ioctl(&file, enable)?;
            }
        }

        let mut setup = unsafe { zeroed::<libc::uinput_setup>() };
        setup.id.bustype = Self::BUS_VIRTUAL;
        let name = b"vncserver keyboard";
        for (target, &byte) in setup.name.iter_mut().zip(name) {
            *target = byte as libc::c_char;
        }
        unsafe {
            ioctl(&file, Setter::<UI_DEV_SETUP, _>::new(setup))?;
            ioctl(&file, NoArg::<UI_DEV_CREATE>::new())?;
        }
        Ok(Self {
            file,
            events: SmallVec::new(),
        })
    }

    pub(super) fn key(&mut self, code: Code, down: bool) {
        let mut event = unsafe { zeroed::<libc::input_event>() };
        event.type_ = Self::EV_KEY;
        event.code = code.0;
        event.value = i32::from(down);
        self.events.push(event);
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if self.events.is_empty() {
            return Ok(());
        }
        self.events.push(unsafe { zeroed() });
        let events = self.events.as_slice();
        let length = size_of_val(events);
        let bytes = unsafe { slice::from_raw_parts(events.as_ptr().cast(), length) };
        self.file.write_all(bytes)?;
        self.events.clear();
        Ok(())
    }
}
