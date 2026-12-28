# VNC Server

A minimal VNC server for Wayland and a drop-in replacement for `wayvnc`.
The server implements RFB 3.8 and accepts inbound connections.

## Features

- Screen capture via `ext-image-copy-capture-v1` (with `wlr-screencopy` fallback)
- Ordered input dispatch with atomic Linux uinput key frames
- Pointer input via `zwlr-virtual-pointer-v1`
- Clipboard sharing via `ext-data-control-v1`
- Regional CPU H.264 with per-track prediction and parallel slices
- Client-negotiated Tight JPEG via the Rust `jpeg-encoder` crate
- Independent input reading and serialized output with bounded encoding work
- Shared latest framebuffer without a queued capture backlog
- Exact per-client RGB differencing with shared immutable full snapshots
- Tight and ZRLE with negotiated zlib or Zstd compression

## Build

Building requires Rust, C and C++ toolchains and the libxkbcommon development
library. Cargo builds OpenH264 and Zstd from source. On x86, you can install
NASM before compiling to get better encoding performance.

## Usage

```sh
cargo build --release
./target/release/vncserver [--port 5901] [--name wayland-vnc] [--password yourpass]
```

The server requires write access to `/dev/uinput`. Without `--password`,
it accepts connections without authentication.
