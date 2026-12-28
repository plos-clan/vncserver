use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use linux_raw_sys::net::{TCP_RTO_MIN_US, tcp_info};
use socket2::SockRef;
use tokio::net::TcpStream;

use super::protocol::{FrameUpdate, ServerReply};
use crate::encoding::VideoCost;

pub(super) const SEND_INTERVAL: Duration = Duration::from_millis(40);
const LOCAL_RTT: Duration = Duration::from_millis(10);
pub(super) const INITIAL_SEGMENTS: usize = 10;

struct Flight {
    end: u64,
    outstanding: usize,
    sent: Instant,
    flow: Flow,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Flow {
    #[default]
    Direct,
    Stream,
    Feedback,
}

#[derive(Default)]
enum InitialWindow {
    #[default]
    Unknown,
    Recovery(usize),
    Delivered {
        bytes: usize,
        initial: usize,
    },
}

#[derive(Default)]
pub(super) struct Transport {
    rate: u64,
    retransmits: u32,
    minimum: Duration,
    queued: u32,
    rtt: Duration,
    app_limited: bool,
    window: InitialWindow,
}

impl Transport {
    fn backed_up(&self) -> bool {
        f64::from(self.queued) > self.rate as f64 * SEND_INTERVAL.as_secs_f64()
    }

    pub fn responsive(&self) -> bool {
        let fast = !self.rtt.is_zero() && self.rtt <= LOCAL_RTT;
        fast && self.queued == 0 && matches!(self.window, InitialWindow::Delivered { .. })
    }

    pub fn configure(stream: &TcpStream) -> io::Result<()> {
        let socket = SockRef::from(stream);
        socket.set_tcp_nodelay(true)?;
        socket.set_tcp_notsent_lowat(1)?;
        socket.set_tcp_thin_linear_timeouts(true)?;
        let micros = Duration::from_millis(40).as_micros() as i32;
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
        let delayed = !base.is_zero() && rtt.saturating_sub(base) > SEND_INTERVAL;
        let troubled = info.tcpi_total_retrans != 0 || delayed;
        let window = if acknowledged >= initial || !troubled {
            let capacity = segment.saturating_mul(cwnd.max(INITIAL_SEGMENTS));
            InitialWindow::Delivered {
                bytes: acknowledged.min(capacity),
                initial,
            }
        } else {
            let segments = cwnd.clamp(2, INITIAL_SEGMENTS);
            InitialWindow::Recovery(segment * segments)
        };
        Self {
            rate: info.tcpi_delivery_rate,
            retransmits: info.tcpi_total_retrans,
            minimum: base,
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
        if incremental {
            let horizon = transport.rtt + SEND_INTERVAL;
            let rate = transport.rate;
            return (rate > 0).then(|| Self::from_rate(rate as f64, horizon));
        }
        let bytes = match transport.window {
            InitialWindow::Recovery(bytes) => bytes,
            InitialWindow::Delivered { bytes, initial } if bytes < initial => {
                let windows = 1 + usize::from(transport.responsive());
                initial.saturating_mul(windows)
            }
            _ => return None,
        };
        Some(Self {
            bytes,
            capacity: bytes,
        })
    }

    pub fn from_rate(rate: f64, horizon: Duration) -> Self {
        let bytes = (rate * SEND_INTERVAL.as_secs_f64()) as usize;
        let capacity = (rate * horizon.as_secs_f64()) as usize;
        Self {
            bytes: bytes.max(1),
            capacity: capacity.max(1),
        }
    }
}

#[derive(Default)]
struct Path {
    spare: Option<(Instant, usize)>,
    retransmits: u32,
    recovery: Option<Instant>,
    startup: Option<(Instant, f64)>,
    rate: f64,
}

impl Path {
    fn recovering(&self) -> bool {
        self.recovery.is_some_and(|until| Instant::now() < until)
    }

    fn observe(&mut self, tcp: &Transport, horizon: Duration) {
        let retried = tcp.retransmits != self.retransmits;
        self.retransmits = tcp.retransmits;
        let rate = tcp.rate as f64;
        if retried || tcp.backed_up() {
            self.startup = None;
            self.recovery = Some(Instant::now() + horizon * 8);
            self.rate = 0.0;
        } else if rate > 0.0 && (!tcp.app_limited || rate > self.rate) {
            self.rate = if self.rate == 0.0 {
                rate
            } else {
                self.rate.midpoint(rate)
            };
        }
    }
}

pub(super) struct Delivery {
    segment: usize,
    window: usize,
    base_rtt: Option<Duration>,
    confirmed: u64,
    flights: VecDeque<Flight>,
    path: Path,
}

impl Delivery {
    const MIN_FRAME: usize = ServerReply::PROBE_BYTES + FrameUpdate::MIN_BYTES;

    pub fn new(segment: usize) -> Self {
        Self {
            segment,
            window: segment.saturating_mul(4).max(2 * Self::MIN_FRAME),
            base_rtt: None,
            confirmed: 0,
            flights: VecDeque::new(),
            path: Path::default(),
        }
    }

    pub fn startup_rate(&self) -> Option<f64> {
        let (observed, rate) = self.path.startup?;
        (observed.elapsed() <= self.horizon() * INITIAL_SEGMENTS as u32).then_some(rate)
    }

    pub fn opening_window(&self) -> Option<usize> {
        if self.path.recovering() || self.path.rate == 0.0 {
            return None;
        }
        if self.confirmed == 0 || !self.drained() {
            return None;
        }
        Some(self.segment * INITIAL_SEGMENTS * 2)
    }

    pub fn completion(&self, bytes: usize, work: Duration) -> Option<Duration> {
        if self.path.recovering() && !self.low_delay() {
            return None;
        }
        let horizon = self.horizon();
        let window = self.window as f64 / horizon.as_secs_f64();
        let rate = self.path.rate.max(window);
        let backlog = Duration::from_secs_f64(self.outstanding() as f64 / rate);
        let transit = work.max(backlog) + Duration::from_secs_f64(bytes as f64 / rate);
        let pending = self.outstanding() + bytes;
        let rtt = self.base_rtt.unwrap_or(SEND_INTERVAL);
        let cost = if pending > self.window { rtt } else { rtt / 2 };
        Some(transit + cost)
    }

    pub fn drained(&self) -> bool {
        self.flights.is_empty()
    }

    pub fn subscribe(&mut self, sample: impl FnOnce() -> Transport) {
        if self.confirmed > ServerReply::PROBE_BYTES as u64 {
            return;
        }
        let transport = sample();
        self.path.observe(&transport, self.horizon());
        let InitialWindow::Delivered { bytes, initial } = transport.window else {
            return;
        };
        let rtt = transport.minimum;
        if !rtt.is_zero() {
            let baseline = self
                .base_rtt
                .map_or(rtt, |base| Budget::baseline(base, rtt));
            self.base_rtt = Some(baseline);
        }
        let rate = transport.rate as f64;
        let capacity = (rate * self.horizon().as_secs_f64()) as usize;
        let credit = if bytes >= initial && transport.responsive() {
            bytes.saturating_mul(INITIAL_SEGMENTS)
        } else {
            let startup = initial.min(self.segment * INITIAL_SEGMENTS);
            bytes.saturating_add(startup).min(startup * 2)
        };
        self.window = self.window.max(credit.min(capacity));
    }

    pub fn headroom(&self) -> Option<usize> {
        let (until, bytes) = self.path.spare?;
        (Instant::now() < until).then_some(bytes)
    }

    pub fn low_delay(&self) -> bool {
        let responsive = self.base_rtt.is_some_and(|rtt| rtt <= LOCAL_RTT);
        responsive && self.window >= self.segment * INITIAL_SEGMENTS * 2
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

    pub fn credit(&self, flow: Flow) -> usize {
        let Some(first) = self.flights.front() else {
            return usize::MAX;
        };
        if self.base_rtt.is_none() {
            return 0;
        }
        if flow == Flow::Feedback {
            return self.feedback_window();
        }
        if first.sent.elapsed() >= self.horizon() {
            return 0;
        }
        self.window.saturating_sub(self.outstanding())
    }

    pub fn horizon(&self) -> Duration {
        self.base_rtt.unwrap_or_default() + SEND_INTERVAL
    }

    pub fn budget(&self, video: Option<VideoCost>) -> Option<Budget> {
        let horizon = self.horizon();
        let rate = self.window as f64 / horizon.as_secs_f64();
        let budget = Budget::from_rate(rate, horizon);
        let reserve = budget.bytes.clamp(Self::MIN_FRAME, self.window / 2);
        if reserve <= self.credit(Flow::Stream) {
            return Some(budget);
        }
        let flight = self.flights.front()?;
        let ready = self.flights.len() == 1 && flight.flow == Flow::Stream;
        let fits = video?.bytes <= self.headroom()?;
        (ready && fits).then_some(budget)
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

    pub fn acknowledge(&mut self, end: u64, sample: impl FnOnce() -> Transport) -> bool {
        let Some(index) = self.flights.iter().position(|flight| flight.end == end) else {
            return false;
        };
        let flight = self.flights.drain(..=index).next_back().unwrap();
        let delivered = (end - self.confirmed) as usize;
        self.confirmed = end;
        self.measure(flight, delivered, sample());
        true
    }

    fn observe_startup(&mut self, delivered: usize, span: Duration) {
        if span.is_zero() || delivered < self.segment * INITIAL_SEGMENTS {
            return;
        }
        let rate = delivered as f64 / span.max(SEND_INTERVAL / 4).as_secs_f64();
        let rate = self.startup_rate().map_or(rate, |old| old.midpoint(rate));
        self.path.startup = Some((Instant::now(), rate));
    }

    fn measure_capacity(&mut self, sample: &Transport, flight: &Flight, bytes: usize) {
        self.path.spare = None;
        if !sample.responsive() || sample.rate == 0 {
            return;
        }
        let retries = sample.retransmits.saturating_sub(self.path.retransmits);
        let lost = (retries as usize).saturating_mul(self.segment);
        let horizon = sample.rtt + SEND_INTERVAL;
        let capacity = (sample.rate as f64 * horizon.as_secs_f64()) as usize;
        if bytes < self.segment || lost > bytes / 16 || capacity / 2 < bytes {
            return;
        }
        let lifetime = flight.sent.elapsed().max(horizon) * 3;
        self.path.spare = Some((Instant::now() + lifetime, capacity / 2));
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
        if flight.flow == Flow::Stream {
            self.measure_capacity(&transport, &flight, delivered);
        }
        let clean = transport.retransmits == self.path.retransmits;
        self.path.observe(&transport, self.horizon());
        if flight.flow != Flow::Stream {
            return;
        }
        if clean && transport.queued == 0 {
            self.observe_startup(delivered, rtt.saturating_sub(base));
        }
        if self.low_delay() && !transport.responsive() && rtt > base + SEND_INTERVAL {
            self.window = self.segment * INITIAL_SEGMENTS;
            self.base_rtt = Some(sample);
            return;
        }
        if flight.outstanding < self.window / 2 {
            return;
        }
        let horizon = self.horizon();
        let window = self.window as f64;
        let rate = transport.rate as f64;
        let backed_up = rate > 0.0 && transport.backed_up();
        let span = if self.headroom().is_some() {
            sample
        } else {
            rtt
        };
        let ratio = horizon.div_duration_f64(span);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confirmed_clean_flights_supply_startup_credit() {
        let mut delivery = Delivery::new(1400);
        let sample = || Transport {
            rate: 1_000_000,
            rtt: SEND_INTERVAL,
            ..Transport::default()
        };
        assert_eq!(delivery.opening_window(), None);
        let now = Instant::now();
        let end = delivery.checkpoint(Flow::Direct, 0, now);
        assert_eq!(delivery.opening_window(), None);
        assert!(delivery.acknowledge(end, sample));
        assert!(delivery.opening_window().is_some());
        assert_eq!(delivery.startup_rate(), None);
        let sent = now - SEND_INTERVAL * 2;
        let end = delivery.checkpoint(Flow::Stream, 40_000, sent);
        assert_eq!(delivery.credit(Flow::Stream), 0);
        assert_eq!(delivery.opening_window(), None);
        assert!(delivery.acknowledge(end, sample));
        assert!(delivery.startup_rate().is_some());
        let end = delivery.checkpoint(Flow::Stream, 40_000, sent);
        let loss = || Transport {
            retransmits: 1,
            ..sample()
        };
        assert!(delivery.acknowledge(end, loss));
        assert_eq!(delivery.startup_rate(), None);
        assert_eq!(delivery.opening_window(), None);
        let end = delivery.checkpoint(Flow::Direct, 0, now);
        assert!(delivery.acknowledge(end, loss));
        assert_eq!(delivery.opening_window(), None);
        delivery.path.recovery = Some(now);
        assert!(delivery.opening_window().is_some());
        assert!(delivery.completion(1400, Duration::ZERO).is_some());
    }

    #[test]
    fn feedback_is_charged_until_acknowledged() {
        let mut delivery = Delivery::new(1400);
        delivery.base_rtt = Some(SEND_INTERVAL);
        let now = Instant::now();
        delivery.checkpoint(Flow::Stream, 9000, now);
        assert_eq!(delivery.credit(Flow::Stream), 0);
        assert_eq!(delivery.credit(Flow::Feedback), 1400);
        let end = delivery.checkpoint(Flow::Feedback, 1000, now);
        let room = 400 - ServerReply::PROBE_BYTES;
        assert_eq!(delivery.credit(Flow::Feedback), room);
        assert!(delivery.acknowledge(end, Transport::default));
        assert_eq!(delivery.feedback_window(), 1400);
    }

    #[test]
    fn spare_capacity_admits_one_video_while_fence_is_pending() {
        let mut link = Delivery::new(1400);
        let sample = |retransmits| Transport {
            rtt: Duration::from_millis(2),
            window: InitialWindow::Delivered {
                bytes: 160_000,
                initial: 14000,
            },
            rate: 20_000_000,
            retransmits,
            ..Transport::default()
        };
        let payload = 160_000;
        let now = Instant::now();
        let then = now - Duration::from_millis(95);
        let end = link.checkpoint(Flow::Stream, payload, then);
        assert!(link.acknowledge(end, || sample(1)));
        assert_eq!(link.base_rtt, Some(Duration::from_millis(2)));
        let end = link.checkpoint(Flow::Stream, payload, now);
        assert_eq!(link.credit(Flow::Stream), 0);
        assert!(link.budget(None).is_none());
        let mut cost = VideoCost::intra(payload * 24);
        assert!(link.budget(Some(cost)).is_some());
        cost.bytes *= 4;
        assert!(link.budget(Some(cost)).is_none());
        assert!(link.acknowledge(end, || sample(30)));
        assert!(link.headroom().is_none());
        let end = link.checkpoint(Flow::Stream, payload, now);
        assert!(link.acknowledge(end, || sample(30)));
        assert!(link.headroom().is_some());
    }
}
