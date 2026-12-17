# 0009. Draw annotations on GNOME Wayland through an XWayland window

Date: 2026-12-17

Status: Proposed

Supersedes the clause of [ADR-0007](0007-desktop-annotation-overlay.md)
that gives GNOME Wayland no window. The rest of ADR-0007 stands.

## Context

Issue #241 asks for Skydive's callouts and ink on the local screen of a
GNOME Wayland desktop at a fractional scale, which is the default Ubuntu
desktop. ADR-0007 left GNOME without a window because Mutter offers no
`zwlr_layer_shell_v1`, so the drawings reached only the video and the
launcher preview.

GNOME 51 runs a rootless XWayland beside its Wayland session and
composites its windows into the same stage as Wayland windows. On the
GNOME 51 desktop this was built on, Mutter owns `_NET_WM_CM_S0` on
XWayland, and the server has SHAPE 1.1 and a 32-bit ARGB visual. Mutter's
compositor puts override-redirect windows in GNOME Shell's top window group,
above normal X11 and Wayland windows and above the top bar. GNOME Shell's
layout code hides that group while the lock screen or the overview is up,
because their session modes show no windows. Everything ADR-0007's X11
window needs is there.

XWayland does not share the compositor's coordinates at a fractional scale.
With XWayland's native scaling at 125%, a monitor that the compositor lays
out at 3072x1728 logical pixels shows 3840x2160 screen pixels and covers
6144x3456 XWayland pixels, since XWayland uses the next whole scale, 2.
None of those sizes can be derived from another, and an X window placed by
the logical or screen numbers lands in the wrong place.

## Decision

When the compositor has no `wlr-layer-shell`, `DesktopOverlay` opens the
X11 window of ADR-0007 on XWayland, over the rectangle of the XWayland
output that shows the Wayland output the session is bound to, and reports
the `xwayland` backend. XWayland is used for drawing only. The process
keeps its Wayland session type, the portal geometry checks stay as they
are, and input and capture stay on the Wayland portal.

`display::xwayland_output` finds that rectangle, and it refuses to name one
unless all of these hold:

- **Server identity.** The X server advertises the `XWAYLAND` extension,
  and the peer of the X socket, read with `SO_PEERCRED`, is the Wayland
  compositor's peer process or its direct child, running as the same user.
  A TCP display or a socket without credentials gives `Unrelated`. An
  inherited `WAYLAND_SOCKET` gives `InheritedConnection`, since its peer
  cannot be tied to `$DISPLAY`. On GNOME 51 Mutter creates the X sockets
  and hands them to Xwayland with `-listenfd`, so both peers are
  `gnome-shell`. The overlay, `opendyv doctor` and `display::xwayland_output`
  check that peer as soon as the socket connects, before the X11 setup
  request carries any Xauthority entry.
- **Output identity.** Outputs match only by protocol name,
  `wl_output.name` or else `xdg_output.name`. A description, a make and
  model, or a `Wayland-<id>` label gives `Unnamed`. Names must be unique on
  each side and the two sets of names equal, or the result is `Ambiguous`
  or `Mismatch`, and a bound output whose name XWayland lacks gives
  `Missing`.
- **Layout.** XWayland rectangles come from the active CRTCs of connected
  outputs, read under one RandR `config_timestamp` with
  `GetScreenResourcesCurrent`, `GetOutputInfo` and `GetCrtcInfo` and
  checked against the timestamps again afterwards. `GetMonitors` is never
  read, because `xrandr --setmonitor` can move a monitor entry. Each CRTC
  must carry exactly one output, and one uniform scale must take every
  logical rectangle, origin and size, onto its XWayland rectangle, checked
  by exact integer cross-multiplication.
- **Consistency.** The compositor's outputs are read before and after the
  RandR snapshot and must be identical, the peer included, or the result is
  `Changed`.

The overlay runs that check on the X connection it then draws with, so the
window always goes to the server that passed. The window maps the picture
onto the whole XWayland rectangle by extent fraction, as the video and the
preview map it onto theirs, and never derives one coordinate space from
another.

XWayland follows the compositor's outputs through its own Wayland
connection, so RandR can trail a change, and no X client can fence that.
The window therefore listens for RandR screen, CRTC and output changes on
its X connection and for `wl_output` globals coming, going and sending
`done` on a Wayland connection of its own, and it starts both watches
before the first check. At the first change it unmaps the window, hands
the drawings back to the capturer as a close does in ADR-0007, and checks
again 200 ms after that first event. When the check passes, it moves or
resizes the window to the new rectangle and shows it again. When the check
fails, the window stays unmapped and it checks again every 200 ms. If the
check still fails 2 seconds after the first failure, it closes the window.
The capturer stops counting a hidden window 250 ms after it hid, however
long the overlay thread then waits on a check. The check keeps the session's binding
to the shared monitor's logical place, size and scale, so the window
follows changes elsewhere in XWayland's layout, such as a new XWayland
scale, and closes when the shared monitor itself moves, resizes or
rescales.

Lock and restacking need nothing of the window's own, since GNOME Shell
hides the top window group on the lock screen and keeps override-redirect
windows above normal windows. Among X11 windows the window restacks as
ADR-0007 describes. Losing either connection or the compositing manager's
selection closes the window. Every round of X requests has a 3-second
deadline, on X11 desktops too, so a stalled X server closes the window and
never wedges the overlay thread.

The window sends the X server only pixels that are drawn now or were drawn
since the server last cleared the window, because the server paints the
window's transparent background wherever it clears it. `opendyv doctor`
reports `available (xwayland)` when the check passes for the primary
display, and the reason otherwise.

## Consequences

- An XWayland rectangle at 125% holds 2.56 times the pixels of the screen it
  shows, and the window's memory and transfer grow with it. Measured with a
  release build on the 6144x3456 output, opening the window took 31 to
  44 ms and sent no pixels, a translucent fill over half the output took 60
  to 115 ms to draw and 21 to 35 ms to send its 46 MB, and the process
  peaked near 100 MB of resident memory, most of it the full-size sheet.
- On the physical desktop, with one 3840x2160 monitor at 125%, a callout
  and a pen stroke landed where the video showed them. A click on the
  stroke reached the window beneath it without a focus change, and erase
  and clear worked on screen. The portal's video carried the window's
  pixels while the capturer painted none, so a half-transparent fill
  blended once in the decoded video. Nothing stayed on screen after the
  session ended.
- The drawings follow GNOME's stacking, checked on the same desktop. They
  cover the top bar, and they leave the screen and the video while the
  overview is up, because the capturer still counts the window as showing
  them. Locking the screen stops GNOME's screen cast, which ends the session
  and closes the window. A window kept open through a lock stays off the
  lock screen and comes back after unlock.
- Any output change takes the drawings off the screen until a check passes,
  about 200 ms when the layout settles at once, so plugging in another
  monitor makes them blink. The capturer paints them into the video from
  250 ms after the window hides, however long the check takes. Moving,
  resizing or rescaling the shared monitor, or a change that never settles,
  closes the window for the rest of the session.
- A session with an inherited Wayland connection, or whose `$DISPLAY` is
  not this compositor's XWayland, gets no window and logs why. The video and
  the preview still show the drawings.
- The GNOME lab session of ADR-0008 starts its overlay before it sets
  Xwayland's `DISPLAY`, so it still sees the refusal, and annotation pixels
  on GNOME remain a lab gap.
