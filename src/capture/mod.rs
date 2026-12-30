mod backend;
mod buffer;
mod clipboard;
mod keyboard;
mod pointer;
mod session;

pub use keyboard::KeyboardMode;
pub use session::Capture;

type Queue = wayland_client::QueueHandle<Capture>;
