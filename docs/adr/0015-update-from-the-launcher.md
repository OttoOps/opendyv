# 0015. Update from the launcher

Date: 2026-12-17

Status: Proposed

## Context

Issue #292 asks the GUI to show the update notice with Update and Dismiss
controls. [ADR-0014](0014-update-notice-on-the-overlay-and-mcp.md) keeps
the overlay card out of `opendyv gui` and leaves the launcher to show its
own notice. [ADR-0012](0012-cached-update-check.md) shows the notice from
a saved answer and starts a check from the CLI notice only when stderr is
a terminal, so a launcher opened from a desktop entry starts none.

`opendyv update` waits on the network and on `gh`, and it replaces the
binary that is running. The launcher draws on the window's thread, so a
slow call there freezes the window.

The launcher is on the shared screen. X11 root and portal captures
record it, and a live session's remote input can click its buttons unless
`--mask-self` keeps input off them.

## Decision

- The launcher draws a banner above its header while the saved answer
  names a newer release that the user has not dismissed. It starts a
  background check when it opens, as the MCP server does.
- Like the overlay card, the banner reads the saved answer and the
  dismissal every 2 seconds, and at once after a dismissal in the same
  process. The launcher's sessions still show no card, so the user sees
  one notice at a time.
- Dismiss writes the same `update-dismissed.json` as
  `opendyv update --dismiss`, so a dismissal anywhere hides the notice
  everywhere.
- Update runs the install path of the `opendyv_update` MCP tool on its
  own thread. opendyv verifies and replaces a standalone binary, and the
  banner then says to restart opendyv, with the result of the provenance
  check. The install dismisses the notice for the installed release, so
  the banner keeps the restart line itself until the launcher exits.
- A managed installation gets its package manager's instructions in place
  of the Update button. They show at once when the saved answer names the
  package manager, and otherwise after Update looks the installation up.
- The install path refuses a Microsoft Store package with the Store's
  instruction, though such a package shows no banner.
- Cancel and closing the launcher interrupt the update at the points where
  a signal interrupts `opendyv update`. The launcher waits for the update to
  stop before it exits, so opendyv removes the scratch files and the binary
  is either the old one or the new one.
- Update is off while a session runs, because the session's remote input
  can click the launcher. Dismiss stays on, since a remote click there only
  hides the notice.

## Consequences

- A user has to disconnect to update from the launcher.
- A launcher left open for days starts no check after it opens. It shows
  releases that checks from other commands save.
- While a session shares the screen, the banner is part of the video, like
  the rest of the launcher.
- Closing the launcher during an update waits for any step that a signal
  cannot interrupt, such as extracting and hashing the archive, to finish.
