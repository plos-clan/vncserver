use bytes::Bytes;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use super::audit::{Audit, AuditOutput};
use super::auth::VncAuth;
use super::client::Client;
use super::datagram::Hub;
use super::desktop::{ClipboardSender, Desktop, SharedSurface};

#[derive(Debug, PartialEq, Eq)]
pub struct PointerEvent {
    pub client_id: usize,
    pub position: [u16; 2],
    pub button_mask: u8,
}

impl PointerEvent {
    pub(crate) const WHEEL: u8 = 0b0111_1000;
}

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
    PointerMove(PointerEvent),
    CutText {
        client_id: usize,
        text: String,
    },
}

pub(super) struct Shared {
    pub(super) surface: SharedSurface,
    pub(super) name: String,
    pub(super) auth: Option<VncAuth>,
    pub(super) clients: Mutex<HashMap<usize, oneshot::Sender<()>>>,
    next_id: AtomicUsize,
    pub(super) workers: Arc<Semaphore>,
    pub(super) events: mpsc::UnboundedSender<ServerEvent>,
    pub(super) clipboard: broadcast::Sender<Bytes>,
}

pub struct VncServer {
    shared: Arc<Shared>,
    audit: AuditOutput,
}

impl VncServer {
    pub fn with_audit_writer(mut self, output: impl Write + Send + 'static) -> Self {
        self.audit = Arc::new(Mutex::new(output));
        self
    }

    pub fn new(name: String, password: Option<String>) -> (Self, Desktop) {
        let (events, input) = mpsc::unbounded_channel();
        let clipboard = broadcast::Sender::new(1);
        let desktop = Desktop {
            events: input,
            clipboard: ClipboardSender(clipboard.clone()),
            surface: SharedSurface::default(),
        };
        let shared = Shared {
            surface: desktop.surface.clone(),
            name,
            auth: password.as_deref().map(VncAuth::new),
            clients: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            workers: Arc::new(Semaphore::new(*super::render::WORKERS)),
            events,
            clipboard,
        };
        let server = Self {
            shared: Arc::new(shared),
            audit: Arc::new(Mutex::new(io::stderr())),
        };
        (server, desktop)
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

    pub async fn run(&self, listener: TcpListener) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        let hub = Hub::bind(listener.local_addr()?).await.ok();
        if let Some(port) = hub.clone() {
            tasks.spawn(async move { port.run().await });
        }
        let closed = self.shared.events.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                () = &mut closed => return Ok(()),
                new = listener.accept() => self.spawn(new?, hub.clone(), &mut tasks),
                Some(done) = tasks.join_next() => done.map_err(io::Error::other)?,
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
        let audit = Audit::new(
            self.audit.clone(),
            id,
            peer,
            stream.local_addr().ok(),
            self.shared.auth.is_some(),
        );
        let (client, closed) = Client::register(self.shared.clone(), id, hub, audit);
        tasks.spawn(async move {
            tokio::select! {
                () = client.run(stream) => {}
                _ = closed => {}
            }
        });
    }
}
