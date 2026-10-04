// Copyright 2025 Dustin McAfee
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::Framebuffer;
use super::auth::VncAuth;
use super::client::{ClientConfig, VncClient};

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

struct ClientHandle {
    clipboard: watch::Sender<Option<Arc<str>>>,
    close: oneshot::Sender<()>,
}

struct Shared {
    framebuffer: Framebuffer,
    name: Arc<str>,
    auth: Option<Arc<VncAuth>>,
    clients: Mutex<HashMap<usize, ClientHandle>>,
    next_id: AtomicUsize,
    events: mpsc::UnboundedSender<ServerEvent>,
}

struct Registration {
    shared: Arc<Shared>,
    id: usize,
    connected: bool,
}

impl Drop for Registration {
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
}

impl VncServer {
    pub fn new(
        width: u16,
        height: u16,
        name: String,
        password: Option<String>,
    ) -> (Self, mpsc::UnboundedReceiver<ServerEvent>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Shared {
            framebuffer: Framebuffer::new(width, height),
            name: name.into(),
            auth: password.as_deref().map(VncAuth::new).map(Arc::new),
            clients: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            events,
        };
        let server = Self {
            shared: Arc::new(shared),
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
        let handle = self.shared.clients.lock().expect("clients").remove(&id);
        handle.is_some_and(|handle| handle.close.send(()).is_ok())
    }

    pub fn disconnect_all_clients(&self) {
        self.shared.clients.lock().expect("clients").clear();
    }

    pub fn send_cut_text_to_all(&self, text: String) {
        let text: Arc<str> = text.into();
        let clients = self.shared.clients.lock().expect("clients");
        for client in clients.values() {
            client.clipboard.send_replace(Some(text.clone()));
        }
    }

    pub async fn listen(&self, port: u16) -> io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
        self.run(listener).await
    }

    pub async fn run(&self, listener: TcpListener) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    self.spawn(stream, &mut tasks);
                }
                result = tasks.join_next(), if !tasks.is_empty() => {
                    match result.expect("client task") {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => log::debug!("client disconnected: {err}"),
                        Err(err) if err.is_panic() => {
                            std::panic::resume_unwind(err.into_panic());
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }

    fn spawn(&self, stream: TcpStream, tasks: &mut JoinSet<io::Result<()>>) {
        let id = self
            .shared
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("client ID exhausted");
        let (clipboard, updates) = watch::channel(None);
        let (close, closed) = oneshot::channel();
        let handle = ClientHandle { clipboard, close };
        self.shared
            .clients
            .lock()
            .expect("clients")
            .insert(id, handle);
        let mut registration = Registration {
            shared: self.shared.clone(),
            id,
            connected: false,
        };
        let config = ClientConfig {
            id,
            framebuffer: self.shared.framebuffer.clone(),
            name: self.shared.name.clone(),
            auth: self.shared.auth.clone(),
            events: self.shared.events.clone(),
        };
        tasks.spawn(async move {
            let session = async {
                let mut client = VncClient::connect(stream, config, updates).await?;
                registration.connected = true;
                let event = ServerEvent::ClientConnected { client_id: id };
                let _ = registration.shared.events.send(event);
                client.run().await
            };
            let result = tokio::select! {
                result = session => result,
                _ = closed => Ok(()),
            };
            drop(registration);
            result
        });
    }
}
