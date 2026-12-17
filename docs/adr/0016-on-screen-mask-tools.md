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

Share guards with every other opendyv process of the user through files
in `$XDG_RUNTIME_DIR/opendyv-screen-guards`, a directory opendyv creates
with mode 0700 and refuses unless the user owns it and no one else can
read it. Each registry writes its guards to its own file, named for its
process id and start time, by writing a temporary file and renaming it.
Times are `CLOCK_MONOTONIC`, which every process on the machine shares.
Each registry reads the other files whenever the masker or the input gate
asks what is guarded, so a separate `opendyv run` on the same display
masks and refuses what the launcher's tools guard.

- A guard is taken only once its file is written. When it can't be, or
  there is no private runtime directory, taking it fails and the tool
  doesn't open. A session with `$XDG_RUNTIME_DIR` set that can't open the
  shared directory, as when it is not private, treats every display as
  guarded and tries again on each read.
- A file of a live process that can't be read or parsed, or a directory
  that is missing, no longer private or can't be listed, guards every
  display whole and refuses all input until it is readable again. So does
  a missing file of a live process the reader has read before, until it is
  back. Each registry checks twice per linger, in a thread of its own, and
  writes its file again when it is gone or its last write failed,
  recreating the directory, so a release always reaches the others.
- A process that died, or whose id now names a later process, holds its
  guards until the linger after a reader first saw it gone. Once twice
  the linger has passed, the reader adds the span its guards covered to
  its own file's spans of forgotten guards, and only then removes the
  dead file, so every reader keeps masking late frames from that span.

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

Every frame and every input command reads the shared directory, which
holds one small file per opendyv process that has drawn a tool.

Guards reach only processes that see the same `$XDG_RUNTIME_DIR` and the
same process ids, so a session in another user account, a container or a
sandbox with its own runtime directory doesn't honour them. Off Linux the
registry stays in the process, as the tools don't run there.

The lab smoke on X11 and Sway drives both tools with real input and checks
that the reference capture shows them while no streamed frame does. The
stream there holds its own registry, so it sees the tools' guards only
through the shared directory. The
GNOME session checks that the tools are refused with and without
XWayland.
