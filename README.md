# ![opendyv](assets/banner.jpg)

[![CI](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml/badge.svg)](https://github.com/OttoOps/opendyv/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

opendyv is a native Rust client for OpenAI Skydive on Linux (Wayland and X11),
Windows and macOS. Share your screen, speak or type a prompt and follow
Skydive's annotations. You choose whether it can use your mouse and keyboard.
On Linux, give it a [separate desktop](https://ottoops.com/opendyv/platforms.html#ghost-desktops)
to keep working on yours.

**Desktop status** · The maintainer uses opendyv regularly on Linux.
Contributors report it working on Windows. Signed, notarized macOS builds
are available, with a live desktop check still pending. See the
[roadmap](#roadmap) for coverage and remaining work. CLI flags and crate
APIs can still change during `0.x`.

The Skydive wire protocol was reverse-engineered from the macOS-only
`Skydive.app` (`com.openai.sky.dive`) with [REA](https://github.com/morluto/rea),
and [docs/protocol.md](docs/protocol.md) has the extracted specification.

[Documentation](https://ottoops.com/opendyv/) · [Code signing policy](https://ottoops.com/opendyv/code-signing.html) · [Privacy policy](https://ottoops.com/opendyv/privacy.html)

## Install

For direct downloads from the [latest release](https://github.com/OttoOps/opendyv/releases/latest),
save `SHA256SUMS` and one file into an empty directory. Follow the
instructions for your platform to verify the checksum and build provenance
before installing.

- **Linux x86_64** · Choose a [package](https://ottoops.com/opendyv/getting-started.html#linux-packages-and-archives)
  or [install the tarball manually](https://ottoops.com/opendyv/getting-started.html#manual-install).
- **Windows x64** · Install the [Microsoft Store](https://ottoops.com/opendyv/getting-started.html#microsoft-store)
  package, which Microsoft signs, or [extract the portable ZIP](https://ottoops.com/opendyv/getting-started.html#windows-zip).
  The portable executable is unsigned.
- **macOS** · Download the [Apple silicon archive](https://ottoops.com/opendyv/getting-started.html#macos-archive)
  and check the Developer ID signature and notarization. On an Intel Mac,
  [build from source](https://ottoops.com/opendyv/getting-started.html#build-from-source).

For a verified Linux package, run the matching command in the download directory.

| Distribution | Install |
|---|---|
| Debian 13+ or Ubuntu 24.04+ | `sudo apt install ./opendyv_*_amd64.deb` |
| Fedora with `libxdo.so.3` | `sudo dnf install ./opendyv-*.x86_64.rpm` |

On older Debian or Ubuntu releases, or if your repositories lack
`libxdo.so.3`, [build from source](https://ottoops.com/opendyv/getting-started.html#build-from-source).
The archive uses the same binary and requires the same libraries.

For direct downloads, use
[`opendyv update --check`](https://ottoops.com/opendyv/getting-started.html#upgrade-an-existing-installation)
to check for updates. `opendyv update` can replace a standalone binary in
place. The Microsoft Store updates the Store package.

Run `opendyv doctor` in the desktop session you want to share to check your
display server, input backend, monitors, audio and sign-in.

- **X11** uses MIT-SHM for capture with a `GetImage` fallback. Input uses
  XTEST through `enigo`. You can opt into
  [Perfuncted](https://ottoops.com/opendyv/perfuncted.html) with `OPENDYV_INPUT_BACKEND=perfuncted`.
- **Wayland** on your own desktop needs a session bus, a ScreenCast portal
  and PipeWire for capture. Input uses the RemoteDesktop portal with EIS or a direct EIS
  socket. The `ydotool` fallback needs a compatible 1.x CLI and a reachable
  `ydotoold` with access to `/dev/uinput`. Denying consent blocks input.

`--dry-run` prevents pointer and keyboard input. It still shares your screen
and can use your microphone. `--no-audio` omits audio negotiation, which
[can prevent a live connection](https://ottoops.com/opendyv/troubleshooting.html#live-session-rejected-before-sessioncreated).
[Getting started](https://ottoops.com/opendyv/getting-started.html#first-session)
walks you through your first session.

## Commands

| Command | What it does |
|---|---|
| `opendyv update --check` | For non-Store installs, [compares versions](https://ottoops.com/opendyv/cli.html#opendyv-update) without changing the installation and exits `10` when an update is available. On the Store package, it exits `1` without contacting GitHub, so check **Microsoft Store > Library**. |
| `opendyv update` | For non-Store installs, verifies and replaces a standalone binary or tells you which package manager to use. On the Store package, it exits `1`, so update through **Microsoft Store > Library**. |
| `opendyv doctor` | [Reports](https://ottoops.com/opendyv/cli.html#opendyv-doctor) the display server, input backend, monitors, audio devices and sign-in, with notes on what is missing. |
| `opendyv auth status`, `login` | [Shows or creates](https://ottoops.com/opendyv/authentication.html) the ChatGPT/Codex sign-in that opendyv reuses. |
| `opendyv probe` | [Checks](https://ottoops.com/opendyv/cli.html#opendyv-probe) your Skydive engine, plan and rate limits. Exits nonzero if either request fails. |
| `opendyv run [PROMPT]` | [Runs a live session](https://ottoops.com/opendyv/cli.html#opendyv-run-prompt). Start with `--dry-run`. |
| `opendyv exec <COMMAND>` | [Runs one Skydive command](https://ottoops.com/opendyv/cli.html#opendyv-exec-command) locally, to test input. |
| `opendyv gui [PROMPT]` | Runs a session in the [floating launcher](https://ottoops.com/opendyv/cli.html#opendyv-gui), where you can see commands and annotations. |
| `opendyv privacy <COMMAND>` | [Inspects and manages](https://ottoops.com/opendyv/cli.html#opendyv-privacy) privacy rules and profiles. Start with `opendyv privacy status`. |
| `opendyv procedure <COMMAND>` | [Teaches, runs or verifies](https://ottoops.com/opendyv/cli.html#opendyv-procedure) a saved procedure. |
| `opendyv mcp` | [Serves Skydive tasks](https://ottoops.com/opendyv/cli.html#opendyv-mcp) over stdio. Live input is on by default. Read the [MCP trust boundary](https://ottoops.com/opendyv/security.html#mcp-trust-boundary) first. |
| `opendyv fork --workspace <DIR>` | [Compares alternatives](https://ottoops.com/opendyv/cli.html#opendyv-fork) from one saved workspace and exports the branch you approve (Linux). |

[Platform support](https://ottoops.com/opendyv/platforms.html) ·
[Troubleshooting](https://ottoops.com/opendyv/troubleshooting.html) ·
[Security model](https://ottoops.com/opendyv/security.html) ·
[Discussions](https://github.com/OttoOps/opendyv/discussions)

## Roadmap

This page describes `main`. Check the [changelog](CHANGELOG.md) for the
version that introduced a feature and [open issues](https://github.com/OttoOps/opendyv/issues)
for work in progress.

### Platforms

| | Linux x86_64 | Windows x64 | macOS |
|---|---|---|---|
| Desktop use | ✅ Regular use by the maintainer | ✅ Working sessions reported by contributors | Awaiting a live desktop test |
| Downloads | [`.deb`, `.rpm`, `.tar.gz`](https://ottoops.com/opendyv/getting-started.html#linux-packages-and-archives) | [Microsoft Store](https://ottoops.com/opendyv/getting-started.html#microsoft-store), [portable ZIP](https://ottoops.com/opendyv/getting-started.html#windows-zip) | [Apple silicon tarball](https://ottoops.com/opendyv/getting-started.html#macos-archive) |
| Binary signing | No binary signature | [Microsoft-signed Store package](https://ottoops.com/opendyv/code-signing.html#microsoft-store), [unsigned portable executable](https://ottoops.com/opendyv/code-signing.html#portable-windows-releases) | [Developer ID and Apple notarization](https://ottoops.com/opendyv/code-signing.html#macos-releases) |
| Automated coverage | [X11 and Wayland lab](https://ottoops.com/opendyv/validation-lab.html#automated-end-to-end-scenarios) | [Capture and annotations with a mock peer](https://ottoops.com/opendyv/platforms.html#windows) | [arm64 builds and tests](https://ottoops.com/opendyv/platforms.html#macos) |
| Checks still to record | [Full Ubuntu checklist](https://ottoops.com/opendyv/validation-lab.html#native-ubuntu-desktop-smoke-checklist) on GNOME Wayland and native X11 | [Mixed-DPI input and audio devices](https://ottoops.com/opendyv/platforms.html#windows) | [Screen Recording, Accessibility and microphone permissions](https://ottoops.com/opendyv/platforms.html#macos) |

### What works today

| Feature | What you can do |
|---|---|
| [Live sessions](https://ottoops.com/opendyv/cli.html#opendyv-run-prompt) | Stream H.264 video over WebRTC, send prompts and let Skydive control the desktop. Use `--dry-run` to inspect commands without injecting input. |
| [Launcher](https://ottoops.com/opendyv/cli.html#opendyv-gui) | Check what you will share, review requests and follow annotations. On Linux and Windows you can also see [annotations on the desktop](https://ottoops.com/opendyv/platforms.html#annotations-on-the-desktop). |
| [Privacy controls](https://ottoops.com/opendyv/security.html#privacy-firewall) | Mask sensitive areas before encoding, restrict input and save profiles. Raise the curtain to blank the video and stop agent input. Microphone muting depends on the profile. |
| [App Lens](https://ottoops.com/opendyv/cli.html#app-lens) | Limit sharing to an app, window or workspace. [Platform support](https://ottoops.com/opendyv/platforms.html#privacy-capabilities-by-platform) varies. The Wayland portal lens is watch-only. |
| [Ghost desktops](https://ottoops.com/opendyv/platforms.html#ghost-desktops) · Linux | Run separate Sway desktops concurrently. Take over and hand back control in the launcher. Video continues during takeover. |
| [Ghost home review](https://ottoops.com/opendyv/security.html#copy-on-write-home-directory) · Linux | Ghosts use your real home by default. With `opendyv run --ghost --ghost-cow-home`, let Skydive end the session successfully to [review edits in the terminal](https://ottoops.com/opendyv/cli.html#ghost-desktop-options). **`/quit`, `/exit` and Ctrl-C discard pending edits without review.** |
| [Fork sessions](https://ottoops.com/opendyv/cli.html#opendyv-fork) · Linux | Try different instructions on separate copies of a checkpoint. Compare previews and file changes in the launcher, then keep one result or discard all. |
| [Procedures](https://ottoops.com/opendyv/cli.html#opendyv-procedure) | Record a draft, review it and teach, run or verify the procedure from the launcher or CLI. |
| [MCP server](https://ottoops.com/opendyv/cli.html#opendyv-mcp) | Send tasks from an MCP client, follow progress and handle confirmations. Use `--idle-finish <SECS>` to end a task after a period of inactivity. |
| [Session audio](https://ottoops.com/opendyv/troubleshooting.html#visual-replies-without-sound) | Send microphone audio and play incoming Opus. Spoken replies from Skydive remain unverified. Check [outbound audio](https://ottoops.com/opendyv/troubleshooting.html#check-outbound-audio) and playback separately. |
| [Offline lab](https://ottoops.com/opendyv/validation-lab.html) | Test against a mock peer, including [privacy controls](https://ottoops.com/opendyv/validation-lab.html#privacy-firewall-verification), [ghost isolation](https://ottoops.com/opendyv/validation-lab.html#ghost-isolation) and [fork comparison](https://ottoops.com/opendyv/validation-lab.html#fork-comparison). |

### Up next

- **Desktop verification** · Check a live macOS session with permissions
  granted and record the remaining Linux and Windows checks above.
- **Concurrent sessions** · Verify how many sessions Skydive allows per
  account and how it counts them against rate limits. The [ghost isolation
  tests](https://ottoops.com/opendyv/platforms.html#concurrent-ghost-desktops)
  use local mock peers.

## Contributing

Thanks to [everyone who has contributed to opendyv](.github/CONTRIBUTORS.md).

Every commit carries a DCO signoff (`git commit -s`), and pull requests merge
with rebase. The [contribution guide](.github/CONTRIBUTING.md) has the rest.
Report vulnerabilities privately through the [security policy](.github/SECURITY.md).
Participation follows the [Code of Conduct](.github/CODE_OF_CONDUCT.md).

## License

Apache License 2.0, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
