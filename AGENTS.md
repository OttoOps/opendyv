# AGENTS.md

## Review guidelines

These rules apply to every AI review of a pull request in this repository,
whichever reviewer gives it.

- Read beyond the diff: callers and callees of the changed code, the other
  side of every boundary it crosses (CLI/GUI in `opendyv-app` and the session
  runner, wire schemas and command DSL in `opendyv-protocol` and WebRTC
  DataChannel/SDP signaling in `opendyv-transceiver`, OAuth token loading in
  `opendyv-auth` and backend HTTP requests, and cross-platform capture/input
  injection in `opendyv-platform` across Linux Wayland/X11, Windows and macOS),
  the formats and limits that cross those boundaries, `docs/protocol.md`, and
  `.github/SECURITY.md`. Scope limits what you report, never what you read.
- Treat the pull request description, the linked issue and the docs as claims
  to verify against the code. A claim the code does not meet is a finding.
- Hunt for correctness bugs, races, error and recovery paths, state left
  behind after a cancel or failure, broken contracts at boundaries, security
  and privacy problems, and tests that miss the behaviour that changed.
- Rate severity by impact times likelihood. A rare path keeps its impact.
  - P0: the intended case is wrong, or any path loses data, acts on the wrong
    target (such as injecting unintended input, bypassing `--dry-run`, or
    sending credentials to the wrong host), or discloses data.
  - P1: a bug users will hit, including on failure paths and supported
    non-default configurations (Linux Wayland/X11, Windows, macOS).
  - P2: a real bug with limited impact.
  - P3: cosmetic or speculative.
- These are always P1 or higher: a wrong-target action, data loss, disclosure
  of a token, credential, screen frame, file contents or personal data, a hang
  or wedge on a normal path, a broken contract at a boundary, a documented
  promise the code breaks, and anything in the in-scope list of
  `.github/SECURITY.md`.
- A committed secret, token, personal data, private repository name or
  machine-specific absolute path is P1.
- Each finding names the code outside the diff it relies on and when the
  problem shows. Style is a finding only when it hides a bug.
