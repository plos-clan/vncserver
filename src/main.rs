mod capture;

use std::sync::Arc;

use crate::capture::{Capture, CaptureHandle, KeyboardEvent, PointerEvent};
use argh::FromArgs;
use rustvncserver::VncServer;
use rustvncserver::server::ServerEvent;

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

    let initial_size = initial_size.await.expect("initial size");
    let (server, mut events) = VncServer::new(
        initial_size.0 as u16,
        initial_size.1 as u16,
        config.name,
        config.password,
    );
    let framebuffer = server.framebuffer().clone();
    let server = Arc::new(server);

    let updater = tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            if framebuffer.width() != frame.width as u16
                || framebuffer.height() != frame.height as u16
            {
                framebuffer
                    .resize(frame.width as u16, frame.height as u16)
                    .await
                    .expect("resize framebuffer");
            }
            framebuffer
                .update_cropped(
                    &frame.data,
                    frame.damage.x as u16,
                    frame.damage.y as u16,
                    frame.damage.width as u16,
                    frame.damage.height as u16,
                )
                .await
                .expect("update framebuffer");
        }
    });

    let clipboard_out = {
        let server = server.clone();
        tokio::spawn(async move {
            while let Some(text) = clipboard_updates.recv().await {
                let _ = server.send_cut_text_to_all(text).await;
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
                ServerEvent::KeyPress { key, down, .. } => {
                    let event = KeyboardEvent {
                        keysym: key,
                        pressed: down,
                    };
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
