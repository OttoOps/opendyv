# 0016. Keep the on-screen mask tools out of the video with screen guards

Date: 2026-12-17

Status: Proposed

Builds on the desktop overlay of
[ADR-0007](0007-desktop-annotation-overlay.md) and the policy state of
[ADR-0005](0005-privacy-firewall.md).

## Context

The mask editor draws zones on a snapshot or a blank canvas. A user who
wants to mask a window on the live desktop has to guess where it sits. The
editor can draw over the desktop instead: a selector that dims the display
while the user drags, and an outline that shows where each zone is.

Both are windows on the shared display, so capture sees them. The model
must not see the selector or the outline, and must not be able to end a
selection with injected input. The overlay of ADR-0007 is meant to be seen
in the video, so its rules don't apply. Neither X11 nor Wayland lets a
client keep its own window out of another client's screen capture.

## Decision

Mask the tools' own pixels with **screen guards**. A guard is an Exclude
area that the masker and the input gate apply on top of the enforced
policy. Guards live in a `ScreenGuards` registry outside the policy, so
adding one bumps no revision, saves nothing and leaves undo alone. The
launcher shares one registry with every handle it builds, so a session
that starts while a tool is open honours the tool's guards.

A guard holds from the moment it is taken until a fixed linger after it is
released, and the masker judges it over the span from a frame's source
time to now. A frame that was captured while the tool was on screen stays
masked even if it reaches the encoder after the tool closed. The registry
keeps the 64 guards that ended last, areas and all, for frames that reach
the masker late, such as a PipeWire buffer that capture reuses on a still
screen. Of older guards it keeps only the span they covered on each
display, and masks a frame whose pixels date from within it whole. A
new guard raises the protect epoch, so the next frame is an IDR.

- The selector takes a guard over the whole display before its window
  opens and releases it after the window closes. That guard also refuses
  all input, keyboard included, so injected Esc or clicks can't drive or
  end the selection. A finished selection becomes a `RegionMask` through
  the editor's own path, so it gets the same session or save choice,
  revision bump, IDR and input refusal as a canvas drag.
- The outline draws an exclusion's border just inside it and a
  spotlight's just outside it, so each line lies where the video is
  masked anyway. Each line is still guarded before it is drawn and
  released only after a present without it, plus the linger, so an edit
  that shrinks or removes a zone can't expose the old line.

Draw the tools only where opendyv controls the window: X11 with a
compositing manager, and Wayland compositors with `wlr-layer-shell` that
are not KDE Plasma. GNOME offers no layer shell, and Mutter refuses
keyboard and pointer grabs from XWayland clients by default, so the
XWayland window of [ADR-0009](0009-gnome-xwayland-overlay.md) can't hold
the selector's input. KDE Plasma offers a layer shell but is not a
wlroots compositor, and no lab session checks the tools there, so they
fail closed. On those desktops, and in ghost sessions, the editor hides
both tools and says why.

## Consequences

While the selector is open the model sees a fully masked display and
every command it sends is refused, for up to two minutes.

Guards cover sessions in the launcher process that shares the registry.
A separate `opendyv run` on the same display doesn't see them and would
capture the tools.

The lab smoke on X11 and Sway drives both tools with real input and checks
that the reference capture shows them while no streamed frame does. The
GNOME session checks that the tools are refused with and without
XWayland.
