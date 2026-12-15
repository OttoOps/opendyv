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

- **Wayland**: uses the XDG Desktop Portal `ScreenCast` interface and PipeWire
  (`wayland-pipewire`). Desktop compositors such as GNOME prompt once per
  session for screen-sharing consent and stream live frames over PipeWire until
  teardown.
- **X11**: uses direct bounded X11 MIT-SHM with automatic `GetImage` fallback
  via `x11rb`.

### Input injection

- **X11**: uses XTest directly through `enigo`.
- **Wayland**: auto-detects `ydotool` (backed by `/dev/uinput`) when available;
  start `ydotoold` with `/dev/uinput` access on compositors that restrict
  Wayland virtual input protocols. Otherwise falls back to `enigo`.
- **Opt-in Perfuncted backend**: set `OPENDYV_INPUT_BACKEND=perfuncted` on
  Linux X11 or supported wlroots Wayland compositors; see
  [Perfuncted input backend](perfuncted.md).

## Windows

- **Screen capture**: DXGI via `xcap`.
- **Input injection**: Win32 `SendInput` via `enigo`.
- **Audio probe**: WASAPI via `cpal`.

Build directly with the MSVC Rust toolchain (`cargo build --release`).

## macOS

- **Screen capture**: CoreGraphics via `xcap`.
- **Input injection**: CoreGraphics / Accessibility via `enigo`.
- **Audio probe**: CoreAudio via `cpal`.

Grant **Screen Recording** and **Accessibility** permissions to your terminal
or `opendyv` binary in **System Settings > Privacy & Security** before running
a live capture or input session.
