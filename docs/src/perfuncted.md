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
- Before each X11 pointer dispatch to `pf`, `opendyv` re-reads the RandR layout
  and the output's active CRTC. It stops before dispatching if the selected
  output is gone, has a different output ID or name, has moved, has been
  resized or rescaled, or no longer scans out the selected rectangle.
- A two-axis scroll dispatches each axis separately, so a layout change between
  axes can leave the first axis applied.
- Persistent X11 holds return an error; use an atomic drag or hotkey instead.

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
