# opendyv

opendyv is a native Rust client for OpenAI Skydive. You can share your screen
and microphone, follow annotations and choose whether Skydive can control
your mouse and keyboard. Start with a [dry run](security.md#dry-run-guarantees)
to see commands without injecting input. Screen and microphone sharing
can still be active in a dry run.

## Desktop support

- **Linux** · The maintainer uses opendyv regularly. The [validation lab](validation-lab.md#automated-end-to-end-scenarios)
  exercises capture and input on X11 and headless Wayland. You can run a
  session on your own desktop or a [separate Sway desktop](platforms.md#ghost-desktops).
- **Windows** · Contributors report working sessions on Windows. The
  [Windows checks](platforms.md#windows) cover capture with a mock peer.
  Mixed-DPI input and physical audio devices still need separate checks.
- **macOS** · [Signed and notarized builds](code-signing.md#macos-releases)
  are available for Apple silicon and Intel. A live desktop session with
  [macOS permissions](platforms.md#macos) granted still needs verification.

[Getting started](getting-started.md#install-a-release) explains how to
verify and install the latest release. CLI flags and crate APIs can change
during `0.x`. See the [release notes](https://github.com/OttoOps/opendyv/releases)
for changes between versions and the [roadmap](https://github.com/OttoOps/opendyv#roadmap)
for current work.

Before connecting, read the [privacy policy](privacy.md). For Windows and
macOS downloads, see the [Code signing policy](code-signing.md).

## Architecture

The [wire protocol](protocol.md) was reverse-engineered from the macOS
`Skydive.app` (`com.openai.sky.dive`) with [REA](https://github.com/morluto/rea).

| Crate | Purpose |
| --- | --- |
| `opendyv-protocol` | Strongly-typed Skydive v1 wire protocol: `SkydiveAppBootstrap`, SDP offer/answer, DataChannel `ServerEvent` / `ClientEvent` JSON schemas, desktop and ink command AST + DSL parser, memory and telemetry types |
| `opendyv-auth` | ChatGPT/Codex OAuth resolver (`$OPENDYV_ACCESS_TOKEN`, `$CODEX_HOME/auth.json` or `~/.codex/auth.json` with JWT expiry detection and refresh, and `codex app-server` JSON-RPC), the `/backend-api/tbo/primary` and `/backend-api/wham/usage` client, and the redacted 401/403/429 diagnostics shared by `probe` and `run` |
| `opendyv-transceiver` | Pure-Rust `webrtc-rs` peer connection (`video/H264` track `"screen"`, `audio/opus` 48 kHz stereo, pre-negotiated DataChannel `id=0` `label=""`) and HTTP SDP signaling client (`https://chatgpt.com/realtime/sd`) |
| `opendyv-platform` | Display discovery, screen capture (X11 MIT-SHM/`GetImage` via `x11rb`, Wayland XDG Desktop Portal `ScreenCast` + PipeWire, GDI via `xcap` on Windows, CoreGraphics via `xcap` on macOS), OpenH264 Annex-B encoder, input injection (`enigo` on X11, Windows and macOS; XDG Desktop Portal `RemoteDesktop` + EIS or `ydotool` on Wayland; opt-in Perfuncted on Linux), audio device probe (`cpal`), and overlay state machine |
| `opendyv-app` | CLI, session runner, `egui` launcher, privacy preferences, procedures, MCP server and Linux workspace forks |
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
