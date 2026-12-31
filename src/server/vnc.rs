use bytes::Bytes;
use std::io::{self, Write};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinSet;

use super::audit::AuditOutput;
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
    pub(super) next_id: AtomicUsize,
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

    pub async fn run(&self, listener: TcpListener) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        let hub = Hub::bind(listener.local_addr()?).await.ok();
        if let Some(port) = hub.clone() {
            tasks.spawn(async move { port.run().await });
        }
        let closed = self.shared.events.closed();
        tokio::pin!(closed);
        loop {
            let connection = tokio::select! {
                () = &mut closed => return Ok(()),
                new = listener.accept() => new?,
                Some(done) = tasks.join_next() => {
                    done.map_err(io::Error::other)?;
                    continue;
                }
            };
            let shared = self.shared.clone();
            let audit = self.audit.clone();
            tasks.spawn(Client::accept(shared, hub.clone(), audit, connection));
        }
    }
}
