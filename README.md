# vncserver

A minimal VNC server for Wayland — a drop-in replacement for `wayvnc`.

## Features

- Screen capture via `ext-image-copy-capture-v1` (with `wlr-screencopy` fallback)
- Keyboard input via Linux uinput
- Pointer input via `zwlr-virtual-pointer-v1`
- Clipboard sharing via `ext-data-control-v1`
- Optional Tight JPEG acceleration via libjpeg-turbo
- Single-threaded async runtime (tokio)

## Usage

```sh
cargo build --release
./target/release/vncserver [--port 5901] [--name wayland-vnc] [--password secret]
```

The process must have write access to `/dev/uinput`. Without `--password`, no authentication is required.

## Why not wayvnc?

Designed from the ground up with a small dependency surface and optional native acceleration.

## Development

Building requires Rust and the libxkbcommon development library. The optional
`turbojpeg` feature also requires the libjpeg-turbo development library. On Nix,
run these commands in a development shell exposing those native libraries to the
linker.

```sh
cargo build --locked
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo fmt --check
```

Tests cover TCP handshakes and connection cleanup, authentication, fragmented
messages, damage tracking, encoding round trips across 8/16/32-bit true-color
formats, persistent compression, and seeded mutation fuzzing. Run the protocol
fuzzer alone with `cargo test fuzz_fragmented_and_mutated_protocol_messages`.

Golden fixtures are compared in every feature configuration.

The server implements RFB 3.8 and inbound connections. Reverse connections,
repeaters, indexed color, and server-initiated CopyRect operations are not exposed.
