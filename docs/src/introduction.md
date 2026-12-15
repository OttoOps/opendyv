# opendyv

Cross-platform native Rust client for OpenAI Skydive targeting Linux (Wayland
and X11), Windows, and macOS.

Built by reverse-engineering the macOS-exclusive `Skydive.app`
(`com.openai.sky.dive`) wire protocol with
[REA](https://github.com/morluto/rea). See [Wire protocol](protocol.md) for the
extracted specification.

Status: early-stage prototype (`0.x`). CLI flags, crate APIs, and internal wire
adapters may still change. Linux (X11 and Wayland) is the primary development
target with automated CI smoke tests; Windows and macOS support builds against
native platform backends.

## Architecture

| Crate | Purpose |
| --- | --- |
| `opendyv-protocol` | Strongly-typed Skydive v1 wire protocol: `SkydiveAppBootstrap`, SDP offer/answer, DataChannel `ServerEvent` / `ClientEvent` JSON schemas, desktop and ink command AST + DSL parser, memory and telemetry types |
| `opendyv-auth` | ChatGPT/Codex OAuth resolver (`$OPENDYV_ACCESS_TOKEN`, `$CODEX_HOME/auth.json` or `~/.codex/auth.json` with JWT expiry detection and refresh, and `codex app-server` JSON-RPC) plus `/backend-api/tbo/primary` and `/backend-api/wham/usage` client |
| `opendyv-transceiver` | Pure-Rust `webrtc-rs` peer connection (`video/H264` track `"screen"`, `audio/opus` 48 kHz stereo, pre-negotiated DataChannel `id=0` `label=""`) and HTTP SDP signaling client (`https://chatgpt.com/realtime/sd`) |
| `opendyv-platform` | Cross-platform screen capture (X11 MIT-SHM/`GetImage` via `x11rb`, Wayland XDG Desktop Portal `ScreenCast` + PipeWire, DXGI via `xcap` on Windows, CoreGraphics via `xcap` on macOS), OpenH264 Annex-B encoder, input injection (`enigo`, Linux Wayland `ydotool`, and opt-in Linux Perfuncted), audio device probe (`cpal`), and overlay state machine |
| `opendyv-app` | `opendyv` CLI, interactive live session runner, diagnostics (`doctor`, `probe`, `auth`, `exec`), and cross-platform floating `egui` launcher (`gui`) |
| `opendyv-lab` | Validation-lab fiducial target window (`opendyv-lab`), isolated X11/Wayland smoke runner (`opendyv-lab-smoke`), and local mock Skydive backend and loopback WebRTC peer (`opendyv-mock` and `opendyv_lab::mock`) |

## Where to go next

- [Getting started](getting-started.md): build dependencies, building from source, and first commands.
- [Authentication](authentication.md): how `opendyv` resolves and refreshes ChatGPT/Codex OAuth credentials.
- [CLI and GUI](cli.md): subcommands, flags, interactive controls, and environment variables.
- [Platform support](platforms.md): capture, input, and permissions across Linux (Wayland and X11), Windows, and macOS.
- [Perfuncted input backend](perfuncted.md): opt-in `OPENDYV_INPUT_BACKEND=perfuncted` support on Linux X11 and Wayland.
- [Security model](security.md): `--dry-run`, credential-bearing URL rules, redaction, and vulnerability reporting.
- [Mock Skydive server](mock-server.md): run sessions end to end locally with `opendyv-mock` and no external network.
- [Validation lab](validation-lab.md): isolated X11 and headless Wayland capture and input smoke tests.
- [Wire protocol](protocol.md): the extracted Skydive v1 signaling, media, DataChannel, and command specification.
- [Contributing](contributing.md): local checks, DCO signoff, and how this documentation site is built.
