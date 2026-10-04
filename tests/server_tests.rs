use bytes::{Buf, BufMut, BytesMut};
use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use vncserver::encoding::PixelFormat;
use vncserver::rect::Rect;
use vncserver::server::{ServerEvent, VncServer};

const DEADLINE: Duration = Duration::from_secs(3);

struct Harness {
    server: Arc<VncServer>,
    task: JoinHandle<()>,
    address: SocketAddr,
    events: mpsc::UnboundedReceiver<ServerEvent>,
}

impl Harness {
    async fn start(password: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (server, events) = VncServer::new(4, 2, "test".into(), password.map(str::to_owned));
        let server = Arc::new(server);
        let pixels = [255, 0, 0, 255].repeat(8);
        server
            .framebuffer()
            .update_cropped(&pixels, 0, 0, 4, 2)
            .await
            .unwrap();
        let running = server.clone();
        let task = tokio::spawn(async move { running.run(listener).await.unwrap() });
        Self {
            server,
            task,
            address,
            events,
        }
    }

    async fn event(&mut self) -> ServerEvent {
        timeout(DEADLINE, self.events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn connected(&mut self) -> usize {
        let ServerEvent::ClientConnected { client_id } = self.event().await else {
            panic!("expected connected event");
        };
        client_id
    }

    async fn peer(&self) -> Peer {
        let stream = TcpStream::connect(self.address).await.unwrap();
        Peer { stream, bpp: 4 }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Peer {
    stream: TcpStream,
    bpp: usize,
}

struct Update {
    rect: Rect,
    encoding: i32,
    pixels: Vec<u8>,
}

impl Peer {
    async fn read(&mut self, size: usize) -> Vec<u8> {
        let mut bytes = vec![0; size];
        timeout(DEADLINE, self.stream.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        bytes
    }

    async fn send(&mut self, bytes: &[u8]) {
        timeout(DEADLINE, self.stream.write_all(bytes))
            .await
            .unwrap()
            .unwrap();
    }

    async fn closed(&mut self) {
        let mut byte = [0];
        let count = timeout(DEADLINE, self.stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count, 0);
    }

    async fn handshake(&mut self, password: Option<&str>) {
        let version = self.read(12).await;
        assert_eq!(version, b"RFB 003.008\n");
        self.send(&version).await;
        let security = if password.is_some() { 2 } else { 1 };
        assert_eq!(self.read(2).await, [1, security]);
        self.send(&[security]).await;
        if let Some(password) = password {
            let mut key = [0_u8; 8];
            for (target, byte) in key.iter_mut().zip(password.bytes()) {
                *target = byte.reverse_bits();
            }
            let cipher = Des::new(&key.into());
            let mut response = self.read(16).await;
            for chunk in response.as_chunks_mut::<8>().0 {
                cipher.encrypt_block(chunk.into());
            }
            self.send(&response).await;
        }
        assert_eq!(self.read(4).await, [0; 4]);
        self.send(&[1]).await;
        let init = self.read(24).await;
        assert_eq!(&init[..4], &[0, 4, 0, 2]);
        let name_len = u32::from_be_bytes(init[20..24].try_into().unwrap());
        assert_eq!(self.read(name_len as usize).await, b"test");
    }

    async fn format(&mut self, format: PixelFormat) {
        let mut packet = BytesMut::from(&[0, 0, 0, 0][..]);
        format.write_to(&mut packet);
        self.send(&packet).await;
        self.bpp = usize::from(format.bits_per_pixel / 8);
    }

    async fn encodings(&mut self, encodings: &[i32]) {
        let mut packet = BytesMut::from(&[2, 0][..]);
        packet.put_u16(encodings.len() as u16);
        for &encoding in encodings {
            packet.put_i32(encoding);
        }
        self.send(&packet).await;
    }

    async fn request(&mut self, rect: Rect, incremental: bool) {
        let mut packet = BytesMut::from(&[3, u8::from(incremental)][..]);
        packet.put_u16(rect.x);
        packet.put_u16(rect.y);
        packet.put_u16(rect.width);
        packet.put_u16(rect.height);
        self.send(&packet).await;
    }

    async fn update(&mut self) -> Vec<Update> {
        let header = self.read(4).await;
        assert_eq!(&header[..2], &[0, 0]);
        let count = u16::from_be_bytes([header[2], header[3]]);
        let mut updates = Vec::new();
        for _ in 0..count {
            let header = self.read(12).await;
            let mut header = &header[..];
            let rect = Rect::new(
                header.get_u16(),
                header.get_u16(),
                header.get_u16(),
                header.get_u16(),
            );
            let encoding = header.get_i32();
            let size = match encoding {
                -223 => 0,
                0 => rect.area() * self.bpp,
                5 => {
                    assert_eq!(rect.area(), 1);
                    1 + self.bpp
                }
                _ => panic!("unexpected encoding {encoding}"),
            };
            let pixels = self.read(size).await;
            updates.push(Update {
                rect,
                encoding,
                pixels,
            });
        }
        updates
    }
}

#[tokio::test]
async fn repeated_connections_forward_fragmented_input_and_release_resources() {
    let mut harness = Harness::start(None).await;
    for _ in 0..16 {
        let mut peer = harness.peer().await;
        peer.handshake(None).await;
        let id = harness.connected().await;
        for byte in [4, 1, 0, 0, 0, 0, 0, 65] {
            peer.send(&[byte]).await;
        }
        let expected = ServerEvent::KeyPress {
            client_id: id,
            down: true,
            key: 65,
        };
        assert_eq!(harness.event().await, expected);
        drop(peer);
        let expected = ServerEvent::ClientDisconnected { client_id: id };
        assert_eq!(harness.event().await, expected);
        assert!(harness.server.client_ids().is_empty());
    }
}

#[tokio::test]
async fn protocol_errors_and_explicit_disconnects_cleanup_connections() {
    let mut harness = Harness::start(None).await;
    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    let id = harness.connected().await;
    peer.send(&[255]).await;
    peer.closed().await;
    let expected = ServerEvent::ClientDisconnected { client_id: id };
    assert_eq!(harness.event().await, expected);
    assert!(harness.server.client_ids().is_empty());

    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    let id = harness.connected().await;
    assert!(harness.server.disconnect_client(id));
    peer.closed().await;
    let expected = ServerEvent::ClientDisconnected { client_id: id };
    assert_eq!(harness.event().await, expected);
    assert!(!harness.server.disconnect_client(id));
}

#[tokio::test]
async fn shutdown_cancels_handshakes_and_live_sessions() {
    let mut harness = Harness::start(None).await;
    let mut pending = harness.peer().await;
    pending.read(12).await;
    harness.server.disconnect_all_clients();
    pending.closed().await;
    assert!(harness.server.client_ids().is_empty());

    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    let id = harness.connected().await;
    harness.task.abort();
    peer.closed().await;
    let expected = ServerEvent::ClientDisconnected { client_id: id };
    assert_eq!(harness.event().await, expected);
    assert!(harness.server.client_ids().is_empty());
}

#[tokio::test]
async fn authentication_cannot_be_downgraded() {
    let mut harness = Harness::start(Some("password")).await;
    let mut peer = harness.peer().await;
    let version = peer.read(12).await;
    peer.send(&version).await;
    assert_eq!(peer.read(2).await, [1, 2]);
    peer.send(&[1]).await;
    assert_eq!(peer.read(4).await, [0, 0, 0, 1]);
    let len = peer.read(4).await;
    let len = u32::from_be_bytes(len.try_into().unwrap());
    peer.read(len as usize).await;
    peer.closed().await;
    assert!(harness.server.client_ids().is_empty());

    let mut peer = harness.peer().await;
    peer.handshake(Some("password")).await;
    harness.connected().await;
}

#[tokio::test]
async fn rgb565_hextile_uses_the_negotiated_wire_format() {
    let mut harness = Harness::start(None).await;
    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    harness.connected().await;
    peer.format(PixelFormat::rgb565()).await;
    peer.encodings(&[5]).await;
    peer.request(Rect::new(0, 0, 1, 1), false).await;
    let updates = peer.update().await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].encoding, 5);
    assert_eq!(updates[0].pixels, [2, 0, 248]);
}

#[tokio::test]
async fn partial_requests_preserve_unrequested_damage() {
    let mut harness = Harness::start(None).await;
    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    harness.connected().await;
    let left = Rect::new(0, 0, 2, 2);
    let right = Rect::new(2, 0, 2, 2);
    peer.request(left, true).await;
    let updates = peer.update().await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].rect, left);
    assert_eq!(updates[0].pixels, [255, 0, 0, 0].repeat(4));
    peer.request(right, true).await;
    let updates = peer.update().await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].rect, right);
}

#[tokio::test]
async fn resize_and_clipboard_are_serialized_with_updates() {
    let mut harness = Harness::start(None).await;
    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    harness.connected().await;
    peer.encodings(&[0, -223]).await;
    harness.server.framebuffer().resize(3, 2).await.unwrap();
    peer.request(Rect::new(0, 0, 4, 2), false).await;
    let updates = peer.update().await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].encoding, -223);
    assert_eq!(updates[0].rect, Rect::new(0, 0, 3, 2));
    peer.request(Rect::new(0, 0, 3, 2), true).await;
    let updates = peer.update().await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].pixels, [255, 0, 0, 0].repeat(6));
    harness.server.send_cut_text_to_all("first".into());
    harness.server.send_cut_text_to_all("latest".into());
    assert_eq!(peer.read(8).await, [3, 0, 0, 0, 0, 0, 0, 6]);
    assert_eq!(peer.read(6).await, b"latest");
}

#[tokio::test]
async fn continuous_updates_respect_the_subscribed_region() {
    let mut harness = Harness::start(None).await;
    let mut peer = harness.peer().await;
    peer.handshake(None).await;
    harness.connected().await;
    peer.encodings(&[0, -313]).await;
    assert_eq!(peer.read(1).await, [150]);
    peer.send(&[150, 1, 0, 2, 0, 0, 0, 2, 0, 2]).await;
    let updates = peer.update().await;
    assert_eq!(updates[0].rect, Rect::new(2, 0, 2, 2));
    let framebuffer = harness.server.framebuffer();
    framebuffer
        .update_cropped(&[0, 255, 0, 255], 0, 0, 1, 1)
        .await
        .unwrap();
    let silence = timeout(Duration::from_millis(40), peer.stream.read_u8()).await;
    assert!(silence.is_err());
    framebuffer
        .update_cropped(&[0, 255, 0, 255], 2, 0, 1, 1)
        .await
        .unwrap();
    let updates = peer.update().await;
    assert_eq!(updates[0].rect, Rect::new(2, 0, 1, 1));
    assert_eq!(updates[0].pixels, [0, 255, 0, 0]);
}
