# Security policy

## Supported code

opendyv is a prototype with no tagged releases yet. We investigate
suspected vulnerabilities in the current `main` branch. Include the commit you
tested so we can identify the affected code.

There is no maintained release series or backport commitment. When releases
exist, this section will name the versions that receive security fixes.

## Report a vulnerability privately

Use [GitHub private vulnerability reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
Do not open a public issue or pull request with exploit details or live
credentials. The maintainer, `potto007`, reviews reports through the private
advisory and may invite the people needed to investigate or fix the problem.

Include what you know:

- The affected crate or component and the commit you tested.
- The configuration, access and other prerequisites: your OS, display server
  (Wayland, X11, Windows, macOS), and CLI flags used (with secrets removed).
- The security impact and the steps to reproduce.
- A minimal proof that uses made-up tokens and synthetic payloads.
- Any mitigation you have found.

Remove OAuth tokens, JWTs, `~/.codex/auth.json` contents,
`$OPENDYV_ACCESS_TOKEN`, machine-specific absolute paths, screenshots with
private data, and personal data from attachments and from any script or log
you paste. Test only on systems you control or have permission to assess.

If details have already been posted publicly, link that post in the private
report and avoid adding further exploit detail there.

## Scope

Reports about these components belong here:

- `opendyv-auth`: how the client reads, refreshes, and sends OAuth tokens from
  `$OPENDYV_ACCESS_TOKEN`, `~/.codex/auth.json`, and `codex app-server`.
- `opendyv-transceiver`: the WebRTC peer connection, SDP signaling client, and
  DataChannel event handling.
- `opendyv-protocol`: deserialization and DSL parsing of untrusted server
  events and desktop/ink commands.
- `opendyv-platform`: screen capture, H.264 encoding, input injection
  (`enigo` / `ydotool`), `--dry-run` enforcement, and overlay state.
- `opendyv-app`: CLI argument handling, live session runner, and GUI launcher.

In scope, for example:

- An OAuth access token, refresh token, or account credential leaking through
  logs, error messages, telemetry, or requests sent to an unintended host.
- A crafted DataChannel message or DSL command bypassing `--dry-run` or
  triggering command injection (for example through `ydotool` argument
  handling).
- A crafted server message causing an out-of-bounds panic, memory corruption,
  or unbounded resource exhaustion in protocol parsing or frame encoding.
- Screen capture or audio capture continuing after session shutdown.

Out of scope here:

- Faults in OpenAI Skydive's backend services or the macOS `Skydive.app`
  client itself. Report those through OpenAI's security program. Report them
  here too if `opendyv`'s handling creates or worsens the exposure.
- Faults in the `codex` CLI itself, unless `opendyv`'s integration makes them
  worse.
- Other local processes running as the same OS user (which share the same
  desktop session and `~/.codex/auth.json` trust boundary).
- Deliberately granting input-control permissions to a live Skydive session
  without `--dry-run`.

Ordinary bugs, usage questions, and feature requests belong in
[GitHub Issues](https://github.com/OttoOps/opendyv/issues).
Conduct concerns follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Triage and disclosure

The maintainer reviews reports, asks for missing details, and coordinates
fixes and disclosure with the reporter through the private advisory. Timing
depends on severity and maintainer availability. There is no guaranteed
acknowledgement or fix deadline, and no bug bounty.

For a confirmed issue, we aim to publish an advisory alongside a fix or a
useful mitigation, naming the affected commits or versions and the fix.
Reporters are credited when they want to be. Keep exploit details and
proposed fixes in the private advisory while we coordinate publication.
