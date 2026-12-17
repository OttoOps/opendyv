# 0007. Draw annotations on the desktop from the session, and leave them out of video painting while shown

Date: 2026-12-16

Status: Proposed

## Context

Issue #216 asks for Skydive's callouts and ink on the Linux screen of the
person sharing it. Earlier parts of #216 paint `OverlayState` into each
captured frame before encoding, through `Annotations` in
`crates/opendyv-platform/src/overlay/raster.rs`, and draw it in the
launcher preview through `paint_preview` in `crates/opendyv-app/src/gui.rs`.
Neither reaches the local screen, and `opendyv run` and `opendyv mcp` have no
window at all.

eframe and winit, which the launcher uses, cannot make an X11 window with an
empty input shape or a `wlr-layer-shell` surface, and the CLI has no event
loop to host one. A window that the screen capture records also puts its
drawings into the video, on top of the capturer's own painting.

## Decision

`opendyv-platform` owns the window as `DesktopOverlay`, with its own thread
and its own connection to the display server, written against `x11rb` and
`wayland-client`, which the crate already uses for capture. The session
runner starts it for every session on the user's own desktop, in `run`,
`gui` and `mcp`, unless `--no-desktop-overlay` is passed. Ghost desktops
never get one, since nobody watches them locally.

- X11 gets a 32-bit ARGB override-redirect window over the display, with an
  empty input shape, only while a compositing manager owns
  `_NET_WM_CM_S<n>`. The window checks that selection on every tick and
  closes once its owner releases it or goes away, because an uncomposited
  ARGB window shows its transparent pixels as black.
  A window shaped to the drawn pixels instead would need one rectangle per
  dithered pixel for a translucent fill, tens of thousands for a highlight,
  which stalls the X server and with it the screen capture. It raises itself
  when it draws and when a window managed by the window manager maps,
  unmaps or restacks, but never above a viewable override-redirect window
  that covers the display, such as a screen locker, and never on a timer.
  When it opens while such a window is up, it stacks itself beneath it.
- Wayland gets a `zwlr_layer_surface_v1` on the overlay layer of the display's
  output, found by the `wl_output` global that display discovery reports and
  then by name, anchored to all edges, with an empty input region, no
  keyboard interactivity and exclusive zone `-1`. It reuses the inherited
  `WAYLAND_SOCKET` connection when discovery adopted one.
- Anything else, GNOME Wayland and X11 without a compositing manager
  included, gets no window. The runner logs the reason and sends it to the
  launcher log, and the session goes on.

The window renders through the same `Layer` raster as the capturer, into a
transparent premultiplied `Sheet` the size of the display, with the picture
size the capturer publishes through an `OverlayLink`. Drawing pixels and
display fractions therefore land on the same screen pixels in the window,
the preview and the video.

X11 root captures and Wayland portal and screencopy captures record overlay
windows. While the window is on screen, `H264ScreenCapturer` skips its own
painting, so each drawing reaches the video once, as the window shows it.
The capturer reads the window's state before and after it takes each frame,
and skips painting if either read says the window shows. A frame that the
window has not caught up with yet can lack the newest drawing.

When the window fails, the capturer paints again 250 ms after the window is
gone. If the window was showing drawings, it skips frames the source
delivered before the last moment the window was seen up with them, since a
PipeWire stream hands back its last frame until the screen changes. A frame
delivered after that moment can still hold the drawings, so until a frame
comes without them, the capturer looks for the drawings' opaque pixels in
each frame and leaves a frame that already shows every one of them as
captured. The source delivers frames in the order it takes them, so once one
lacks the drawings, every later one does too, and the checks stop. They also
stop after one second, since a desktop that happens to match the drawings'
opaque pixels would otherwise keep every drawing out of the video. Drawings
with no opaque pixel, such as a translucent veil, give the check nothing to
compare, and a compositor that scales the window by a fraction can blur the
pixels it compares. In both cases the capturer paints the frame, because
drawings shown twice for a frame or two do less harm than drawings missing
from the video until the screen next changes.

## Consequences

- The video shows what the local screen shows, so on X11 an
  override-redirect window such as a menu or a notification can cover
  drawings, for the model too, until the next drawing or restack raises the
  overlay, and a screen locker keeps them covered.
- With ADR-0005, protected rectangles are masked after capture, so masks
  cover the window's pixels as they would cover painted annotations.
- `--dry-run` is unchanged, since the window only draws and injects no input.
- Windows and macOS keep video and preview drawing only. A native overlay
  there would reuse `Sheet` and `OverlayLink` behind the same `Surface`
  trait.
