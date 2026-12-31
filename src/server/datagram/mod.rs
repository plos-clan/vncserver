mod feedback;
mod flight;
mod media;
mod meter;
mod pacing;
mod queue;
mod shards;

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use snow::{Builder, HandshakeState, StatelessTransportState};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

pub(super) use feedback::Command;
pub(super) use media::{Media, Route as DeliveryRoute};
pub(super) use pacing::{Channel, Plan, Traffic};
pub(super) use queue::Interruption;
pub(super) use shards::{Frame, Packetizer, Stamp};

pub(super) const OFFER_BYTES: usize = 33;
pub(super) const ENCODING: i32 = i32::from_be_bytes(*b"VDG5");
const NOISE: &str = "Noise_NN_25519_ChaChaPoly_SHA256";
const MTU: usize = 1200;
pub(super) const BODY: usize = MTU - 32;
const TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Packet {
    from: SocketAddr,
    bytes: Bytes,
}

struct Route {
    remote: IpAddr,
    tx: mpsc::Sender<Packet>,
}

pub(super) struct Hub {
    socket: UdpSocket,
    routes: Mutex<HashMap<u64, Route>>,
}

impl Hub {
    pub(super) async fn bind(address: SocketAddr) -> io::Result<Arc<Self>> {
        let socket = UdpSocket::bind(address).await?;
        Ok(Arc::new(Self {
            socket,
            routes: Mutex::default(),
        }))
    }

    pub(super) async fn run(&self) {
        let mut buf = BytesMut::new();
        loop {
            buf.clear();
            buf.reserve(MTU + 1);
            let mut packet = (&mut buf).limit(MTU + 1);
            let Ok((n, from)) = self.socket.recv_buf_from(&mut packet).await else {
                break;
            };
            if !(33..=MTU).contains(&n) {
                continue;
            }
            let id = buf.get_u64();
            let routes = self.routes.lock().unwrap();
            let Some(route) = routes.get(&id) else {
                continue;
            };
            if route.remote != from.ip() {
                continue;
            }
            if let Ok(slot) = route.tx.try_reserve() {
                let bytes = buf.split().freeze();
                slot.send(Packet { from, bytes });
            }
        }
    }

    pub(super) fn offer() -> io::Result<(HandshakeState, [u8; OFFER_BYTES])> {
        let params = NOISE.parse().map_err(io::Error::other)?;
        let mut state = Builder::new(params)
            .build_initiator()
            .map_err(io::Error::other)?;
        let mut request = [0; OFFER_BYTES];
        request[0] = 250;
        state
            .write_message(&[], &mut request[1..])
            .map_err(io::Error::other)?;
        Ok((state, request))
    }

    pub(super) fn register(
        self: &Arc<Self>,
        mut state: HandshakeState,
        answer: &[u8],
        remote: IpAddr,
    ) -> io::Result<(Peer, mpsc::Receiver<Packet>)> {
        state
            .read_message(answer, &mut [])
            .map_err(io::Error::other)?;
        let id = u64::from_be_bytes(state.get_handshake_hash()[..8].try_into().unwrap());
        let cipher = state
            .into_stateless_transport_mode()
            .map_err(io::Error::other)?;
        let (tx, rx) = mpsc::channel(64);
        let mut routes = self.routes.lock().unwrap();
        if routes.contains_key(&id) {
            return Err(io::Error::other("duplicate datagram session"));
        }
        routes.insert(id, Route { remote, tx });
        let peer = Peer {
            hub: self.clone(),
            id,
            cipher,
            tx: 0,
            rx: ReplayWindow::default(),
            route: None,
        };
        Ok((peer, rx))
    }
}

#[derive(Default)]
struct ReplayWindow {
    highest: u64,
    seen: u128,
}

impl ReplayWindow {
    fn loss(&self) -> f64 {
        if self.seen == 0 {
            return 0.0;
        }
        let span = self.highest.saturating_add(1).min(u128::BITS.into());
        let recent = (span / 4).min(8);
        let delivered = (self.seen >> recent).count_ones();
        1.0 - f64::from(delivered) / (span - recent) as f64
    }

    fn accept(&mut self, nonce: u64) -> bool {
        if nonce > self.highest {
            let delta = nonce - self.highest;
            self.seen = if delta < u128::BITS.into() {
                self.seen << delta
            } else {
                0
            };
            self.highest = nonce;
        }
        let distance = self.highest - nonce;
        if distance >= u128::BITS.into() {
            return false;
        }
        let bit = 1 << distance;
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }
}

struct Address {
    remote: SocketAddr,
    challenge: [u8; 8],
    valid_until: Option<Instant>,
}

impl Address {
    fn overhead(&self) -> usize {
        if self.remote.is_ipv4() { 28 } else { 48 }
    }
}

pub(super) struct Peer {
    hub: Arc<Hub>,
    id: u64,
    cipher: StatelessTransportState,
    tx: u64,
    rx: ReplayWindow,
    route: Option<Address>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.hub.routes.lock().unwrap().remove(&self.id);
    }
}

impl Peer {
    fn deadline(&self) -> Option<Instant> {
        let expires = self.route.as_ref()?.valid_until?;
        (expires > Instant::now()).then_some(expires)
    }

    fn send(&mut self, data: &[u8]) -> usize {
        let Some(address) = &self.route else {
            return 0;
        };
        let mut buf = [0; MTU];
        let mut header = &mut buf[..16];
        header.put_u64(self.id);
        header.put_u64(self.tx);
        let Ok(n) = self.cipher.write_message(self.tx, data, &mut buf[16..]) else {
            return 0;
        };
        self.tx += 1;
        self.hub
            .socket
            .try_send_to(&buf[..16 + n], address.remote)
            .map_or(0, |bytes| bytes + address.overhead())
    }

    fn challenge(&mut self, remote: SocketAddr, valid_until: Option<Instant>) {
        let Ok(random) = getrandom::u64() else {
            self.route = None;
            return;
        };
        let challenge = random.to_be_bytes();
        self.route = Some(Address {
            remote,
            challenge,
            valid_until,
        });
        self.probe(challenge);
    }

    fn probe(&mut self, challenge: [u8; 8]) {
        let mut reply = [0; 9];
        reply[1..].copy_from_slice(&challenge);
        self.send(&reply);
    }

    fn receive(&mut self, packet: Packet, buf: &mut [u8]) -> Option<(usize, bool)> {
        let bytes = packet.bytes;
        let nonce = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let n = self.cipher.read_message(nonce, &bytes[8..], buf).ok()?;
        if n == 0 || !self.rx.accept(nonce) {
            return None;
        }
        let remote = packet.from;
        let known = self.route.as_mut().filter(|r| r.remote == remote);
        let Some(route) = known else {
            if buf[0] == 0 && nonce == self.rx.highest {
                self.challenge(remote, None);
            }
            return None;
        };
        if buf[0] == 0 && buf[1..n] != route.challenge {
            let challenge = route.challenge;
            self.probe(challenge);
            return None;
        }
        if buf[0] == 0 {
            route.valid_until = Some(Instant::now() + TIMEOUT);
        }
        Some((n, nonce == self.rx.highest))
    }
}
