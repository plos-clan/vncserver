mod capture;

use std::sync::Arc;

use crate::capture::{Capture, CaptureHandle, KeyboardEvent, PointerEvent};
use argh::FromArgs;
use vncserver::server::{ServerEvent, VncServer};

#[derive(FromArgs)]
#[argh(description = "Wayland VNC server")]
struct Config {
    #[argh(option, short = 'p', default = "51145")]
    #[argh(description = "TCP port to listen on")]
    port: u16,

    #[argh(option, default = "String::from(\"wayland-vnc\")")]
    #[argh(description = "desktop name presented to clients")]
    name: String,

    #[argh(option, short = 'w')]
    #[argh(description = "VNC password (no authentication when omitted)")]
    password: Option<String>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let config: Config = argh::from_env();

    let CaptureHandle {
        mut frames,
        pointer,
        keyboard,
        clipboard,
        mut clipboard_updates,
        initial_size,
    } = Capture::start();

    let (width, height) = initial_size.await.expect("initial size");
    let width = u16::try_from(width).expect("RFB framebuffer width");
    let height = u16::try_from(height).expect("RFB framebuffer height");
    let (server, mut events) = VncServer::new(width, height, config.name, config.password);
    let framebuffer = server.framebuffer().clone();
    let server = Arc::new(server);

    let updater = tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            let width = u16::try_from(frame.width).expect("RFB frame width");
            let height = u16::try_from(frame.height).expect("RFB frame height");
            if (framebuffer.width(), framebuffer.height()) != (width, height) {
                framebuffer.resize(width, height).await.expect("resize");
            }
            let damage = frame.damage;
            let x = u16::try_from(damage.x).expect("damage x");
            let y = u16::try_from(damage.y).expect("damage y");
            let width = u16::try_from(damage.width).expect("damage width");
            let height = u16::try_from(damage.height).expect("damage height");
            framebuffer
                .update_cropped(&frame.data, x, y, width, height)
                .await
                .expect("update framebuffer");
        }
    });

    let clipboard_out = {
        let server = server.clone();
        tokio::spawn(async move {
            while let Some(text) = clipboard_updates.recv().await {
                server.send_cut_text_to_all(text);
            }
        })
    };

    let input = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                ServerEvent::PointerMove {
                    client_id,
                    x,
                    y,
                    button_mask,
                } => {
                    let event = PointerEvent {
                        client_id,
                        x,
                        y,
                        button_mask,
                    };
                    let _ = pointer.send(event);
                }
                ServerEvent::KeyPress {
                    client_id,
                    key,
                    down,
                } => {
                    let event = KeyboardEvent::Key {
                        client_id,
                        keysym: key,
                        pressed: down,
                    };
                    let _ = keyboard.send(event);
                }
                ServerEvent::ClientDisconnected { client_id } => {
                    let event = KeyboardEvent::ClientDisconnected { client_id };
                    let _ = keyboard.send(event);
                }
                ServerEvent::CutText { text, .. } => {
                    let _ = clipboard.send(text);
                }
                _ => {}
            }
        }
    });

    tokio::select! {
        result = server.listen(config.port) => result.expect("listen"),
        result = updater => result.expect("updater task"),
        result = input => result.expect("input task"),
        result = clipboard_out => result.expect("clipboard task"),
    }
}
