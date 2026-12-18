# AGENTS.md

## Contributing and PR workflow

Follow [.github/CONTRIBUTING.md](.github/CONTRIBUTING.md) as the source of truth
for contributor, signoff, release, and pull request rules.

- **Issue required for every PR.** Every pull request (including small fixes and
  documentation changes) must reference an existing, triaged issue in
  `OttoOps/opendyv` outside HTML comments and code blocks (`Closes #N`,
  `Fixes #N`, or `Refs #N`) and carry `--trailer "Github-Issue:#N"` on every
  commit. Do not open drive-by pull requests without an issue. Only automated
  `ottoops-release-bot` (`release-plz`) and `dependabot` pull requests are
  exempt.
- **Check work in progress and claim before coding.** Before starting work on an
  issue, check its assignees, labels (`ready`, `claimed`, `needs-info`,
  `blocked`, `blocked: external`), comments, and existing open pull requests
  (both draft and ready for review). Comment on the issue to claim it before
  coding, and optionally open a linked draft pull request early so maintainers
  and automation do not duplicate work.
- **Discuss core changes first.** Discuss the approach in the issue before
  implementing substantial features or changes to `opendyv-protocol`,
  `opendyv-auth`, `opendyv-transceiver`, `opendyv-platform`, or `opendyv-app`.
- **DCO signoff and linear history.** Every human-authored commit needs a
  `Signed-off-by` trailer matching its author (`git commit -s`). A human must
  review the work and authorize their own DCO signoff; an agent must never add
  or forge someone else's signoff without authorization. Pull requests land via
  **Rebase and merge**, so keep commits linear, standalone, and formatted with
  Conventional Commits (imperative subject of 50 characters or less).
- **Agent-opened pull requests.** Automated agent pull requests must follow the
  `ottoops-agents[bot]` submission sequence in
  [.github/CONTRIBUTING.md](.github/CONTRIBUTING.md#agent-opened-pull-requests)
  (App-routed `gh pr create` with preflight `viewer` check and post-create
  author verification).
- **Validation.** Run the checks listed under `## Agent workflow` before opening
  a pull request (plus `lab/container x11` and `lab/container wayland` when
  changing Linux capture, input, or lab code; for docs-only changes, verify
  examples and links).

## Agent workflow

- Tracker: `github-issues`
- Merge method: `rebase`
- In-progress label: `claimed`
- Checks: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `actionlint` (when changing workflows), `bash .github/scripts/test_ai_review_gate.sh`, `python3 -B -m unittest discover -s .github/scripts -p 'test_*.py'`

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
