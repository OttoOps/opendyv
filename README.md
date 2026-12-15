<img src="assets/icon.svg" width="64" height="64" alt="">

# opendyv

[![CI](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml/badge.svg)](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Cross-platform native **Rust** client for **OpenAI Skydive** targeting **Linux (Wayland + X11)**, **Windows**, and **macOS**.

Built by reverse-engineering the macOS-exclusive `Skydive.app` (`com.openai.sky.dive`) wire protocol with [REA](https://github.com/morluto/rea). See [docs/protocol.md](docs/protocol.md) for the complete extracted protocol specification.

## Architecture

| Crate | Purpose |
| --- | --- |
| `opendyv-protocol` | Strongly-typed Skydive v1 wire protocol: `SkydiveAppBootstrap`, SDP offer/answer, all DataChannel `ServerEvent` / `ClientEvent` JSON schemas, desktop & ink command AST + DSL parser, memory & telemetry types |
| `opendyv-auth` | ChatGPT/Codex OAuth resolver (`$OPENDYV_ACCESS_TOKEN`, `~/.codex/auth.json`, and `codex app-server` JSON-RPC) + `/backend-api/tbo/primary` & `/backend-api/wham/usage` client |
| `opendyv-transceiver` | Pure-Rust `webrtc-rs` peer connection (`video/H264` track `"screen"`, `audio/opus` 48 kHz stereo, pre-negotiated DataChannel `id=0` `label=""`) + HTTP SDP signaling client (`https://chatgpt.com/realtime/sd`) |
| `opendyv-platform` | Cross-platform screen capture (`xcap`: PipeWire/XDG Portal & X11 on Linux, DXGI on Windows, CoreGraphics on macOS), OpenH264 Annex-B encoder, input injection (`enigo` + Linux Wayland `ydotool` auto-detection), audio device probe (`cpal`), and overlay state machine |
| `opendyv-app` | `opendyv` CLI, interactive live session runner, diagnostics (`doctor`, `probe`, `auth`, `exec`), and cross-platform floating `egui` launcher (`gui`) |
| `opendyv-lab` | Validation-lab target window (`opendyv-lab`): fills an X11 or Wayland display with a fixed color grid for pixel assertions and logs every pointer, scroll and keyboard event it receives as JSONL (`--log` or `$OPENDYV_LAB_LOG`); mock Skydive backend and signaling server on `127.0.0.1` (`opendyv-mock`), and the same server in-process for tests with scriptable HTTP faults and a loopback WebRTC peer that answers offers, sends scripted server events, records client events and decodes the client's H.264 screen video (`opendyv_lab::mock`) |

## Quick Start

```bash
# Build the workspace
cargo build --release

# Inspect your OS, display server (Wayland/X11/Windows/macOS), monitors, audio, and auth
cargo run -- doctor

# Authenticate via Codex CLI (or reuse existing ~/.codex/auth.json)
cargo run -- auth status
cargo run -- auth login

# Probe Skydive backend entitlement & usage endpoints
cargo run -- probe

# Test local command parsing/execution safely
cargo run -- exec "move 640,360" --dry-run

# Run a live Skydive session (add --dry-run to inspect commands without moving the cursor)
cargo run -- run "Describe what is on my screen" --dry-run

# Launch the floating cross-platform launcher UI
cargo run -- gui
```

## Platform Notes

### Linux (Wayland & X11)
- **Display server auto-detection**: Detects `$XDG_SESSION_TYPE` / `$WAYLAND_DISPLAY` / `$DISPLAY`.
- **Screen capture**: Uses `xcap` (XDG Desktop Portal + PipeWire on Wayland; XCB/XShm on X11).
  - Build deps on Debian/Ubuntu: `sudo apt install pkg-config libdbus-1-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev libxrandr-dev libpipewire-0.3-dev libclang-dev libasound2-dev libxdo-dev libegl1-mesa-dev libxkbcommon-dev libwayland-dev`
- **Input injection**:
  - **X11**: Uses XTest directly via `enigo`.
  - **Wayland**: Auto-detects `ydotool` (backed by `/dev/uinput`). Start `ydotoold` with access to `/dev/uinput` for synthetic pointer/keyboard events on compositors that restrict Wayland input protocols.
- **Validation lab**: `lab/container x11` and `lab/container wayland` check capture and input against the `opendyv-lab` target in a private Xvfb or headless sway session. See [docs/validation-lab.md](docs/validation-lab.md).
- **Mock Skydive server**: `cargo run -p opendyv-lab --bin opendyv-mock -- --peer` serves the mock backend and signaling endpoints on `127.0.0.1` with a real loopback WebRTC peer behind them, so a session runs end to end with no account and no external network. The peer sends `session.created`, records client events, and decodes the client's H.264 `"screen"` track with OpenH264. It prints the frame, keyframe and size counts as they change, and a summary on Ctrl-C. Point a client at the signaling URL it prints: `OPENDYV_ACCESS_TOKEN=synthetic cargo run -- run --signaling-url <URL> --no-ice-servers --dry-run`. Without `--peer`, the mock answers every offer with a canned SDP (`--answer-sdp <file>` replaces it) for signaling-only tests.

### Windows
- Screen capture uses DXGI (`xcap`), input uses Win32 `SendInput` (`enigo`), audio uses WASAPI (`cpal`).
- Build directly with MSVC Rust toolchain: `cargo build --release`.

### macOS
- Grant **Screen Recording** and **Accessibility** permissions to your terminal or `opendyv` binary in **System Settings → Privacy & Security**.

## Contributing

Every commit carries a DCO signoff (`git commit -s`), and pull requests merge
with rebase. The [contribution guide](.github/CONTRIBUTING.md) has the rest.
Report vulnerabilities privately through the [security policy](.github/SECURITY.md).
Participation follows the [Code of Conduct](.github/CODE_OF_CONDUCT.md).

## License

Apache License 2.0, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
