# opendyv

Cross-platform native Rust client for OpenAI Skydive targeting Linux (Wayland
and X11), Windows, and macOS.

Built by reverse-engineering the macOS-exclusive `Skydive.app`
(`com.openai.sky.dive`) wire protocol with
[REA](https://github.com/morluto/rea). See [Wire protocol](protocol.md) for the
extracted specification.

Status: early prototype (`0.x`), so CLI flags, crate APIs and internal wire
adapters may still change. CI builds and tests Linux and Windows x64, and
macOS arm64 when a change can behave differently there.
The Linux lab checks the GUI, capture and input on X11 and headless Wayland.
The Windows job streams the runner desktop to a local mock peer and checks
the packaged executable. Release tags also build macOS archives for Apple
silicon and Intel ([#199](https://github.com/OttoOps/opendyv/issues/199)).
The v0.24.0 archives are unsigned, and from the first release after v0.24.0
the release workflow signs the macOS binaries with a Developer ID and has
Apple notarize them ([#200](https://github.com/OttoOps/opendyv/issues/200)).

[Getting started](getting-started.md#install-a-release) explains how to
verify and install the latest release. For changes between versions, see
the [release notes](https://github.com/OttoOps/opendyv/releases).

Before connecting, read the [privacy policy](privacy.md). For Windows and
macOS downloads, see the [Code signing policy](code-signing.md).

## Architecture

| Crate | Purpose |
| --- | --- |
| `opendyv-protocol` | Strongly-typed Skydive v1 wire protocol: `SkydiveAppBootstrap`, SDP offer/answer, DataChannel `ServerEvent` / `ClientEvent` JSON schemas, desktop and ink command AST + DSL parser, memory and telemetry types |
| `opendyv-auth` | ChatGPT/Codex OAuth resolver (`$OPENDYV_ACCESS_TOKEN`, `$CODEX_HOME/auth.json` or `~/.codex/auth.json` with JWT expiry detection and refresh, and `codex app-server` JSON-RPC), the `/backend-api/tbo/primary` and `/backend-api/wham/usage` client, and the redacted 401/403/429 diagnostics shared by `probe` and `run` |
| `opendyv-transceiver` | Pure-Rust `webrtc-rs` peer connection (`video/H264` track `"screen"`, `audio/opus` 48 kHz stereo, pre-negotiated DataChannel `id=0` `label=""`) and HTTP SDP signaling client (`https://chatgpt.com/realtime/sd`) |
| `opendyv-platform` | Display discovery, screen capture (X11 MIT-SHM/`GetImage` via `x11rb`, Wayland XDG Desktop Portal `ScreenCast` + PipeWire, GDI via `xcap` on Windows, CoreGraphics via `xcap` on macOS), OpenH264 Annex-B encoder, input injection (`enigo` on X11, Windows and macOS; XDG Desktop Portal `RemoteDesktop` + EIS or `ydotool` on Wayland; opt-in Perfuncted on Linux), audio device probe (`cpal`), and overlay state machine |
| `opendyv-app` | `opendyv` CLI, interactive live session runner, diagnostics (`doctor`, `probe`, `auth`, `exec`), and cross-platform floating `egui` launcher (`gui`) |
| `opendyv-lab` | Validation-lab target window (`opendyv-lab`), which fills an X11 or Wayland display with a fixed color grid and logs every pointer, scroll and keyboard event it receives as JSONL; isolated X11/Wayland smoke runner (`opendyv-lab-smoke`); and the mock Skydive backend, signaling server and loopback WebRTC peer (`opendyv-mock`, and `opendyv_lab::mock` in-process for tests) |

## Where to go next

- [Getting started](getting-started.md): build dependencies, building from source, and first commands.
- [Authentication](authentication.md): how `opendyv` resolves and refreshes ChatGPT/Codex OAuth credentials.
- [CLI and GUI](cli.md): subcommands, flags, interactive controls, and environment variables.
- [Platform support](platforms.md): capture, input backend selection, and permissions across Linux (Wayland and X11), Windows, and macOS.
- [Perfuncted input backend](perfuncted.md): opt-in `OPENDYV_INPUT_BACKEND=perfuncted` support on Linux X11 and Wayland.
- [Security model](security.md): `--dry-run`, credential-bearing URL rules, redaction, and vulnerability reporting.
- [Troubleshooting](troubleshooting.md): what `doctor` notes, input errors, and 401/403/429 responses mean, and what to do about them.
- [Mock Skydive server](mock-server.md): run sessions end to end locally with `opendyv-mock` and no external network.
- [Validation lab](validation-lab.md): GUI, capture and input smoke tests on isolated X11 and headless Wayland desktops.
- [Wire protocol](protocol.md): the extracted Skydive v1 signaling, media, DataChannel, and command specification.
- [Contributing](contributing.md): local checks, DCO signoff, and how this documentation site is built.
