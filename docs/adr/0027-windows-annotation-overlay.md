# 0027. Draw annotations on Windows through a layered window

Date: 2026-12-23

Status: Proposed

Supersedes the clause of [ADR-0007](0007-desktop-annotation-overlay.md)
that gives Windows video and preview drawing only. The rest of ADR-0007
stands, and macOS still has no window.

## Context

Issue #403 asks for Skydive's callouts and ink on the shared Windows
display. ADR-0007 left Windows out, but built the window behind a `Surface`
trait. `Sheet` renders the picture, and `OverlayLink` tells the capturer when
the window shows it, so that only one of them draws.

The capturer reads a Windows monitor through `xcap`, which copies it from
the desktop window's device context with `BitBlt` and `SRCCOPY`. Windows
documents `CAPTUREBLT` as the flag that includes layered windows, and that
copy lacks it. The flag can make the mouse cursor flicker.

On the Windows Server 2025 CI runner, a plain `SRCCOPY` copy of the screen
held the overlay window too. We found no documentation that promises this for
other Windows versions. The `windows_desktop` tests log it on every run.

## Decision

`DesktopOverlay` opens a `win32` surface on Windows, in `run`, `gui` and
`mcp`, unless `--no-desktop-overlay` is passed.

- **Window.** It is a popup with `WS_EX_LAYERED`, `WS_EX_TRANSPARENT`,
  `WS_EX_NOACTIVATE`, `WS_EX_TOOLWINDOW` and `WS_EX_TOPMOST`. Clicks go to the
  window beneath, the focus stays where it is, and the window has no taskbar
  button. The `NonRudeHWND` property tells the shell that a window the size of
  the display is not a full-screen app.
- **Pixels.** `UpdateLayeredWindowIndirect` takes the premultiplied `Sheet`
  from a 32-bit bitmap, with the changed rectangle, so Windows blends each
  drawing with its own alpha.
- **Place.** The window covers the physical rectangle of the monitor that
  display discovery named. The monitor's handle, device name and rectangle are
  compared on every tick, and a change closes the window, since the drawings
  would land in the wrong place.
- **App Lens.** The drawings follow the lens's rectangle. While the lens is
  paused, because its window was minimized, closed or left the display, the
  window shows no drawings, which would otherwise point at whatever is under
  them. The Linux windows still leave them at their last place.
- **Order.** It raises itself when it draws and when another window comes to
  the foreground, never on a timer.
- **Availability.** A process whose window station is not visible, such as a
  service or an SSH session, gets no window. `opendyv doctor` reports the same
  check.
- **Capture.** While the window shows a drawing or the update notice, the
  capturer copies the monitor itself, with `SRCCOPY | CAPTUREBLT`, so the
  video holds the window. At all other times it captures through `xcap` as
  before, which keeps the cursor steady in a session without drawings.

The window stays in screen captures. `WDA_EXCLUDEFROMCAPTURE` would keep it out
of the video and let the capturer paint as before, but also out of the
user's own screenshots and recordings, and no test could then compare the
desktop with the video. The capturer skips its own painting while the window
shows, as ADR-0007 describes, and paints again once it is gone.

The on-screen mask tools of [ADR-0016](0016-on-screen-mask-tools.md) stay
on Linux.

## Consequences

- The mouse cursor can flicker on the local screen while drawings show. If
  plain copies prove to hold the window on every Windows version we support,
  the flag and its separate copy can go.
- The `windows_desktop` tests compare the composited desktop with the decoded
  video on every CI run, so a drawing that is missing or drawn twice in the
  video fails there.
- An always-on-top window that opens without taking the foreground can cover
  drawings until the next drawing or foreground change.
- A monitor that moves or changes size during a session ends the window for
  that session, and the video carries the drawings from then on.
- CI has one monitor at one scale factor, so other layouts need a manual check.
