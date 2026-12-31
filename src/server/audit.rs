use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::datagram::{Interruption, Stamp};
use super::delivery::SEND_INTERVAL;
use super::protocol::DisplayCommand;
use crate::frame::Rect;

pub(super) type AuditOutput = Arc<Mutex<dyn Write + Send>>;

#[derive(Debug, PartialEq, Eq)]
enum Access {
    Pending,
    Granted,
    Denied,
    Connected,
    Closed,
}

pub(super) struct Audit {
    output: AuditOutput,
    id: usize,
    peer: SocketAddr,
    local: Option<SocketAddr>,
    authentication: &'static str,
    started: Instant,
    access: Access,
    pub(super) phase: &'static str,
}

impl Audit {
    pub(super) fn new(
        output: AuditOutput,
        id: usize,
        peer: SocketAddr,
        local: Option<SocketAddr>,
        password: bool,
    ) -> Self {
        let audit = Self {
            output,
            id,
            peer,
            local,
            authentication: if password { "vnc_password" } else { "none" },
            started: Instant::now(),
            access: Access::Pending,
            phase: "transport",
        };
        audit.record("connection_open", format_args!(""));
        audit
    }

    pub(super) fn authentication(&mut self, result: Result<&str, &str>) {
        let (access, reason) = match result {
            Ok(reason) => (Access::Granted, reason),
            Err(reason) => (Access::Denied, reason),
        };
        self.access = access;
        self.record("authentication_result", format_args!("reason={reason}"));
    }

    pub(super) fn connected(&mut self, shared: u8, bounds: Rect) {
        self.access = Access::Connected;
        self.phase = "session";
        let width = bounds.width;
        let height = bounds.height;
        self.record(
            "login_success",
            format_args!("shared_flag={shared} desktop={width}x{height}"),
        );
    }

    pub(super) fn parameters(&self, message: &DisplayCommand) {
        let encodings = match message {
            DisplayCommand::SetPixelFormat(format) => {
                return self.record("pixel_format", format_args!("value={format:?}"));
            }
            DisplayCommand::SetEncodings(encodings) => encodings,
            _ => return,
        };
        let count = encodings.count;
        let shown = &encodings.sample;
        let omitted = count - shown.len();
        let fields = format_args!("count={count} values={shown:?} omitted={omitted}");
        self.record("encodings", fields);
    }

    pub(super) fn close(&mut self, error: Option<&io::Error>, reason: &'static str) {
        if self.access == Access::Closed {
            return;
        }
        let duration = self.started.elapsed().as_millis();
        let kind = error.map(io::Error::kind);
        let code = error.and_then(io::Error::raw_os_error);
        let detail = error.map(ToString::to_string);
        let fields = format_args!(
            "reason={reason} duration_ms={duration} error_kind={kind:?} \
             os_error={code:?} detail={detail:?}",
        );
        self.record("connection_closed", fields);
        self.access = Access::Closed;
    }

    pub(super) fn record(&self, event: &'static str, fields: fmt::Arguments<'_>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let time = now.as_millis();
        let pid = std::process::id();
        let mut output = self.output.lock().expect("audit output");
        let _ = writeln!(
            output,
            "audit time_unix_ms={time} pid={pid} client_id={} peer={} \
             local={:?} authentication={} phase={} access={:?} \
             event={event} {fields}",
            self.id, self.peer, self.local, self.authentication, self.phase, self.access,
        );
    }
}

impl Drop for Audit {
    fn drop(&mut self) {
        self.close(None, "cancelled");
    }
}

#[derive(Debug, Default)]
pub(super) struct Stages {
    pub(super) queue: Duration,
    pub(super) capture: Duration,
    pub(super) encode: Duration,
    pub(super) send: Duration,
    pub(super) bytes: usize,
    pub(super) media: Option<Stamp>,
    pub(super) pacing: Duration,
    pub(super) recovery: Option<(u64, Interruption)>,
}

pub(super) struct Timeline<'a> {
    audit: &'a Audit,
    recent: VecDeque<Stages>,
    last: Option<Instant>,
}

impl<'a> Timeline<'a> {
    pub(super) fn new(audit: &'a Audit) -> Self {
        Self {
            audit,
            recent: VecDeque::new(),
            last: None,
        }
    }

    pub(super) fn observe(&mut self, sample: Stages) {
        let incident = sample.recovery.is_some();
        if sample.bytes == 0 && !incident {
            return;
        }
        let work = sample.queue + sample.capture + sample.encode;
        let elapsed = work + sample.send + sample.pacing;
        if self.recent.len() == 8 {
            self.recent.pop_front();
        }
        self.recent.push_back(sample);
        let slow = elapsed >= SEND_INTERVAL * 3;
        if !incident && !slow {
            return;
        }
        if self
            .last
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.report();
        self.last = Some(Instant::now());
    }

    pub(super) fn report(&self) {
        if !self.recent.is_empty() {
            self.audit
                .record("frame_timing", format_args!("recent={:?}", self.recent));
        }
    }
}
