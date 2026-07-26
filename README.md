# vncserver

A minimal, secure VNC server for Wayland — a drop-in replacement for `wayvnc`.

## Features

- Screen capture via `ext-image-copy-capture-v1` (with `wlr-screencopy` fallback)
- Keyboard and pointer input via `zwp-virtual-keyboard-v1` / `zwlr-virtual-pointer-v1`
- Clipboard sharing via `ext-data-control-v1`
- Single-threaded async runtime (tokio)

## Usage

```sh
cargo build --release
./target/release/vncserver [--port 5901] [--name wayland-vnc] [--password secret]
```

Connects to `$WAYLAND_DISPLAY` and listens for VNC clients on port `5901` by default. Without `--password`, no authentication is required.

## Why not wayvnc?

Designed from the ground up with fewer dependencies, no external libraries, and a tighter security surface.
