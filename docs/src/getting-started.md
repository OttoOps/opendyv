# Getting started

## Install a release

On Windows x64, [install from the Microsoft Store](#microsoft-store) or use
the portable [Windows ZIP](#windows-zip).
On macOS, follow the [macOS archive instructions](#macos-archive).

### Linux packages and archives

On Linux x86_64, download `SHA256SUMS` and **one** asset from the
[latest release](https://github.com/OttoOps/opendyv/releases/latest) into
an empty directory. For archive-only releases such as v0.13.0, choose
`opendyv-<version>-x86_64-unknown-linux-gnu.tar.gz`. If the release also
offers a compatible `.deb` or `.rpm`, you can choose that package instead.

In that directory, check the checksum and verify the build attestation with
the GitHub CLI (`gh`). Continue only if both checks pass.

```sh
sha256sum --check --ignore-missing SHA256SUMS &&
  gh attestation verify ./opendyv* --repo OttoOps/opendyv
```

For a `.tar.gz` archive, continue to [Manual install](#manual-install).

For a `.deb` or `.rpm`, run the matching command below. The package
manager installs the binary in `/usr/bin` and resolves library dependencies
from your configured repositories.

| Distribution | Command |
|---|---|
| Debian 13+ or Ubuntu 24.04+ | `sudo apt install ./opendyv_*_amd64.deb` |
| Fedora with `libxdo.so.3` | `sudo dnf install ./opendyv-*.x86_64.rpm` |

On older Debian or Ubuntu releases, or if your repositories lack
`libxdo.so.3`, [build from source](#build-from-source).
The archive uses the same binary and requires the same libraries.

### Microsoft Store

The Store package needs an x64 PC with Windows 10 version 2004 or later.
Open [opendyv in the Microsoft Store](https://apps.microsoft.com/detail/9P69THCWDTQJ),
check that the publisher is Otto Ops LLC and install it. Microsoft signs
the package.

Open **opendyv** from the Start menu. The launcher starts disconnected and
stays in dry run until you quit. Dry run blocks mouse and keyboard input
from Skydive. It doesn't stop sharing. When you choose **Connect** or send
a prompt, Skydive receives your screen and microphone audio by default.

The package also adds an `opendyv` command. To check your setup without
starting a session, open PowerShell and run

```powershell
opendyv doctor --json
```

If you also have a portable copy, run `Get-Command opendyv -All` to see which
one PowerShell runs first. To connect without sharing your screen or
microphone, start the launcher with
`opendyv gui --dry-run --no-audio --no-video`. The default endpoint has
[rejected offers without audio](troubleshooting.md#live-session-rejected-before-sessioncreated).
Read [Windows desktop checks](platforms.md#windows) and the
[launcher options](cli.md#opendyv-gui) before you enable live input.

The Microsoft Store delivers updates to this package. To check for one, open
**Microsoft Store > Library**. `opendyv update` can't update the Store
package. It updates the [portable ZIP](#windows-zip) build from GitHub
releases, which can get a new version before the Store does.

### Windows ZIP

The portable Windows executable is [unsigned](code-signing.md#portable-windows-releases).
Verify the ZIP before you run it.

Download `opendyv-<version>-x86_64-pc-windows-msvc.zip` and `SHA256SUMS` from
the [same release](https://github.com/OttoOps/opendyv/releases/latest) into
an empty directory. If the release has no Windows ZIP, [build from source](#windows).

Open PowerShell in that directory with the GitHub CLI (`gh`) installed.
Check the exact archive name and SHA-256 digest, verify the GitHub build
attestation, then extract and run the executable.

```powershell
$ErrorActionPreference = 'Stop'
$zip = @(Get-ChildItem -File 'opendyv-*-x86_64-pc-windows-msvc.zip')
if ($zip.Count -ne 1) { throw 'Expected one Windows ZIP' }
$zip = $zip[0]
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip.FullName).Hash
if ((Get-Content .\SHA256SUMS) -notcontains "$hash  $($zip.Name)") { throw 'Checksum mismatch' }
gh attestation verify $zip.FullName --repo OttoOps/opendyv
if ($LASTEXITCODE -ne 0) { throw 'Attestation verification failed' }
Expand-Archive -LiteralPath $zip.FullName -DestinationPath .
Set-Location -LiteralPath $zip.BaseName
.\opendyv.exe doctor
```

Run `.\opendyv.exe gui --dry-run` from that directory to open the launcher.
A connected dry run can still share your desktop and microphone. See
[Windows desktop checks](platforms.md#windows) before enabling live input.

See the [Code signing policy](code-signing.md) and [privacy policy](privacy.md).
To uninstall the portable build, exit opendyv, delete the extracted directory
and remove any PATH entry you added for it. Shared Codex credentials remain.

### macOS archive

The archive is for Apple silicon, where `uname -m` prints `arm64`. On an
Intel Mac, [build from source](#build-from-source). The last release with an
Intel archive is
[v0.43.2](https://github.com/OttoOps/opendyv/releases/tag/v0.43.2).

Download `SHA256SUMS` and `opendyv-<version>-aarch64-apple-darwin.tar.gz`
from the [same release](https://github.com/OttoOps/opendyv/releases/latest)
into an empty directory. If the release has no macOS archive,
[build from source](#build-from-source).

In that directory, check the checksum and verify the build attestation with
the GitHub CLI (`gh`). Continue only if both checks pass.

```sh
shasum -a 256 --check --ignore-missing SHA256SUMS &&
  gh attestation verify ./opendyv-*-apple-darwin.tar.gz --repo OttoOps/opendyv
```

Run `tar -xzf opendyv-*-apple-darwin.tar.gz`. Releases from v0.28.0 onward
include a Developer ID signature and Apple notarization.
The first run needs a network connection while Gatekeeper fetches the
notarization ticket. To check the signature yourself, see the
[Code signing policy](code-signing.md#macos-releases).

The v0.24.0 binary is unsigned, so when a browser downloaded that archive,
macOS refuses to run the binary until you remove its quarantine flag with
`xattr -d com.apple.quarantine opendyv-0.24.0-*-apple-darwin/opendyv`.

Copy the extracted `opendyv` binary to a directory on your `PATH`, and grant
the [macOS permissions](platforms.md#macos) before a live session.

### Manual install

The archive does not bundle shared libraries. Even on Wayland, the loader
needs `libxdo.so.3` before `opendyv doctor` can run. On Debian 13 or Ubuntu
24.04 and later, install the runtime packages with

```sh
sudo apt install libxdo3 libxkbcommon0 libdbus-1-3 libstdc++6 libgcc-s1 \
  libpipewire-0.3-0t64 libasound2t64 libc6
```

On Fedora, query the exact library version and install the runtime
dependencies. If DNF cannot find a provider for `libxdo.so.3`, [build from
source](#build-from-source). A package providing only `libxdo.so.4` cannot
load this binary.

```sh
dnf provides '*/libxdo.so.3'
sudo dnf install 'libxdo.so.3()(64bit)' libxkbcommon dbus-libs libstdc++ \
  libgcc pipewire-libs alsa-lib glibc
```

Check `ldd --version` for your glibc version. The v0.13.0 archive requires
glibc 2.43 or newer. If your distribution ships an older version, use a
compatible release or [build from source](#build-from-source).

Run `tar -xzf opendyv-*-x86_64-unknown-linux-gnu.tar.gz`
and copy the extracted `opendyv` binary to a directory on your `PATH`.
If switching to a package, check `command -v opendyv` for an older copy
that takes precedence over `/usr/bin/opendyv`.

## Upgrade an existing installation

Standalone updates support Linux x86_64 GNU, Windows x64 MSVC, and macOS
arm64 from the first release with macOS archives. An Intel Mac can update only
as far as v0.43.2, with `opendyv update --version 0.43.2`. For later versions,
[build from source](#build-from-source).
The [Microsoft Store](#microsoft-store) updates the package you install from it.
For the portable build, open PowerShell in the private directory where you
extracted the [Windows ZIP](#windows-zip). Run `.\opendyv.exe update --check` to check
for a newer version and `.\opendyv.exe update` to install it. If the release
has no Windows ZIP, [build with MSVC](#windows).

If you run v0.14.0 or earlier, [install a release](#install-a-release) to get the
`update` command. The v0.15.0 standalone binary can check for updates,
but you still need to install the next release manually.

Run `opendyv update --check` to compare your installed version with the
latest stable release. It leaves your installation alone and exits `10`
when a newer release is available. Exit `0` means you're current or ahead.

If a newer release is available, run `opendyv update`.

- If you copied the binary from the archive to a directory you own, such
  as `~/.local/bin`, opendyv verifies the download and replaces the binary.
  Sign in to GitHub with `gh` 2.49.0 or newer before you update if you want
  opendyv to [verify the build attestation](cli.md#opendyv-update).
- If a package manager owns the binary, opendyv tells you which manager
  to use and exits `0` without installing anything. For a downloaded
  `.deb` or `.rpm`, [verify the new package and install it](#install-a-release)
  with apt or DNF.

Run `opendyv --version` to confirm which version is on your `PATH`.

On macOS, an update from the unsigned v0.24.0 binary to a signed release can
drop the permissions you granted to the binary. See
[Permissions across updates](code-signing.md#permissions-across-updates).

## Build from source

Use Git and stable Rust 1.95 or later on Linux, Windows, or macOS.

### Debian and Ubuntu

Install the C and C++ build tools and the native development packages
that the Ubuntu lab image uses for the workspace.

```sh
sudo apt-get update
sudo apt-get install -y \
  build-essential pkg-config libdbus-1-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libxrandr-dev libpipewire-0.3-dev libclang-dev libasound2-dev libxdo-dev \
  libgl1-mesa-dev libegl1-mesa-dev libxkbcommon-dev libwayland-dev
```

### Linux desktop requirements

Run the client as your desktop user. On X11, you need access to the X
display and XTEST for input. On GNOME Wayland, check that the session bus,
PipeWire, a session manager such as WirePlumber, `xdg-desktop-portal` and
`xdg-desktop-portal-gnome` are available. Screen sharing needs ScreenCast.
Remote control needs RemoteDesktop with EIS or a
[supported input backend](platforms.md#wayland-input-backends).
For voice, configure a default microphone and audio output.

The [validation lab](validation-lab.md) installs its own desktop tools,
including Xvfb and Sway, when you build the container.

### Windows

Install the Visual Studio Build Tools with **Desktop development with C++**
and a Windows SDK. Use the stable x64 MSVC Rust toolchain from PowerShell.

```powershell
rustup toolchain install stable-x86_64-pc-windows-msvc
cargo +stable-x86_64-pc-windows-msvc build --release --locked --bin opendyv
.\target\release\opendyv.exe doctor
```

### macOS

Build with the standard Apple toolchain. Before a live session, grant
**Screen Recording** and **Accessibility** permissions to your terminal or the
`opendyv` binary in **System Settings > Privacy & Security**.

### Build

```sh
cargo build --release
```

The binary is written to `target/release/opendyv` (`target\release\opendyv.exe`
on Windows). The commands below call it `opendyv`; from a source checkout,
`cargo run --` works in its place.

## First session

Check what `opendyv` detects on this machine: OS, display server, monitors,
the number of audio devices, input backend, and sign-in. Its notes say what to fix when an
input backend is missing.

```sh
opendyv doctor
```

Check your ChatGPT/Codex sign-in, or sign in through the Codex CLI. See
[Authentication](authentication.md) for where credentials come from.

```sh
opendyv auth status
opendyv auth login
```

Check the assigned engine and rate limits. If either backend request fails,
`probe` exits nonzero. Read the entitlement and usage hints even on success.

```sh
opendyv probe
```

Parse and run one command locally without moving the pointer or sending
keystrokes:

```sh
opendyv exec "move 640,360" --dry-run
```

Run a live session in `--dry-run` mode, so you can watch the commands Skydive
sends before you let it control input. Live sessions share your screen and also
capture from your default microphone (and play assistant audio) whenever the
peer accepts audio. The example disables audio. The default endpoint has
[rejected offers without audio](troubleshooting.md#live-session-rejected-before-sessioncreated).
If that happens, retry without `--no-audio` only if you want to share audio.
For a local test, use the [mock peer](mock-server.md#full-loopback-webrtc-peer).

```sh
opendyv run "Describe what is on my screen" --dry-run --no-audio
```

During a session, type follow-up prompts on stdin. Enter `/clear` to clear the
overlay annotations, `/audio-clear` to flush queued assistant audio playback, or
`/quit` (or `/exit`) to end the session. When Skydive asks you to confirm an
action outside `--dry-run`, reply `y` followed by the code in the prompt, or
`n`; see [CLI and GUI](cli.md#opendyv-run-prompt). Drop `--dry-run` once the
commands look right, and drop `--no-audio` when you want live voice audio. On
Wayland, screen sharing can prompt even in dry run. Live control can
prompt separately for [input permission](platforms.md#portal-and-eis).

Skydive's callouts and ink reach the screen video it sees. On Linux and
Windows, they also appear on your screen in a
[click-through window](platforms.md#annotations-on-the-desktop). On macOS,
open the [floating launcher](cli.md#opendyv-gui) with
`opendyv gui --dry-run --no-audio` and send a prompt to see them in its
preview. This shares your screen. Add `--no-video` to keep the session text
only.

To exercise scripted commands without an account, run the
[validation lab](validation-lab.md#automated-end-to-end-scenarios).
