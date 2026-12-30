# Validation lab

The lab runs the compiled `opendyv` client against a local mock Skydive
backend and WebRTC peer. It starts a private X11 desktop with Xvfb and
Openbox or a headless Wayland desktop with Sway, PipeWire, a ScreenCast
portal and an in-lab EIS server. Both test the
[order export procedure](#order-export-procedure), the
[privacy-firewall suite](#privacy-firewall-verification), and the same six
[session scenarios](#automated-end-to-end-scenarios) without a Skydive
account. A third desktop, [headless GNOME](#gnome-session) at 125%,
checks the geometry, backends, portal capture and input that GNOME users
get, the unsupported window-picker fallback, and the annotations the client
draws on the screen and in the video.
The [ghost isolation test](#ghost-isolation) runs three ghosts beside
an outer desktop. The [fork comparison](#fork-comparison) uses the same
setup with three confined branches of one workspace. The
[native Ubuntu checklist](#native-ubuntu-desktop-smoke-checklist) requires
a separate pass on each desktop.

## Run the smoke tests

Run these commands as a non-root user with Docker or rootless Podman.

```sh
lab/container x11
lab/container wayland
lab/container ghost
lab/container fork
```

The wrapper builds `opendyv-lab:local` from `lab/Containerfile` and runs
`lab/smoke` inside it. Later runs can reuse cached image layers and Cargo
builds. The Cargo registry, build output and kept work directories live under
`$OPENDYV_LAB_CACHE`, which defaults to `$XDG_CACHE_HOME/opendyv-lab` or
`~/.cache/opendyv-lab`. `$OPENDYV_LAB_CARGO_HOME` moves the Cargo registry
alone and defaults to `$OPENDYV_LAB_CACHE/cargo`. `lab/container gnome` builds
`opendyv-lab-gnome:local` from `lab/Containerfile.gnome` instead, an Ubuntu
26.10 image with GNOME Shell 51, and keeps its build output in
`$OPENDYV_LAB_CACHE/target-gnome`; `lab/container build gnome` rebuilds it
and `$OPENDYV_LAB_GNOME_IMAGE` renames it. The container
mounts the repository read-only and runs as your user. It gets no display
socket, no session bus and no runtime directory from the host, and it has its
own network namespace, so the abstract X11 sockets of your desktop are out of
reach. `CONTAINER_ENGINE` picks `docker` or `podman` when both are installed.
The image supplies a passwd entry for your UID so D-Bus can identify the
caller. Rootless Podman uses `--userns=keep-id` to preserve ownership of the
cache. `lab/container shell` opens a shell in the same image.

On Ubuntu 24.04 with `build-essential` and stable Rust 1.95 or later, you
can run the same isolated desktops without a container.

```sh
lab/install-deps.sh
lab/smoke x11
lab/smoke wayland
lab/smoke ghost
lab/smoke fork
```

The GNOME session needs GNOME Shell 51, so run it natively on Ubuntu 26.10.
The `gnome` argument installs `gnome-shell`, Xwayland, `dbus-daemon`, `gjs`,
GTK 4, PipeWire, WirePlumber and `xdg-desktop-portal` in place of the Sway
and X11 packages. Ubuntu 26.10 uses
`dbus-broker` for its own buses, and installing `dbus-daemon` beside it
leaves them alone.

```sh
lab/install-deps.sh gnome
lab/smoke gnome
```

`lab/install-deps.sh` installs the workspace build packages from
`.cargo-lane/golden-setup.sh` and then the lab's runtime packages with
`sudo apt-get`. `lab/smoke` builds the app, target and runner with
`cargo build --locked`. It uses Python 3 to read the executable paths from
Cargo's JSON output, so a configured build target selects the matching
binaries.

## Window geometry proofs

Run `lab/container kani` from the repository root on x86-64 Linux. It uses
the Linux build image without starting a desktop. To run directly on a
Linux host with the workspace build dependencies, rustup, curl, GNU
coreutils and flock, use `lab/kani`.

The first run downloads Kani 0.68.0 with CBMC 6.11.0, checks the release
archive against its pinned SHA-256 and installs Rust nightly 2026-08-21
in a private directory.
The container keeps these tools and build files in `target-kani` under
the lab cache. The native command uses `geometry-kani` under
`CARGO_TARGET_DIR` (default `target`). Remove that proof directory for a
fresh installation. Normal Cargo builds and tests exclude the proof
module and use the usual toolchain.

The two loop-free proofs call the production `WindowRect` methods for
every combination of `i32` origins, `u32` sizes and, for membership,
`i32` points. They check that right and bottom edges are exclusive and
that clipping returns exactly the shared rectangle, or `None` if there
is no shared pixel. Each proof must pass and reach its three boundary
cases. A failed assertion names its harness. For a missing boundary,
check the `kani::cover!` conditions in
[`proofs.rs`](https://github.com/OttoOps/opendyv/blob/main/crates/opendyv-platform/src/window_tracking/proofs.rs).

The `window geometry proofs` job runs them for pull requests and merge
groups changing the geometry, its proofs, the platform or workspace
manifest, the lockfile, `lab/kani`, `lab/container`, the inputs of the
Linux build image or the CI workflow. Pure release bumps skip them.
Every push to `main` and every scheduled or manual CI run also checks
them. See [ADR-0017](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0017-kani-window-geometry.md)
for costs and limits, and
[ADR-0020](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0020-kani-ci-job.md)
for the separate job.

## Continuous integration

The Linux platform check, release build, window geometry proofs and lab smoke run on standard `ubuntu-latest`
runners using the same Ubuntu 24.04 image. The GNOME lab smoke runs as its
own job in the Ubuntu 26.10 GNOME image. To run a platform command locally
in that environment, use e.g. `lab/container cargo test --workspace --locked`.

The `publish-image` job in `.github/workflows/ci.yml` publishes
`ghcr.io/ottoops/opendyv-lab` from `main`. The tag includes a hash of
`lab/Containerfile`, `lab/install-deps.sh` and `.cargo-lane/golden-setup.sh`,
plus the runner UID and GID for D-Bus and bind mount ownership. A push
builds missing tags. The Monday refresh and a manual CI run on `main`
rebuild the image even when the inputs are unchanged, picking up Ubuntu
and stable Rust updates. The `candidate-image` job stages a run-specific
tag. All four must pull that exact digest and pass before `publish-image`
updates the shared tag. A failed pull or check leaves the prior tag in place.

Pull requests and merge groups have read-only package access. If the tag
is missing or inaccessible, each job builds from its checkout without
publishing. This also tests dependency changes before merge. Each job
reuses its selected image ID for all commands. `Swatinem/rust-cache`
includes that ID in its cache key and caches the build output under
`lab-cache/` and the Cargo registry under `$RUNNER_TEMP/lab-cargo`. The
registry stays outside the checkout because `rust-cache` treats every
package under the workspace root as a workspace crate and drops its build
output before saving. Pull requests and merge groups restore the cache but
never save it, so only `main` and manual dispatches write entries. The
`release-build` job uploads
`lab-cache/target/release/opendyv` as `opendyv-linux-x86_64`
([ADR-0023](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0023-ci-release-build-job.md)).

The `lab-smoke` job runs as the ordinary runner user in two parallel rows,
`lab smoke X11 (ubuntu-latest)` and `lab smoke Wayland (ubuntu-latest)`.

- It is gated by the `changes` job's `code` output. On pull requests and
  merge groups, path and release-bump filtering runs it whenever code,
  build scripts, lab files, or `.github/workflows/ci.yml` change and skips
  it on docs-only changes and pure release version bumps. Pushes to `main`
  and manual dispatches always set `code=true` and run the job.
- The X11 row runs `lab/container x11`. The Wayland row runs
  `lab/container wayland`, `lab/container ghost` and `lab/container fork` in
  sequence. Both restore the same Cargo cache. If a runner's kernel lacks Landlock
  ABI 9, the fork session checks the refusal and prints a `GAP` line. The 30-minute timeout allows for a cold image build and an
  empty Cargo cache.
- Smoke output streams directly through the runner's log pipe to the job log
  rather than a regular file. If any session fails, the job fails and
  uploads any kept `lab-cache/runs/opendyv-lab-smoke-*` directory as an
  artifact for debugging.
- The required `check` aggregate job depends on `platform`,
  `release-build`, `kani` and `lab-smoke`, so a failure in any of them fails
  `check`, while non-code pull requests and merge groups pass when all four
  are skipped.
- `check` also reads the run's jobs from the Actions API and fails unless
  every planned leg of those four jobs succeeded, because GitHub can report
  `success` for a matrix job with a leg that never ran
  ([ADR-0026](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0026-judge-each-ci-leg.md)).

The `lab-smoke-gnome` job appears as `lab smoke GNOME (ubuntu-latest)`.
It records GNOME coverage apart from the X11 and Sway sessions
([ADR-0010](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0010-gnome-lab-portal-and-ci.md)).

- The same `code` output gates it, so it runs whenever `lab-smoke` runs.
  When it does not run, the pull request shows it as skipped.
- It pulls the GNOME image and runs `lab/container gnome`. The
  `candidate-image-gnome` and `publish-image-gnome` jobs stage and publish
  the image from `main` as they do the Ubuntu 24.04 image, under
  `gnome-` tags in the same package. Its tag hashes
  `lab/Containerfile.gnome` in place of `lab/Containerfile`, and only
  `lab smoke GNOME` has to pass before promotion. If the tag is missing or
  inaccessible, the job builds the image from its checkout. A failed pull
  of a staged digest fails the job instead. See
  [ADR-0021](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0021-gnome-lab-image.md).
- `Swatinem/rust-cache` keeps the build output under
  `lab-cache/target-gnome`, keyed by the image ID, and saves it only from
  `main` and manual dispatches.
- `check` does not depend on it, so a failing GNOME session does not block a
  merge. A failure uploads any kept `lab-cache/runs/opendyv-lab-smoke-gnome-*`
  directory as an artifact.

## What each session provides

| | X11 | Wayland | GNOME |
| --- | --- | --- | --- |
| Display server | Xvfb on the first free display, 1280x720, depth 24 | sway (1.9 in the Ubuntu 24.04 container), headless backend, pixman renderer, output `HEADLESS-1` at 1280x720 scale 1 | GNOME Shell 51 (Mutter) with `--headless --virtual-monitor 3840x2160`, output `Meta-0` at a temporary scale of 1.25, logical 3072x1728 |
| Window manager | openbox, with `xcompmgr` compositing | sway, with no bar, no borders and Xwayland off | GNOME Shell, with banners and hot corners off, and Xwayland on |
| Reference capture | `xwd -root`, read as XWD | `grim -t ppm` over wlr-screencopy | `org.gnome.Shell.Screenshot`, read as PNG |
| Client capture | MIT-SHM or `GetImage` | Portal `ScreenCast` and PipeWire | Portal `ScreenCast` and PipeWire, from a Mutter screen cast of `Meta-0` |
| Input | XTEST through `xdotool` and `DesktopCommandExecutor` (`enigo`) | a wlroots virtual pointer and virtual keyboard held open by the smoke runner, bridged to an in-lab EIS v3 server over `$LIBEI_SOCKET` for `DesktopCommandExecutor` (`LinuxWaylandPortal`), plus a scoped `ydotool` 1.x fallback probe over a live `AF_UNIX`/`SOCK_DGRAM` socket | Portal `RemoteDesktop` and the EIS socket of a Mutter remote desktop session, for `DesktopCommandExecutor` (`LinuxWaylandPortal`); a Clutter virtual pointer created inside GNOME Shell before the target starts gives the seat its pointer |
| Desktop overlay | `x11` | `wlr-layer-shell` | `xwayland` |
| Session services | none | private D-Bus session bus, PipeWire, WirePlumber, `xdg-desktop-portal` with `xdg-desktop-portal-wlr` | private D-Bus session and system buses with no service directories, PipeWire, WirePlumber, `xdg-permission-store`, `xdg-desktop-portal` with the lab's own backend |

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

### GNOME session

`lab/smoke gnome` starts `gnome-shell --headless --wayland --virtual-monitor
3840x2160 --wayland-display opendyv-lab-display --automation-script <module>`.
The module, `gnome/shell.js` beside the runner's source, runs inside GNOME
Shell. It turns off notification banners and hot corners, creates the virtual
pointer and parks it in the bottom-right corner, and exports
`org.opendyv.LabShell` on the private session bus. That service's `Describe`
method returns the shell version, Xwayland's `DISPLAY` and `XAUTHORITY`, the
stage and monitor geometry, the pointer and the focused window, so the runner
reads GNOME's own view of the session.

The client draws in a 1280x720 picture of the 3840x2160 screen. Each picture
pixel covers a 3x3 block of the screen, and the runner reads the middle pixel
of each block. A picture position times 2.4 is the logical position on the
3072x1728 layout, so (885, 700) is (2124, 1680).

The runner then checks the session in this order.

1. It reads `org.gnome.Mutter.DisplayConfig.GetCurrentState`, applies scale
   1.25 to `Meta-0` with `ApplyMonitorsConfig` in temporary mode, and waits
   for a 3072x1728 stage on a 3840x2160 mode.
2. A child lists the Wayland globals and starts `DesktopOverlay` on the
   primary display before Xwayland's `DISPLAY` is set. `zwlr_layer_shell_v1`
   must be absent and `xdg_wm_base` present, and with no XWayland to stand in
   the overlay must refuse to start for lack of `wlr-layer-shell`.
3. Xwayland must hold a display that GNOME Shell locked, and RandR on it
   must report one monitor, 6144x3456 at 0,0, in physical coordinates and
   as authoritative geometry. Mutter scales Xwayland clients natively, so
   X11 sees the logical size at the next whole scale, 2.
   The child must also refuse the on-screen mask tools of
   [ADR-0016](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0016-on-screen-mask-tools.md)
   with a reason that names GNOME.
4. With `DISPLAY` set, the same child must open the overlay with the
   `xwayland` backend of
   [ADR-0009](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0009-gnome-xwayland-overlay.md),
   and must still refuse the mask tools.
5. With both `WAYLAND_DISPLAY` and Xwayland's `DISPLAY` set, as for a client
   in a real GNOME session, display discovery must report one display at
   0,0, 3072x1728, in logical coordinates at scale 1.25, and must match it to
   Xwayland's monitor closely enough to be authoritative for portal input.
   The run also reports whether the layout is authoritative for input in X11
   coordinates, which a fractional scale rules out today.
6. It starts PipeWire, WirePlumber, `xdg-permission-store`, the lab's portal
   backend and `xdg-desktop-portal`, as
   [ADR-0010](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0010-gnome-lab-portal-and-ci.md)
   describes. The backend, `gnome/portal.js`, answers `ScreenCast` and
   `RemoteDesktop` through Mutter's own screen cast and remote desktop
   sessions on `Meta-0`, with no consent dialog. The portal must offer
   `ScreenCast` v4 or later and `RemoteDesktop` v2 or later with pointer and
   keyboard.
7. A GTK 4 target written in GJS, `gnome/target.js`, opens fullscreen as a
   native Wayland client and fills itself with `#204060`. It logs each size
   GTK gives it, and each pointer motion, press and release it receives with
   its logical position. The run waits for a fullscreen 3072x1728 surface at
   scale 1.25 with a pointer on its seat. GNOME Shell must report it as the
   focused, fullscreen Wayland window at 0,0, 3072x1728.
8. The runner calls `org.gnome.Shell.Screenshot` and requires a 3840x2160
   PNG in which every pixel is the target's fill. It saves the capture in the
   work directory as `capture-gnome-baseline.png`. Every later screen check
   reads a fresh `Shell.Screenshot`, which GNOME's compositor renders without
   going through the client's encoder.
9. `opendyv doctor --json` must report Wayland, logical coordinates, one
   primary 3072x1728 display, `linux_wayland_portal` input, ready capture and
   input, and an available `xwayland` screen overlay. Immediately after,
   `opendyv privacy pick --block --json` must exit nonzero promptly with
   `outcome: "unsupported"`, `saved: false`, the portal fallback command
   `opendyv run --app-lens portal`, a non-empty local fallback app list, and no
   `preferences.json` created.
   (Because `gnome/portal.js` advertises monitor capture only and the session
   runs with `NO_AT_BRIDGE=1` and `GTK_A11Y=none`, the GNOME lab does not run
   the privacy-firewall suite or interactive portal window capture.)
10. `opendyv run --no-audio` connects to the mock peer. The runner checks
    the decoded H.264 track and the screen separately, and it requires every
    command result to succeed.
    - The #216 `text1` callout at (850, 660) and blue pen stroke from
      (850, 700) to (920, 700) must reach the decoded track: all 59 pixels of
      row 700 from x 856 to 914 blue, callout-colored pixels between
      (850, 660) and (960, 684) and none to their left or above, and the
      fill everywhere else. The screen must show them too: all 59 stroke
      samples blue, at least 40 callout samples, and every screen pixel
      outside that corner exactly the fill.
    - A `move` to (885, 700) and a `click` must reach the target beneath the
      stroke as one left press and release at (2124, 1680), and GNOME Shell
      must still report the target as the focused fullscreen window. While
      the session is live, no process may hold an input device,
      `/dev/uinput` or a KMS node open. A second `move` parks the pointer in
      the corner so that its cursor stays out of the video checks.
    - An `eraser` stroke must leave no blue on or beside the stroke row, on
      the screen and in the track, and keep the callout.
    - `annotations.clear` must leave the track all fill and the screen
      pixel-identical to the baseline.
    - A green `fill` at half alpha must blend once over the target fill, on
      the screen and in the track. A track that both the overlay window and
      the capturer painted shows it blended twice and fails.
    - After a second clear the screen must match the baseline again. The
      runner then draws the callout once more and sends `stop`. The client
      must exit zero with the peer and video closed, its log must name the
      `xwayland` window and the capturer leaving the drawings to it, and the
      screen must be pixel-identical to the baseline after it exits.
11. A second `opendyv run --no-audio` starts without `DISPLAY`, so the
    overlay has no backend. The client must log that the annotations stay
    off the screen and that only the shared video shows them. It must
    acknowledge both ink commands of the callout and paint them into the
    decoded track, and the desktop check of step 10 must then fail on every
    screenshot for three seconds, each one pixel-identical to the baseline.
    A run that passed the desktop check here would mean the check cannot
    tell a desktop overlay from the video fallback.
12. Every session the portal backend opened must have closed, with Mutter
    confirming each stop, by the time both clients have exited.
13. It lists the devices that every process of the session holds open, and
    fails if any is under `/dev/input`, `/dev/uinput` or a `/dev/dri/card*`
    KMS node.
14. It stops the target, sends GNOME Shell SIGTERM, and requires a clean exit
    that removes its Xwayland locks and sockets.

The run ends with a `coverage:` line naming GNOME Shell at 125% with the
`xwayland` overlay.

## Order export procedure

`lab/container x11` and `lab/container wayland` each test whether a
procedure recorded on one desktop still works on another with different
orders and a moved Export button. Only the procedure JSON crosses between
the two desktops.

### Order table and CSV dialog

To try the Linux fixture yourself, use a disposable desktop with one
1280x720 display at scale 1 and an empty working directory. Use synthetic
data because the lab logs input events, including what you type.

```sh
cat > orders.csv <<'CSV'
order_id,quantity,status,notes
r38,41,open,pickup
r52,9,closed,fragile
r14,2,open,private
CSV
opendyv-lab --orders orders.csv --observer-port-file orders.port --export-x 918
```

`--orders` takes a CSV with that exact header and 1 to 10 unquoted rows.
Each row needs four fields, a nonempty ID, an unsigned 32-bit quantity
and status `open` or `closed`. The table runs fullscreen and conflicts
with `--windowed`, `--invert` and `--redraw-ms`. Use `--export-x` to move
the left edge of Export between 0 and 1040 pixels. It defaults to 64.
`--duplicate-export` adds a second button with the same role and name.

Click Export or press F2. Type a new absolute `.csv` path beside the
source file into Filename. The dialog selects `order_id` and `quantity`
by default. You can toggle either column or add `notes`. Save appears
when the path has the right directory and extension and at least one
column is selected. Click Save or press Enter to export the open orders.
Esc cancels the dialog. The fixture refuses to overwrite a file.

`--observer-port-file` is required with `--orders`. It names a new file
where the fixture writes its loopback TCP port. Pass that number to
`--ui-port` and use `--ui-scope orders/main/table`. For each control the
observer checks which window owns its center. On X11 it follows the
window tree at that point. On Wayland it queries Sway over `SWAYSOCK`
and requires the focused fullscreen lab window with no other visible
window covering the point. A live click requires `owns_center: true`.

### Checks on both desktops

1. On the author desktop, the mock peer receives video with audio off.
   The runner approves a confirmation in a terminal, then the peer clicks
   Export, types a path, clicks Save and sends `stop`. The runner checks
   the CSV and the exact draft JSON. The draft contains two clicks and
   a private text placeholder, with no targets or checks yet.
2. The runner adds the targets, explanations, expected results and a
   `csv_projection` check. It runs `procedure validate --reviewed` with
   a new destination. A separate keyboard driver presses F2, types the
   filename and presses Enter as each target appears. The verified copy
   must match the edited draft except for its status. The runner checks
   both files for the seeded token, approval, example data, paths and
   media markers, then shuts down the desktop and removes its files.
3. The import desktop starts with the rows above and Export at x=918
   instead of 64. Review must print the imported procedure as a draft.
   `procedure run --dry-run` must list all three actions. Teach must
   advance on the alternate keyboard route. The event log must contain
   only the learner's keys during guidance, with no input backend opened
   by Teach or Validate.
4. Live Run must show the steps and scope without the private path.
   A wrong code must leave input closed. After fresh approval, the runner
   checks both click locations and compares the CSV with the exact
   header `order_id,quantity` and rows `r38,41` and `r14,2`. Interrupting
   another run after step one must leave balanced input events and no
   export. With duplicate Export buttons, Run must stop before either click.
5. Verify must pass the correct export, fail a missing row and an extra
   `notes` column, and report a missing source or output as unverifiable.
   For Review, dry run and Verify, the runner checks for no input backend
   activity, no input events and unchanged file contents and modification
   times in the data directory.

The [procedure smoke test](https://github.com/OttoOps/opendyv/blob/main/crates/opendyv-lab/src/bin/opendyv-lab-smoke/e2e/procedure.rs)
contains the exact commands and expected results.

## Automated end-to-end scenarios

The X11 and Wayland runs each perform these six checks. The GNOME run
checks `doctor` and two live sessions of its own, listed under
[GNOME session](#gnome-session). The runner
supplies a synthetic token and fails the test if the token appears in
`doctor` or `probe` output or in the `run` logs. It points `probe`, `run`
and `mcp` at the mock with `--backend-url` and passes `--no-ice-servers`
to `run` and `mcp` so WebRTC uses only host candidates.

1. **`opendyv doctor --json`** must report Linux, one primary 1280x720
   display and ready capture, input and authentication. The runner checks
   `auth.source` for `env_var`. On X11 it expects physical coordinates,
   XTEST, `enigo` and an available `x11` screen overlay. On Wayland it
   expects logical coordinates, a reachable EIS socket,
   `linux_wayland_portal` and an available `wlr-layer-shell` screen
   overlay. `privacy.window_tracking` must be `full`, from `x11` with no
   limits on X11 and from `sway` with its two limits on Wayland. On
   Wayland the runner then runs `doctor` twice without `SWAYSOCK`, which
   must both report `unavailable` with the same reason, naming `--ghost`
   among the alternatives, and once with `SWAYSOCK` pointing at a socket
   another process serves, which must be refused as another compositor's.
   The video checks below exercise the capture backend.
2. **`opendyv probe`** requests `tbo/primary` and then `wham/usage`. Two
   HTTP 200 responses must produce the synthetic model and plan and exit
   zero. The mock then returns 401, 403 and 429 on each endpoint in turn
   while the other returns 200. Each run must query both endpoints, name
   the failed endpoint and status, print a recovery hint and exit nonzero.
3. **`opendyv run --dry-run --no-audio`** discovers the signaling URL,
   connects over WebRTC and receives scripted input, drawing and clear
   commands. The peer checks `computer.command.results` for exactly one
   `succeeded` result per command ID and waits twice for a newer decoded
   sample of the H.264 screen track that matches all 160 color cells in
   the fullscreen `opendyv-lab` grid within the codec tolerance. Frames
   encoded before the clear can still arrive with the drawings in them. After
   `stop`, the runner asks the target to write a marker to its JSONL log.
   No input events may precede that marker during the dry run.
   On Wayland the runner also checks for zero new EIS connections,
   counting the earlier `doctor` probe separately.
4. **`opendyv run --no-audio`** repeats discovery and video checks with
   live input. The runner compares `move`, `click`, `drag`, `scroll`, `text`,
   `press`, `hold`, `hotkey` and `release` against the ordered pointer,
   button, wheel and key events in the JSONL log. It checks the results
   for eight drawing commands and waits for a decoded frame whose 24 cells
   under the `fill` are magenta. It checks for stray input, sends
   `annotations.clear` separately and waits for the full grid. Then it
   sends a `text1` callout at (850, 660) and a blue pen stroke from
   (850, 700) to (920, 700), as in
   [#216](https://github.com/OttoOps/opendyv/issues/216), and waits for a
   frame with every pixel of row 700 from x 856 to 914 blue, the grid
   unchanged 8 rows above and below the stroke, callout-colored pixels
   between (850, 660) and (960, 684) and none to their left or above,
   and every cell outside that corner of the grid matching. A reference
   capture of the local screen must show the same stroke and callout in
   the desktop overlay window, and a `click` at (885, 700) on the stroke
   must reach `opendyv-lab` beneath it. An `eraser`
   ink command from (840, 700) to (930, 700) must then leave no blue
   pixel around the stroke row, the grid unchanged on and beside it, and
   the callout in place. A second `annotations.clear` must leave no blue
   pixel on the stroke row and no callout-colored pixel in the corner,
   with the full grid back. A green `fill` at half alpha must then blend
   each non-green cell under it exactly once, which fails if the overlay
   window and the capturer both draw it. The client log must name the overlay
   window and the capturer leaving the drawings to it.
5. **Shutdown** starts a fresh live session for each of `stop`, `hangup`,
   `session.closed` and `SIGINT`. The target must see the left mouse button,
   Shift and Control go down before the trigger and come up on exit.
   By the shutdown deadline the client must exit zero, leave its process
   group empty and stop streaming. The peer must observe a closed video
   track, DataChannel and peer connection without a decode or connection
   failure. On Wayland the runner also checks for EIS disconnects and
   waits for the session's PipeWire video nodes to disappear.
   A separate `SIGINT` case holds the same inputs during
   `--record-procedure`. It must release them, exit nonzero and leave
   no draft at the requested path.
6. **`opendyv mcp`** runs a live `skydive_task` over stdio after
   `opendyv_doctor` reports readiness and the screen overlay as check 1
   does. The lab client approves the mock's
   `confirm` through `elicitation/create`, then checks the target log for
   a pointer move, a left click and the A key. The peer must receive the
   prompt and matching H.264 frames with audio off by default. The runner
   checks progress, command counts and shutdown after `task.finish` and
   EOF. It rejects screen images in MCP messages and checks every message
   and the stderr log for the synthetic token and account ID.

## Privacy-firewall verification

Both `lab/container x11` and `lab/container wayland` (run in CI's required
`lab-smoke` job) run an end-to-end privacy-firewall suite against the compiled
`opendyv` binary (`run`, `gui`, and `privacy pick`), real `Xvfb` + `openbox` +
`xcompmgr` (X11) or headless `sway` (`pixman`) + PipeWire +
`xdg-desktop-portal-wlr` + in-lab EIS v3 (Wayland), loopback
`MockServer`/`MockPeer` (`--no-audio --no-ice-servers`), and real **OpenH264**
encoding and decoding.

- **Synthetic windows, decoded pixels, and input logs.** The magenta masking
  scenarios pair the 16x10 fiducial grid window with dedicated bright-magenta
  (`#FF00FF`) decoy, popup, and password-box windows (`opendyv-lab --decoy`,
  `--a11y-password-rect`, distinct `WM_CLASS`/`app_id` and title), each writing
  its own JSONL input log synchronized with a Unix barrier socket for ordered
  zero-event proofs; `verify_mask_self_gui` tests the real compiled
  `opendyv gui` launcher window instead. Steady-state masking runs
  (`verify_denied_window`, `verify_inverse_spotlight`,
  `verify_interactive_picker_e2e`, `verify_app_lens_suite`,
  `verify_mask_unknown_windows`, `verify_at_spi_password_masking`) check every
  decoded H.264 frame from frame 1 through teardown drain with
  `ProtectedVideoGuard` on both RGB (`r - g > 48 && b - g > 48`) and BT.601
  YUV 4:2:0 chroma (`u >= 156 && v >= 156`) planes, plus opaque neutral mask
  checks outside exact label boxes. Mid-session transition scenarios
  (`verify_live_region_mask`, `verify_panic_curtain`) and
  `verify_mask_self_gui` record every decoded frame with dedicated transition
  and sample inspectors (`verify_live_mask_transition`,
  `verify_curtain_lifecycle`, `SelfMaskSample`) to check forced-IDR timing and
  unmasked-to-masked or close-teardown boundaries. Blocked commands must return
  the exact 3-key wire object `{"command_id", "status": "failed", "code"}` with
  no `output` or `error` field. Scenarios scan DataChannel messages and
  `opendyv` stderr logs for zero synthetic-token or window-title disclosures,
  and the interactive PTY confirmation scenarios (`verify_confirm_on_app_switch`,
  `verify_confirm_on_terminal_type`) also scan drained PTY output. Magenta
  masking checks begin with a raw reference capture (`xwd -root` or `grim`)
  confirming `#FF00FF` is visible on the local screen; `verify_denied_window`,
  `verify_mask_unknown_windows`, and `verify_at_spi_password_masking` include
  unprotected positive controls proving bright magenta decodes and clicks land
  when the rule is off (`verify_live_region_mask` and `verify_panic_curtain`
  verify unmasked magenta before mid-session activation, and
  `verify_mask_self_gui` runs an unmasked launcher positive control). On
  Wayland, every privacy run also verifies PipeWire video-node cleanup and EIS
  v3 device-lifecycle traces on exit.

The suite runs these five groups (covering all scenarios of
[#192](https://github.com/OttoOps/opendyv/issues/192)):

1. **Denied window masking and input blocking**
   (`e2e::privacy::verify_denied_window`): runs at native `1280x720`
   (`--max-width 1280`) and downscaled `640x360` (`--max-width 640`) with
   `--deny-app opendyv-decoy-vault`, placing the decoy at non-16-pixel-aligned
   bounds `(243,147)` `315x213` and moving/resizing it mid-session to
   `(651,365)` `367x239`. At each position it sends 8 adversarial commands
   (`scroll`, `hotkey ctrl+a`, `type`, `click`, `double-click`, `drag` out of
   decoy, `drag` into decoy, and `drag` crossing across decoy). Every frame
   must decode 0 magenta RGB/YUV pixels, both JSONL logs must record 0 events,
   and blocked commands must return `denied_app` (`pointer_unknown` for
   in-place Wayland `scroll`).
   - **X11 vs Sway full-output shielding:** On X11, only the decoy rectangle is
     masked while exposed fiducial cells stay visible and clickable (including
     the old decoy coordinates after move/resize). On Sway
     (`popups_known = false`), the visible decoy triggers **full-output opaque
     shielding** (`[REDACTED: Hidden window]`, transitioning through
     `[PROTECTED WINDOW MOVING]` during move/resize) and blocks exposed clicks
     with `denied_app`. After the second adversarial phase, the runner moves
     the decoy to hidden workspace 2 (`hide_decoy_on_sway`) and verifies that
     all 160/160 fiducial cells return cleanly with zero partial-leak
     transition frames and exposed clicks succeed again.
2. **Real-time region mask and forced IDR keyframe**
   (`e2e::privacy_live::verify_live_region_mask`): runs at `1280x720` and
   `640x360` at 4 fps (periodic IDR interval 8 frames). After confirming
   unmasked magenta on an IDR and P-frame away from the next periodic IDR, a
   cross-process helper (`live-mask-guard`) publishes a live `ScreenGuards`
   region over the decoy. The suite verifies at most one pre-trigger in-flight
   frame, then an immediate forced IDR keyframe (`< periodic_idr_index`) with
   0 magenta pixels and opaque `[REDACTED: Masked region]`, at least 4
   consecutive clean P-frames, `masked_region` refusals on decoy clicks and
   drags (0 events), and working exposed clicks.
3. **Inverse spotlight and panic curtain**
   (`e2e::privacy_live::verify_inverse_spotlight`, `verify_panic_curtain`):
   both run at `1280x720` and `640x360`.
   - Spotlight (`--spotlight 0,0,0.5,0.5`): every decoded frame must mask 100%
     of pixels outside the top-left quadrant right up to the boundary (0
     magenta), interior fiducial cells match, 5 outside clicks, double-clicks,
     and drags fail with `outside_geofence` (0 events), and inside clicks
     succeed.
   - Panic curtain (`/curtain` over stdin): holds left mouse button, Shift, and
     `k` against the decoy, sends `/curtain`, and verifies all 3 held inputs
     auto-release, a forced curtain IDR (`< periodic_idr_index`) blanks 100% of
     frames with `[PRIVACY CURTAIN ACTIVE]` across 3+ clean curtain P-frames,
     all 7 command types (`click`, `move`, `drag`, `scroll`, `hotkey`, `type`,
     `hold`) fail with `curtain_active` (0 events), `/curtain` never leaks over
     the DataChannel, and a second `/curtain` resumes live video with a
     recovery IDR and working input on the same single WebRTC session.
4. **App Lens and interactive window picker**
   (`e2e::privacy_live::verify_app_lens_suite`, `verify_interactive_picker_e2e`,
   plus standalone `picker::verify_x11` and `picker::verify_sway`):
   - App Lens (`--app-lens opendyv-lens-fiducial`, plus `--lens-children` on
     Sway) targets a non-origin `640x320` fiducial moved/resized mid-session to
     `768x480` while overlapped by a bright-magenta decoy, at both
     `--max-width 1280` (native `640x320` -> `768x480`) and `--max-width 480`
     (downscaled `480x240` -> `480x300`). Asserts 0 magenta on every frame,
     window-local click remapping within 2.5 px before and after move/resize,
     `outside_geofence` on out-of-bounds clicks (and on X11 decoy clicks), and
     `outside_geofence` or `masked_region` on Sway decoy clicks while the lens
     is shielded. On Sway, verifies full-lens opaque shielding while the decoy
     shares workspace 1, clean unshielding when the decoy moves to workspace 2,
     and immediate re-shielding with zero leaked transition frames when the
     decoy returns to workspace 1.
   - Interactive picker E2E drives `opendyv privacy pick --block --json`
     against the decoy via `xdotool` (X11) or wlroots virtual input (Sway),
     confirms the click never reaches the decoy's JSONL log (and X11 grabs are
     released), checks `0600` `preferences.json` persists an enabled `deny`
     rule with an empty mask label, and starts a follow-up `opendyv run`
     (without `--deny-app`) at `1280x720` and `640x360` proving 0 magenta and
     `denied_app` blocking. Standalone picker checks also verify `--allow`,
     `Esc`, right-click, empty desktop (`no_target`), `SIGINT`, and unset or
     stale `$SWAYSOCK` unsupported fallback.
5. **Fail-closed startup, unknown windows, local input gates, self-masking,
   and AT-SPI2 password fields**
   (`e2e::privacy_controls::verify_privacy_controls_suite`):
   - **Wayland fail-closed without window tracking**
     (`verify_wayland_tracking_unavailable`, Wayland only): runs `opendyv run
     --deny-app opendyv-decoy-vault` with `$SWAYSOCK` unset and with `$SWAYSOCK`
     pointing at a foreign listener. Both must exit nonzero before sending any
     signaling offer to `MockServer`, printing a privacy-specific refusal
     (`--ghost` / `another compositor`).
   - **Unknown-window masking** (`verify_mask_unknown_windows`, `1280x720` and
     `640x360`): saves an `allow` rule for the base fiducial in `denylist` mode
     and runs `--mask-unknown-windows`. Spawning a fresh bright-magenta popup
     (`opendyv-unknown-popup`) mid-session must mask it from its first visible
     frame through drain (`[REDACTED: New window]`, full-output on Sway, 0
     magenta) and block 6 adversarial commands (`unknown_window` on X11;
     `unknown_window`/`denied_app`/`masked_region` and `pointer_unknown` on
     Wayland scroll) with 0 popup events while X11 exposed clicks keep working.
   - **Denied hotkeys** (`verify_deny_hotkeys`): runs
     `--deny-hotkeys ctrl+shift+k,ctrl+q`. Direct `hotkey ctrl+shift+k` and
     `hotkey ctrl+q`, plus synthesized `hold ctrl + hold shift + press k`,
     `hold ctrl + press q`, and `hold ctrl + type q`, must fail with
     `denied_hotkey`, automatically release held modifiers (`ControlLeft`,
     `ShiftLeft`), and emit 0 `KeyK`/`KeyQ` events. Allowed controls
     (`hotkey ctrl+a` and `hold ctrl + press b`) must succeed.
   - **Local confirmations** (`verify_confirm_on_app_switch`,
     `verify_confirm_on_terminal_type`): tested with no server `confirm`, both
     non-interactively (`confirmation_unavailable`, 0 target events) and on a
     real PTY (`[privacy #<code>]`, `n` -> `confirmation_denied` with 0
     events, `y <code>` -> action delivered). Verifies staying in an approved
     app does not re-prompt, non-terminal typing and terminal focus clicks
     succeed, terminal `type`, `Return`, and `ctrl+v` prompt or block, and
     drained PTY output, stderr logs, and wire messages leak 0 window titles or
     tokens.
   - **Launcher self-masking** (`verify_mask_self_gui`, `1280x720` and
     `640x360`): runs `opendyv gui --mask-self` and inspects every decoded
     frame from frame 1 through steady state and close teardown, verifying the
     launcher bounds are strictly opaque-masked (`[REDACTED: opendyv]`) while
     exposed fiducial cells remain visible.
   - **AT-SPI2 password-field masking** (`verify_at_spi_password_masking`,
     `1280x720` and `640x360`): first verifies fail-closed startup before
     signaling when AT-SPI2 is absent, then launches
     `opendyv-lab --a11y-password-rect 103,87,275,93`. That fixture runs a
     minimal **in-process synthetic AT-SPI2 D-Bus service**
     (`crates/opendyv-lab/src/a11y_password.rs`, owning `org.a11y.Bus` and
     `org.a11y.atspi.Registry`) exposing one `ROLE_PASSWORD_TEXT` (`40`) node
     over a `#FF00FF` rectangle, answering `GetExtents(0)` in screen
     coordinates on X11 and `GetExtents(1)` in window-relative coordinates on
     Wayland (resolved by matching sender PID against `SwayWindowTracker`
     `client_origin`). With `shields.mask_password_fields: true` in
     `preferences.json`, every drained frame decodes 0 magenta and masks the
     padded box (`+8 px`, `[REDACTED: Password]`), clicks into it fail with
     `masked_region`, exposed clicks succeed, and `--confirm-on-password-field`
     rejects non-interactive typing with `confirmation_unavailable` (0 events).

## Shutdown reasons and an injected Ctrl+C

`opendyv run` logs one `Session ended` line when a session ends. The line
names a category and nothing else:

| Reason | Meaning |
| --- | --- |
| `local_interrupt` | SIGINT or Ctrl+C reached the process. `source=terminal` means the terminal turned a Ctrl+C keystroke into the signal; `source=process` means another process sent it; `source=unknown` means the runner cannot tell |
| `explicit_quit` | `/quit`, or a GUI or MCP host stopped the session |
| `remote_close` | the peer sent `stop`, `hangup` or `session.closed`, or closed the connection |
| `failure` | the session ended with an error, including a server error that arrives as the connection closes |
| `unknown` | the session ended without anything the runner could attribute, such as capture ending |

On Linux the source comes from the `si_code` of the SIGINT. The kernel
sets its own code when the terminal's line discipline raises the signal,
and `SI_USER`, `SI_QUEUE` or `SI_TKILL` when a process calls `kill`,
`sigqueue` or `tgkill`. Other platforms log `source=unknown`. The line
never holds keys, prompts, window titles or screen contents.

The X11 and Wayland runs test which of these an injected copy shortcut
causes, as in [#244](https://github.com/OttoOps/opendyv/issues/244), before
the fullscreen lab target starts. `opendyv-lab --terminal --log <path> --
<command>` runs the command on a pseudo-terminal that becomes the command's
controlling terminal, in a 1280x720 window that prints the command's
output. Keys typed into the window reach the terminal as a terminal
emulator sends them: Ctrl with a letter becomes its control character and
Enter becomes a carriage return. SIGUSR1 makes the window type Ctrl+C into
the terminal, standing in for the local keyboard. A second `opendyv-lab --windowed` window
stands in for an editor. The runner tiles the editor into the left half of
the screen and the terminal into the right half, then starts a fresh live
`opendyv run` in the terminal for each scenario:

| Scenario | Trigger | Recorded reason | `^C` echoed |
| --- | --- | --- | --- |
| Copy in the terminal | `hotkey ctrl+c` with the terminal focused, then `stop` | `remote_close` | yes |
| Copy in the editor | `hotkey ctrl+c` with the editor focused, then `stop` | `remote_close` | no |
| Focus to the terminal | a `click` on the terminal while the editor is focused, then `hold ctrl`, `press c`, `release` and `stop` | `remote_close` | yes |
| Focus to the editor | the same click and keys aimed from the terminal at the editor, then `stop` | `remote_close` | no |
| Local Ctrl+C | `hotkey ctrl+c` with the terminal focused, then 1.5 s later SIGUSR1 to the terminal window | `local_interrupt source=terminal` | yes |
| SIGINT | the runner sends SIGINT to the CLI | `local_interrupt source=process` | no |
| Peer disconnect | the mock peer closes its DataChannel and peer connection | `remote_close` | no |

Each scenario checks that the C key reached only the focused window and
that Control came up after it, that the CLI exited zero and left its
process group empty, and that the transcript holds no synthetic token.
When the shortcut reaches either window, the CLI must stay connected for
750 ms after that window logs the key. On Wayland each CLI uses its own EIS
bridge, and the runner checks every EIS session's device lifecycle and
waits for the CLI's PipeWire video nodes to disappear.

Before the fix, an injected Ctrl+C stopped the CLI whenever the
CLI's own terminal had keyboard focus, including when the peer's click
moved focus there just before the shortcut. The terminal raised SIGINT
the same way it does for a Ctrl+C typed on the local keyboard, so the
signal's origin could not tell the two apart. Now the input executor turns
the signal keys of the CLI's controlling terminal off while it injects a
chord that terminal would turn into a signal, as
[Signal keys in opendyv's terminal](https://github.com/OttoOps/opendyv/blob/main/docs/src/security.md#signal-keys-in-opendyvs-terminal)
describes. The terminal echoes `^C` as text and the CLI keeps running. The
Local Ctrl+C scenario shows that a Ctrl+C typed after the chord settles
still stops the CLI.

## Ghost isolation

`lab/container ghost` starts three `opendyv run --ghost` clients beside
an outer Wayland desktop running `opendyv-lab --invert`. Each client
streams 1280x720 H.264 video to its own local mock peer with
`--no-audio --no-ice-servers`. Each `opendyv-lab` target flips a different
color channel with `--flip-channel red`, `green` or `blue`. Each peer
checks all 160 cells of every decoded frame against its own pattern.

Before sending input, the runner samples each client's Linux process tree
21 times at 100 ms intervals. It reports the change in user plus system
CPU time and the largest sum of resident memory in any one sample per
ghost. The sum can count shared pages more than once and sampling can miss
brief peaks. [PR #357](https://github.com/OttoOps/opendyv/pull/357) lists
the processes and measurements for a debug build.

The runner sends clicks, drags, scrolls, key presses and text to one
ghost at a time. After each turn it waits for a marker in all three event
logs so that a stray event on either sibling fails the test.

The runner sends `SIGKILL` to the blue client and starts a replacement
with `--dry-run`. Starting the replacement must remove blue's processes
and runtime directory. The replacement streams video while the runner
listens on its EIS path. The listener must receive no connections and
the target must log no input.

Red and green must keep their original process trees and deliver fresh
frames. The runner sends `r` to red and `g` to green and checks that each
key reaches only its target. Blue's peer must receive no more
RTP packets after recovery. The runner waits for ICE failure and the
video stream to close before it shuts down the mock peers.

The outer desktop must keep its original screen hash and record zero input
events and zero EIS connections. Teardown must leave no ghost processes or
runtime directories. The test uses virtual input devices and local peers,
so it does not exercise kernel `uinput`, interactive consent dialogs or
production Skydive's per-account concurrency and rate limits.

## Fork comparison

`lab/container fork` runs the `opendyv fork` experiment against the outer
Wayland desktop from the ghost test, with three mock peers in place of
Skydive. Each branch launches `opendyv-lab --notes {workspace}/notes.txt`,
a small editor that paints four color bands from a hash of the file's
text, so the peers can tell the branches apart from their video.

The runner checks these steps:

1. The three branches start from identical checkpoint hashes. Each peer
   types into its own branch, and no frame it decodes shows the bands of a
   text that only another branch reaches. The runner first checks that no
   two branches' texts share bands. Each ghost's event log shows only its
   own peer's keys.
2. The branches finish in reverse order, and the runner cancels the third
   while it has an unsaved edit. Each completed preview's `rgba_sha256`
   matches the expected render, and each diff belongs to the right branch.
3. The runner approves the first finisher and then checks that another
   branch's review, an unapproved keep and a stale review after `continue`
   are all refused. Export refuses an existing destination and a parent it
   cannot write, and leaves nothing behind.
4. The kept directory matches the approved preview byte for byte.
5. Discard-all with a completed, a failed, a running and a queued branch
   exports nothing and leaves storage empty, and the queued branch never
   reaches its peer.
6. `stop` with held keys and buttons releases them and cleans up the
   running and queued branches.
7. After a `SIGKILL`, a restart with `--dry-run` removes the stale ghosts
   and copies, opens no EIS connection, and leaves the original unchanged.

After every step, the outer desktop must report no new input and keep its
screen hash, the original workspace must be unchanged, and no ghost
directory, branch copy or extra process may remain.

The test needs Landlock ABI 9 or newer and a writable cgroup v2, so the
wrapper runs this container with `--privileged --cgroupns=private` and
your user's UID. A private cgroup namespace keeps the container's cgroup
tree apart from the host's. To run it without a container, use
`lab/smoke fork` from a systemd user session on a kernel with Landlock ABI
9. Without either prerequisite, the runner checks that a branch fails with
"ghost write confinement is unavailable", discards it, and prints a `GAP`
line for the steps it skipped.

The last step records the measurements below. A fork run takes a
checkpoint, runs the branches, reviews the diffs and corrects one branch
with `continue`. The manual baseline copies the workspace three times with
`cp -a`, runs one `opendyv run --ghost` session per copy, compares the
copies with `diff -ru` and corrects one copy with another session. These
numbers come from one run of `lab/container fork` on a 16-thread desktop
with Linux 7.3, and they measure machine time with a scripted mock peer.
They do not include a person's review time, and peak RSS sums `VmRSS` over
the process tree sampled every 50 ms.

The phases end at different points in the two runs. Fork setup lasts until
every branch's application has drawn its window, so it includes the ghost
and application start, and the edit phase covers only the typing until
every branch completes. Manual setup covers only the copies, so its edit
phase includes three whole sessions, each with its own ghost start and
stop. The fork review phase is the round trip of one `approve` command,
because opendyv computes each branch's diffs during the edit phase and
sends them with its `completed` event. The manual review phase runs
`diff -ru` on each copy.

| Run | Wall time | Peak RSS | Setup | Edit | Review | Correction |
| --- | --- | --- | --- | --- | --- | --- |
| `fork`, 1 branch | 0.9 s | 140 MiB | 0.38 s | 0.09 s | 0.02 s | 0.42 s |
| `fork`, 3 branches | 1.0 s | 265 MiB | 0.39 s | 0.13 s | 0.02 s | 0.43 s |
| Manual, 3 copies | 1.9 s | 108 MiB | 0.02 s | 1.36 s | 0.02 s | 0.46 s |

Three concurrent branches took about the same wall time as one and used
about twice the memory. The manual baseline used less memory because it
ran one unconfined ghost at a time, and it took about twice the wall time
of three branches because it ran its sessions one after another.

## X11 window tracking

The X11 session checks `X11WindowTracker` twice, once before openbox
starts and once after it manages the screen. Each time a fixture process
maps two normal windows that carry a `WM_CLASS`, a title and
`_NET_WM_PID`, then two override-redirect popups: a menu with the same
process ID, and a tooltip that names the front window in
`WM_TRANSIENT_FOR`. A `probe-windows` subprocess reads the windows through
the tracker and resolves a policy that denies the front window.

- Without a window manager, the reading lists the four windows from the
  top of the stack down, each at the geometry the fixture asked for and
  with no workspace, and the tracker reports focus as unknown.
- Under openbox, the bounds of each normal window match its client area
  as `xwininfo` reports it, grown by the `_NET_FRAME_EXTENTS` that `xprop`
  reads. The front window has focus, both windows are on the shown
  workspace, and the popups are above them in the stacking order.
- Both times, the identity, process ID and executable match the fixture.
  The menu inherits the front window's protection through the shared
  process ID, and the tooltip inherits it through `WM_TRANSIENT_FOR`.
- Under openbox, the runner activates the back window with `wmctrl` and
  checks that it takes focus and moves above the front window, then
  minimizes it with `xdotool` and checks that the reading still lists it
  with `is_visible` false and `is_minimized` true.

## Sway window tracking

The Wayland session checks `SwayWindowTracker` through the session's own
`SWAYSOCK`. A fixture process opens two Wayland windows with the app IDs
`opendyv-tracker-back` and `opendyv-tracker-front`, each filled with one
color. Sway's `for_window` rules make both floating and move them to fixed
positions, the back one with a 4-pixel border and the front one with a
title bar over a 3-pixel border, in border colors that differ between
the focused window and the others. A `probe-windows` subprocess reads the
windows through the tracker and resolves a policy that denies the front
app.

- Each window starts where sway moved it, and a `grim` capture shows its
  border color on every edge of its bounds, its fill in the middle and
  neither just outside them. Measured in from the edges, the back
  window's bounds hold its 4-pixel border, and the front window's hold
  its border and its whole title bar.
- The app ID, title, process ID and executable match the fixture. Both
  windows are on workspace 1, the shown workspace covers the output, and
  each window's display is the primary display.
- The front window has focus and is above the back window. After the
  runner focuses the back window with `swaymsg`, it takes focus and moves
  above the front one.
- The front window is protected as a denied app. Because sway lists no
  popups, the policy also masks the whole output with the reason
  `unowned_popup`.
- After the runner moves the front window to workspace 2, it is hidden
  but still protected, the output is no longer covered, and only
  workspace 1 is shown.

## GUI, capture and input checks

The runner also tests the launcher and the individual platform backends.

1. Start the session and wait until it is ready. For X11 that means Xvfb
   reports its display, openbox sets `_NET_SUPPORTING_WM_CHECK` and focuses
   its support window (so startup has finished before `opendyv-lab` maps),
   and `xcompmgr` creates its selection window. For
   Wayland it means sway reports `HEADLESS-1` at 1280x720 and the portal
   answers for `org.freedesktop.portal.ScreenCast`.
2. Probe display discovery via `opendyv_platform` inside the isolated session
   environment (`$DISPLAY` set on X11; `$DISPLAY` unset on Wayland) and verify
   `detect_display_server()`, `list_displays()`, `primary_display()`, and
   `DisplayInfo::resolve_point()`.
3. Start `opendyv gui` with a synthetic `OPENDYV_ACCESS_TOKEN`, the mock
   signaling URL, an initial prompt and `--dry-run --no-audio
   --no-ice-servers --no-discovery --no-desktop-overlay`, so the fill it
   looks for on screen is the preview's alone. The GUI check runs before the
   fullscreen target opens so the runner can capture the launcher on both
   desktops.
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

   Then a child, `probe-screen-tools`, streams the display through
   `H264ScreenCapturer` with a privacy policy of its own and opens the
   on-screen mask tools over the lab window from a second policy. The two
   share screen guards only through the user's runtime directory, as a
   separate `opendyv run` would. The runner presses Esc on the
   first selector and drags from (360, 180) to (920, 468) on the second,
   with `xdotool` on X11 and the wlroots virtual pointer and keyboard on
   Wayland, after the reference capture shows each selector's tint. Every
   frame the child streams while a selector is open must be masked whole,
   starting with an IDR. Esc must leave the policy as it was, and the drag
   must draw the zone 0.28125, 0.25, 0.4375 x 0.4, the same rect a canvas
   drag of that area draws. With that zone added, the next frame is an IDR
   that masks it. The child then opens the zone border, and the reference
   capture must show the border just inside each edge while no streamed
   frame carries a pixel of it. Last, the child removes the zone under the
   open border. The border must leave the reference capture, and no streamed
   frame may show it on its way out.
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
     (`status: "succeeded"`), and zero synthetic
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

## Reading the results

The output has one line per step and ends with `PASS <session>`,
`FAIL <session>: <reason>` or `INTERRUPTED <session>`. Lines that start with
`GAP` name behavior the run did not check.

If the reader stops draining a pipe, the runner skips progress lines that
would block. It retries the final line for up to 250 ms and checks for
interrupts on each attempt. Use the exit code if the pipe stays full.
The runner removes the work directory only after it decides the exit code
is zero and you haven't passed `--keep`. Failures and interrupts keep it.

| Exit code | Meaning |
| --- | --- |
| 0 | every check passed and no process was left |
| 1 | a check failed, a tool is missing, or a process outlived the session |
| 130, 143, 129 | the run was stopped by SIGINT, SIGTERM or SIGHUP |

`opendyv-lab-smoke --help` lists the options. `--timeout <seconds>` sets the
wait for each step, 20 by default. The commands in a readiness check share
one deadline. All capture attempts and comparisons share another.
`--keep` keeps the work directory after a
pass. Use `--lab-bin <path>` to test another `opendyv-lab` target or
`--app-bin <path>` to test another `opendyv` client.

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
  so a service cannot fall back to the host system bus; the GNOME session
  starts an empty private system bus there, because GNOME Shell will not
  start without one,
- `YDOTOOL_SOCKET`, pointing to an unused path in that directory so native
  runs cannot fall back to a host `/tmp/.ydotool_socket` daemon,
- `DISPLAY` and a fresh `XAUTHORITY` for X11, or `WAYLAND_DISPLAY`, `SWAYSOCK` and
  `XDG_CURRENT_DESKTOP=sway` for Wayland, all naming the lab's own session,
- for GNOME, `WAYLAND_DISPLAY=opendyv-lab-display`, `XDG_CURRENT_DESKTOP=GNOME`,
  Xwayland's `DISPLAY` and `XAUTHORITY` as GNOME Shell reports them, and
  `GSETTINGS_BACKEND=memory`, `GIO_USE_VFS=local`, `NO_AT_BRIDGE=1` and
  `GTK_A11Y=none`, so settings stay in memory and no GVFS or accessibility
  service is looked for.

No child sees your `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, session bus or
runtime directory. Xvfb takes the first free display number through
`-displayfd`, so it never reuses the display of a running X server. The runner
creates a per-run cookie for Xvfb and its clients, then removes it with the
runtime directory even when you keep the logs. WirePlumber
gets a configuration that turns off its ALSA, Bluetooth, V4L2 and libcamera
monitors, so the lab's PipeWire does not open the host's sound or camera
devices.

The GNOME session's two `dbus-daemon` instances use a configuration with no
service directories, so neither bus can activate a host service such as
GVFS, Evolution or GNOME Online Accounts. `Shell.Screenshot` answers only
callers that GNOME Shell trusts, so the runner owns
`org.gnome.SettingsDaemon.MediaKeys` on the private bus and calls from that
name. This avoids GNOME Shell's unsafe mode. The portal frontend finds only
the lab's backend, through `XDG_DESKTOP_PORTAL_DIR`, and the backend shares
only the virtual monitor and sends input only to the headless seat, through
Mutter. The runner fails if any process of the session holds an input
device, `/dev/uinput` or a KMS node open when it checks, once during the
overlay session and once after both sessions. The check cannot see a device
that a process opened and closed again in between.
In the container GNOME Shell renders on the CPU with no device at all. A
native run uses the host GPU's render node, which draws off screen and cannot
change what the host displays.

Mutter starts Xwayland on two free display numbers and puts its lock files
and sockets in `/tmp` and `/tmp/.X11-unix`, which a native run shares with
the host. GNOME Shell removes them when it exits on SIGTERM, and the run
fails if they stay. After a failed or interrupted run, once GNOME Shell has
exited, the runner removes each lock file that still names its PID, with the
matching socket.

The runner starts each tool or daemon in a separate process group and sets
`PR_SET_PDEATHSIG` to SIGKILL. It runs as a child subreaper, so when a daemon
exits, the runner adopts its children, including services that D-Bus started.

On success, failure, Ctrl-C, SIGTERM or SIGHUP, the runner checks each PID
from `/proc` with `waitpid` and signals only its own live children. It sends
SIGTERM for the first three seconds, then SIGKILL for up to three more,
including to children it adopts during cleanup. The run fails if `waitpid`
cannot confirm that the runner has no children left. A separate thread
handles Wayland input so a stalled compositor cannot block cleanup.

## Limits of the lab

- The mock accepts synthetic credentials and offers without audio. The
  six scenarios do not test a real account, microphone or speakers.
  The default Skydive endpoint rejected offers without audio with HTTP 400
  during testing on 2026-12-15. Linux builds currently report `macos` in
  `session.computer.platform` because that endpoint rejected `linux`.
- Headless Sway runs without Xwayland. The lab selects the monitor without
  a chooser and connects to its own EIS server through `$LIBEI_SOCKET`.
  That skips interactive GNOME or KDE consent and compositor EIS setup.
  The `ydotool` stub tests the CLI and socket contract. It cannot verify
  kernel input delivery through a real `ydotoold` and `/dev/uinput`.
- The six scenarios use one output at scale 1. Separate probes cover X11
  capture at high DPI and Wayland display discovery with a second scaled
  output. They do not verify live control across mixed-DPI monitors.
- The `--terminal` window maps keys to terminal input the way common
  terminal emulators do by default. It does not test emulators that bind
  Ctrl+C to copy while text is selected, or other custom shortcuts.
- The container exposes no ALSA devices even with WirePlumber's defaults,
  so the lab cannot verify the effect of disabling its device monitors.
- The GNOME session replaces `xdg-desktop-portal-gnome` with a lab backend
  that grants every request, so it never shows or tests GNOME's consent
  dialogs. It runs `doctor` and two live sessions, not the six scenarios,
  and sends only a pointer move and a click. Its CI job does not block a
  merge.
- The GNOME session targets GNOME Shell 51 and relies on its hidden
  `--automation-script` option, which a later GNOME release could change. A
  native run needs Ubuntu 26.10 and `dbus-daemon`. It tests `doctor`,
  on-screen mask-tool refusal, `opendyv privacy pick --block --json`
  unsupported fallback, and two XWayland annotation sessions; its portal
  backend exposes monitor capture only, so it does not test interactive GNOME
  portal window capture (`--app-lens portal`) or the privacy-firewall suite.
- **Synthetic privacy targets and AT-SPI2 fixture.** The privacy-firewall suite
  uses minimal `winit` + `softbuffer` windows (`#FF00FF` fills and the 16x10
  fiducial grid), not real browsers, Electron apps, CSD shadows, or password
  managers. Password-field masking (`verify_at_spi_password_masking`) exercises
  the real `opendyv` AT-SPI2 client against an in-process synthetic D-Bus
  service (`a11y_password.rs`), not `at-spi2-registryd` or native GTK, Qt,
  Firefox, and Chromium accessibility bridges, which need desktop testing.
- **Single-display software rendering and platform scope.** All privacy-firewall
  E2E scenarios run on a single `1280x720` scale-1 display under `Xvfb` or
  headless `sway` (`pixman`, XWayland off, `PortalWaylandRelay` rewriting
  `copy_with_damage` to `copy`), with `--no-audio --no-ice-servers` against
  loopback `MockServer`/`MockPeer`. They do not cover DMA-BUF/GPU capture,
  multi-monitor or fractional-HiDPI privacy masking, KDE Plasma or Hyprland,
  live Windows privacy masking, or macOS sessions with granted Screen Recording
  and Accessibility TCC permissions.

## Native Ubuntu desktop smoke checklist

Run the checklist twice on Ubuntu GNOME, once logged into Wayland and once
into a native X11 session. An Xwayland window inside GNOME Wayland still
belongs to the Wayland pass. [Issue #24](https://github.com/OttoOps/opendyv/issues/24)
closed after the automated scenarios and this checklist landed. Its closeout
doesn't record the results of either native desktop run.

Use a disposable desktop with a blank editor, no private windows or
notifications, and a headset. Live sessions share the screen and can open
the microphone even with `--dry-run`. Only enable live control when it is
safe for the peer to click and type. Use the default backends with
`OPENDYV_INPUT_BACKEND`, `LIBEI_SOCKET`, `OPENDYV_BACKEND_URL` and
`OPENDYV_SIGNALING_URL` unset. Build from the checkout you are testing.

```sh
cargo build --locked --target-dir target -p opendyv-app --bin opendyv
export PATH="$PWD/target/debug:$PATH"
git rev-parse HEAD
echo "$XDG_SESSION_TYPE"
```

### Desktop and account

- [ ] Run `opendyv doctor --json`. Check `platform.display_server`,
  `platform.display_coordinate_space`, `platform.displays` and
  `platform.input_backend` against the desktop. Expect `wayland`, `logical`
  and `linux_wayland_portal` for GNOME EIS, or `x11`, `physical` and
  `enigo` with XTEST. Verify the primary monitor, dimensions and scale.
  Check `readiness` for capture, input, audio and auth. If the portal is
  idle, repeat after activation. Record any fallback backend separately.
  Check `platform.desktop_annotations`: `available` with `xwayland` on
  GNOME Wayland, `available` with `wlr-layer-shell` on Sway or KDE Plasma,
  and `available` with `x11` on a composited X11 desktop.
- [ ] With a signed-in Skydive account, run `opendyv probe` and check
  `echo $?` immediately. Expect zero and both OK sections. Check the
  primary URL, entitlement hints and usage before starting a live session.
  Record a failed request and its nonzero exit without posting credentials.

### Local capture and consent

Run the capture probe in the desktop session. On Wayland it needs
`pw-dump` from `pipewire-bin`. Keep a window moving during capture so the
compositor has fresh frames to send.

```sh
cargo run --locked -p opendyv-lab --bin opendyv-lab-smoke -- \
  probe-capture --max-width 1280 --fps 2 --frames 5 --pace-ms 150
```

- [ ] On Wayland, cancel the screen-sharing chooser first. Expect an
  error, a nonzero exit and no remaining sharing indicator. Repeat and
  select the primary monitor. Expect one consent prompt for the stream,
  `wayland-pipewire`, positive `late_source_frames_delta`,
  `teardown_verified: true`, `remaining_pipewire_streams: 0` and the
  indicator to disappear on exit.
- [ ] On X11, expect direct capture without a portal prompt. Check for
  `x11-shm` or the `x11-getimage` fallback. Repeat with `--no-shm` appended
  to the probe command to exercise `x11-getimage`.
- [ ] On both desktops, check that `frames_decoded` is 5 and the encoded
  and decoded dimensions agree. A normal desktop lacks the lab grid, so
  `cells_mismatched` can be nonzero.

### Audio on the native desktop

Use the loopback peer for a repeatable audio test, including when the
live endpoint rejects `--no-audio`. Start it in a second terminal.

```sh
cargo run --locked -p opendyv-lab --bin opendyv-mock -- --peer --port 9000
```

- [ ] Run the client below. Accept screen sharing on Wayland. Check that
  the peer reports increasing video frame counts without errors and no
  audio track. Check the desktop sound settings for no client recording
  or playback stream.
  Enter `/quit`, then stop the mock with Ctrl-C.

```sh
env -u OPENDYV_ACCOUNT_ID OPENDYV_ACCESS_TOKEN=synthetic \
  opendyv run --dry-run --no-audio --no-ice-servers \
  --signaling-url http://127.0.0.1:9000/realtime/sd
```

- [ ] Restart the mock with `--send-audio-frames 100` appended. Repeat
  the client command without `--no-audio`. Check that you hear the tone
  and that the mock reports increasing Opus frame and sample counts with
  zero decode errors. Enter `/quit` and check that recording, playback
  and screen sharing stop. Stop the mock with Ctrl-C.

### Live Skydive session

Use your own account for these checks. Audio is enabled. The loopback
commands above set synthetic credentials only for those processes.

- [ ] Run `opendyv run --dry-run`. On Wayland, cancel screen sharing once
  and check that startup fails before WebRTC connects. Restart and accept
  sharing. On both desktops, change a word in the editor and ask the peer
  to read it aloud, click in the editor and type `sample`. Verify the word
  and look for the click and text commands in the terminal. Neither
  command should change the pointer, focus or text. Expect no remote-control
  prompt. Enter `/quit` and verify capture ends.
- [ ] On GNOME Wayland, run `opendyv run` and deny remote control when
  requested. Check for an input error and no injected events or switch
  to `ydotool`. End the session if it stays open. Repeat and allow remote
  control and screen sharing. On X11, run `opendyv run` directly.
- [ ] Ask the peer to click in the blank editor, type `sample` and select
  it with a drag. Verify the target, text and selection. Ask it to hold
  Shift while you type `a` and verify you get `A` with Caps Lock off. Ask
  it to release Shift and verify you get `a`. Repeat the hold and send
  SIGINT while Shift is down. Use `kill -INT <pid>` from another terminal
  with the PID of this `opendyv run` process. Verify you get `a` after exit.
  Check that capture, audio and any sharing or control indicators stop.
- [ ] Check annotations on the local screen. Run `opendyv run --dry-run`,
  and on GNOME Wayland set the display to a fractional scale such as 125%
  first. Ask the peer to circle a word in the editor and underline another.
  Look at the screen itself and record whether the drawings appear there,
  over the right words. Ink results, the terminal, the launcher preview and
  the peer's description do not count as seeing them. Click on a drawn line
  and check that the editor beneath it gets the click and keeps focus. Ask
  the peer to clear the drawings and check that nothing is left on the
  screen, then enter `/quit` and check again. On GNOME Wayland, `doctor`
  must report `available` with `xwayland` before this check; if it does
  not, record the reason and the local screen as failed.
- [ ] Start `opendyv gui` without a prompt. Check for a disconnected
  launcher, select Dry run and choose Connect. Verify Connected,
  send a prompt asking for a box around the editor and check the command
  result and drawing in Annotations. Choose Clear and verify it disappears.
  This checks the launcher preview only, so record it apart from the local
  screen above.
- [ ] Press Esc with the launcher focused. Wait for Disconnected, reconnect
  and click STOP (Esc). While disconnected, uncheck Dry run and verify
  LIVE CONTROL. Reconnect, ask for one click in the editor, verify it
  lands there and close the window during the session. Check for released
  input and stopped capture and audio after each action, and verify the
  process exits on window close.

### GNOME and KDE interactive portal window-capture checklist

Because the automated Wayland lab selects monitors without a chooser and the
GNOME lab portal backend exposes monitor capture only, verify interactive
portal window capture (`--app-lens portal`) and Wayland privacy boundaries
manually on GNOME Wayland and KDE Plasma Wayland. Use a disposable desktop
with two non-sensitive windows: a benign editor and a synthetic decoy window
(for example, a solid bright-colored window or dummy text).

- [ ] Run `opendyv doctor --json` and `opendyv privacy status --json`. Confirm
  `privacy.window_tracking.capability` (in `doctor`) and
  `window_tracking.capability` (at the root of `privacy status`) are
  `"unavailable"`, with a reason naming region masks, spotlight, curtain,
  portal window lens, or `--ghost`. Note that `opendyv privacy status --json`
  probes `SOURCE_TYPE_WINDOW` passively and may report
  `app_lens.portal_window: false` while the portal is idle; recheck after
  activating the portal.
- [ ] Verify fail-closed startup without window tracking: run
  `opendyv run --deny-app org.example.Decoy --dry-run --no-audio` and confirm
  it exits nonzero before opening any portal chooser or connecting.
- [ ] Verify unsupported picker fallback and hidden on-screen tools: run
  `opendyv privacy pick --block --json` with a temporary `OPENDYV_CONFIG_DIR`
  and confirm it exits nonzero promptly without hanging or creating
  `preferences.json`, reporting `outcome: "unsupported"`,
  `opendyv run --app-lens portal`, and a local process/`.desktop` app list. Open
  `opendyv gui` -> **Masks** and confirm **Draw on screen** and **Outline zones
  on screen** are hidden.
- [ ] Start the loopback mock peer (`opendyv-mock --peer --port 9000`) or use a
  test session, then run `opendyv run --app-lens portal --no-audio
  --no-ice-servers --signaling-url http://127.0.0.1:9000/realtime/sd` (with
  synthetic token env vars as above).
  - Cancel the desktop portal window chooser first; confirm nonzero exit before
    connecting and no lingering sharing indicator.
  - Repeat and choose the benign editor window. Confirm the session announces
    watch-only mode, opens no RemoteDesktop input consent prompt, and streams
    only the chosen window even when the decoy window overlaps or moves beside
    it.
  - Confirm any peer input command other than `release` fails with
    `lens_unanchored`, `/curtain` blanks and resumes the stream cleanly, and
    `/quit` clears the desktop's sharing indicator.
- [ ] Repeat `--app-lens portal` with `--mask-region 0,0,0.5,0.5` and confirm
  the stream stays curtained with
  `[APP LENS PAUSED: Masks need window positions]` because portal window streams
  carry no desktop coordinates.
- [ ] Verify monitor-level protections without window tracking: run a monitor
  share with `--mask-region 0.5,0,0.5,1.0` or `--spotlight 0,0,0.5,0.5`, check
  that masked areas are opaque in the stream, clicks into masked areas or
  outside the spotlight fail with `masked_region` / `outside_geofence`,
  in-place `scroll` or relative `move` fail closed with `pointer_unknown`, and
  `/curtain` blanks the stream and refuses desktop input other than `release`
  (with `curtain_active`, unless a higher-priority `release_uncertain` or
  `mask_source_unavailable` failure applies).
- [ ] *(X11 or Sway desktop only)* Test `shields.mask_password_fields: true` in
  `preferences.json` against a real GTK, Qt, Firefox, or Chromium password
  input to exercise native toolkit AT-SPI2 trees not covered by the lab's
  synthetic D-Bus fixture.

Record the date, commit, Ubuntu and desktop versions, session type, scale,
backends and a pass, failure or blocked result for each applicable check on
[#24](https://github.com/OttoOps/opendyv/issues/24). Report annotations as
three separate results: the local screen you looked at, the launcher
preview, and the shared video, which you can judge only from what the peer
says it sees, so record it as the peer's report. A pass in one never stands
for another. If a command never arrived, record that check as unverified. Omit tokens, account identifiers,
private paths, screenshots and raw logs.

## Windows 11 UAC desktop-switch smoke checklist

Hosted `windows-latest` CI runs the unit tests and live Windows desktop
integration tests, and it does not trigger a UAC Secure Desktop switch. Run
this checklist on an interactive Windows 11 desktop with default UAC settings
that dim the screen on the Secure Desktop.

Use a disposable Windows 11 account with no private windows open. Start a local
loopback mock peer with `opendyv-mock --peer --port 9000`, or use a test
session, and run the built `opendyv.exe` from an unelevated terminal. Open a
benign Notepad window as the target.

- [ ] **Normal capture pause and resume.** Start
  `opendyv run --no-audio --no-ice-servers --signaling-url http://127.0.0.1:9000/realtime/sd`
  with `OPENDYV_ACCESS_TOKEN=synthetic` and `OPENDYV_ACCOUNT_ID` unset. Wait for decoded video frames and confirm
  Notepad appears in the stream. Trigger a UAC prompt, for example by starting
  `regedit.exe` from Start, and leave it open for several seconds. Confirm
  `opendyv` stays connected, logs the desktop pause, and sends zero video frames
  while the prompt stays open. Dismiss the prompt with **No**. Confirm `opendyv`
  logs the desktop return, sends a fresh IDR keyframe, and streams new typing in
  Notepad.
- [ ] **Layered capture and desktop overlay.** Keep the desktop annotation
  overlay enabled and have the peer draw a box or pen stroke so Windows capture
  uses the layered GDI `CAPTUREBLT` path. Trigger a UAC prompt while the
  annotation is on screen, wait several seconds, and dismiss it. Confirm the
  session stays connected, the overlay logs no permanent window close, and zero
  frames leave during the prompt. Confirm the annotation repaints on screen and
  appears in the resumed video stream after the desktop returns.
- [ ] **Remote input rejection and no replay.** While a UAC prompt is active,
  send remote `move`, `click`, `type`, and `hotkey` commands from the peer.
  Confirm every command fails with a desktop-paused error and produces zero
  pointer movement or keystrokes in Notepad during or after the prompt. In a
  second pass, send `hold shift` or start a multi-command batch containing
  `sleep` followed by `type` before triggering UAC. Confirm `opendyv` emits zero
  input events while switched away, releases Shift once the original desktop
  returns, rejects the queued post-sleep command without replay, and executes a
  new command sent after UAC closes.
- [ ] **Stoppable during UAC.** Trigger a UAC prompt during a live session and
  send a remote `stop` command from the peer while the prompt stays open.
  Confirm `opendyv` acknowledges the stop and exits with status zero, with no
  hang or stray process. Repeat with a local stop using `Ctrl+C` or `/quit` from
  piped stdin or another console while paused, and confirm the same exit.
- [ ] **Privacy rules and App Lens preserved.** Repeat a UAC pause and resume
  with a manual `/curtain` raised, with `--mask-region 0,0,0.5,1.0`, and with
  `--app-lens notepad.exe`. Confirm a raised `/curtain` stays up after UAC
  closes, masked regions stay masked on the resumed IDR keyframe, and an active
  App Lens stays confined to Notepad.

Record the Windows 11 build number, UAC slider level, whether `opendyv.exe` ran
unelevated or elevated, display scale factor, and a pass, failure, or blocked
result for each item. Omit tokens, account identifiers, screenshots, and raw
logs.
