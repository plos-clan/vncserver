use bytes::{BufMut, Bytes, BytesMut};
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use super::Framebuffer;
use super::audit::{Audit, AuditOutput};
use super::auth::VncAuth;
use super::datagram::Hub;
use crate::rect::Rect;

#[derive(Debug, PartialEq, Eq)]
pub enum ServerEvent {
    ClientConnected {
        client_id: usize,
    },
    ClientDisconnected {
        client_id: usize,
    },
    KeyPress {
        client_id: usize,
        down: bool,
        key: u32,
    },
    PointerMove {
        client_id: usize,
        x: u16,
        y: u16,
        button_mask: u8,
    },
    CutText {
        client_id: usize,
        text: String,
    },
}

pub(super) struct Shared {
    pub framebuffer: Framebuffer,
    pub name: String,
    pub auth: Option<VncAuth>,
    clients: Mutex<HashMap<usize, oneshot::Sender<()>>>,
    next_id: AtomicUsize,
    pub workers: Arc<Semaphore>,
    pub events: mpsc::UnboundedSender<ServerEvent>,
}

pub(super) struct Client {
    pub shared: Arc<Shared>,
    pub id: usize,
    pub audit: Audit,
    pub hub: Option<Arc<Hub>>,
    connected: bool,
}

impl Client {
    pub fn connected(&mut self, shared: u8, bounds: Rect) {
        self.audit.connected(shared, bounds);
        self.connected = true;
        let event = ServerEvent::ClientConnected { client_id: self.id };
        let _ = self.shared.events.send(event);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared
            .clients
            .lock()
            .expect("clients")
            .remove(&self.id);
        if self.connected {
            let event = ServerEvent::ClientDisconnected { client_id: self.id };
            let _ = self.shared.events.send(event);
        }
    }
}

pub struct VncServer {
    shared: Arc<Shared>,
    clipboard: broadcast::Sender<Bytes>,
    audit: AuditOutput,
}

impl VncServer {
    pub fn with_audit_writer(mut self, output: impl Write + Send + 'static) -> Self {
        self.audit = Arc::new(Mutex::new(output));
        self
    }

    pub fn new(
        framebuffer: Framebuffer,
        name: String,
        password: Option<String>,
    ) -> (Self, mpsc::UnboundedReceiver<ServerEvent>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let concurrency = std::thread::available_parallelism()
            .map_or(1, |count| count.get().saturating_sub(1).max(1));
        let shared = Shared {
            framebuffer,
            name,
            auth: password.as_deref().map(VncAuth::new),
            clients: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            workers: Arc::new(Semaphore::new(concurrency)),
            events,
        };
        let server = Self {
            shared: Arc::new(shared),
            clipboard: broadcast::Sender::new(1),
            audit: Arc::new(Mutex::new(io::stderr())),
        };
        (server, receiver)
    }

    pub fn framebuffer(&self) -> &Framebuffer {
        &self.shared.framebuffer
    }

    pub fn client_ids(&self) -> Vec<usize> {
        self.shared
            .clients
            .lock()
            .expect("clients")
            .keys()
            .copied()
            .collect()
    }

    pub fn disconnect_client(&self, id: usize) -> bool {
        let close = self.shared.clients.lock().expect("clients").remove(&id);
        close.is_some_and(|signal| signal.send(()).is_ok())
    }

    pub fn disconnect_all_clients(&self) {
        self.shared.clients.lock().expect("clients").clear();
    }

    pub fn send_cut_text_to_all(&self, text: String) {
        if self.clipboard.receiver_count() == 0 || text.len() > super::protocol::CLIPBOARD_BYTES {
            return;
        }
        let Ok(length) = u32::try_from(text.len()) else {
            return;
        };
        let mut packet = BytesMut::with_capacity(8 + text.len());
        packet.extend_from_slice(&[3, 0, 0, 0]);
        packet.put_u32(length);
        packet.extend_from_slice(text.as_bytes());
        let _ = self.clipboard.send(packet.freeze());
    }

    pub async fn listen(&self, port: u16) -> io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
        self.run(listener).await
    }

    pub async fn run(&self, listener: TcpListener) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        let hub = Hub::bind(listener.local_addr()?).await.ok();
        if let Some(port) = hub.clone() {
            tasks.spawn(async move { port.run().await });
        }
        loop {
            let idle = tasks.is_empty();
            tokio::select! {
                accepted = listener.accept() => self.spawn(accepted?, hub.clone(), &mut tasks),
                Some(result) = tasks.join_next(), if !idle => result.map_err(io::Error::other)?,
            }
        }
    }

    fn spawn(
        &self,
        (stream, peer): (TcpStream, SocketAddr),
        hub: Option<Arc<Hub>>,
        tasks: &mut JoinSet<()>,
    ) {
        let id = self
            .shared
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("client ID exhausted");
        let clipboard = self.clipboard.subscribe();
        let (close, closed) = oneshot::channel();
        self.shared
            .clients
            .lock()
            .expect("clients")
            .insert(id, close);
        let audit = Audit::new(
            self.audit.clone(),
            id,
            peer,
            stream.local_addr().ok(),
            self.shared.auth.is_some(),
        );
        let client = Client {
            shared: self.shared.clone(),
            id,
            hub,
            audit,
            connected: false,
        };
        tasks.spawn(async move {
            tokio::select! {
                () = client.run(stream, clipboard) => {}
                _ = closed => {}
            }
        });
    }
}
