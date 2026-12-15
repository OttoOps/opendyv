# Validation lab

The validation lab opens `opendyv gui` on a private X11 or headless Wayland
desktop and connects it to a local mock Skydive peer. After the launcher
closes, the runner opens the `opendyv-lab` target window, compares a screen
capture with its fiducial grid pixel for pixel and checks the JSONL log for
pointer, wheel and key events. Both sessions run alongside your desktop
without touching it.

## Run the smoke tests

Run either command as a non-root user with Docker or rootless Podman.

```sh
lab/container x11
lab/container wayland
```

The first run creates the `opendyv-lab:local` image from `lab/Containerfile`
and builds the app and lab binaries inside it. Later runs reuse both. The
Cargo registry, the build output and the kept work directories live under
`~/.cache/opendyv-lab`, or `$OPENDYV_LAB_CACHE` when it is set. The container
mounts the repository read-only and runs as your user. It gets no display
socket, no session bus and no runtime directory from the host, and it has its
own network namespace, so the abstract X11 sockets of your desktop are out of
reach. `CONTAINER_ENGINE` picks `docker` or `podman` when both are installed.
The image supplies a passwd entry for your UID so D-Bus can identify the
caller. Rootless Podman uses `--userns=keep-id` to preserve ownership of the
cache. `lab/container shell` opens a shell in the same image.

On Ubuntu 24.04, which is the container's base image, you can run the tests
without a container:

```sh
lab/install-deps.sh
lab/smoke x11
lab/smoke wayland
```

`lab/install-deps.sh` installs the workspace build packages from
`.cargo-lane/golden-setup.sh` and then the lab's runtime packages with
`sudo apt-get`. `lab/smoke` builds the app, target and runner with
`cargo build --locked`. It uses Python 3 to read the executable paths from
Cargo's JSON output, so a configured build target selects the matching
binaries.

## Continuous integration

Both the Linux platform check and lab smoke run on standard `ubuntu-latest`
runners using the same Ubuntu 24.04 image. To run a platform command locally
in that environment, use e.g. `lab/container cargo test --workspace --locked`.

The `publish-image` job in `.github/workflows/ci.yml` publishes
`ghcr.io/ottoops/opendyv-lab` from `main`. The tag includes a hash of
`lab/Containerfile`, `lab/install-deps.sh` and `.cargo-lane/golden-setup.sh`,
plus the runner UID and GID for D-Bus and bind mount ownership. A push
builds missing tags. The Monday refresh and a manual CI run on `main`
rebuild the image even when the inputs are unchanged, picking up Ubuntu
and stable Rust updates. The `candidate-image` job stages a run-specific
tag. Both checks must pull that exact digest and pass before `publish-image`
updates the shared tag. A failed pull or check leaves the prior tag in place.

Pull requests and merge groups have read-only package access. If the tag
is missing or inaccessible, each job builds from its checkout without
publishing. This also tests dependency changes before merge. Each job
reuses its selected image ID for all commands. `Swatinem/rust-cache`
includes that ID in its cache key and caches the Cargo registry and build
output under `lab-cache/`. The platform job uploads
`lab-cache/target/release/opendyv` as `opendyv-linux-x86_64`.

The `lab-smoke` job runs as the ordinary runner user.

- It is gated by the `changes` job's `code` output. On pull requests and
  merge groups, path and release-bump filtering runs it whenever code,
  build scripts, lab files, or `.github/workflows/ci.yml` change and skips
  it on docs-only changes and pure release version bumps. Pushes to `main`
  and manual dispatches always set `code=true` and run the job.
- It runs `lab/container x11` followed by `lab/container wayland`. The
  30-minute timeout allows for a cold image build and an empty Cargo cache.
- Smoke output streams directly through the runner's log pipe to the job log
  rather than a regular file. If either session fails, the job fails and
  uploads any kept `lab-cache/runs/opendyv-lab-smoke-*` directory as an
  artifact for debugging.
- The required `check` aggregate job depends on both `platform` and
  `lab-smoke`, so a failure in either session fails `check`, while
  non-code pull requests and merge groups pass when both jobs are skipped.

## What each session provides

| | X11 | Wayland |
| --- | --- | --- |
| Display server | Xvfb on the first free display, 1280x720, depth 24 | sway (1.9 in the Ubuntu 24.04 container), headless backend, pixman renderer, output `HEADLESS-1` at 1280x720 scale 1 |
| Window manager | openbox | sway, with no bar, no borders and Xwayland off |
| Capture | `xwd -root`, read as XWD | `grim -t ppm` over wlr-screencopy |
| Input | XTEST through `xdotool` and `DesktopCommandExecutor` (`enigo`) | a wlroots virtual pointer and virtual keyboard held open by the smoke runner, bridged to an in-lab EIS v3 server over `$LIBEI_SOCKET` for `DesktopCommandExecutor` (`LinuxWaylandPortal`), plus a scoped `ydotool` 1.x fallback probe over a live `AF_UNIX`/`SOCK_DGRAM` socket |
| Session services | none | private D-Bus session bus, PipeWire, WirePlumber, `xdg-desktop-portal` with `xdg-desktop-portal-wlr` |

The Wayland session uses sway because sway draws nothing above a fullscreen
window when no bar is configured. Weston's desktop shell keeps its panel above
fullscreen windows at scale 2, which breaks the pixel check. The runner
configures the portal backend to share `HEADLESS-1` without a chooser dialog,
and exposes a private Wayland relay socket only to `dbus-daemon` (which
activates `xdg-desktop-portal-wlr` 0.7.1 on Ubuntu 24.04) so the portal can
complete `wlr-screencopy` v3 negotiation under headless `pixman` while
streaming real `WL_SHM` pixels over PipeWire. `opendyv-lab` and the capture
probes talk directly to sway's unmodified Wayland socket.

The runner keeps one virtual pointer and one virtual keyboard open for the
whole Wayland session, because short-lived tools such as `wlrctl` add and
remove a device on every call. The seat then gains and loses its pointer
before the lab window binds a `wl_pointer`, so the window never sees the
events.

## What the smoke test checks

`opendyv-lab-smoke x11` and `opendyv-lab-smoke wayland` run the same steps:

1. Start the session and wait until it is ready. For X11 that means Xvfb
   reports its display and openbox sets `_NET_SUPPORTING_WM_CHECK` and focuses
   its support window (so startup has finished before `opendyv-lab` maps). For
   Wayland it means sway reports `HEADLESS-1` at 1280x720 and the portal
   answers for `org.freedesktop.portal.ScreenCast`.
2. Probe display discovery via `opendyv_platform` inside the isolated session
   environment (`$DISPLAY` set on X11; `$DISPLAY` unset on Wayland) and verify
   `detect_display_server()`, `list_displays()`, `primary_display()`, and
   `DisplayInfo::resolve_point()`.
3. Start `opendyv gui` with a synthetic `OPENDYV_ACCESS_TOKEN`, the mock
   signaling URL, an initial prompt and `--dry-run --no-audio
   --no-ice-servers --no-discovery`. The GUI check runs before the fullscreen
   target opens so the runner can capture the launcher on both desktops.
   - The mock peer receives the prompt in `input.text.append` and decodes a
     1280x720 video frame of the isolated desktop. The runner checks that
     `move` succeeds without sending the local `dry-run` diagnostic on the
     wire and that `box`, `rect`, `fill`, `circle`, `line`, `polyline`, `ink`
     and `label` each return a successful result.
   - The runner finds the magenta fill in a desktop capture. The peer sends
     a status update and an allowed safety result one at a time. Each adds
     a row above the preview, which moves the fill down. The runner checks
     both moves, then checks that `annotations.clear` succeeds and the
     preview background replaces the fill.
   - The runner asks Openbox through `wmctrl` or sway through `swaymsg kill`
     to close the launcher by process ID and window title. The GUI must
     exit with status zero, leave its process group empty and close the
     data channel and video track before the runner shuts down the mock.
4. Start `opendyv-lab --backend x11|wayland --log <new path>` and wait for its
   `presented` record at 1280x720 and scale 1.
5. Wait until the window has focus and covers the output at 0,0. Check
   `_NET_WM_STATE_FULLSCREEN` on X11 or `fullscreen_mode` on sway, since a
   maximized window can have the same dimensions.
6. Capture the screen and compare every pixel with
   `opendyv_lab::fiducial::Pattern::color_at`. The runner captures again
   until the frame matches or the step times out. A failure names the count
   of wrong pixels and the first five, with expected and found colors.
   On X11, the runner also captures H.264 Annex-B frames through
   `H264ScreenCapturer` over both MIT-SHM (`x11-shm`, native `1280x720` across
   5 frames verifying exact IDR cadence and independent fresh-decoder decoding
   of every keyframe, plus bilinear-downscaled `640x360`) and the `GetImage`
   fallback (`x11-getimage`), verifies SPS compatibility with
   `profile-level-id=42e01f` (including `constraint_set1_flag`), and checks
   all 160 fiducial cells on every decoded frame within lossy YUV420
   tolerance. On Wayland (`$DISPLAY` unset), the runner captures H.264 Annex-B
   frames through `H264ScreenCapturer` over XDG Desktop Portal `ScreenCast` +
   PipeWire (`wayland-pipewire`) at native `1280x720` (5 frames, exact IDR
   cadence, independent keyframe decoding) and bilinear-downscaled `640x360`,
   verifies SPS `42e01f` compatibility and all 160 fiducial cells per frame,
   and confirms deterministic PipeWire and portal session teardown. In the X11
   session's Wayland-with-`$DISPLAY` fallback check, it verifies that broken
   Wayland capture fails with an actionable error instead of falling back to
   rootless XWayland.
7. Inject input and read each log line with
   `opendyv_lab::record::Record::parse_line`. A line that does not parse fails
   the run. First, the baseline session injector (`xdotool` on X11, wlroots
   virtual pointer and keyboard on Wayland) checks:
   - the pointer at (200, 150),
   - a left press and release at (200, 150),
   - one wheel step up logged as one `scroll` record, `unit` line, `dy` 1,
   - `a` pressed and released, with code `KeyA` and text `a`,
   - Shift+a logged as Shift held, `A` with text `A`, then both `KeyA` and
     Shift released in either order.
8. Verify `opendyv`'s `DesktopCommandExecutor` and `parse_dsl_line` inside the
   live session against `opendyv-lab`:
   - **Dry-run isolation (X11 and Wayland):** run the `opendyv` CLI binary
     through `opendyv exec --dry-run` for every DSL line and `opendyv run
     --dry-run --no-video --no-audio --no-ice-servers --no-discovery` against
     the local
     `MockServer`/`MockPeer` WebRTC peer for every structured desktop command.
     Confirm every `opendyv exec --dry-run` call returns `ok: true` with output
     `"dry-run"`, every `opendyv run --dry-run` WebRTC command result succeeds
     (`status: "succeeded"`, deserialized as `ok: true`), and zero synthetic
     input events reach `opendyv-lab`. On Wayland with
     `$LIBEI_SOCKET` active, also confirm zero connections open to the EIS
     socket; with a mock `ydotoold` socket on `PATH`, confirm zero `ydotool`
     invocations occur.
   - **Full command suite (X11 `Enigo` and Wayland `LinuxWaylandPortal` over
     EIS v3):** execute `move` (absolute pixel, absolute normalized, relative
     positive and negative, and DSL), `click` (left, right, middle, single,
     double, and triple), `drag` (holding the button between endpoints),
     `scroll` (vertical and horizontal in both directions), `press` (`a`,
     `delete`, `backspace`, `enter`, `tab`, `arrowleft`), `text` (`"Hi 42!"`),
     `hold` (`hold left`, `hold shift`, `hold b`) plus `release`, and `hotkey`
     (`shift+a`, `ctrl+c`, `cmd+z`). Assert the exact event sequences for
     pointer coordinates, button counts, scroll units and deltas, key codes,
     text, and modifier transitions in the JSONL log, rejecting stray events.
   - **Teardown and cancellation release (X11 and Wayland):** hold a mouse
     button, a modifier key, and a regular key, then trigger explicit
     `release_all()`, mid-command cancellation via `execute_cancellable`,
     explicit `shutdown()` while inputs remain held, and process exit by
     dropping `DesktopCommandExecutor` without calling `release_all()` or
     `shutdown()`. Confirm `opendyv-lab` logs release events for every held
     input in all four paths, and confirm ordered per-device EIS transitions
     (`Created`, `Ready`, `StartEmulating`, `StopEmulating`, `Closed`) plus
     one `Disconnect` per active session on Wayland.
   - **Wayland `Unavailable` and `ydotool` fallback:** before enabling the
     in-lab EIS bridge, verify `collect_diagnostics()` reports
     `InputBackendKind::Unavailable`, every command returns `ok: false` with an
     explicit Wayland unavailability error and zero target events, and forced
     `LinuxWaylandPortal` or `LinuxYdotool` fail with actionable missing-portal
     or unreachable-socket errors. In a scoped probe with a live
     `AF_UNIX`/`SOCK_DGRAM` socket and a `ydotool` 1.x CLI stub, verify
     auto-detection selects `LinuxYdotool`, commands terminate negative and
     user arguments with `--`, non-ASCII text and unsupported drags return
     explicit errors without invoking the CLI, and both explicit `release` and
     `Drop` teardown release held inputs in reverse order.
9. On X11, set `Xft.dpi: 192` in `RESOURCE_MANAGER`, re-run display discovery
   to verify `scale_factor = 2.0` while root-window coordinates stay in
   physical pixels for XTest/XShm, and verify `H264ScreenCapturer` still
   captures full physical `1280x720` H.264 frames matching all 160 fiducial
   cells. On Wayland, dynamically add a second
   headless output `HEADLESS-2` at 2560x1440 scale 2 (logical 1280x720 at
   offset 1280,0) and re-run display discovery to verify multi-monitor offsets,
   HiDPI `scale_factor`, primary selection, authoritative `xdg-output`
   geometry, and frame/logical coordinate resolution.
10. Stop every process the session started and confirm that none is left.

The output has one line per step and ends with `PASS <session>`,
`FAIL <session>: <reason>` or `INTERRUPTED <session>`. Lines that start with
`GAP` name behavior the run did not check.

If the reader stops draining a pipe, the runner skips progress lines that
would block. It retries the final line for up to 250 ms and checks for
interrupts on each attempt. Use the exit code if the pipe stays full.
The runner removes the work directory only after it decides the exit code
is zero and you haven't passed `--keep`. Failures and interrupts keep it.

```text
wayland: capture (grim, wlr-screencopy): 921600/921600 pixels match the fiducial
wayland: input (wlroots virtual pointer and keyboard): one wheel step up logged one scroll
wayland: cleanup: 8 process(es) stopped, none left
PASS wayland in 0.7 s
```

| Exit code | Meaning |
| --- | --- |
| 0 | every check passed and no process was left |
| 1 | a check failed, a tool is missing, or a process outlived the session |
| 130, 143, 129 | the run was stopped by SIGINT, SIGTERM or SIGHUP |

`opendyv-lab-smoke --help` lists the options. `--timeout <seconds>` sets the
wait for each step, 20 by default. The commands in a readiness check share
one deadline. All capture attempts and comparisons share another.
`--keep` keeps the work directory after a
pass. `--lab-bin <path>` tests another `opendyv-lab` binary.

## Isolation and cleanup

The runner creates a work directory, `opendyv-lab-smoke-<session>-<time>-<pid>`
under `$TMPDIR`, with mode 0700. It removes the directory after a pass and
keeps it after a failure or an interrupt. The directory holds the JSONL log,
the capture, each process's log and the output of every tool call.

Every child process starts with an empty environment plus these variables:

- `PATH` and `LANG=C.UTF-8`,
- `HOME` and the `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME` and
  `XDG_STATE_HOME` directories inside the work directory,
- `XDG_RUNTIME_DIR`, a separate private directory under `/tmp` so long paths in
  `TMPDIR` do not exceed the Unix socket path limit,
- `DBUS_SESSION_BUS_ADDRESS`, pointing at a socket in that runtime directory,
- `DBUS_SYSTEM_BUS_ADDRESS`, pointing to an unused path in that directory
  so a service cannot fall back to the host system bus,
- `YDOTOOL_SOCKET`, pointing to an unused path in that directory so native
  runs cannot fall back to a host `/tmp/.ydotool_socket` daemon,
- `DISPLAY` and a fresh `XAUTHORITY` for X11, or `WAYLAND_DISPLAY`, `SWAYSOCK` and
  `XDG_CURRENT_DESKTOP=sway` for Wayland, all naming the lab's own session.

No child sees your `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, session bus or
runtime directory. Xvfb takes the first free display number through
`-displayfd`, so it never reuses the display of a running X server. The runner
creates a per-run cookie for Xvfb and its clients, then removes it with the
runtime directory even when you keep the logs. WirePlumber
gets a configuration that turns off its ALSA, Bluetooth, V4L2 and libcamera
monitors, so the lab's PipeWire does not open the host's sound or camera
devices.

The runner starts each tool or daemon in a separate process group and sets
`PR_SET_PDEATHSIG` to SIGKILL. It runs as a child subreaper, so when a daemon
exits, the runner adopts its children, including services that D-Bus started.

On success, failure, Ctrl-C, SIGTERM or SIGHUP, the runner checks each PID
from `/proc` with `waitpid` and signals only its own live children. It sends
SIGTERM for the first three seconds, then SIGKILL for up to three more,
including to children it adopts during cleanup. The run fails if `waitpid`
cannot confirm that the runner has no children left. A separate thread
handles Wayland input so a stalled compositor cannot block cleanup.

## Known gaps

- The Wayland session has no Xwayland. Native Wayland display discovery is
  exercised against sway (`wl_output` + `xdg-output-unstable-v1`), including a
  second HiDPI output at scale 2. Screen capture is exercised end-to-end over
  both `grim` (wlr-screencopy) and `H264ScreenCapturer` (XDG Desktop Portal
  `ScreenCast` + PipeWire `wayland-pipewire`) against `xdg-desktop-portal-wlr`
  without an interactive chooser dialog.
- Wayland EIS input is verified end-to-end against `opendyv-lab` through an
  in-lab EIS v3 server over `$LIBEI_SOCKET` bridged to sway's wlroots virtual
  pointer and virtual keyboard (compiled from the standard US XKB layout). The
  `ydotool` fallback is verified with a scoped CLI stub over a live
  `AF_UNIX`/`SOCK_DGRAM` socket. Kernel `/dev/uinput` delivery through a real
  `ydotoold` daemon requires root or `uinput` group access that neither the
  container nor a stock CI runner has, and interactive GNOME or KDE
  `RemoteDesktop` portal consent dialogs are outside the headless sway session.
- The fiducial capture and input checks run at scale 1 with one output;
  multi-output HiDPI (scale 2) is currently verified for display discovery on
  Wayland.
- Only sway is covered on Wayland in automated CI. GNOME, KDE and Weston are
  not.
- No test shows that the WirePlumber override keeps the host's devices
  closed. In the container, WirePlumber lists no ALSA device even with its
  defaults, so the two setups look the same there.

## Manual verification on GNOME Wayland

Because automated CI runs headless sway with `xdg-desktop-portal-wlr`, verify
interactive portal consent, PipeWire streaming, and GNOME/Mutter teardown on a
live GNOME Wayland desktop:

```sh
cargo run -- doctor --json
cargo run -p opendyv-lab --bin opendyv-lab-smoke -- probe-capture --max-width 1280 --fps 2 --frames 5 --pace-ms 150
```

Checklist:

1. `opendyv doctor --json` reports `display_server: wayland`, `display_coordinate_space: logical`,
   accurate logical dimensions and HiDPI `scale_factor`, and the Portal/PipeWire capture note.
2. `probe-capture` opens GNOME's screen-sharing portal dialog once (no per-frame prompts or
   screenshot flashes).
3. Cancelling the portal dialog returns a clear cancellation error and leaves no GNOME
   recording indicator active.
4. Accepting the primary monitor (while moving the pointer or showing a changing window so a
   damage-driven compositor emits live frames) streams H.264 frames (`wayland-pipewire`),
   enforces live PipeWire source-frame progress across the paced loop, verifies `Session::Close()`
   and PipeWire producer/consumer/link cleanup on `H264ScreenCapturer::stop()`, and clears the
   GNOME recording indicator (`opendyv run` stops and joins the capture worker on Ctrl-C and
   `/quit` since #67; fail-fast capture startup is still pending in the follow-up runner
   lifecycle PR for `#18`).
