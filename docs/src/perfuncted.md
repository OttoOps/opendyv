# Perfuncted input backend

On Linux, `opendyv` includes an opt-in input backend backed by the Perfuncted
2.3.x CLI (`pf`). With `pf` on `PATH`, set `OPENDYV_INPUT_BACKEND=perfuncted`
for `opendyv run` or `opendyv exec`. `opendyv doctor` reports the selection.
Without that variable, `opendyv` keeps its default input backend selection.

```sh
OPENDYV_INPUT_BACKEND=perfuncted opendyv exec --dry-run 'move 0.5,0.5'
```

## Supported actions

The backend supports:

- pointer moves,
- single, double, and triple clicks with coordinates,
- left-button drags (and middle- and right-button drags on Perfuncted 2.3.1+),
- in-place clicks (Perfuncted 2.3.1+),
- scrolling on X11,
- literal typing,
- key presses and atomic hotkeys.

`opendyv` strips `OPENDYV_ACCESS_TOKEN` and `OPENDYV_ACCOUNT_ID` from the
environment before spawning `pf`. Perfuncted requires a session without
writable `/dev/uinput`. `opendyv` reports backend errors directly without
silently switching to another backend, and `--dry-run` bypasses input
initialization and never launches `pf`.

## X11 behavior

- Supports Perfuncted 2.3.0 and verifies relative destinations in X11 root
  pixels.
- Perfuncted 2.3.1 adds middle- and right-button drags and in-place clicks.
- Scrolling and in-place clicks require a single unscaled output and a pointer
  inside that output. Coordinate-based input uses an unscaled selected display.
- For pointer commands, `opendyv` grabs the X server, verifies the RandR layout
  and active CRTC, and sends XTest events over the same connection. Keyboard
  commands still use `pf`.
- If the initial check finds a changed output identity, position, size, scale
  or scanout, or an active or frozen pointer grab, the command sends no input.
  A positioned click or drag can move the pointer before a later check stops
  the button press.
- Scrolls run vertically first, then horizontally, up to 120 ticks per axis.
  Each tick requires unchanged topology and a pointer inside the output.
  Long scrolls release the server between batches so other clients can run.
  Before resuming, `opendyv` grabs the server again and repeats the output
  and pointer checks. Each batch has a two-second I/O deadline. To allow
  for repeated checks, the whole scroll gets the longer of 20 seconds or
  two seconds plus 250 ms per requested tick across both axes. A cancellation,
  layout change or timeout stops further scrolling. Completed ticks remain
  in effect.
- Persistent X11 holds return an error; use an atomic drag or hotkey instead.

The server grab serializes requests from ordinary X11 clients such as
`xrandr`. Hardware input, hotplug events, clients exempt from server grabs
and passive grabs activated by a button press can still affect delivery.

## Wayland behavior

- Requires Perfuncted 2.3.1 or later in the 2.x series and a compositor with
  the wlroots virtual pointer and virtual keyboard protocols.
- Tested on Sway with one unscaled output at the origin. GNOME and KDE portal
  input, scaled outputs, and multiple Wayland outputs are outside this
  backend's supported configuration.
- Relative moves use native logical units and are subject to compositor
  constraints and edge clamping. Display-wide cursor readback is unavailable on
  Sway.
- `opendyv` rejects Wayland scroll requests because the published CLI can exit
  before the compositor observes the scroll frame.
- Keyboard holds (`hold shift` and other supported keys) use a local Perfuncted
  input script scoped to the `opendyv` session. `release` releases every key
  owned by that script. Pointer commands can run while keys are held. Text
  containing an opening brace or control characters requires releasing keys
  first. Mouse button holds return an error; use an atomic drag instead.

## Running the native regression suite

To run the Linux native Perfuncted regression test, install `Xvfb`, `xauth`,
`xdpyinfo`, `xev`, `xdotool`, `sway`, `wev`, and GNU `stdbuf`. Run as an
unprivileged user and set `OPENDYV_TEST_PF_230` and `OPENDYV_TEST_PF_231` to
the absolute paths of the two published `pf` binaries in separate directories:

```sh
cargo test --locked -p opendyv-app --test perfuncted_native published_perfuncted -- --ignored --nocapture
```
