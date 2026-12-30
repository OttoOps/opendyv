# Platform support

`opendyv-platform` abstracts display discovery, screen capture, H.264 Annex-B
encoding (OpenH264 constrained baseline Level 3.1 matching
`profile-level-id=42e01f`), input injection, and audio device probing across
Linux, Windows, and macOS.

Run `opendyv doctor` on your machine to see the detected display server,
coordinate space, input backend, monitors and readiness checks. Use
`opendyv doctor --json` for the underlying Linux probes. An idle portal
can appear unavailable until a live session activates it.

## Privacy capabilities by platform

Privacy enforcement depends on two separate capabilities that work
differently, especially on Wayland:

- **Window tracking (`WindowTracker`)** reads live window bounds, stacking
  order, app identities, and (where supported) keyboard focus and workspaces
  from the display server or OS. App and title rules, sensitive-app presets,
  `mask_self`, `mask_notifications`, `mask_unknown_windows`, interactive App
  and Workspace Lenses, and `--confirm-on-app-switch` /
  `--confirm-on-terminal-type` require window tracking and fail closed before
  signaling when it is unavailable.
- **Portal capture (Wayland XDG Desktop Portal `ScreenCast` + PipeWire)**
  delivers pixel frames only, with no desktop coordinate, stacking-order, or
  other-window metadata. Monitor capture streams all visible pixels on the
  selected monitor (including any other windows on it), while portal window
  capture (`--app-lens portal`) streams pixels of only the chosen window. On
  Wayland compositors without a `WindowTracker` backend in `opendyv` (GNOME,
  KDE Plasma, Hyprland, and other non-Sway compositors), monitor capture still
  enforces region masks, spotlights, and the panic curtain, and
  `--app-lens portal` can stream one chosen window watch-only (refusing all
  input except `release` with `lens_unanchored`, and curtaining if combined
  with spatial masks). `opendyv` never falls back to XWayland X11 windows to
  emulate Wayland window tracking.

| Capability | Linux X11 | Linux Wayland: Sway (and `--ghost`) | Other Linux Wayland (GNOME, KDE, Hyprland, other wlroots) | Windows | macOS |
| --- | --- | --- | --- | --- | --- |
| `WindowTracker` (`doctor` source) | Yes (`x11`) | Yes (`sway`; `$SWAYSOCK` verified via `SO_PEERCRED` PID) | Unavailable (`unavailable`) | Yes (`win32`) | Yes (`core_graphics`) if Screen Recording granted, else `unavailable` |
| Bounds, z-order & identities | `wm_class`, `wm_instance`, `executable`, `title`, `pid`, `transient_for` | `app_id`, XWayland `wm_class`/`wm_instance`, `executable`, `title`, `pid`, `client_origin` | None | `executable` (basename; UWP child resolved), `title`, `pid`, `GW_OWNER` | `bundle_id`, `executable`, `title`, `pid` (active Space on-screen windows only) |
| Popups & notifications (`popups_known`) | Yes (override-redirect + EWMH types) | No (`popups_known = false`: non-self protected windows shield the whole output; `mask_notifications` refused) | N/A | Yes (heuristic for toast notifications) | Yes (Quartz layers; no `transient_for` links, so firm protections inherit across same-PID layer-0 windows) |
| Keyboard focus (`focus_known`) | Yes under EWMH WM (`_NET_ACTIVE_WINDOW`), else unknown | Yes | N/A | Yes (`GetForegroundWindow`), else unknown | No (`focus_known = false` always: focus-dependent gates, focus reveals, and keyboard input under window rules/App Lens fail closed) |
| Workspaces / virtual desktops | Yes (EWMH desktops) | Yes (`GET_WORKSPACES`) | N/A | Monitor only (no virtual desktop names) | Monitor only (active Space only, no Space names) |
| Pointer readback | Yes (`Enigo`; atomic X11 `GrabServer` + `QueryPointer` with window rules) | No on EIS, `ydotool`, and Wayland Perfuncted (`pointer_unknown` on relative/in-place pointer commands when spatial masks active) | No on EIS, `ydotool`, and Wayland Perfuncted (`pointer_unknown` when spatial masks active) | Yes (`Enigo`) | Yes (`Enigo`) |
| Region masks, spotlight, panic curtain | Yes | Yes | Yes | Yes | Yes |
| App/title rules, presets, `mask_self`, `mask_unknown_windows` | Yes | Yes (non-self protected windows shield full output) | Unavailable (fails closed at startup) | Yes | Yes (with Screen Recording permission; keyboard input fails closed due to unknown focus) |
| App / Window Lens (interactive) | Yes | Yes (requires `--lens-children` to avoid output-wide shield) | Unavailable (fails closed at startup) | Yes | Yes (pointer only; keyboard input fails closed due to unknown focus) |
| Workspace Lens (`--workspace-lens`) | Yes | Yes | Unavailable | Unavailable (no workspace names) | Unavailable (no Space names) |
| Portal Window Lens (`--app-lens portal`, watch-only) | No (Wayland only) | Only if portal advertises `SOURCE_TYPE_WINDOW` (refused with `--ghost`) | Yes on GNOME/KDE (`SOURCE_TYPE_WINDOW` required; watch-only, irreversible) | No | No |
| Interactive window picker (`privacy pick` / **Pick window**) | Yes (X11 grabs) | Yes (`wlr-layer-shell` overlay; ghost preview canvas in GUI) | Unsupported fallback (portal lens + local `/proc` and `.desktop` list) | Not implemented (`unsupported`) | Not implemented (`unsupported`) |
| On-screen mask tools (**Draw on screen**, **Outline zones**) | Yes (with compositing manager) | Yes (`wlr-layer-shell`; hidden in `--ghost`) | Hidden on GNOME/KDE; `wlr-layer-shell` compositors such as Hyprland support them | Not implemented (hidden) | Not implemented (hidden) |
| Password-field & secret scanning (`a11y`, `confirm_on_password_field`) | Yes (AT-SPI2 `GetExtents(0)` screen coords) | Yes (AT-SPI2 `GetExtents(1)` + Sway `client_origin`; masking/scanning fail closed at startup in `--ghost` unless AT-SPI2 runs on ghost bus) | Unavailable (`mask_password_fields` and `redact_secret_patterns` fail closed at startup because Wayland needs window origins; `confirm_on_password_field` alone refuses keyboard commands at command time with `mask_source_unavailable`) | Unavailable (Linux-only: `mask_password_fields`/`redact_secret_patterns` fail closed at startup; `confirm_on_password_field` alone refuses keyboard commands at command time) | Unavailable (Linux-only: `mask_password_fields`/`redact_secret_patterns` fail closed at startup; `confirm_on_password_field` alone refuses keyboard commands at command time) |
| Screen-lock shield (`blank_on_screen_lock`) | Yes (`logind` + `ScreenSaver` D-Bus) | Yes (`logind` + `ScreenSaver` D-Bus) | Yes (`logind` + `ScreenSaver` D-Bus) | Unavailable (Linux-only; fails closed if enabled) | Unavailable (Linux-only; fails closed if enabled) |
| Required OS permissions / services | X11 `$DISPLAY`, XTEST, MIT-SHM/`GetImage`, EWMH WM; AT-SPI2 & `logind`/`ScreenSaver` for those shields | Matching `$SWAYSOCK`, ScreenCast portal + PipeWire, RemoteDesktop EIS / `ydotool` / `pf`, `wlr-layer-shell`; AT-SPI2 & `logind`/`ScreenSaver` for those shields | ScreenCast portal + PipeWire (`SOURCE_TYPE_WINDOW` for portal lens), RemoteDesktop EIS / `ydotool` | Interactive desktop, PerMonitorV2 DPI manifest (UIPI hides elevated process executables from unelevated callers) | **Screen Recording** (non-prompting preflight; required for capture and `CoreGraphicsWindowTracker`) and **Accessibility** (for input injection) |
| Automated CI verification | Full privacy-firewall E2E lab (`lab/container x11`) | Full privacy-firewall E2E lab on Sway (`lab/container wayland`); `lab/container ghost` and `lab/container fork` run separate ghost-isolation and confined-fork suites (`e2e::ghost`, `e2e::fork`), while ghost privacy isolation and takeover are covered by `opendyv-platform` tests (`ghost/privacy_tests.rs`) | GNOME lab checks `doctor`, XWayland overlay, mask-tool refusal, and picker fallback only (non-blocking); KDE & Hyprland unverified in CI | `Win32WindowTracker` unit + live `EnumWindows` tests + dry-run capture smoke (no live privacy-masking E2E) | `CoreGraphicsWindowTracker` unit tests + non-prompting denied-permission fail-closed check (live granted TCC flow unverified in CI) |

## Linux (Wayland and X11)

### Ghost desktops

Use `opendyv run --ghost` or `opendyv gui --ghost` to keep working on your
desktop while Skydive controls a separate Linux desktop. Install `sway` and
`dbus-daemon` on `PATH`. The ghost check in `opendyv doctor` looks for both
executables and reports whether it found `systemd-run`. It does not check
versions or start a compositor to test its capabilities.

```sh
opendyv doctor
opendyv gui --ghost --ghost-size 1280x720 --launch firefox
```

When you connect, opendyv starts headless Sway with a private session bus
and Xwayland disabled. It captures the ghost directly over
`wlr-screencopy`, so screen sharing needs neither PipeWire nor a portal
on your desktop. A private EIS bridge sends input to Sway's virtual
pointer and keyboard. Privacy window tracking binds strictly to the ghost's
own Sway IPC socket and private session bus (never host `$SWAYSOCK`,
`$DISPLAY`, or `$DBUS_SESSION_BUS_ADDRESS`) and fails closed without falling
back to host state if tracking is missing, stale, or disconnected. The
launcher shows the ghost after it applies app rules, region masks, the
lens and the curtain.

The preview in `opendyv gui --ghost` starts in watch mode.
Click **Take over** to pause agent input and drive the ghost with your
mouse and keyboard. Click inside the picture to focus a window, then
type using the ghost's US keyboard layout. **Esc** stops the session.
The curtain shortcut still works.

If the launcher loses focus or you raise the curtain, opendyv releases
your keys and mouse buttons and keeps the agent paused.
Click **Resume control** to keep driving or **Hand back** to let the
agent drive again.

Take-over requires live video of the full ghost desktop. Exit the lens
and close the window picker first. With `--dry-run`, the preview stays
in watch mode.

The default desktop is 1280x800 at scale 1. At the default 4 frames per
second and 1280-pixel width limit, H.264 Level 3.1 limits the stream to
1204x752. Use `--ghost-size 1280x720` for 1:1 video at those settings.
See the [launch options](cli.md#ghost-desktop-options) and
[which files a ghost can change](security.md#ghost-desktops).

#### Copy-on-write home directory

For `opendyv run --ghost --ghost-cow-home`, install Bubblewrap with
`bwrap --overlay` support and enable unprivileged user namespaces and
OverlayFS. Set `$HOME` to the absolute path of a directory you own,
with the ghost runtime directory outside it. All applications in the
ghost see each other's edits during the session. Let Skydive end the session
successfully to [review the edits in the terminal](cli.md#ghost-desktop-options).
Ending it yourself with `/quit`, `/exit` or Ctrl-C discards the edits.

The `Ghost home` check in `opendyv doctor` tries a temporary mount over
your home. Startup can still fail if the runtime filesystem cannot store
the overlay's upper and work directories. If the mount fails, opendyv
refuses to launch the applications. Regular desktops and shared-home
ghosts work without this mount.

#### Concurrent ghost desktops

Start `opendyv run --ghost` in a separate terminal for each desktop. Repeating
`--launch` on one command starts several applications on the same desktop.
Each ghost has its own headless Sway compositor, Wayland capture socket,
D-Bus session bus and preview buffer. Each accepts input through its own
EIS bridge unless you pass `--dry-run`.

Stopping one session leaves the others running. If a client exits on
`SIGKILL`, the next ghost you start under the same runtime root cleans up
the abandoned processes and directory. Live siblings keep streaming and
accepting input during [recovery](security.md#ghost-recovery).

The [isolation test](validation-lab.md#ghost-isolation) uses local mock
peers. We have not verified how many simultaneous sessions production
Skydive allows per account or how it counts them against rate limits.

#### Resource use per ghost

In the [first run reported in PR #357](https://github.com/OttoOps/opendyv/pull/357),
three Linux ghosts streamed 1280x720 H.264 video from headless Sway to
separate local mock peers. The debug build ran without audio or external
ICE servers. Before sending scripted input, the lab sampled all three
process trees 21 times at 100 ms intervals over the same 2.000 seconds.

| Ghost | User + system CPU time | Peak sampled RSS |
| --- | ---: | ---: |
| Red | 0.250 s | 117.88 MiB |
| Green | 0.240 s | 119.17 MiB |
| Blue | 0.270 s | 118.46 MiB |

Each row covers `opendyv`, its `sh` supervisor, `dbus-daemon`, `sway` and
the `opendyv-lab` target. The lab excludes the outer desktop and mock peers.
CPU time is the increase in user and system time between the first and last
samples. For each sample the lab sums the resident set sizes of the five
processes and reports the largest sum as peak sampled RSS. The sum can
count shared pages more than once, and the sampler can miss brief peaks.
This run establishes neither a memory budget nor a limit on ghost count.

### Display server detection

`opendyv` inspects `$XDG_SESSION_TYPE`, `$WAYLAND_DISPLAY` / `$WAYLAND_SOCKET`
(or an inherited Wayland connection), and `$DISPLAY`. When Wayland is detected,
`opendyv` does not silently fall back to rootless XWayland for screen capture.

### Window tracking

The [privacy firewall](security.md#privacy-firewall) needs to know where
windows are (see [Privacy capabilities by platform](#privacy-capabilities-by-platform)
for the full matrix across Linux, Windows and macOS). On Linux, opendyv reads
them from the X server on X11 and from the Sway IPC socket that `$SWAYSOCK`
names on Sway (verifying via `SO_PEERCRED` that the socket belongs to the same
process as the Wayland display). Both report each window's position, app,
title, process, focus and workspace. Sway leaves out menus, tooltips and
notifications (`popups_known = false`), so on Sway a protected window other
than `mask_self` protects its whole display while it is shown, and the
notification shield stops the session before it connects. `opendyv` has no
`WindowTracker` backend for GNOME, KDE Plasma, Hyprland, or other non-Sway
Wayland compositors, and never falls back to XWayland's X11 windows there; a
session whose rules need window tracking stops before it connects, while
region masks, spotlights, the curtain, `--app-lens portal` (watch-only) and
`--ghost` still work. `opendyv doctor` reports which source it found under
`privacy.window_tracking`.

### Screen capture

- **Wayland**: uses the XDG Desktop Portal `ScreenCast` interface and PipeWire.
  You need a session bus and a portal backend that supports monitor
  capture. GNOME can ask which monitor to share even with `--dry-run`.
  Choose the primary monitor. If capture fails to start, the client stops
  before it connects over WebRTC.
- **X11**: uses direct bounded X11 MIT-SHM with automatic `GetImage` fallback
  via `x11rb`.

### Annotations on the desktop

During a session on your own desktop, `opendyv run`, `gui` and `mcp` draw
Skydive's callouts, ink and shapes in a transparent window over the shared
display. The window never takes focus or input, so clicks and keystrokes go
to the windows beneath it. It draws the same pixels at the same places as the
video and the launcher preview. Ghost desktops never get one.

- **X11.** The window is a 32-bit ARGB override-redirect window with an
  empty SHAPE 1.1 input shape, shown while a compositing manager runs, as
  one does on most desktop environments. Without one there is no window,
  since the screen beneath would show through only as black.
- **Wayland.** The window is a `wlr-layer-shell` surface on the overlay
  layer with an empty input region, on compositors that offer the protocol,
  such as Sway, Hyprland and KDE Plasma.
- **GNOME Wayland.** GNOME offers no `wlr-layer-shell`, so the window is the
  X11 window above, opened on GNOME's XWayland over the XWayland output that
  shows the shared monitor. The session stays on Wayland, and input and
  capture still go through the portal.
- **Windows.** The window is a topmost layered Win32 window over the shared
  monitor, at its physical pixels, that passes clicks through and never
  activates. A service or an SSH session has no visible desktop, so it gets
  no window.

`opendyv doctor` reports whether your desktop can show the window as
`Screen overlay`, and in `--json` as `platform.desktop_annotations`, without
opening it.

While the window is on screen, the video carries it as captured, so each
drawing reaches Skydive once. Without a window, such as on an X11 desktop
with no compositing manager, the launcher preview and the video still show
the drawings. `--no-desktop-overlay` keeps the drawings off your screen.
macOS draws them only in the video and the preview so far. See
[ADR-0007](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0007-desktop-annotation-overlay.md)
and, for Windows,
[ADR-0027](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0027-windows-annotation-overlay.md).

The mask editor's [on-screen tools](cli.md#opendyv-gui), a zone selector
and a zone outline, use the same windows on X11 and on `wlr-layer-shell`
compositors. They are hidden on GNOME, even with XWayland, and on KDE
Plasma under Wayland, where opendyv can't keep its own window out of the
video. See
[ADR-0016](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0016-on-screen-mask-tools.md).

Each session logs the window's state once, and while the session runs
`opendyv gui` shows it as `Screen window` beside the annotation preview:

- `Opened a window over the shared display for annotations (x11)`,
  `(wlr-layer-shell)`, `(xwayland)` or `(win32)`: the window opened. A screen
  locker or another window above it can still hide the drawings.
- `Annotations stay off your screen (<why>); <where they show>`: no window
  opened, and `<why>` is `--no-desktop-overlay`, `ghost desktop`, or a fixed
  reason the window could not open. When the desktop lacks what the window
  needs, such as a compositing manager on X11, that reason is the one
  `opendyv doctor` gives for `Screen overlay`. `<where they show>` names what
  still shows the drawings: the shared video, and in `opendyv gui` the
  launcher preview.
- The same line with `(the window closed: <reason>)`: the window closed
  during the session, for example because the X11 compositing manager
  stopped, or the shared monitor moved or changed size. The session logs it
  once, and the video carries the drawings from then on.

None of these lines repeats for each drawing or frame. A command result such
as `ink -> ok=true (annotations changed)` means the session took the drawing,
and only the lines above say whether a window draws it on your screen.

When a newer release is out, the window also shows the
[update notice](cli.md#update-notices) as a card in the top-right corner
of the screen, outside `opendyv gui`, which shows
[its own banner](cli.md#updates-in-the-launcher).

#### GNOME Wayland

At a fractional scale GNOME gives one monitor three sizes. At 125%, a
3840x2160 monitor is 3072x1728 in the compositor's logical layout and
6144x3456 on XWayland, because XWayland scales its clients to the next
whole scale, 2. opendyv matches the shared monitor to its XWayland output by
connector name, checks that the XWayland on `$DISPLAY` belongs to the
compositor and that every output lines up at one scale, and opens the window
over the whole XWayland output. The drawings land where the video shows
them because the window spans the output that the portal captures.

The window follows XWayland's layout. When a monitor is added, removed,
moved or rescaled during a session, the window hides, checks the shared
monitor again about 200 ms later, and shows again wherever XWayland now
shows it. While the window is hidden, the video and the preview carry the
drawings, and if XWayland and GNOME still disagree on where the monitor is
after 2 seconds, the window closes for the rest of the session. A session stays bound to the
shared monitor's place, size and scale in GNOME's layout, so moving,
resizing or rescaling that monitor closes the window too. Mutter puts
override-redirect windows in GNOME Shell's top window group, so the window
draws above the top bar and hides in the overview and on the lock screen.

On GNOME 51 with one 3840x2160 monitor at 125%, a callout and a pen stroke
landed on the monitor where the video showed them, and a click on the
stroke reached the window beneath it without a focus change. The eraser and
a clear took the drawings off the screen and out of the video, a
half-transparent fill blended once in the decoded video, and nothing stayed
on screen after the session ended. In the video, a fill over the top bar
blended once over it and was gone in the overview. Locking the screen
stopped GNOME's screen sharing, which ends an opendyv session and closes
the window. A window kept open through a lock did not show on the lock
screen and came back after unlock.

There is no window when the session inherited its Wayland connection
through `WAYLAND_SOCKET`, when `$DISPLAY` is not set, or when the X server
on `$DISPLAY` is not GNOME's own XWayland. `opendyv doctor` names the
reason. See
[ADR-0009](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0009-gnome-xwayland-overlay.md).

### X11 input

X11 input uses the XTEST extension through `enigo` and `libxdo`. To opt
into [Perfuncted](perfuncted.md), put `pf` 2.3.0 or later in the 2.x
series on `PATH` and set `OPENDYV_INPUT_BACKEND=perfuncted`. This backend
uses XTEST for pointer commands and `pf` for keyboard commands. Persistent
holds are unavailable on X11 with Perfuncted.

### Wayland input backends

Wayland compositors do not let ordinary clients inject input, so `opendyv`
picks the first of these that the session supports, without showing any
prompt while it checks:

1. **Perfuncted**, when `OPENDYV_INPUT_BACKEND=perfuncted` is set.
   This requires wlroots virtual input and one unscaled output. See
   [Perfuncted input backend](perfuncted.md).
2. **XDG Desktop Portal `RemoteDesktop` with EIS** (`linux_wayland_portal`),
   when `$LIBEI_SOCKET` names a reachable EIS socket (a relative name is
   resolved under `$XDG_RUNTIME_DIR`), or when the session bus offers the
   `RemoteDesktop` portal at version 2 or later with pointer and keyboard
   devices.
3. **`ydotool`** (`linux_ydotool`), when a `ydotoold` socket answers and a
   `ydotool` 1.x on `PATH` supports `mousemove --absolute` and `--wheel`. The
   socket is `$YDOTOOL_SOCKET` when that is set, otherwise the first reachable
   of `$XDG_RUNTIME_DIR/.ydotool_socket` and `/tmp/.ydotool_socket`.
4. **None** (`unavailable`). Capture still works, but every input command
   fails with an error, and `opendyv doctor` says how to enable a backend.

`--dry-run` never initializes any of these.

#### Portal and EIS

This is the primary Wayland path and needs no special privileges. When
`$LIBEI_SOCKET` is reachable, `opendyv` connects to it directly and shows no
prompt. Otherwise, when it sets up input for a session or an `opendyv exec`
command, it opens a `RemoteDesktop` portal session, and the compositor asks
you to allow remote control of the desktop. If you deny or cancel that prompt,
input fails; `opendyv` never falls back to `ydotool` to get around your
answer. It switches to `ydotool` at that point only when the portal turns out
to be unusable (the session bus cannot be reached, or the portal is missing,
too old, or does not support the request) and a `ydotoold` socket is
reachable.

With EIS, text goes through the server's text interface when it offers one.
Otherwise `opendyv` types through the keymap the server provides, so text
follows your keyboard layout, and uses a US QWERTY map only when the server
provides none. Absolute pointer moves need one EIS absolute pointer whose
advertised region matches the selected display exactly, or, when none matches
exactly, one whose region covers it; when no device qualifies, or more than
one does, they fail with an error. When the pointer or display layout changes
during a session, absolute moves fail until you restart the session, which
maps the outputs again.

#### `ydotool`

`ydotool` drives a virtual device through `/dev/uinput`, so `ydotoold` needs
access to it. It is a best-effort fallback with limits that `opendyv` enforces
rather than guessing:

- Text must be printable ASCII, tab, or newline, and cannot be typed while
  Shift is held. A shifted key cannot be held directly; hold `shift`
  separately.
- Absolute coordinates on a scaled display whose logical origin is not `0,0`
  are rejected, because they would land on the wrong monitor. Use the portal
  backend on mixed-DPI layouts.
- The cursor position cannot be read back.
- Normal `ydotool` commands have a 5-second base timeout plus `ydotool`'s
  built-in per-event delay (12 ms per key event, 25 ms per button edge, 40 ms
  per typed character), and `opendyv` reports its output when a call fails.
- Releasing held keys and buttons batches contiguous compatible events in LIFO
  order under a 3-second cleanup budget (1-second base step timeout plus
  per-event delay) and retries failed releases at most once while keeping
  unresolved holds tracked until confirmed released.

## Windows

- **Window tracking**: Win32 (`win32`), using `EnumWindows`, `DwmGetWindowAttribute`
  (`DWMWA_EXTENDED_FRAME_BOUNDS` with `GetWindowRect` fallback and `DWMWA_CLOAKED`
  filtering), `GetWindowThreadProcessId`, `QueryFullProcessImageNameW` (basename
  only, resolving UWP child windows under `ApplicationFrameHost.exe`),
  `GetForegroundWindow`, and `WindowFromPoint`.
- **Screen capture**: GDI via `xcap`.
- **Input injection**: Win32 `SendInput` via `enigo`.
- **Microphone and playback**: WASAPI via `cpal`.

Use the [Windows x64 ZIP](getting-started.md#windows-zip) or
[build with MSVC](getting-started.md#windows). The executable declares
per-monitor DPI awareness so capture, input, and window tracking all use the
same physical virtual desktop coordinates on scaled and multi-monitor displays.

### Windows window tracking behavior and limits

`opendyv doctor` reports `win32` under `privacy.window_tracking`. Rules match
on executable basename (for example `KeePassXC.exe`) and window title; Win32
class names are used internally to classify dialogs, popups, tooltips, docks,
and desktop surfaces rather than as `wm_class` matchers. Cloaked windows
(suspended UWP frames and windows on other virtual desktops) are excluded from
visible geometry, and windows are never assumed opaque so translucent or
rounded surfaces never punch holes in masks beneath them.

- **Focus and fail-closed behavior**: keyboard focus comes from
  `GetForegroundWindow()` resolved to its top-level root window. When
  `GetForegroundWindow()` returns null (such as on a UAC Secure Desktop, lock
  screen, or mid-switch transition) or references an unlisted window, the
  tracker reports focus as unknown so focus-dependent gates fail closed. If
  `EnumWindows` or display discovery fails, the reading fails closed instead
  of returning an empty snapshot.
- **UIPI and elevated windows**: an unelevated `opendyv` process still sees
  elevated window bounds and titles, while `QueryFullProcessImageNameW` can
  fail with access denied under UIPI, leaving `executable` unset for those
  windows.
- **Virtual desktops, notifications, and Linux-only shields**: Windows does not
  expose virtual desktop names (`--workspace-lens` is unavailable) or a single
  standard window type for every toast notification; use region masks if you
  need to cover custom or localized notification areas. Interactive
  click-to-target `opendyv privacy pick` is not yet implemented on Windows
  (returns `unsupported`). Password-field masking (`mask_password_fields`),
  secret scanning (`redact_secret_patterns`), and `blank_on_screen_lock` are
  currently Linux-only and fail closed at startup if enabled on Windows;
  `--confirm-on-password-field` alone does not stop startup and instead refuses
  keyboard commands at command time with `mask_source_unavailable`.

CI builds and tests `Win32WindowTracker` on `windows-latest` (including
synthetic conversion/matching fixtures, live `EnumWindows`/`WindowFromPoint`
and `privacy status`/`list` checks), and starts the CLI on a disposable Windows
desktop to stream H.264 to a local mock peer with audio and input disabled. The
same run draws annotations over a synthetic app and compares screenshots of the
desktop with the decoded video: before and after each clear and shutdown, with
clicks and keys sent through the window, under a region mask, over a moving and
a minimized App Lens, and with the window lost or turned off. It has one
monitor, so a second monitor and mixed scale factors remain manual checks. The
release job extracts the ZIP and checks the version, `doctor --json` and a
dry-run pointer command.

For an interactive native desktop check (not covered by hosted CI), use a
disposable account with no private windows open. Run `.\opendyv.exe doctor` and
compare the reported monitors and `privacy.window_tracking` with Windows
display settings. Check a single display, then a pair with different scale
factors, and verify app rules against both standard Win32 and UWP apps (plus
an elevated window if you test UIPI behavior). On a test desktop where moving
the pointer is safe, run `.\opendyv.exe exec "move 100,100"` and check its
position on the primary monitor. Repeat after changing the primary display.
Check microphone input and playback separately using the
[mock peer](mock-server.md) with a headset.

### Windows desktop switches and UAC

On a visible window station, `opendyv` checks whether its thread desktop is
still the active input desktop through `GetUserObjectInformationW` with
`UOI_IO`. If that query fails, it falls back to `OpenInputDesktop` and compares
desktop names via `UOI_NAME`. When Windows switches away from the session
desktop, such as during a UAC Secure Desktop prompt or lock screen, `opendyv`
pauses both normal `xcap` capture and layered GDI `CAPTUREBLT` capture, drops
queued or mid-switch frames, rejects remote input with a desktop-paused error
without calling `SendInput`, and pauses the Win32 annotation overlay instead of
closing it. Unrelated capture errors on the active desktop continue to stop the
session. Manual `/curtain`, region masks, and App Lens state stay unchanged
across the pause. When the original desktop returns, `opendyv` releases
pre-pause held keys or mouse buttons on the restored desktop, resumes video with
a fresh IDR keyframe, rejects queued pre-pause commands without replay, and
accepts new commands once focus and video settle. If the session is stopped
while switched away from the session desktop, `opendyv` exits promptly without
sending input into the inactive desktop and logs a warning when held keys or
buttons could not be released during teardown.

Hosted `windows-latest` CI verifies the live desktop probe and cross-platform
transition regression tests, and it does not trigger an interactive UAC Secure
Desktop switch. Run the
[Windows 11 UAC desktop-switch smoke checklist](validation-lab.md#windows-11-uac-desktop-switch-smoke-checklist)
on an interactive Windows 11 desktop to test the live Secure Desktop path.

## macOS

- **Window tracking**: CoreGraphics (`core_graphics`), using
  `CGWindowListCopyWindowInfo` (`kCGWindowListOptionOnScreenOnly |
  kCGWindowListExcludeDesktopElements`), reading owner name and PID, logical
  Quartz bounds, window layer, and bundle identifier / executable basename
  lookup (`NSRunningApplication` and `proc_pidpath`).
- **Screen capture**: CoreGraphics via `xcap`.
- **Input injection**: CoreGraphics / Accessibility via `enigo`.
- **Audio probe**: CoreAudio via `cpal`.

Live desktop use on macOS still needs verification. In **System Settings >
Privacy & Security**, grant **Screen Recording** for capture and window
tracking, **Accessibility** for input and **Microphone** for voice input.
Check which permissions macOS requests for your terminal or `opendyv` binary.

### macOS window tracking behavior and limits

`opendyv doctor` reports `core_graphics` under `privacy.window_tracking`.
Window bounds use Quartz global logical points (origin at the primary display's
top-left corner), matching `CGDisplayBounds`, `xcap` capture, and `enigo`
input. Rules match on Bundle ID (for example `com.1password.1password`),
executable basename, and window title. All on-screen Quartz layers - including
menus, popups, dialogs, and Notification Center banners - are enumerated, and
windows are never assumed opaque.

- **Screen Recording permission (fail-closed, non-prompting)**: macOS strips
  `kCGWindowName` (window titles) from other processes' windows when Screen
  Recording is not granted, which would silently bypass title-based rules such
  as private browsing detection. `opendyv` checks permission non-interactively
  with `CGPreflightScreenCaptureAccess()` without triggering a system prompt.
  When permission is absent - or when `CGWindowListCopyWindowInfo` returns no
  window list - tracking reports `unavailable` and fails closed. Enable
  **Screen & System Audio Recording** in **System Settings > Privacy &
  Security** and restart the terminal or `opendyv`.
- **Unknown keyboard focus**: `CGWindowListCopyWindowInfo` does not report
  which window holds keyboard focus. The tracker therefore reports
  `focus_known = false`, so focus-dependent input gates
  (`--confirm-on-app-switch`, `--confirm-on-terminal-type`), focus-following
  reveals, and keyboard input under window-tracked rules or App Lens stay
  unavailable and fail closed rather than guessing from stacking order.
- **Active Space only, parentless sheets/panels, and Linux-only shields**:
  `kCGWindowListOptionOnScreenOnly` reports only on-screen windows on the
  active Space; minimized windows and windows on other Spaces are omitted, and
  Space names are not reported (`--workspace-lens` is unavailable). Because
  `CGWindowListCopyWindowInfo` does not report parent-window links
  (`transient_for`), firm protections on a window (such as a title-denied
  private browsing window) fail closed across all same-PID windows - including
  normal-level sheets, modal panels, and floating utility windows - without
  relaxing allowlist rules. Interactive click-to-target `opendyv privacy pick`
  is not yet implemented on macOS (returns `unsupported`). Password-field
  masking (`mask_password_fields`), secret scanning (`redact_secret_patterns`),
  and `blank_on_screen_lock` are currently Linux-only and fail closed at
  startup if enabled on macOS; `--confirm-on-password-field` alone does not
  stop startup and instead refuses keyboard commands at command time with
  `mask_source_unavailable`.

CI checks macOS arm64 on `macos-15` on every push to `main` and on pull
requests whose diff can behave differently on macOS
([ADR-0005](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0005-macos-ci-scope.md)).
Hosted macOS CI compiles and tests `CoreGraphicsWindowTracker` with synthetic
conversion/matching fixtures and verifies the non-prompting Screen Recording
fail-closed path; live visual masking with Screen Recording granted requires an
interactive macOS desktop test in an isolated account.

Each release also has a `.tar.gz` archive for `aarch64-apple-darwin`, built
on `macos-15` and listed in `SHA256SUMS` with build provenance. The release
workflow runs the binary's `--version`. The download has carried a Developer
ID signature and Apple notarization since v0.28.0. The last release with an
Intel archive is v0.43.2; CI no longer builds for Intel Macs. The
[Code signing policy](code-signing.md#macos-releases) covers
the entitlement, how to check a download, and how permission grants carry
across updates.
[Install a release](getting-started.md#macos-archive) covers the download.
