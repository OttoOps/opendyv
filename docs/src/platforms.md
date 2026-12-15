# Platform support

`opendyv-platform` abstracts display discovery, screen capture, H.264 Annex-B
encoding (OpenH264 constrained baseline Level 3.1 matching
`profile-level-id=42e01f`), input injection, and audio device probing across
Linux, Windows, and macOS.

Run `opendyv doctor` on your machine to see the detected display server,
coordinate space, input backend, monitors, and actionable platform notes.

## Linux (Wayland and X11)

### Display server detection

`opendyv` inspects `$XDG_SESSION_TYPE`, `$WAYLAND_DISPLAY` / `$WAYLAND_SOCKET`
(or an inherited Wayland connection), and `$DISPLAY`. When Wayland is detected,
`opendyv` does not silently fall back to rootless XWayland for screen capture.

### Screen capture

- **Wayland**: uses the XDG Desktop Portal `ScreenCast` interface and PipeWire.
  Desktop compositors such as GNOME prompt once per session for screen-sharing
  consent and stream live frames over PipeWire until teardown.
- **X11**: uses direct bounded X11 MIT-SHM with automatic `GetImage` fallback
  via `x11rb`.

### X11 input

X11 input uses XTest through `enigo`. Set `OPENDYV_INPUT_BACKEND=perfuncted` to
use the [Perfuncted backend](perfuncted.md) instead.

### Wayland input backends

Wayland compositors do not let ordinary clients inject input, so `opendyv`
picks the first of these that the session supports, without showing any
prompt while it checks:

1. **Perfuncted**, when `OPENDYV_INPUT_BACKEND=perfuncted` is set. See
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
`opendyv` sets up input for a session, or for an `opendyv exec` command, the
compositor asks you to allow remote control of the desktop. If you deny or cancel that prompt, input fails for the session;
`opendyv` never falls back to `ydotool` to get around your answer. It uses
`ydotool` instead only when the portal is too old to offer `ConnectToEIS` and a
`ydotoold` socket is reachable.

With EIS, `opendyv` types through the keymap the compositor's EIS server
provides, so text follows your keyboard layout; it uses a US QWERTY map only
when the server provides none. Absolute pointer moves need exactly one EIS
absolute pointer whose advertised region covers the selected display, and fail
with an error otherwise. When the pointer or display layout changes during a
session, absolute moves fail until you restart the session, which maps the
outputs again.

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
- Each `ydotool` call has a 5-second timeout, and `opendyv` reports its output
  when it fails.

## Windows

- **Screen capture**: DXGI via `xcap`.
- **Input injection**: Win32 `SendInput` via `enigo`.
- **Audio probe**: WASAPI via `cpal`.

Build with the MSVC Rust toolchain (`cargo build --release`). CI does not build
Windows during Linux bring-up
([#15](https://github.com/OttoOps/opendyv/issues/15)).

## macOS

- **Screen capture**: CoreGraphics via `xcap`.
- **Input injection**: CoreGraphics / Accessibility via `enigo`.
- **Audio probe**: CoreAudio via `cpal`.

Grant **Screen Recording** and **Accessibility** permissions to your terminal
or `opendyv` binary in **System Settings > Privacy & Security** before running
a live capture or input session. CI does not build macOS during Linux bring-up
([#15](https://github.com/OttoOps/opendyv/issues/15)).
