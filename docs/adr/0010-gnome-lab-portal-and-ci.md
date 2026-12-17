# 0010. Drive GNOME's screen cast and remote desktop through a lab portal backend, and run the GNOME lab in CI

Date: 2026-12-17

Status: Proposed

## Context

Issue #242 asks the GNOME lab session of [ADR-0008](0008-gnome-lab-session.md)
to check annotations end to end. The compiled client has to share the screen
and drive input on GNOME at 125%, and the overlay window of
[ADR-0009](0009-gnome-xwayland-overlay.md) has to be checked on the screen and
in the shared video separately. A run where the overlay is missing has to fail
the desktop check even though every ink command succeeds.

On GNOME the client reaches the screen and input only through
`xdg-desktop-portal`, which hands `ScreenCast` and `RemoteDesktop` to
`xdg-desktop-portal-gnome`. That backend asks for consent in a dialog on every
session, because the client asks the portal not to remember the choice. A
headless run would have to click through those dialogs, and their layout
changes between releases. Behind the dialogs, the backend calls Mutter's own
`org.gnome.Mutter.ScreenCast` and `org.gnome.Mutter.RemoteDesktop`, which
answer any caller on the session bus.

ADR-0008 kept the GNOME session out of CI. Its image is Ubuntu 26.10 and is
not published, so a change that breaks the session shows only when someone
runs `lab/container gnome`, and a CI run that passes says nothing about GNOME.

## Decision

The lab supplies its own portal backend, `gnome/portal.js`, a GJS service on
the private session bus that owns `org.freedesktop.impl.portal.desktop.opendyvlab`.
It implements `org.freedesktop.impl.portal.ScreenCast` and
`org.freedesktop.impl.portal.RemoteDesktop` with no dialog:

- `ScreenCast.Start` records the lab's virtual monitor through
  `RecordMonitor` on a Mutter screen cast session and returns its PipeWire
  node with the position and size Mutter gives the stream.
- `RemoteDesktop.Start` starts a Mutter remote desktop session, and
  `ConnectToEIS` hands the client the EIS socket that Mutter opens for it.
- Closing a portal session stops the Mutter session behind it, and the
  backend logs every session it creates and closes.

The real `xdg-desktop-portal` frontend sits in front of it. The runner points
`XDG_DESKTOP_PORTAL_DIR` at a directory that holds only the backend's
`.portal` file and a `gnome-portals.conf` that picks it for both interfaces.
The client therefore goes through the same frontend, Request and Session
objects, and PipeWire remote as on a GNOME desktop, and only the consent step
differs.

The GNOME session joins CI as its own job, `lab smoke GNOME`, that builds the
Ubuntu 26.10 image and runs `lab/container gnome`. It runs whenever the
ordinary lab smoke runs, and shows as skipped when it does not. The required
`check` job does not depend on it, so a failure is visible on the pull request
without blocking the merge.

## Consequences

- The runner now asks for the overlay both before and after it sets
  Xwayland's `DISPLAY`. The first request must refuse for lack of
  `wlr-layer-shell`, and the second must open the `xwayland` window. This
  closes the lab gap that the last consequence of ADR-0009 names.
- The lab checks GNOME's portal capture, Mutter's EIS input and the XWayland
  overlay together at 125%, so a click on a drawing has to land on the native
  Wayland window beneath it at the logical position the client mapped. It
  does not check `xdg-desktop-portal-gnome` or its dialogs; the native Ubuntu
  checklist still covers consent.
- Mutter could restrict who may call its screen cast and remote desktop
  APIs, as GNOME Shell does for `Shell.Screenshot`. The backend would then
  have to own one of the names Mutter trusts, as the runner does for the
  screenshot.
- The GNOME job adds a cold image build and a separate Cargo build to every
  CI run that touches code. Its Cargo output is cached under
  `lab-cache/target-gnome`, keyed by the image's inputs.
- A failing GNOME job does not stop a merge. Reviewers have to read the job,
  and a change that knowingly leaves it red needs its own issue.
