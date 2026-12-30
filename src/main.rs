use std::io;
use std::net::Ipv4Addr;

use argh::FromArgs;
use tokio::net::TcpListener;
use vncserver::{Capture, KeyboardMode, VncServer};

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

    #[argh(option, default = "KeyboardMode::Auto")]
    #[argh(description = "keyboard input: auto (default), uinput or disabled")]
    keyboard: KeyboardMode,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let config: Config = argh::from_env();
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.port)).await?;
    let (server, desktop) = VncServer::new(config.name, config.password);
    let keyboard = config.keyboard;
    let capture = tokio::task::spawn_blocking(move || Capture::run(desktop, keyboard));
    server.run(listener).await?;
    capture.await?
}
