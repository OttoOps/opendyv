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

On Linux x86_64, open the [latest release](https://github.com/OttoOps/opendyv/releases/latest).
Download `SHA256SUMS` and one Linux asset into an empty directory, then
[verify the download](https://ottoops.com/opendyv/getting-started.html#install-a-release).

For archive-only releases such as v0.13.0, choose the Linux `.tar.gz` and
[check the runtime libraries](https://ottoops.com/opendyv/getting-started.html#manual-install).
v0.13.0 requires glibc 2.43 or newer and `libxdo.so.3` even on Wayland.
Extract the archive and copy `opendyv` to a directory on your `PATH`.

If the release includes a package for your distribution, you can choose it
instead and install it from the download directory.

| Distribution | Install |
|---|---|
| Debian 13+ or Ubuntu 24.04+ | `sudo apt install ./opendyv_*_amd64.deb` |
| Fedora with `libxdo.so.3` | `sudo dnf install ./opendyv-*.x86_64.rpm` |

On older Debian or Ubuntu releases, or if your repositories lack
`libxdo.so.3`, [build from source](https://ottoops.com/opendyv/getting-started.html#build-from-source).
The archive uses the same binary and requires the same libraries.

You can [check for updates](https://ottoops.com/opendyv/getting-started.html#upgrade-an-existing-installation)
with `opendyv update --check` in v0.15.0 and later. Starting with v0.16.0,
`opendyv update` can replace a standalone binary in place.

Run `opendyv doctor` in the desktop session you want to share to check your
display server, input backend, monitors, audio and sign-in.

- **X11** uses MIT-SHM for capture with a `GetImage` fallback. Input uses
  XTEST through `enigo`. You can opt into
  [Perfuncted](docs/src/perfuncted.md) with `OPENDYV_INPUT_BACKEND=perfuncted`.
- **Wayland** needs a session bus, a ScreenCast portal and PipeWire for
  capture. Input uses the RemoteDesktop portal with EIS or a direct EIS
  socket. The `ydotool` fallback needs a compatible 1.x CLI and a reachable
  `ydotoold` with access to `/dev/uinput`. Denying consent blocks input.

`--dry-run` prevents pointer and keyboard input. It still shares your screen
and can use your microphone. `--no-audio` omits audio negotiation, which
[can prevent a live connection](docs/src/troubleshooting.md#live-session-rejected-before-sessioncreated).
[Getting started](https://ottoops.com/opendyv/getting-started.html) walks
you through your first session. For Windows, macOS or a local Linux build,
see [Build from source](https://ottoops.com/opendyv/getting-started.html#build-from-source).

## Commands

| Command | What it does |
|---|---|
| `opendyv update --check` | [Compares versions](https://ottoops.com/opendyv/cli.html#opendyv-update) without changing the installation. Exits `10` when an update is available. |
| `opendyv update` | Verifies and replaces a standalone binary or tells you which package manager to use. |
| `opendyv doctor` | [Reports](https://ottoops.com/opendyv/cli.html#opendyv-doctor) the display server, input backend, monitors, audio devices and sign-in, with notes on what is missing. |
| `opendyv auth status`, `login` | [Shows or creates](https://ottoops.com/opendyv/authentication.html) the ChatGPT/Codex sign-in that opendyv reuses. |
| `opendyv probe` | [Checks](https://ottoops.com/opendyv/cli.html#opendyv-probe) your Skydive engine, plan and rate limits. Exits nonzero if either request fails. |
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
The [validation lab](docs/validation-lab.md) runs five end-to-end scenarios
on X11 and headless Wayland in CI. [Issue #24](https://github.com/OttoOps/opendyv/issues/24)
stays open until both native Ubuntu desktop results are recorded.

| # | Step | Status |
|:-:|---|:-:|
| 1 | Offline test lab: a mock Skydive server and isolated X11 and Wayland desktops | Done |
| 2 | Live sessions on Linux: screen streaming, input and sign-in on X11 and Wayland | Implemented, hardening underway |
| 3 | Audio in sessions | Implemented |
| 4 | A launcher that runs sessions and draws Skydive's annotations | Implemented |
| 5 | End-to-end verification on Linux | Lab running in CI, native GNOME Wayland and X11 checks pending |
| 6 | Windows and macOS builds and releases | Paused during Linux bring-up |

## Contributing

Thanks to [everyone who has contributed to opendyv](.github/CONTRIBUTORS.md).

Every commit carries a DCO signoff (`git commit -s`), and pull requests merge
with rebase. The [contribution guide](.github/CONTRIBUTING.md) has the rest.
Report vulnerabilities privately through the [security policy](.github/SECURITY.md).
Participation follows the [Code of Conduct](.github/CODE_OF_CONDUCT.md).

## License

Apache License 2.0, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
