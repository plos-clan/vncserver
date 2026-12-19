use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use linux_raw_sys::net::{TCP_RTO_MIN_US, tcp_info};
use socket2::SockRef;
use tokio::net::TcpStream;

use super::protocol::{FrameUpdate, ServerReply};

pub(super) const FRAME_BUDGET: Duration = Duration::from_millis(40);
pub(super) const INITIAL_SEGMENTS: usize = 10;

struct Flight {
    end: u64,
    outstanding: usize,
    sent: Instant,
    flow: Flow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    Direct,
    Stream,
    Feedback,
}

#[derive(Default)]
enum InitialWindow {
    #[default]
    Unknown,
    Recovery(usize),
    Delivered(usize),
}

#[derive(Default)]
pub(super) struct Transport {
    rate: u64,
    queued: u32,
    rtt: Duration,
    app_limited: bool,
    window: InitialWindow,
}

impl Transport {
    pub fn configure(stream: &TcpStream) -> io::Result<()> {
        let socket = SockRef::from(stream);
        socket.set_tcp_nodelay(true)?;
        socket.set_tcp_notsent_lowat(1)?;
        socket.set_tcp_thin_linear_timeouts(true)?;
        let micros = FRAME_BUDGET.as_micros() as i32;
        let status = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                TCP_RTO_MIN_US as i32,
                (&raw const micros).cast(),
                size_of_val(&micros) as libc::socklen_t,
            )
        };
        if status == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOPROTOOPT | libc::EINVAL) => Ok(()),
            _ => Err(error),
        }
    }

    pub fn sample(socket: impl AsFd) -> Self {
        let mut info = std::mem::MaybeUninit::<tcp_info>::zeroed();
        let mut len = size_of::<tcp_info>() as libc::socklen_t;
        let fd = socket.as_fd().as_raw_fd();
        let result = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if result != 0 {
            return Self::default();
        }
        let info = unsafe { info.assume_init() };
        let segment = info.tcpi_snd_mss as usize;
        let cwnd = info.tcpi_snd_cwnd as usize;
        let initial = segment.saturating_mul(INITIAL_SEGMENTS);
        let acknowledged = info.tcpi_bytes_acked as usize;
        let rtt = Duration::from_micros(info.tcpi_rtt.into());
        let base = Duration::from_micros(info.tcpi_min_rtt.into());
        let delayed = !base.is_zero() && rtt.saturating_sub(base) > FRAME_BUDGET;
        let troubled = info.tcpi_total_retrans != 0 || delayed;
        let window = if !troubled {
            let capacity = segment.saturating_mul(cwnd.max(INITIAL_SEGMENTS));
            InitialWindow::Delivered(acknowledged.min(capacity))
        } else if acknowledged < initial {
            let segments = cwnd.clamp(2, INITIAL_SEGMENTS);
            InitialWindow::Recovery(segment * segments)
        } else {
            InitialWindow::Unknown
        };
        Self {
            rate: info.tcpi_delivery_rate,
            queued: info.tcpi_notsent_bytes,
            rtt,
            app_limited: info.tcpi_delivery_rate_app_limited() != 0,
            window,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub bytes: usize,
    pub capacity: usize,
}

impl Budget {
    pub fn burst(&self) -> usize {
        self.capacity.saturating_add(self.bytes).saturating_mul(2)
    }

    pub fn baseline(previous: Duration, sample: Duration) -> Duration {
        let sample = sample.max(Duration::from_micros(1));
        previous.saturating_add(sample / 400).min(sample)
    }

    pub fn on_demand(transport: Transport, incremental: bool) -> Option<Self> {
        if !incremental {
            let InitialWindow::Recovery(bytes) = transport.window else {
                return None;
            };
            return Some(Self {
                bytes,
                capacity: bytes,
            });
        }
        if transport.rate == 0 {
            return None;
        }
        let horizon = transport.rtt + FRAME_BUDGET;
        Some(Self::from_rate(transport.rate as f64, horizon))
    }

    pub fn from_rate(rate: f64, horizon: Duration) -> Self {
        let bytes = (rate * FRAME_BUDGET.as_secs_f64()) as usize;
        let capacity = (rate * horizon.as_secs_f64()) as usize;
        Self {
            bytes: bytes.max(1),
            capacity: capacity.max(1),
        }
    }
}

pub(super) struct Delivery {
    segment: usize,
    window: usize,
    base_rtt: Option<Duration>,
    confirmed: u64,
    flights: VecDeque<Flight>,
}

impl Delivery {
    const MIN_FRAME: usize = ServerReply::PROBE_BYTES + 4 + FrameUpdate::RECTANGLE_HEADER_BYTES + 4;

    pub fn new(segment: usize) -> Self {
        Self {
            segment,
            window: segment.saturating_mul(4).max(2 * Self::MIN_FRAME),
            base_rtt: None,
            confirmed: 0,
            flights: VecDeque::new(),
        }
    }

    pub fn drained(&self) -> bool {
        self.flights.is_empty()
    }

    pub fn subscribe(&mut self, sample: impl FnOnce() -> Transport) {
        if self.confirmed > ServerReply::PROBE_BYTES as u64 {
            return;
        }
        let transport = sample();
        let InitialWindow::Delivered(bytes) = transport.window else {
            return;
        };
        let rtt = transport.rtt;
        if !rtt.is_zero() {
            let baseline = self
                .base_rtt
                .map_or(rtt, |base| Budget::baseline(base, rtt));
            self.base_rtt = Some(baseline);
        }
        let capacity = transport.rate as f64 * self.horizon().as_secs_f64();
        self.window = self.window.max(bytes.min(capacity as usize));
    }

    pub fn feedback_window(&self) -> usize {
        let mut room = self.segment;
        let mut previous = self.confirmed;
        for flight in &self.flights {
            if flight.flow == Flow::Feedback {
                let bytes = (flight.end - previous) as usize;
                room = room.saturating_sub(bytes);
            }
            previous = flight.end;
        }
        room
    }

    pub fn permits(&self, flow: Flow, bytes: usize) -> bool {
        let Some(first) = self.flights.front() else {
            return true;
        };
        let Some(base) = self.base_rtt else {
            return false;
        };
        if flow == Flow::Feedback && bytes <= self.segment {
            return bytes <= self.feedback_window();
        }
        if first.sent.elapsed() >= base + FRAME_BUDGET {
            return false;
        }
        bytes <= self.window.saturating_sub(self.outstanding())
    }

    pub fn horizon(&self) -> Duration {
        self.base_rtt.unwrap_or_default() + FRAME_BUDGET
    }

    pub fn budget(&self) -> Option<Budget> {
        let horizon = self.horizon();
        let rate = self.window as f64 / horizon.as_secs_f64();
        let budget = Budget::from_rate(rate, horizon);
        let reserve = budget.bytes.clamp(Self::MIN_FRAME, self.window / 2);
        self.permits(Flow::Stream, reserve).then_some(budget)
    }

    fn outstanding(&self) -> usize {
        self.flights
            .back()
            .map_or(0, |f| (f.end - self.confirmed) as usize)
    }

    pub fn checkpoint(&mut self, flow: Flow, payload: usize, sent: Instant) -> u64 {
        let outstanding = self.outstanding() + payload + ServerReply::PROBE_BYTES;
        let end = self.confirmed + outstanding as u64;
        let flight = Flight {
            end,
            outstanding,
            sent,
            flow,
        };
        self.flights.push_back(flight);
        end
    }

    pub fn acknowledge(&mut self, end: u64, transport: impl FnOnce() -> Transport) -> bool {
        let Some(index) = self.flights.iter().position(|flight| flight.end == end) else {
            return false;
        };
        let flight = self.flights.drain(..=index).next_back().unwrap();
        let delivered = (end - self.confirmed) as usize;
        self.confirmed = end;
        self.measure(flight, delivered, transport());
        true
    }

    fn measure(&mut self, flight: Flight, delivered: usize, transport: Transport) {
        let rtt = flight.sent.elapsed().max(Duration::from_micros(1));
        let sample = if transport.rtt.is_zero() {
            rtt
        } else {
            transport.rtt.min(rtt)
        };
        let base = self.base_rtt.unwrap_or(sample);
        self.base_rtt = Some(Budget::baseline(base, sample));
        if flight.flow != Flow::Stream || flight.outstanding < self.window / 2 {
            return;
        }
        let horizon = self.horizon();
        let window = self.window as f64;
        let rate = transport.rate as f64;
        let queue_limit = rate * FRAME_BUDGET.as_secs_f64();
        let backed_up = rate > 0.0 && f64::from(transport.queued) > queue_limit;
        let ratio = horizon.div_duration_f64(rtt);
        let mut estimate = if backed_up || ratio < 1.0 {
            flight.outstanding as f64 * ratio
        } else {
            window + delivered as f64 * (ratio - 1.0).min(1.0)
        };
        if rate > 0.0 && (!transport.app_limited || backed_up) {
            estimate = estimate.min(rate * horizon.as_secs_f64());
        }
        let weight = (delivered as f64 / window).min(1.0) * 0.5;
        let smoothed = window + weight * (estimate - window);
        self.window = (smoothed as usize).max(self.segment.max(2 * Self::MIN_FRAME));
    }
}
