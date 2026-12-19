use rustix::event::{EventfdFlags, eventfd};
use rustix::io::{Errno, dup, read, retry_on_intr, write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use tokio::sync::mpsc;

pub struct EventSender<T> {
    sender: mpsc::UnboundedSender<T>,
    signal_fd: OwnedFd,
}

impl<T> EventSender<T> {
    pub(super) fn channel() -> (Self, EventReceiver<T>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let flags = EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK;
        let signal_fd = eventfd(0, flags).expect("eventfd");
        let poll_fd = dup(&signal_fd).expect("dup eventfd");

        let sender = Self { sender, signal_fd };
        let receiver = EventReceiver {
            receiver,
            signal_fd: poll_fd,
        };

        (sender, receiver)
    }

    pub fn send(&self, value: T) -> bool {
        if self.sender.send(value).is_err() {
            return false;
        }

        let token = 1_u64.to_ne_bytes();
        match retry_on_intr(|| write(&self.signal_fd, &token)) {
            Ok(8) | Err(Errno::AGAIN) => true,
            Ok(_) => panic!("short eventfd write"),
            Err(Errno::BADF) | Err(Errno::PIPE) => false,
            Err(err) => panic!("eventfd write: {err}"),
        }
    }
}

pub(super) struct EventReceiver<T> {
    receiver: mpsc::UnboundedReceiver<T>,
    signal_fd: OwnedFd,
}

impl<T> EventReceiver<T> {
    pub(super) fn poll_fd(&self) -> BorrowedFd<'_> {
        self.signal_fd.as_fd()
    }

    pub(super) fn drain(&mut self, mut f: impl FnMut(T)) {
        let mut token = [0u8; 8];
        match retry_on_intr(|| read(&self.signal_fd, &mut token)) {
            Ok(8) | Err(Errno::AGAIN) => {}
            Ok(_) => panic!("short eventfd read"),
            Err(err) => panic!("eventfd read: {err}"),
        }

        let pending = self.receiver.len();
        for _ in 0..pending {
            let Ok(value) = self.receiver.try_recv() else {
                break;
            };
            f(value);
        }
    }
}
