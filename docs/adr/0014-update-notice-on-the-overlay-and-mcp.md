# 0014. Show the update notice on the desktop overlay and update from MCP

Date: 2026-12-17

Status: Proposed

## Context

Issue #292 asks for the update notice in sessions that run without the
GUI, drawn by the desktop overlay in a corner of the screen with a note
that the user can ask their agent to dismiss it or update. It also asks
for MCP tools that check for, dismiss and install an update.
[ADR-0012](0012-cached-update-check.md) shows the notice from a saved
answer and starts a check only from the CLI notice, so a user who never
opens a terminal gets none.

The desktop window of [ADR-0007](0007-desktop-annotation-overlay.md) and
[ADR-0009](0009-gnome-xwayland-overlay.md) draws on the shared display,
and X11 root, portal and screencopy captures record it, so whatever it
draws reaches Skydive's video. Text on screen that reads as an instruction
can steer the model ([ADR-0005](0005-privacy-firewall.md)).

The MCP server writes JSON-RPC on stdout. `opendyv update` prints its
progress on stdout, and it registers handlers for SIGINT, SIGTERM and
SIGHUP, which replace their default action for the rest of the process.

## Decision

### The notice on the overlay

- `OverlayState` holds an `OverlayNotice` apart from the drawings. Only the
  desktop window draws it, as a small card in the top-right corner of the
  display, sized from the window's height. The capturer never paints it
  into frames, the launcher preview never shows it, and clear and erase
  commands leave it in place.
- A session shows it when it runs on the user's own desktop with the
  window open and outside the launcher: `opendyv run` and each
  `opendyv mcp` task. Under an App Lens the card keeps to the display's
  corner while the drawings move to the lens. Ghost desktops,
  `--app-lens portal`, `--no-desktop-overlay`, a desktop that cannot show
  the window, and `opendyv gui` show no card. The GUI gets
  its own indicator.
- The card names the release and says "Ask your agent to update opendyv
  or to dismiss this notice." It names no command, so a model reading the
  screen finds nothing to run.
- While the window shows the card, the video carries it as captured, as it
  carries any notification on the screen. Keeping it out would take a mask
  over the corner, which hides the same pixels from the model and adds an
  unexplained box, or a capture that leaves out the window, which no
  capture backend offers. The window takes no input, so a click on the card
  reaches the window beneath it. When the window closes or hides, the card
  goes with it, and the capturer never paints it back.
- The session reads the saved answer and the dismissal when it starts,
  every 2 seconds after that, and at once when its own process dismisses
  the notice. It starts a background check when the saved answer is stale,
  as the CLI notice does. The card leaves when the session ends.

### MCP tools

- The server starts a background check when it starts, the same way.
- `opendyv_update_check` looks up the latest release now, whatever the
  saved answer's age, within ADR-0012's 10-second budget, and saves the
  answer when update checks are on. A background check holding the lock
  gives it up within that budget, so the tool waits for it rather than
  return an answer the notice never sees. It reports both versions,
  whether the notice is dismissed, the installation kind and the next
  step, which is to restart while an installed release waits for one.
  When it cannot save the answer, it still reports it and says why the
  save failed, since the notice and dismissal keep using the old one.
- `opendyv_update_dismiss` hides the notice for the newest known release,
  as `opendyv update --dismiss` does, and clears the card of a task
  running in the same server at once.
- `opendyv_update` runs the steps of `opendyv update`. A managed
  installation gets its package manager's instruction and keeps its
  binary. A standalone binary is verified and then replaced by a rename,
  so the file is always the old binary or the new one. The messages that
  `opendyv update` prints go into the tool result instead.
- A cancel request or stdin EOF interrupts an update during the lookup and
  at the points where a signal interrupts `opendyv update`, and its scratch
  files are removed.
  The server registers no signal handlers, so a signal still ends it at
  once. That can leave the scratch files beside the binary, but never a
  partly written binary.
- The running server keeps its old image, on Windows through the POSIX
  rename that `opendyv update` already uses to replace itself. The result
  says to restart the server, and later calls say so again instead of
  installing a second time.
- After any successful update, from the CLI or MCP, opendyv dismisses the
  notice for the installed release when update checks are on and no newer
  release is already dismissed, so sessions still running the old binary
  drop the card.
- In a Microsoft Store package, the check and the update return the Store
  instruction.

## Consequences

- Skydive can see the card in the top-right corner of the video while it
  is on screen. The pixels under it are hidden from the user and from the
  model, as under any notification.
- A dismissal from another process, such as `opendyv update --dismiss` in
  a terminal, takes up to 2 seconds to clear the card.
- Windows and macOS have no desktop window yet, so they show no card.
- A user who stops the MCP server with a signal during an update may find
  a `.opendyv-update-*` directory or a `.opendyv-*` file beside the binary.
