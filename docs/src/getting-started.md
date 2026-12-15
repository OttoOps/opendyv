# Getting started

## Build requirements

Use Linux, Windows, or macOS, Git, and stable Rust 1.95 or later.

### Debian / Ubuntu Linux

Install the native libraries required for Wayland, X11, PipeWire, D-Bus, ALSA,
OpenH264/bindgen, and EGL:

```sh
sudo apt-get update
sudo apt-get install -y \
  pkg-config libdbus-1-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libxrandr-dev libpipewire-0.3-dev libclang-dev libasound2-dev libxdo-dev \
  libegl1-mesa-dev libxkbcommon-dev libwayland-dev
```

### Windows

Build directly with the MSVC Rust toolchain:

```sh
cargo build --release
```

### macOS

Build with the standard Apple toolchain, then grant **Screen Recording** and
**Accessibility** permissions to your terminal or `opendyv` binary in
**System Settings > Privacy & Security**.

## Build from source

```sh
cargo build --release
```

The binary is written to `target/release/opendyv` (or `target/release/opendyv.exe`
on Windows).

## Quick start

Inspect your OS, display server, monitors, audio devices, input backend, and
auth state:

```sh
cargo run -- doctor
```

Check authentication status or sign in through the Codex CLI:

```sh
cargo run -- auth status
cargo run -- auth login
```

Probe the Skydive backend entitlement and usage endpoints:

```sh
cargo run -- probe
```

Test local DSL command parsing and execution safely without moving the pointer
or sending keystrokes:

```sh
cargo run -- exec "move 640,360" --dry-run
```

Run a live Skydive session in `--dry-run` mode so you can inspect incoming
commands before granting input control:

```sh
cargo run -- run "Describe what is on my screen" --dry-run
```

Launch the floating cross-platform launcher UI:

```sh
cargo run -- gui
```

During an interactive `opendyv run` session, type prompts on stdin. Enter
`/clear` to clear active overlay annotations, or `/quit` (or `/exit`) to close
the session cleanly.
