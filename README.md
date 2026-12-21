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
CI covers Linux and Windows x64. See the [roadmap](#roadmap) for platform
coverage and remaining desktop checks.

Documentation: https://ottoops.com/opendyv/

[Code signing policy](https://ottoops.com/opendyv/code-signing.html) · [Privacy policy](https://ottoops.com/opendyv/privacy.html)

## Install

On Windows x64, follow the [Windows ZIP instructions](https://ottoops.com/opendyv/getting-started.html#windows-zip)
to verify the download and run `opendyv.exe doctor`. If your release predates
Windows ZIPs, [build with MSVC](https://ottoops.com/opendyv/getting-started.html#windows).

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
  [Perfuncted](https://ottoops.com/opendyv/perfuncted.html) with `OPENDYV_INPUT_BACKEND=perfuncted`.
- **Wayland** needs a session bus, a ScreenCast portal and PipeWire for
  capture. Input uses the RemoteDesktop portal with EIS or a direct EIS
  socket. The `ydotool` fallback needs a compatible 1.x CLI and a reachable
  `ydotoold` with access to `/dev/uinput`. Denying consent blocks input.

`--dry-run` prevents pointer and keyboard input. It still shares your screen
and can use your microphone. `--no-audio` omits audio negotiation, which
[can prevent a live connection](https://ottoops.com/opendyv/troubleshooting.html#live-session-rejected-before-sessioncreated).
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

✅ available · 🆕 new in 0.21 or 0.22 · 🚧 in progress · 🗓️ planned · ➖ not applicable

This section covers `main`, which can be ahead of the
[latest release](https://github.com/OttoOps/opendyv/releases/latest). The
[changelog](CHANGELOG.md) lists what each version added.

### Platforms

| | Linux x86_64 | Windows x64 | macOS |
|---|---|---|---|
| Build and CI | ✅ [CI and lab](https://ottoops.com/opendyv/validation-lab.html#automated-end-to-end-scenarios) | ✅ [CI with mock peer](https://ottoops.com/opendyv/platforms.html#windows) | ✅ [CI when a change touches macOS](https://ottoops.com/opendyv/platforms.html#macos) |
| Release download | ✅ `.tar.gz`, `.deb`, `.rpm` | ✅ portable ZIP | ✅ `.tar.gz` for arm64 and x86_64 |
| Verified downloads | ✅ [`SHA256SUMS`, provenance](https://ottoops.com/opendyv/getting-started.html#install-a-release) | ✅ [`SHA256SUMS`, provenance](https://ottoops.com/opendyv/getting-started.html#windows-zip) | ✅ [`SHA256SUMS`, provenance](https://ottoops.com/opendyv/getting-started.html#macos-archive) |
| Signed binaries | ➖ | 🗓️ [#197](https://github.com/OttoOps/opendyv/issues/197) | 🚧 [Developer ID, notarized](https://ottoops.com/opendyv/code-signing.html#macos-releases), from the first release after v0.24.0 |
| Store | ➖ | 🗓️ [#198](https://github.com/OttoOps/opendyv/issues/198) | ➖ |
| Native desktop check | 🗓️ [checklist](https://ottoops.com/opendyv/validation-lab.html#native-ubuntu-desktop-smoke-checklist), unrecorded | 🗓️ [mixed DPI, audio](https://ottoops.com/opendyv/platforms.html#windows), unverified | 🗓️ [permissions](https://ottoops.com/opendyv/platforms.html#macos), unverified |

The Windows ZIP is unsigned until [#197](https://github.com/OttoOps/opendyv/issues/197) lands.
The release workflow already builds the Store package, and
[#198](https://github.com/OttoOps/opendyv/issues/198) covers the listing. The v0.24.0 macOS archives are unsigned, and
from the first release after v0.24.0 the release workflow signs the macOS
binaries with a Developer ID and has Apple notarize them.

### What works today

| Area | Feature | Notes |
|---|---|---|
| Sessions | ✅ Linux sessions | Sign in, stream H.264 video and control the desktop on X11 or Wayland. The client rechecks the display layout before sending input. |
| | ✅ Ghost desktops | On Linux, [#172](https://github.com/OttoOps/opendyv/issues/172) lets you run several [private Sway desktops](https://ottoops.com/opendyv/platforms.html#ghost-desktops) at once. Production Skydive's per-account concurrency and rate limits remain unverified. See the [launch options](https://ottoops.com/opendyv/cli.html#ghost-desktop-options). |
| | 🚧 Fork sessions | 0.22 adds checkpoint, export and recovery of fork workspaces. You can start a fork once the branch runner, GUI and CLI land in [#156](https://github.com/OttoOps/opendyv/issues/156). |
| | 🆕 App Lens | [`--app-lens` and `--workspace-lens`](https://ottoops.com/opendyv/cli.html#app-lens) share one app, window or workspace and refuse input outside it, on X11 and Sway. `--app-lens portal` shares one window watch-only on other Wayland desktops. |
| Launcher | ✅ Launcher | Paste prompts on Wayland and preview streamed drawings and text labels. |
| | 🆕 Sharing choices | The [launcher](https://ottoops.com/opendyv/cli.html#opendyv-gui) says whether you share your screen, microphone or both before you connect. |
| Automation | 🆕 Procedures | [Teach, run and verify](https://ottoops.com/opendyv/cli.html#opendyv-procedure) recorded procedures from the CLI or the launcher. |
| | 🆕 MCP server | [`opendyv mcp`](https://ottoops.com/opendyv/cli.html#opendyv-mcp) serves Skydive tasks over stdio. Read the [trust boundary](https://ottoops.com/opendyv/security.html#mcp-trust-boundary) first. |
| | 🆕 Runner events | Sessions report progress events and ask for confirmation asynchronously, which MCP progress and approvals use. |
| Audio | ✅ Session audio | The client sends microphone audio and plays incoming Opus audio. Spoken replies from Skydive remain unverified. |
| | ✅ Diagnostics | `--outbound-audio-summary` and `--audio-summary` report [send](https://ottoops.com/opendyv/troubleshooting.html#check-outbound-audio) and [playback](https://ottoops.com/opendyv/troubleshooting.html#visual-replies-without-sound) statistics. |
| Install | ✅ Linux packages | Choose a tarball, `.deb` or `.rpm`. [`opendyv update`](https://ottoops.com/opendyv/cli.html#opendyv-update) upgrades standalone binaries. |
| | 🆕 Windows packages | The packaged (MSIX) client [opens an idle launcher in dry run](https://ottoops.com/opendyv/cli.html#opendyv-gui) from the Start menu, ready for the Store listing in [#198](https://github.com/OttoOps/opendyv/issues/198). |
| Testing | ✅ Offline lab | CI runs [six scenarios](https://ottoops.com/opendyv/validation-lab.html#automated-end-to-end-scenarios) against a mock Skydive server on X11 and headless Wayland. |
| | ✅ Ghost isolation | [`lab/container ghost`](https://ottoops.com/opendyv/validation-lab.html#ghost-isolation) streams three ghosts to separate mock peers and checks that two keep working after `SIGKILL` stops the third client. |
| | 🗓️ Native Ubuntu | The [desktop checklist](https://ottoops.com/opendyv/validation-lab.html#native-ubuntu-desktop-smoke-checklist) covers GNOME Wayland and native X11, but no results are recorded yet. |

### Up next

- 🗓️ [Epic #196](https://github.com/OttoOps/opendyv/issues/196): signed macOS and Windows releases, 4 sub-issues
- 🗓️ [Epic #180](https://github.com/OttoOps/opendyv/issues/180): pre-encoder privacy firewall, 12 sub-issues (#181-#192)
- 🚧 [#156](https://github.com/OttoOps/opendyv/issues/156): fork sessions, with the branch runner in [PR #204](https://github.com/OttoOps/opendyv/pull/204)
- 🗓️ Ghost desktop follow-ups include input takeover [#170](https://github.com/OttoOps/opendyv/issues/170) and copy-on-write home [#171](https://github.com/OttoOps/opendyv/issues/171)

## Contributing

Thanks to [everyone who has contributed to opendyv](.github/CONTRIBUTORS.md).

Every commit carries a DCO signoff (`git commit -s`), and pull requests merge
with rebase. The [contribution guide](.github/CONTRIBUTING.md) has the rest.
Report vulnerabilities privately through the [security policy](.github/SECURITY.md).
Participation follows the [Code of Conduct](.github/CODE_OF_CONDUCT.md).

## License

Apache License 2.0, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
