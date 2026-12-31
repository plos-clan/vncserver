use bytes::Buf;
use std::time::Duration;

pub(in crate::server) enum Command<'a> {
    Probe {
        ready: bool,
    },
    Status {
        history: &'a [u8],
        fence: u64,
        wake: bool,
    },
}

pub(super) enum Recovery<'a> {
    Complete,
    Receiving {
        sequence: u64,
        spacing: Duration,
    },
    Decoding(u64),
    Reset(u64),
    Missing {
        sequence: u64,
        indices: &'a [[u8; 2]],
    },
}

pub(super) struct Report<'a> {
    pub(super) ack: u64,
    pub(super) delay: Duration,
    pub(super) span: Duration,
    pub(super) fence: u64,
    pub(super) loss: f64,
    pub(super) history: &'a [u8],
    pub(super) recovery: Recovery<'a>,
}

impl<'a> Report<'a> {
    pub(super) fn read(mut data: &'a [u8]) -> Option<Self> {
        if data.len() < 35 {
            return None;
        }
        let ack = data.get_u64();
        let delay = Duration::from_micros(data.get_u32().into());
        let span = Duration::from_micros(data.get_u32().into());
        let fence = data.get_u64();
        let loss = f64::from(data.get_u8()) / 255.0;
        let length = usize::from(data.get_u16());
        let (history, mut details) = data.split_at_checked(length)?;
        if details.len() < 8 || !details.len().is_multiple_of(2) {
            return None;
        }
        let recovery = match details.get_u64() {
            0 if details.len() == 12 => {
                let sequence = details.get_u64();
                let spacing = Duration::from_nanos(details.get_u32().into());
                if spacing.is_zero() {
                    Recovery::Decoding(sequence)
                } else {
                    Recovery::Receiving { sequence, spacing }
                }
            }
            0 if details.is_empty() => Recovery::Complete,
            0 => return None,
            u64::MAX => Recovery::Reset(u64::from_be_bytes(details.try_into().ok()?)),
            sequence => Recovery::Missing {
                sequence,
                indices: details.as_chunks().0,
            },
        };
        Some(Self {
            ack,
            delay,
            span,
            fence,
            loss,
            history,
            recovery,
        })
    }
}
