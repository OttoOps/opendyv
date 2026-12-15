# ![opendyv](assets/banner.jpg)

[![CI](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml/badge.svg)](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

opendyv is a native Rust client for OpenAI Skydive on Linux (Wayland and X11),
Windows and macOS. It streams your screen to a Skydive session as H.264 over
WebRTC, receives the session's commands over its DataChannel, and turns its
desktop commands into real pointer and keyboard input. With `--dry-run` it
logs pointer and keyboard commands instead of injecting them.

The Skydive wire protocol was reverse-engineered from the macOS-only
`Skydive.app` (`com.openai.sky.dive`) with [REA](https://github.com/morluto/rea),
and [docs/protocol.md](docs/protocol.md) has the extracted specification.

Status: early prototype (`0.x`), so CLI flags and crate APIs may still change.
Linux is the development target; the [roadmap](#roadmap) shows where it
stands.

Documentation: https://ottoops.com/opendyv/

## Install

Each [release](https://github.com/OttoOps/opendyv/releases) has a Linux x86_64
archive, a `SHA256SUMS` file and a build attestation. The documentation follows
`main`, which is ahead of the latest release. To build from source, use stable
Rust 1.95 or later:

```bash
cargo build --release              # writes target/release/opendyv
target/release/opendyv doctor      # display server, input backend, monitors, audio, auth
```

On Linux the build needs the Wayland, X11, PipeWire, D-Bus and ALSA
development packages. [Getting started](https://ottoops.com/opendyv/getting-started.html)
lists them, shows how to verify a release archive, and walks through a first
session.

## Commands

| Command | What it does |
|---|---|
| `opendyv doctor` | [Reports](https://ottoops.com/opendyv/cli.html#opendyv-doctor) the display server, input backend, monitors, audio devices and sign-in, with notes on what is missing. |
| `opendyv auth status`, `login` | [Shows or creates](https://ottoops.com/opendyv/authentication.html) the ChatGPT/Codex sign-in that opendyv reuses. |
| `opendyv probe` | [Checks](https://ottoops.com/opendyv/cli.html#opendyv-probe) your Skydive engine, plan and rate limits. |
| `opendyv run [PROMPT]` | [Runs a live session](https://ottoops.com/opendyv/cli.html#opendyv-run-prompt). Start with `--dry-run`. |
| `opendyv exec <COMMAND>` | [Runs one Skydive command](https://ottoops.com/opendyv/cli.html#opendyv-exec-command) locally, to test input. |
| `opendyv gui [PROMPT]` | Runs a session in the [floating launcher](https://ottoops.com/opendyv/cli.html#opendyv-gui), where you can see commands and annotations. |

How capture and input work on each platform is in
[Platform support](https://ottoops.com/opendyv/platforms.html). When something
refuses or fails, see
[Troubleshooting](https://ottoops.com/opendyv/troubleshooting.html). What
opendyv does with your token, screen and input is in the
[Security model](https://ottoops.com/opendyv/security.html).

## Roadmap

[Epic #15](https://github.com/OttoOps/opendyv/issues/15) tracks Linux bring-up.
Implemented features are available on `main`.
[Issue #24](https://github.com/OttoOps/opendyv/issues/24) tracks the remaining checks.

| # | Step | Status |
|:-:|---|:-:|
| 1 | Offline test lab: a mock Skydive server and isolated X11 and Wayland desktops | Done |
| 2 | Live sessions on Linux: screen streaming, input and sign-in on X11 and Wayland | Implemented, hardening underway |
| 3 | Audio in sessions | Implemented |
| 4 | A launcher that runs sessions and draws Skydive's annotations | Implemented |
| 5 | End-to-end verification on Linux in CI and on real desktops | In progress |
| 6 | Windows and macOS builds and releases | Paused during Linux bring-up |

## Contributing

Every commit carries a DCO signoff (`git commit -s`), and pull requests merge
with rebase. The [contribution guide](.github/CONTRIBUTING.md) has the rest.
Report vulnerabilities privately through the [security policy](.github/SECURITY.md).
Participation follows the [Code of Conduct](.github/CODE_OF_CONDUCT.md).

## License

Apache License 2.0, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
