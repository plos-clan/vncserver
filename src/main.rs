mod capture;
mod input;

use std::pin::pin;

use crate::capture::{Capture, CaptureHandle};
use crate::input::Input;
use argh::FromArgs;
use vncserver::server::VncServer;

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
        framebuffer,
        pointer,
        clipboard,
        mut clipboard_updates,
        ready,
    } = Capture::start();

    let (server, events) = VncServer::new(framebuffer, config.name, config.password);
    let input = Input { pointer, clipboard };
    let mut worker = tokio::task::spawn_blocking(move || input.run(events));
    ready.await.expect("initial capture");
    let mut listen = pin!(server.listen(config.port));
    loop {
        tokio::select! {
            result = &mut listen => return result.expect("listen"),
            result = &mut worker => return result.expect("input worker"),
            Some(text) = clipboard_updates.recv() => server.send_cut_text_to_all(text),
        }
    }
}
