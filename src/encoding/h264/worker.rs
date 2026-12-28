use std::io::{Error, Result};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;

use super::{Prepared, Track, VideoFrame};

struct Job {
    track: Track,
    input: Prepared,
}

pub(super) struct Worker {
    submit: SyncSender<Job>,
    finished: Receiver<(Track, Result<(usize, bool)>)>,
}

impl Worker {
    pub fn spawn(ceiling: u8) -> Result<Self> {
        let (submit, queue) = sync_channel::<Job>(1);
        let (output, finished) = sync_channel(1);
        let worker = thread::Builder::new().name("video".into());
        worker.spawn(move || {
            for Job { mut track, input } in queue {
                let result = track.compress(input, ceiling);
                if output.send((track, result)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self { submit, finished })
    }

    pub fn submit(&self, track: &mut Track, frame: &VideoFrame<'_>) -> Result<()> {
        let job = Job {
            input: track.prepare(frame)?,
            track: std::mem::take(track),
        };
        if let Err(error) = self.submit.send(job) {
            *track = error.0.track;
            return Err(Error::other("video worker stopped"));
        }
        Ok(())
    }

    pub fn collect(&self, slot: &mut Track) -> Result<(usize, bool)> {
        let (track, result) = self.finished.recv().map_err(Error::other)?;
        *slot = track;
        result
    }
}
