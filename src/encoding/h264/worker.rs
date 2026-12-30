use std::io::{Error, Result};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;

use super::{Encoded, Prepared, Track, VideoFrame};

struct Job {
    track: Track,
    input: Prepared,
}

pub(super) struct Worker {
    submit: SyncSender<Job>,
    finished: Receiver<Result<(Track, Encoded)>>,
}

impl Worker {
    pub(super) fn spawn(ceiling: u8) -> Result<Self> {
        let (submit, queue) = sync_channel::<Job>(1);
        let (output, finished) = sync_channel(1);
        let worker = thread::Builder::new().name("video".into());
        worker.spawn(move || {
            let run = |Job { mut track, input }: Job| {
                let encoded = track.compress(input, ceiling);
                output.send(encoded.map(|packet| (track, packet))).ok()
            };
            let _ = queue.into_iter().try_for_each(run);
        })?;
        Ok(Self { submit, finished })
    }

    pub(super) fn pair(
        &self,
        mut track: Track,
        frame: &VideoFrame<'_>,
        primary: impl FnOnce() -> Result<Encoded>,
    ) -> Result<(Track, Encoded)> {
        let input = track.prepare(frame)?;
        let job = Job { track, input };
        self.submit
            .send(job)
            .map_err(|_| Error::other("video worker stopped"))?;
        let local = primary();
        let (track, mut packets) = self.finished.recv().map_err(Error::other)??;
        packets += local?;
        Ok((track, packets))
    }
}
