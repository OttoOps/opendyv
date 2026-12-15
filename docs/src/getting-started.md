# Getting started

## Install a release

This site documents the `main` branch. Releases up to v0.7.0 predate engine
discovery in `opendyv run` (`--backend-url`, `--no-discovery`), the Wayland
portal/EIS input backend and the hardened `ydotool` backend, confirmation
codes, and `--telemetry-report`. Until the next release, build from source to
use them.

Each [release](https://github.com/OttoOps/opendyv/releases) carries a Linux
x86_64 archive, `opendyv-<version>-x86_64-unknown-linux-gnu.tar.gz`, a
`SHA256SUMS` file, and a build provenance attestation for the archive. Windows
and macOS archives return when their builds come back after Linux bring-up
([#15](https://github.com/OttoOps/opendyv/issues/15)); until then, build from
source on those platforms.

Download the archive and `SHA256SUMS` from the release into one directory, set
`archive` to the archive's file name, and unpack it only if both checks pass:

```sh
archive=opendyv-0.7.0-x86_64-unknown-linux-gnu.tar.gz
sha256sum --check --ignore-missing SHA256SUMS &&
  gh attestation verify "$archive" --repo OttoOps/opendyv &&
  tar -xzf "$archive"
```

The archive holds the `opendyv` binary, `README.md`, `LICENSE`, `NOTICE`, the
[wire protocol](protocol.md) specification, the project's banner and icons,
and its security policy, contribution guide and Code of Conduct. Put the
binary anywhere on your `PATH`.

## Build from source

Use Git and stable Rust 1.95 or later on Linux, Windows, or macOS.

### Debian and Ubuntu

Install the native libraries for Wayland, X11, PipeWire, D-Bus, ALSA,
OpenH264/bindgen, and EGL. This is the list CI installs:

```sh
sudo apt-get update
sudo apt-get install -y \
  pkg-config libdbus-1-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev \
  libxrandr-dev libpipewire-0.3-dev libclang-dev libasound2-dev libxdo-dev \
  libgl1-mesa-dev libegl1-mesa-dev libxkbcommon-dev libwayland-dev
```

### Windows

Build with the MSVC Rust toolchain.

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

Check that your account has a Skydive engine and is within its rate limits:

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
peer accepts audio, so pass `--no-audio` when you only want screen sharing:

```sh
opendyv run "Describe what is on my screen" --dry-run --no-audio
```

During a session, type follow-up prompts on stdin. Enter `/clear` to clear the
overlay annotations, `/audio-clear` to flush queued assistant audio playback, or
`/quit` (or `/exit`) to end the session. When Skydive asks you to confirm an
action outside `--dry-run`, reply `y` followed by the code in the prompt, or
`n`; see [CLI and GUI](cli.md#opendyv-run-prompt). Drop `--dry-run` once the
commands look right, and drop `--no-audio` when you want live voice audio. On
Wayland, the first session may show a screen-sharing prompt and a
remote-control prompt; see [Platform support](platforms.md).

To see annotations as Skydive draws them, open the [floating launcher](cli.md#opendyv-gui)
with `opendyv gui --dry-run --no-audio` and send a prompt. This shares your
screen. Add `--no-video` to keep the session text only.

To try all of this with no account and no network, run the
[mock Skydive server](mock-server.md).
