# CLI and GUI

Run `opendyv --help` to list the subcommands. For the options on a
specific command, run it with `--help`, as in `opendyv update --help`.

## Subcommands

### `opendyv update`

For a Windows MSIX installation, use **Microsoft Store > Library**.
Both `update` and `upgrade`, including `--check`, exit with code 1 without
contacting GitHub or modifying the installation. The following behavior
applies to other installations.

`opendyv update` and its alias `opendyv upgrade` compare the installed
version with the latest stable release. If a newer release is available,
opendyv updates a standalone binary or tells you how to update a managed
installation. It never downgrades unless you ask it to.

- `--check` prints both versions without inspecting or locking the
  installation. It reads the release's `SHA256SUMS` to find the archive
  for your platform, even if you installed a package. It never downloads
  the archive or runs `gh`.
- `--version <vX.Y.Z>` selects a stable version and skips the latest
  release lookup. You can omit the `v`, but the version must have three
  numbers without leading zeros, prerelease labels or build metadata.
  Selecting an older version requests a downgrade. To check first, run
  `opendyv update --check --version v0.15.0`.
- `--dismiss` hides the [update notice](#update-notices) for the newest
  release opendyv knows about, without contacting GitHub. The notice
  comes back when a newer release is out.

| Exit code | `opendyv update --check` | `opendyv update` |
| --- | --- | --- |
| `0` | You're current, ahead of the latest stable release, or already on the requested version. | opendyv found no change necessary, installed the release or printed package manager instructions. |
| `10` | A newer release or a requested downgrade is available. | Unused. |
| `1` | The lookup failed, the platform is unsupported, or the release lacks a valid checksum for its archive. | The release lookup, installation checks, download, verification or replacement failed. |
| `2` | Invalid command line, including a malformed version. | Same as `--check`. |

#### Update notices

When a newer stable release is out, opendyv prints a notice on stderr. It
appears after the output of `opendyv --version` and `opendyv --help`, and
at the start of other commands. The notice names both versions and tells
you to run `opendyv update` or, for a managed installation, which package
manager to use.

opendyv prints the notice only when stderr is a terminal, so scripts that
read `opendyv --version` see no change. `opendyv mcp`,
`opendyv doctor --json`, `opendyv privacy status --json`,
`opendyv privacy list --json`, `opendyv update` and the help of a subcommand
never print it.

opendyv reads the notice from a saved answer, so no command waits for the
network. When the answer is more than a day old, the command starts a
background `opendyv` process that asks GitHub, or `OPENDYV_RELEASES_URL`,
for the latest stable release and saves it for the next command. The
process also saves how the binary was installed, so that the notice can
name the package manager. Only one check runs at a time, and it gives up
after 10 seconds. After a failed check, opendyv waits an hour before it
tries again. `opendyv mcp`, [the launcher](#updates-in-the-launcher) and
every session that shows the screen notice below start the same check, so
you get notices without a terminal.

On Linux and Windows, a session on your own desktop that opens the
[annotation window](platforms.md#annotations-on-the-desktop) shows the
notice there too, as a small card in the top-right corner of the screen:
`opendyv <version> is available`, with "Ask your agent to update opendyv
or to dismiss this notice." under it. `opendyv run` and each
`opendyv mcp` task show it, and under an [App Lens](#app-lens) it stays
in the screen's corner. Ghost desktops, `--app-lens portal`,
`--no-desktop-overlay` and `opendyv gui` don't. The launcher shows
[its own banner](#updates-in-the-launcher) instead. The window takes no
input, so clicks on the card reach the window beneath it. Like the
drawings, the card is part of the screen the session shares, so Skydive
can see it. opendyv never paints it into the video when the window is not
showing it. The card goes away
within 2 seconds of a dismissal from another process, and at once when
the MCP server that runs the task dismisses it. See
[ADR-0014](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0014-update-notice-on-the-overlay-and-mcp.md).

opendyv keeps these files in its config directory, next to
`preferences.json`. The directory is `$XDG_CONFIG_HOME/opendyv` on Linux,
`~/Library/Application Support/opendyv` on macOS and
`%APPDATA%\opendyv\config` on Windows, unless you set
`OPENDYV_CONFIG_DIR` to an absolute path.

- `update-check.json` holds the latest release, the releases URL it came
  from, when opendyv last checked, and the path and installation type of
  the binary that checked. opendyv ignores it after you change
  `OPENDYV_RELEASES_URL`.
- `update-dismissed.json` holds the release whose notice you hid with
  `opendyv update --dismiss`, the MCP `opendyv_update_dismiss` tool or the
  launcher's **Dismiss**. A
  newer release shows the notice again. After an update, opendyv records
  the release it installed here, unless you already dismissed a newer one,
  so sessions still running the old binary stop showing the notice.
- `update-check.lock` keeps a second check from starting while one runs.

Set `OPENDYV_NO_UPDATE_CHECK=1` to turn off the notice and the check.
Both are also off when `CI` is set, and in Microsoft Store packages,
which update through the Store. opendyv treats either variable as unset
when it is empty, `0` or `false`.

#### Package managers and source builds

When opendyv detects a managed installation and the version needs to
change, it prints instructions and leaves the binary in place. Use the
original installer or package manager. For a Cargo build, rebuild from
source. opendyv treats system paths such as `/usr/local/bin` as managed.
On a managed installation, `update` skips the archive lookup unless you
pass `--check`. Neither command checks your package manager's repositories.

#### Standalone updates

For a standalone [archive installation](getting-started.md#manual-install),
opendyv locks the installation before looking up the release. On Linux and
macOS, you must own the binary and its directory and be able to write to
both, and neither can be writable by other users. On Linux, either one can
be writable by its group only if that group is your user private group,
meaning your primary group with no other members and no other account using
it as a primary group. opendyv can confirm that only when
`/etc/nsswitch.conf` lists nothing but `files` and `systemd` for `passwd`,
`group` and any `initgroups` line. With `systemd` listed, the group ID must
also be 60000 or lower, outside the ranges systemd gives its own accounts.
`/run/systemd/userdb` can then hold only GDM's service and systemd's own
services other than systemd-homed's, and the userdb drop-in directories,
such as `/etc/userdb`, must hold no records. If GDM's service is registered
there, opendyv also asks GDM whether any greeter account uses the group, and
the update stops if GDM doesn't answer. On a system opendyv can't confirm,
such as one using `sss` or `ldap`, remove the group write permission
instead. opendyv refuses setuid, setgid and hard-linked binaries, and on
Linux it also refuses a binary or directory with an extended access ACL.
Each refusal names the path and the check that failed, and if opendyv can't
lock the installation or preserve its permissions, the update stops.

1. opendyv downloads the matching archive and checks its SHA-256 digest
   against the release's `SHA256SUMS`.
2. If `gh` is signed in to github.com, opendyv runs `gh attestation verify`
   on the archive for `OttoOps/opendyv`. If `gh` is missing or confirms
   you're signed out, opendyv prints why it skipped this check and
   continues. The update stops if `gh` is broken, reports an unknown
   version or one older than 2.49.0, can't determine your sign-in status
   or fails to verify the attestation.
3. opendyv hashes the extracted binary, then runs it with `--version`.
   The output must match the target version exactly. opendyv checks the
   staged copy against that hash before replacing the installed binary.

opendyv checks that the installation path still points to the same file,
then replaces it with an atomic rename in the same directory. If the
update fails or stops before the rename, the previous binary stays in
place. opendyv keeps no backup after the rename.

### `opendyv doctor`

Reports your OS, architecture, display server, monitor geometry and scale, coordinate
space, input backend and audio devices. It checks local sign-in without
refreshing credentials or contacting Skydive. It reports whether an account
ID is present and omits its value. Use `opendyv probe` to check live access.

With `--json`, inspect `platform`, `auth`, `readiness`, `ghost` and `privacy`.
A successful report can still show degraded or unavailable capture, input,
audio or authentication. On Linux, `platform.linux` includes X11, portal and
PipeWire probes. The audio inventory is passive and an idle portal can report
pending activation. The `platform.input_backend` values are `enigo`,
`linux_wayland_portal`, `linux_ydotool`, `linux_perfuncted`, `unavailable`
and `dry_run`. See [Platform support](platforms.md).

`Ghost tools` reports the checks for `--ghost`. `Ghost home` reports the
separate mount check for `--ghost-cow-home`. In JSON, read `ghost.check`
and `ghost.cow_home` for each check's status, summary and remediation.
Neither check changes `readiness.overall`.

`privacy` reports the privacy preferences file that sessions enforce
through the [privacy firewall](security.md#privacy-firewall). The
`privacy` fields never change `readiness`.

- `privacy.preferences.path`: `preferences.json` in the opendyv config
  directory, which is `$XDG_CONFIG_HOME/opendyv` on Linux,
  `~/Library/Application Support/opendyv` on macOS and
  `%APPDATA%\opendyv\config` on Windows, or in `OPENDYV_CONFIG_DIR` when
  that is set to an absolute path. On Windows the file takes the
  directory's permissions, so point `OPENDYV_CONFIG_DIR` only at a
  directory other accounts cannot read.
- `privacy.preferences.status`: `missing` when there is no file and the
  defaults apply, `loaded`, or `error` when the file cannot be used, with
  the reason in `privacy.preferences.error`, which can quote the file,
  including rule and region IDs. A file that cannot be read or
  parsed, uses a newer schema or has a field this build does not know is
  an error, and opendyv does not fall back to the defaults for it. On Linux
  and macOS, so is a file or directory that another user owns or that its
  group or other users can write, and a symbolic link in place of the file.
- `privacy.active_profile`, `privacy.has_app_rules` and
  `privacy.has_regions`: the active profile, whether it has any app rules
  or presets, and whether it has region masks. They name no rules or
  windows, and are `null` on an error.
- `privacy.at_spi.available` and `privacy.secret_scanning.available`
  report whether Linux accessibility is enabled
  and opendyv can reach the AT-SPI2 registry. This check reads no field
  contents and does not affect readiness. Individual applications may
  omit fields from their accessibility trees.
- `privacy.lock_monitor.available` reports whether the client can read
  and watch screen lock changes. The human report calls this `Lock monitor`.
  Neither report exposes the current lock state or counts the monitor
  toward readiness.
- `privacy.window_tracking.capability`: `full`, `identity_only` or
  `unavailable`, with a `reason` when unavailable. `doctor` takes one
  reading of the windows to decide, and gives up after a few seconds
  without prompting.
- `privacy.window_tracking.source`: where the reading came from: `x11` on
  an X11 session, `sway` on a Wayland session with `$SWAYSOCK`, `win32` on
  Windows, or `core_graphics` on macOS. It is absent when the session has no
  source. On any other Wayland desktop, such as GNOME or KDE, the capability
  is `unavailable` and the reason names what works there instead: region masks
  or a spotlight, the curtain, the portal window lens, or `--ghost`. opendyv
  never reads XWayland's X11 windows in place of a Wayland desktop's. On
  macOS without Screen Recording permission, the source is `core_graphics`
  with `unavailable` capability and a permission reason.
- `privacy.window_tracking.limits`: what the source leaves out, absent
  when there is nothing to report. On Sway,
  menus, tooltips and notifications have no position, so a protected
  window protects its whole display while it is shown, and the
  notification shield is unavailable. On Windows, UIPI can hide elevated
  executables and Windows does not expose virtual desktop names or a single
  notification type for every toast. On macOS, `CGWindowListCopyWindowInfo`
  does not report keyboard focus and includes only on-screen windows on the
  active Space. The human report prints one `Limit` line for each.
- `privacy.app_lens.desktop` says whether this desktop can run
  `--app-lens` with an app or window id and `--workspace-lens`, which need
  full window tracking (`--workspace-lens` also needs reported workspace names,
  available on X11, Sway and Linux `--ghost`). `privacy.app_lens.portal_window`
  says whether the session is on Wayland, where `--app-lens portal` can ask
  the desktop portal for one window; unlike `opendyv privacy status`, `doctor`
  does not probe whether the active portal advertises `SOURCE_TYPE_WINDOW`.
  The human report prints them as one `App Lens` line.
- `privacy.lens`: when the active profile saves a lens or you preview one with
  `opendyv doctor --privacy-profile NAME`, `--app-lens`, `--workspace-lens` or
  `--lens-children`, reports `kind` (`app`, `window`, `workspace`, or `portal`),
  `children`, and `source` (`flag` or `profile`), without naming the target app,
  window id or workspace. `null` when no lens is configured. The human report
  prints it as `Active Lens`.

`platform.desktop_annotations` says whether a session can draw Skydive's
annotations on your screen, as
[Annotations on the desktop](platforms.md#annotations-on-the-desktop)
describes. The human report shows it as `Screen overlay`.

- `status`: `available`, `unavailable` or `unknown`.
- `backend`, when available: `x11`, `wlr-layer-shell`, or `xwayland` on
  GNOME Wayland.
- `reason`, otherwise: why the desktop has no overlay, such as a Wayland
  compositor without `wlr-layer-shell` whose XWayland cannot stand in, or an
  X11 desktop without a compositing manager, or why the display server could
  not say.

The check only reads what the display server offers. It never opens, maps or
draws a window. The shared video and the launcher preview show the drawings
whatever it reports, so it never changes `readiness`.

### `opendyv auth [status | login]`

- `opendyv auth` / `opendyv auth status`: report whether credentials resolve,
  their source, and the account ID (if present). Never prints the access token.
- `opendyv auth login`: run the Codex CLI login flow and then print the
  resulting auth status.

### `opendyv probe`

Queries the two Skydive backend endpoints with your resolved credentials and
prints a section for each as it finishes:

- **`tbo/primary`**: the primary signaling URL and default model your account
  is assigned, the redacted response, and a warning when the returned URL
  would be refused by [engine discovery](#engine-discovery). A response with no
  primary URL gets an entitlement hint.
- **`wham/usage`**: your plan, rate-limit status (`ok`, `reached`,
  `blocked (allowed=false)`, or `unknown`, with the percentage used and the
  reset time when reported), and credits. When the rate limit is reached, or
  the plan is `free`, or `tbo/primary` answered 403, it adds a hint.

If either request fails, `probe` prints both sections and exits nonzero.
A 401, 403 or 429 includes a [recovery hint](troubleshooting.md#backend-401-403-and-429).
A successful response can still report a missing engine or an exhausted
quota, so check the output as well as the exit status.

- `--backend-url <URL>` (env: `OPENDYV_BACKEND_URL`): override the backend base
  URL (defaults to `https://chatgpt.com/backend-api`). Plain `http://` is
  accepted only for loopback hosts.

### `opendyv run [PROMPT]`

Connects to Skydive over WebRTC, streams H.264 screen video (unless
`--no-video` is set) and Opus audio (unless `--no-audio` is set), and runs an
interactive desktop session over the DataChannel. When audio is enabled on a
headless host with no usable audio input or output device, `opendyv` logs a
warning and continues without the unavailable audio direction.

With video enabled, `opendyv` opens screen capture on the display it uses for
input and encodes a test frame locally before connecting. If screen capture
fails to start, the session never opens. A screen capture failure during the
session ends the run.

- `PROMPT`: optional initial prompt. With video enabled, the client waits for
  `session.created` and a successful write of the first live video frame
  before sending the prompt. With `--no-video`, it only waits for
  `session.created`.
- `--signaling-url <URL>` (env: `OPENDYV_SIGNALING_URL`): connect to this
  WebRTC SDP signaling endpoint and skip engine discovery. It takes precedence
  over `--backend-url` and `--no-discovery`, and the discovery origin checks do
  not apply to it, so set it only to an endpoint you trust with your token.
- `--backend-url <URL>` (env: `OPENDYV_BACKEND_URL`): backend base URL for
  engine discovery (defaults to `https://chatgpt.com/backend-api`). Plain
  `http://` is accepted only for loopback hosts.
- `--no-discovery`: skip engine discovery. Without a signaling URL, connect to
  the default, `https://chatgpt.com/realtime/sd`.
- `--model <MODEL>`: model override. Takes precedence over the default model
  from engine discovery.
- `--reasoning <LEVEL>`: reasoning effort (`none`, `xlow`, `low`, `medium`,
  `high`, `xhigh`, `2xhigh`, `3xhigh`, or `max`; default `medium`). Any other
  value is rejected.
- `--fps <N>`: target capture frames per second (default `4`).
- `--max-width <PX>`: maximum encoded screen width in pixels (default `1280`).
  `0` removes this cap, values below `16` count as `16`, and the H.264 level
  and encoder limits apply either way. Pointer commands address pixels of the
  encoded picture, and `opendyv` moves the pointer to the desktop point under them.
- `--dry-run`: log incoming commands without executing real pointer or keyboard
  actions. A dry run still captures a real display by default. On a headless
  machine, use `--dry-run --no-video`.
- `--no-video`: disable screen capture, so no frames are sent. The session
  still negotiates its video track, and audio remains enabled unless
  `--no-audio` is also passed. Pass `--no-video --no-audio` for signaling and
  DataChannel only.
- `--no-desktop-overlay`: keep annotations off the local screen. By default,
  on Linux and Windows, a click-through window over the shared display shows
  them; see
  [Annotations on the desktop](platforms.md#annotations-on-the-desktop). The
  video and the launcher preview show them either way.
- `--no-audio`: disable microphone capture, remote audio playback, and WebRTC
  audio track negotiation without opening any audio device. For a text-only
  session without a display, use `--dry-run --no-video --no-audio` with
  the mock peer. The default endpoint has
  [rejected offers without audio](troubleshooting.md#live-session-rejected-before-sessioncreated).
- `--audio-summary` writes one `inbound_audio` line to stderr when a connected
  session ends. The GUI also shows it in the session log. The summary stays
  local even with `--telemetry-report` enabled. It contains counts and status
  only, with no audio, transcripts or identifiers. See
  [Visual replies without sound](troubleshooting.md#visual-replies-without-sound).
- `--outbound-audio-summary` logs [microphone levels and local Opus writes](troubleshooting.md#check-outbound-audio)
  to stderr at info level every five seconds and once at shutdown. This flag is
  off by default. It works with `--no-audio` and sends no diagnostics to the peer.
- `--telemetry-report`: send batched startup and command timing as
  `telemetry.report` events over the DataChannel. Off by default.
- `--ice-server <URL>`: repeatable `stun:host[:port]` URL replacing the default
  `stun:stun.l.google.com:19302`. TURN URLs are rejected because `opendyv` does
  not pass TURN credentials.
- `--no-ice-servers`: use no ICE servers (host candidates only, including
  loopback) for offline local runs. Conflicts with `--ice-server`.
- `--record-procedure` keeps a redacted [procedure draft](#opendyv-procedure)
  for a successful session with desktop actions. Recording is off by default.
- `--save-as-procedure <FILE>` requires `--record-procedure`. On success,
  `run` saves the draft to a new file and prints the example session UUID.
  Without a path, `run` asks for one in an interactive terminal. Press Enter
  to skip saving. In `gui` the flag fills in the path for you.
- The [privacy options](#privacy-options) add restrictions to your privacy
  profile for the session.

While a session is active and no confirmation is waiting, `opendyv` reads stdin
line by line. On Linux and macOS it drops control characters other than Tab
from each line, along with any printable character the terminal's `stty`
settings make a signal key:

- `/clear`: clear active overlay annotations.
- `/audio-clear`: flush `opendyv`'s queued assistant audio playback buffer
  immediately, advance the inbound RTP clear epoch, and send `audio_clear` over
  the DataChannel (samples already handed to the OS audio backend's active
  low-latency output buffer, typically ~20-40 ms, may finish playing).
- `/quit` or `/exit`: end the session cleanly.
- `/curtain`: toggle the privacy curtain up or down. Takes no arguments or
  subcommands (exact trimmed line `/curtain`). While it's up,
  the video is blank and every desktop input command other than `release` is
  refused with `curtain_active` (unless a higher-priority `release_uncertain`
  or lock-monitor `mask_source_unavailable` failure applies). Raising it stops
  any input still running, clears active temporary reveals, and releases
  held keys and buttons at once. A command it stops does not resume when
  the curtain lowers. For remaining commands in a batch the model sent before
  then, `release`, `stop`, `hangup`, and `confirm.cancel` still run (and
  `task.finish` is not cut off by the curtain unless an earlier command in the
  batch already failed); otherwise the first suppressed command fails with
  `curtain_active` and later commands in the batch are skipped after that
  failure. If
  the profile's `mute_mic_on_curtain`
  shield is on, as in Strict, Coding and Single-App, the microphone is muted
  too. Lowering it resumes the video with a fresh keyframe, and the session
  stays connected throughout. The line never reaches Skydive (and in MCP
  `skydive_task` prompts, `"/curtain"` is not treated as a local command).
  Lowering is refused if a CLI or MCP lock holds the curtain up. With
  `blank_on_screen_lock` enabled, unlocking
  the screen leaves the curtain up; enter `/curtain` locally to resume
  once the monitor reports an unlocked screen.
- `/privacy`: print the active privacy summary. Takes no arguments or
  subcommands (exact trimmed line `/privacy`). Prints the active profile,
  whether the curtain is up, app policy mode, counts of enabled app rules,
  exclude regions and spotlights, which presets, shields and input gates are
  on, denied hotkeys, CLI lock count, and any active
  [App Lens](#app-lens) kind, child-window setting, source (`flag` or
  `profile`), and state. It names no app, window, workspace, title pattern or
  region, and the line never reaches Skydive.

```text
/privacy
/curtain
/curtain
```

When a local confirmation gate (`--confirm-on-app-switch`,
`--confirm-on-terminal-type`, or `--confirm-on-password-field`) triggers during
`opendyv run`, the terminal prompts locally with a fresh 6-character hex code:

```text
[privacy #a1b2c3] "Allow the next action to type into a terminal (Alacritty)?" -> reply [y a1b2c3 / n]: y a1b2c3
```
- Any other non-blank line: send it to Skydive as a prompt. `opendyv` ignores
  blank lines, discards lines longer than 64 KiB in the Unix and Windows stdin
  readers, and logs an error without sending if the serialized DataChannel
  event exceeds 64 KiB.

While waiting for the first video frame, `opendyv` continues streaming audio
if enabled and handles `/audio-clear`, `/curtain`, `/privacy`, `/quit` and
`/exit` immediately. It
queues up to 16 other lines and drops extra lines with a warning.

While a command is running, `/quit` and `/exit` request cancellation of the
running command as soon as `opendyv` receives the line, give it up to 250 ms to
settle, and start tearing down the session. `/audio-clear` and `/privacy`
also run immediately without cancelling the command. `/curtain` runs
immediately too, and raising it stops the running desktop input and refuses
the rest of the batch it belongs to. `opendyv`
defers up to 16 other lines it receives while executing commands and drops any
further lines beyond 16. Once the current command batch finishes, `opendyv`
handles those deferred lines as ordinary input if the session continues.

When Skydive asks you to confirm an action, `opendyv` prints
`[confirm #<code>] "<prompt>" -> reply [y <code> / n]:`, with a new random code
each time, and waits for a reply on stdin. Reply `y <code>` or `yes <code>` to
approve, or `n`, `no`, `n <code>`, `no <code>`, or a blank line to deny; both
the reply word and the code are case-insensitive. Before committing an
approval, `opendyv` drains ready server events, so a cancellation, safety
denial, or terminal session event still prevents approval even after a matching
reply. If a denial reply and a server cancellation or revocation are ready at
the same time, the denial reply is handled first and reports a user denial
while still draining ready transport events, releasing held inputs, and
suppressing remaining and already-queued batches. Enter `/audio-clear` to flush
playback and send `audio_clear` while keeping the confirmation pending,
`/curtain` or `/privacy` to run them without answering, or `/quit` or `/exit`
to end the session. Any other line re-prompts until you
enter a valid reply.

Before printing a confirmation prompt, `opendyv` drains and discards lines
waiting in its stdin queue. After printing and flushing the prompt, it records
the time and discards any arriving line whose reader timestamp is earlier than
that time. `/quit`, `/exit`, `/audio-clear`, `/curtain` and `/privacy` are the
exceptions in both cases (`/quit` and `/exit` end the session; the others run
without answering the prompt). `opendyv` keeps lines it already
deferred while executing an earlier command and handles them as ordinary input
once the current command batch finishes, if the session continues.

With `--dry-run`, `opendyv` approves confirmations without prompting because it
injects no input, even when stdin is not a terminal or has closed. A cancelled
confirmation, a revoked earlier confirmation in the same batch, a safety
denial, a queued `confirm.cancel`, or a `stop` or `hangup` later in the same
batch still prevents approval in `--dry-run`; an incoming `stop` or `hangup`
batch ends the session without approving it. Without `--dry-run`, `opendyv`
denies confirmations when the executor returns an error releasing held inputs
before prompting, when stdin is not a terminal, or when stdin reaches EOF
without a valid reply.

When Skydive cancels a command in the stream before it starts, `opendyv`
produces no result and drops it unless a `ready` update identifies it as a
`confirm`. If a `ready` `confirm` is cancelled in the stream before it starts,
whether before or after its `ready` update arrives, `opendyv` keeps it so that
reaching it reports a `confirmation cancelled` failure and suppresses the
remaining commands in that batch and any already-queued batches. After
pre-prompt input release succeeds, or in `--dry-run`, `opendyv` drains ready
transport events; an uncancelled `confirm.cancel`, `stop`, or `hangup` already
later in that batch, an already-queued uncancelled `confirm.cancel`, or a
stream cancellation drained there for that `confirm` or an earlier approved
`confirm` in the same batch prevents the prompt, reports a cancelled
confirmation failure, and suppresses the remaining commands in that batch and
any already-queued batches. That failure uses `confirmation cancelled by safety
outcome` when a non-allowed safety outcome contributes to the cancellation
decision, and `confirmation cancelled` otherwise. If pre-prompt input release
fails outside `--dry-run`, `opendyv` denies the confirmation with a
failed-release error before checking queued cancellations. While a `confirm`
waits for your reply, stream cancellation for that `confirm` or an earlier
approved `confirm` in the same batch, or an uncancelled `confirm.cancel`,
cancels it with that same cancellation failure and suppression (unless a ready
denial reply is handled first, as noted above). A standalone `confirm.cancel`
that has already run does not cancel future `confirm` commands. While a
non-`confirm` command in the same batch as an approved `confirm` is running, or
before the next command in that batch starts (including a later `confirm`),
cancelling that approval or sending an uncancelled `confirm.cancel` interrupts
any running command and suppresses the remaining commands in that batch
(without emitting a result for suppressed commands, unless the command is a
`ready` `confirm` directly cancelled in the stream, which reports
`confirmation cancelled`, or an earlier command failure or non-allowed safety
outcome has already marked the batch failed, in which case other skipped
commands report `skipped after earlier command failure`) and
any already-queued batches. When Skydive cancels a running command, `opendyv` interrupts it where
it can, reports it as failed, and suppresses the rest of that batch. If an
accepted incoming batch carries an uncancelled `stop` or `hangup` before a
command starts, in a pre-prompt or pre-commit drain (including in `--dry-run`),
or while a confirmation prompt or command is active, that terminal command
takes precedence; `opendyv` interrupts any active prompt or command,
acknowledges `stop` or `hangup`, and ends the session without reporting a
cancellation failure for the interrupted item.

On cancellation, `sleep` stops on every backend. On the worker-backed input
backends, namely `enigo`, Wayland portal/EIS, and `ydotool`, long typing and
scrolling run in small chunks so `opendyv` can stop between chunks. On
Perfuncted, `opendyv` checks for cancellation between X11 scroll ticks. For
actions that use `pf`, it cancels the active command or script wait and
closes any held-input script.
Whenever `opendyv` handles a cancelled or revoked `confirm` or interrupts a
running command, it tries to release held keys and buttons and logs a warning
for any release error that reaches the session runner; internal backend
cleanup, including Perfuncted script close and best-effort cleanup inside the
executor, can discard errors without returning them to the runner. When a batch
is suppressed, `stop`, `hangup`, `confirm.cancel`, and `release` bypass
suppression unless Skydive cancelled them too.

A server error ends the session, and `opendyv run` exits non-zero.

#### Privacy options

`run`, `gui`, `mcp`, `exec` and `procedure` (`teach`, `run`, `verify`,
`validate`) apply the active profile of the privacy
preferences file that [`opendyv doctor`](#opendyv-doctor) names, through the
[privacy firewall](security.md#privacy-firewall). `--privacy-profile` selects
a different baseline profile for the session (and lens flags override any saved
profile lens), without modifying `preferences.json`. All other privacy flags
below add locked restrictions on top of that selected baseline: they can't
loosen it, and nothing during the session can undo them.

```sh
opendyv run --privacy-profile Coding \
  --deny-app org.example.Vault --deny-title "*Private*" \
  --mask-region 0.75,0,0.25,0.1:Clock "Tidy my desktop"

opendyv run --spotlight 0,0,0.5,0.5 \
  --deny-hotkeys ctrl+shift+k,ctrl+q \
  --confirm-on-app-switch --confirm-on-terminal-type \
  --mask-self --mask-unknown-windows "Review the left pane"

opendyv run --allow-app app_id=org.example.Editor --mask-unknown-windows \
  --secret-patterns-file ./patterns.json --audit-window-titles 2>privacy.log
```

- `--privacy-profile NAME`: select a [saved or built-in profile](#privacy-profiles)
  for this session (case-insensitive). For example,
  `--privacy-profile "Team demo"` selects the saved profile even if you named
  it `Team Demo`. An unknown name stops startup. The flag locks the selection
  and leaves the file alone.
- `--deny-app [FIELD=]ID`: hide an app's windows and refuse input to them.
  `FIELD` is `app_id`, `wm_class`, `executable` or `bundle_id`. Without it, `ID`
  expands to match all four fields. Mask labels stay empty. Repeatable.
- `--deny-title GLOB`: hide windows whose title matches `GLOB`, where `*` and
  `?` are wildcards (case-folded), and refuse input to them. Repeatable.
- `--allow-app [FIELD=]ID` and `--allow-title GLOB`: switch the session to
  `allowlist` mode, showing only the apps and windows they name (along with any
  allow rules the profile already has), hiding the rest and refusing input to
  it. Repeatable. A profile already in `allowlist` mode, such as `Single-App`,
  refuses them since they would widen the allowlist. A saved profile that
  already enables `mask_unknown_windows`, such as `Strict`, also refuses them;
  passing `--allow-app` or `--allow-title` alongside `--mask-unknown-windows`
  on the same command line is allowed.
- `--mask-region X,Y,W,H[:LABEL]`: hide a rectangle of the display and
  refuse pointer input whose checked target or path hits it (absolute `move`
  and coordinate-bearing absolute `click` check the destination point only,
  in-place actions check the current pointer, and relative `move` and `drag`
  check the full segment; standalone region masks do not block keyboard input
  into a focused window behind the mask - see
  [Inbound capability firewall](security.md#inbound-capability-firewall)). `X`, `Y`, `W` and `H` are fractions
  of the display from `0` to `1` (`W > 0`, `H > 0`, `X + W <= 1`,
  `Y + H <= 1`), so `0.75,0,0.25,0.1` is the top-right corner. Applies to all
  displays. Under `opaque_labeled` (the default), the mask draws `LABEL` (or
  "Masked region" without one) into the shared video stream, so keep private
  details out of `LABEL`. Repeatable.
- `--spotlight X,Y,W,H` (alias `--geofence X,Y,W,H`): show only this rectangle
  of the display and refuse pointer input outside it with `outside_geofence`
  (pair with window rules or an App Lens to isolate keyboard input from focused
  windows outside the spotlight). A geofence hides the rest of the display too,
  since the firewall has no input-only fence. Give one per session. A profile
  with its own spotlight refuses it, since two spotlights show more than one.
- `--deny-hotkeys CHORD,...`: refuse these key chords, such as
  `ctrl+alt+delete,super+l` (modifiers accept `ctrl`/`control`, `alt`/`option`,
  `shift`, `super`/`meta`/`win`, `cmd`/`command`). Blocks both direct `hotkey`
  commands and synthesized chords formed from held modifiers with `press` or
  `text`, and releases held modifiers on refusal. Repeatable and comma-separated.
- `--confirm-on-app-switch`: ask locally before input reaches a different app
  than the last input did.
- `--confirm-on-terminal-type`: ask locally before text, Enter, a paste chord
  (`Ctrl+V`, `Super+V`, `Shift+Insert`), or a middle-button click, drag or hold
  reaches a terminal window.
- `--confirm-on-password-field`: ask locally before typing into a password
  field. On Linux, opendyv checks AT-SPI2 focus in the active window's process.
  If the window or focused field is unknown, including on platforms without
  AT-SPI2 or Wayland compositors without window origins, keyboard commands fail
  with `mask_source_unavailable`.
- `--mask-unknown-windows`: hide windows that no allow rule covers and
  refuse input to them. This flag locks the shield. To accept windows
  during a session, turn on the shield in [Preferences](#opendyv-gui)
  instead of setting the flag.
- `--redact-secret-patterns`: turn on [local AT-SPI2 secret scanning](security.md#outbound-pre-encoder-pixel-masking)
  for visible text on Linux. `Strict` and `Coding` already turn it on.
- `--secret-patterns-file FILE`: turn on scanning, lock `redact_secret_patterns`,
  and add patterns for this session. Keep the file private. It must be a
  regular file of up to 64 KiB holding a JSON array, for example
  `[{"literal":"demo.id"},{"regex":"DEMO_[0-9]+"}]`. To save patterns, put the
  same array in the profile's `secret_patterns` field in `preferences.json` and
  set `shields.redact_secret_patterns` to `true`. The profile and session
  together can have up to 16 patterns of 1 to 512 bytes each. Use Rust regex
  syntax; expressions that can match empty text, exceed the compilation limits,
  or use lookaround or backreferences are rejected.
- `--mask-self`: hide opendyv's own windows and refuse input to them.
- `--audit-window-titles`: include the window title in local stderr `[privacy]`
  audit lines when stderr goes to a file or pipe. Only `run` and `gui` accept
  it (not `mcp`, `exec`, `procedure` or `fork`), and the launcher log always
  omits window titles.

Settings that live in `preferences.json` or the launcher's **Preferences**
dialog rather than standalone CLI flags include `mask_style` (`opaque_labeled`
or `solid_black`), individual sensitive-app `presets` (`password_managers`,
`authenticators`, `auth_prompts`, `private_browsing`, `chat_mail`, `terminals`),
`shields.mask_password_fields`, `shields.mask_notifications`,
`shields.blank_on_screen_lock`, `shields.mute_mic_on_curtain`, and per-display
region targeting (`regions[].display`).

App and title rules, `--mask-unknown-windows`, `--mask-self`,
`--confirm-on-app-switch` and `--confirm-on-terminal-type` need window
positions, which opendyv reads on Linux X11 (`x11`), Linux Sway (`sway`),
Linux `--ghost` sessions (bound strictly to the ghost compositor's Sway IPC
socket, never host `$SWAYSOCK` or `$DISPLAY`), Windows (`win32`), and macOS
(`core_graphics`, requiring Screen Recording permission). On Wayland desktops
without window tracking (such as GNOME, KDE Plasma, and Hyprland), or when
ghost window tracking is unavailable, they stop the session before signaling.
The two confirmation flags also require reported keyboard focus, which X11
reports only under an EWMH window manager and macOS `CGWindowListCopyWindowInfo`
does not report (so focus-dependent gates and keyboard input under window rules
fail closed on macOS). `--redact-secret-patterns` and `--secret-patterns-file`
require Linux AT-SPI2 (plus Sway window origins on Wayland) and stop startup
before signaling off Linux or on non-Sway Wayland compositors;
`--confirm-on-password-field` alone allows the session to start and refuses
keyboard commands at command time with `mask_source_unavailable` when AT-SPI2
focus is unreadable. Region masks, spotlights and denied hotkeys work
everywhere. A flag the profile refuses also stops the session before
connecting, and the error names the flag.

When a confirmation flag asks, `run` prints a `[privacy #<code>]` question and
waits for `y <code>` / `yes <code>` or `n` / `no`, just like a Skydive
[`confirm`](#opendyv-run-prompt). `gui` shows a 60-second [dialog](#opendyv-gui)
and `mcp` asks the MCP client with `elicitation/create`. `exec`, `fork`
branches, and a terminal-less `run` can't ask, so they refuse the command with
`confirmation_unavailable`.

Each refused command and each question prints a `[privacy]` line to stderr
on this machine, such as `[privacy] refused click: denied_app (Hidden window)`. The
line names the code or the gate, and the rule label for a refusal. With
`--audit-window-titles` and stderr sent to a file or a pipe, such as
`2>privacy.log`, it also names the window's title. A terminal on the
shared screen streams like any other window, so the line leaves the title
out there. The launcher shows the same lines in its log, without titles,
since its window is on the screen too. Skydive gets only the reason code listed in
the [wire protocol](https://github.com/OttoOps/opendyv/blob/main/docs/protocol.md#privacy-refusals),
which names no title, app, rule label or region.

#### App Lens

An App Lens shares one app, window or workspace for the session. The video
is cropped to it and everything else is masked, and input outside it is
refused. `run`, `gui` and `mcp` take it. `exec`, `procedure` and `fork` don't
take lens flags (`exec` and `procedure` also refuse profiles with a saved lens).

```sh
opendyv run --app-lens org.example.Editor "Rename the open file"
opendyv run --app-lens org.example.Editor --lens-children "Save the file"
opendyv run --app-lens 0x400003 "Check this window"
opendyv run --workspace-lens 2 "Tidy this workspace"
opendyv run --app-lens portal "Describe this window"
```

- `--app-lens [FIELD=]ID` shares the windows of one app. FIELD and ID work
  as they do for `--deny-app`. Without FIELD, the lens uses the first of
  `app_id`, `wm_class`, `executable` and `bundle_id` that one of the app's
  windows carries. The app must have a window open when the session starts.
- `--app-lens WINDOW_ID` shares one window, by the id the window tracker
  reports, in decimal or `0x` hexadecimal. `window=ID` says the same thing.
  On X11 that is the application window's X id, as `xdotool` prints it,
  and on Sway it is the node id from `swaymsg -t get_tree`.
- `--workspace-lens NAME|INDEX` shares one workspace, by the name the
  window tracker reports. Sway names numbered workspaces by their number.
  On X11, a desktop the window manager leaves unnamed has its 1-based
  number as its name. The workspace must be shown or hold a window when the
  session starts, and an unknown name stops startup with a list of the
  workspaces the tracker sees.
- `--lens-children` also shares the dialogs, menus and other child windows
  of the windows the lens shares. Without it, an app lens shares only the
  app's top-level windows. On Sway, which reports no popups, a window or app
  lens needs `--lens-children` to stream anything.
- `--app-lens portal` asks the desktop portal to let you pick one window on
  GNOME, KDE or another Wayland desktop whose portal offers window capture.
  The session is watch-only and irreversible for the session. The portal never
  says where the window is, so every command except `release` is refused with
  `lens_unanchored`. The session says so when it starts, and it opens no input
  backend, as with `--dry-run`. To let Skydive act in one app, use an app
  or window lens on a desktop with window tracking, or run the app on a
  [ghost desktop](#ghost-desktop-options).
  A region mask, a spotlight or a password or secret shield curtains the
  window (`[APP LENS PAUSED: Masks need window positions]`), since the portal
  doesn't say where it sits. A policy that needs window tracking, such as an
  app rule, still stops the session before it connects, as it does without a
  lens. No overlay window draws on the desktop, and the annotations go into
  the streamed frames only.

Give one lens per session. `--app-lens` and `--workspace-lens` refuse each
other and `--no-video`. `--lens-children` requires a lens and is refused with
`--app-lens portal`. An app or window lens needs full window tracking, which
opendyv has on Linux X11, Linux Sway, Linux `--ghost` sessions (when combined
with `--launch`, startup waits up to 5 seconds for launched ghost windows to
map before resolving the lens), Windows (`win32`), and macOS (`core_graphics`,
where `focus_known = false` causes keyboard input under a lens to fail closed).
`--workspace-lens` also needs reported workspace names, so it runs on X11,
Sway, and Linux `--ghost`, and is unavailable on Windows, macOS, and Wayland
compositors without window tracking. `--app-lens portal` is for host Wayland
desktop sessions and is refused with `--ghost`. On any desktop lacking the
required tracker, the session stops before it connects, and on Wayland the
error names `--app-lens portal`.

You can also save an optional lens in any privacy profile, either in
`preferences.json` under the profile's `lens` field or in the launcher's
**Preferences -> Profiles -> Saved App Lens** section:

```json
{ "kind": "app", "field": "app_id", "value": "org.example.Editor", "children": true }
{ "kind": "window", "id": 4194307, "children": false }
{ "kind": "workspace", "name": "2", "children": true }
{ "kind": "portal" }
```

For `app`, `field` is optional (`app_id`, `wm_class`, `executable`, or
`bundle_id`); `children` defaults to `false` and is not supported on `portal`.
Profiles without a `lens` field keep sharing the full display. Passing
`--app-lens` or `--workspace-lens` on the command line overrides the saved
profile lens for that session only, locks the session lens, and leaves
`preferences.json` untouched. Loading a profile with a saved lens on a desktop
without the window tracking it requires refuses to start before any frame is
sent, with the same error as the matching flag, and never falls back to the
full display. In a live GUI session, switching to or editing a desktop lens
applies immediately and curtains the transition; switching into or away from a
`portal` lens requires reconnecting. `opendyv exec` and `opendyv procedure`
stream no video to crop and refuse to run while the selected privacy profile
has a saved lens (select a profile without a lens with `--privacy-profile` or
clear the profile's lens). `opendyv doctor`, `/privacy`, session startup
notices, and local `[privacy]` audit lines report whether the active lens came
from `flag` or `profile` without naming the target app, window id or workspace.

While the session runs, the lens follows its target. When the target moves
or resizes, the video follows with a fresh keyframe, and `inspect` reports
the size of the lens's frame. When the target is minimized or
closed, its workspace is switched away, or it leaves the display, the video
shows a blank frame with a `[LENS PAUSED: ...]` caption, held keys and
buttons are released, and every command except `release` is refused with
`lens_paused` until the target is back. The lens never widens to the whole
display. Annotations on your own screen are drawn over the lens's rectangle.
On Windows they are hidden while the lens is paused, so they don't point at
whatever is under it.
`--dry-run` maps and checks lens coordinates without sending any input.

#### Privacy profiles

`Default`, `Strict`, `Coding` and `Single-App` always exist. Use those
spellings in `preferences.json`. If you omit a built-in from `profiles`,
opendyv uses its original settings:

| Profile | Mode & style | Presets & rules | Shields | Input gates & denied hotkeys |
| --- | --- | --- | --- | --- |
| `Default` | `denylist`, `opaque_labeled` | None | None | None |
| `Strict` | `denylist`, `solid_black` | `password_managers`, `authenticators`, `auth_prompts`, `private_browsing`, `chat_mail` | All 7 (`mask_self`, `mask_notifications`, `mask_password_fields`, `redact_secret_patterns`, `mask_unknown_windows`, `blank_on_screen_lock`, `mute_mic_on_curtain`) | All 3 (`confirm_on_app_switch`, `confirm_on_password_field`, `confirm_on_terminal_type`); `ctrl+alt+delete`, `super+l` |
| `Coding` | `denylist`, `opaque_labeled` | Same 5 presets + deny title `*.env*` | `mask_self`, `blank_on_screen_lock`, `mute_mic_on_curtain`, `mask_password_fields`, `redact_secret_patterns` | `confirm_on_password_field`; `ctrl+alt+delete`, `super+l` |
| `Single-App` | `allowlist`, `opaque_labeled` | `password_managers`, `authenticators`, `auth_prompts` | `mask_self`, `blank_on_screen_lock`, `mute_mic_on_curtain`, `mask_notifications`, `mask_unknown_windows` | `confirm_on_app_switch`; `ctrl+alt+delete`, `super+l` |

Give each custom profile its own
entry under `profiles` and set `active_profile` to the name you want
sessions to use. Each entry contains the whole policy.

For example, this file denies a hotkey in the `Team Demo` profile.
If you already have a file, keep your existing rules when adding a profile.

```json
{
  "schema": 2,
  "active_profile": "Team Demo",
  "profiles": {
    "Team Demo": { "input_gates": { "denied_hotkeys": ["ctrl+q"] } }
  }
}
```

Use 1 to 64 ASCII letters, digits, spaces, hyphens or underscores.
Start with a letter or digit and leave off trailing spaces. Names must
be unique even when you change the case. Choose a name you can show
in the local `/privacy` log and `opendyv doctor` output.

opendyv reads schema 1 without changing the file contents. To add a
custom profile by hand, change `schema` to `2` in the same edit. Older
builds refuse schema 2, so keep a copy before you edit if you need to
run an older build. Check the result with `opendyv doctor`.

#### Ghost desktop options

On Linux, `run`, `gui` and `mcp` can start a
[ghost desktop](platforms.md#ghost-desktops). For MCP, set the options
when you start the server. By default, applications can edit your
[real home directory](security.md#ghost-desktops) directly.

```sh
opendyv run --ghost --launch firefox "Describe the open tabs"
opendyv run --ghost --ghost-cow-home --launch 'code notes.txt' "Edit notes.txt"
opendyv gui --ghost --ghost-size 1280x720 --launch firefox --launch 'code "project notes.txt"'
```

- `--ghost` starts a private Wayland desktop for the session. The GUI
  preview starts in watch mode and shows the same redactions as the shared
  video. Use [Take over and Hand back](platforms.md#ghost-desktops) to
  switch who drives the ghost.
- `--ghost-size WxH` requires `--ghost` and defaults to `1280x800`. Each
  side must be 16 to 8192 pixels, with at most 16,777,216 pixels total.
  Use `1280x720` for 1:1 video at the default frame rate and width limit.
- `--launch COMMAND` requires `--ghost`. Repeat it to start several
  applications before the first prompt. Name a supported executable
  directly, such as Firefox, Chromium or VS Code. The client splits each
  command into arguments using shell quoting rules without running a
  shell. It leaves `~`, `$HOME` and wildcards literal.
- `--ghost-cow-home` requires `run --ghost`. It gives the applications a
  shared, temporary layer for writes to `$HOME`. If the mount fails,
  startup stops. The GUI, MCP server and `fork` reject this flag.

When the remote session ends successfully, opendyv stops the applications
and lists added, modified and deleted paths relative to `$HOME`. If there
are changes, type `y` followed by a space and the code on your terminal
to apply **all** of them, including deletions. Press Enter to discard.
A wrong reply, end of input or Ctrl-C at the prompt also discards the edits.
If either stdin or stdout is redirected, opendyv prints counts only and
discards the edits. If you end the session with `/quit`, `/exit` or Ctrl-C,
or if the session fails, opendyv discards the edits without a prompt.

#### Engine discovery

Unless a signaling URL is set (`--signaling-url` or `OPENDYV_SIGNALING_URL`) or
you pass `--no-discovery`, `opendyv run` first asks `<backend-url>/tbo/primary`
which signaling endpoint and default model your account uses:

- **Success**: `opendyv` connects to the returned primary URL and, when
  `--model` is unset, uses the returned default model. The returned URL must
  pass the origin rules in the [Security model](security.md#engine-discovery);
  a refused URL stops the run.
- **No primary URL**: `opendyv` falls back to
  `https://chatgpt.com/realtime/sd`, except when `--backend-url` is set, where
  it stops instead of sending your token to production.
- **401, 403, or 429**: `opendyv` stops with the diagnostic and a hint, and
  names the flag that bypasses discovery.
- **Any other failure**: `opendyv` logs a warning and falls back to
  `https://chatgpt.com/realtime/sd`, except when `--backend-url` is set, where
  it stops.

Each backend request has a 15-second time budget and a 256 KiB cap on the
decoded success body.

### `opendyv procedure`

One procedure can guide someone through an export, run it on your desktop
or check a CSV you already have. Only live Run controls the desktop.
The [order table](validation-lab.md#order-export-procedure) supplies the
trusted UI observer for the examples below.

#### Record and review a draft

To record a Skydive session, opt in before you connect. The first command
starts a live session and shares your screen and microphone by default.
Review the draft after the session ends.

```sh
opendyv run --record-procedure --save-as-procedure draft.json
opendyv procedure review draft.json
```

`review` prints editable JSON before it checks completeness, so expect a
nonzero exit on a new recording. Edit a copy. Remove detours, resolve or
remove gestures such as drags and hotkeys, and give each step a target
by role and name, an explanation and an expected result. Version 1 can
click a control or type a named input. It replaces each recorded text
entry with a private input such as `value_1`.

You can try the lab export without a Skydive session by saving this
example as `edited.json`. The last step and the final
check both compare the export with the source, so a reviewer can check the
same result without opening the dialog.

```json
{
  "version": 1, "status": "draft",
  "inputs": [
    {"name": "value_1", "private": true},
    {"name": "source", "private": false},
    {"name": "status", "private": false}
  ],
  "steps": [
    {
      "action": {"kind": "click"},
      "target": {"role": "button", "name": "Export"},
      "explanation": "Export open orders",
      "expected": {"kind": "ui_visible", "target": {"role": "textbox", "name": "Filename"}}
    },
    {
      "action": {"kind": "type", "input": "value_1"},
      "target": {"role": "textbox", "name": "Filename"},
      "explanation": "Choose a private destination",
      "expected": {"kind": "ui_visible", "target": {"role": "button", "name": "Save"}}
    },
    {
      "action": {"kind": "click"},
      "target": {"role": "button", "name": "Save"},
      "explanation": "Save only IDs and quantities",
      "expected": {
        "kind": "csv_projection", "source": "source", "output": "value_1",
        "filter_column": "status", "equals_input": "status", "columns": ["order_id", "quantity"]
      }
    }
  ],
  "checks": [{
    "kind": "csv_projection", "source": "source", "output": "value_1",
    "filter_column": "status", "equals_input": "status", "columns": ["order_id", "quantity"]
  }]
}
```

Declare each input once and use it in an action or a check. Start names
with an ASCII letter and use only ASCII letters, digits and underscores.
Include at least one final check. Every mode checks completeness before
use. Even a verified copy opens as a draft.

#### Bind inputs and validate

Supply values at use time with `--bindings <FILE>`, a local JSON object
mapping input names to nonblank strings. Keep these files private.

Run the following commands in a second interactive terminal with access
to the lab's display and input session. On Sway, use a terminal outside
the lab's graphical desktop so the fullscreen table keeps focus while
you approve live Run. If the terminal takes focus, Run stops before the
first click.

Use `jq` in the directory containing the lab's `orders.csv` to write
a bindings file for each use. This example assumes the
original destination was `example.csv`. Choose unused paths for
validation, Teach and Run.

```sh
umask 077
for name in example validation taught live; do
  jq -n --arg dir "$(pwd -P)" --arg name "$name" \
    '{source: ($dir + "/orders.csv"), status: "open", value_1: ($dir + "/" + $name + ".csv")}' \
    > "$name.json"
done
```

Teach, Validate and live Run need `--ui-port <PORT>` on `127.0.0.1` and
`--ui-scope <application/window/ancestor>` matching the observer's scope
exactly. Use the port file the lab created. Start with the table visible
and the export dialog closed.

```sh
port=$(cat orders.port)
scope=orders/main/table
opendyv procedure review edited.json
opendyv procedure validate edited.json --reviewed --example example.json \
  --bindings validation.json --ui-port "$port" --ui-scope "$scope" \
  --save-as procedure.json
```

`--reviewed` confirms you've checked the edited steps. Supply the original
bindings with `--example` and a different set with `--bindings`. Change
every private value. For a procedure without inputs, omit both files and
use `--example-session <UUID>` with the original session UUID instead.
Follow the prompts yourself, using the validation destination. Only after
every step and final check passes does Validate save a verified copy to
the new path in `--save-as`.

#### Teach, run or verify

Teach marks the target with `#` on a terminal map and waits for each
expected result. You can press F2, type the absolute path to `taught.csv`
and press Enter as each step appears.

```sh
opendyv procedure teach procedure.json --bindings taught.json \
  --ui-port "$port" --ui-scope "$scope"
```

Preview the steps with `--dry-run`, which checks the bindings without
contacting the observer. For live control, check the actions and scope
in the terminal, then enter `y <code>` with the displayed code to approve this
run. Press Ctrl-C to cancel. If a target is ambiguous or the expected
state never appears, live Run stops. Restore the starting state before
you try again.

```sh
opendyv procedure run procedure.json --bindings live.json --dry-run
opendyv procedure run procedure.json --bindings live.json \
  --ui-port "$port" --ui-scope "$scope"
```

Verify reads the existing result and reports each final check as
`passed`, `failed` or `unverifiable` with a reason. You can omit bindings
used only by steps. Only final UI checks need the observer options.
`teach`, `validate`, `run` and `verify` also accept the
[privacy options](#privacy-options) and enforce the active privacy profile.
See [procedure security](security.md#local-procedures) for what each
check establishes.

```sh
opendyv procedure verify procedure.json --bindings live.json
```

### `opendyv mcp`

Register opendyv as a local Model Context Protocol server. Start with
a dry run. This example also turns off screen sharing.

```sh
claude mcp add opendyv -- opendyv mcp --dry-run --no-video
```

Without `--dry-run`, Skydive can use your mouse and keyboard. The following
registration also shares your screen with Skydive during each task.

```sh
claude mcp add opendyv-live -- opendyv mcp
```

The server takes the [session flags for run](#opendyv-run-prompt) except
for procedure recording and `--audit-window-titles`, and the
[privacy options](#privacy-options). The tool call supplies the prompt, so there's
no positional argument. Audio defaults to off. Pass `--audio` to enable the microphone and
playback, or `--no-audio` to keep them off. The flags conflict.
`--dry-run` alone still shares your screen.

Pass `--allow-control` (`mcp` only, off by default) to expose the local
`control` tool. Without `--allow-control`, the server exposes six tools and
returns no screen frames. With `--allow-control`, `control` executes explicit
desktop steps locally without contacting Skydive and returns a
privacy-filtered PNG to the MCP client, which may forward that screenshot to
its model provider. Read the [MCP trust boundary](security.md#mcp-trust-boundary)
and [ADR-0028](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0028-opt-in-local-mcp-control.md)
before enabling `--allow-control`.

Pass `--idle-finish <SECS>` (a positive integer, off by default, `mcp`
only) to end a task once Skydive has gone quiet. Details follow the tool list.

Pass `--context-file <FILE>` (`mcp` only) to give every task standing
instructions. The server reads the file when each task starts and sends its
text as the session's context, apart from the task's prompt. The file is read
before anything else starts, and a cancellation or the task's `timeout_secs`
ends a read that stalls. A file that can't be read, or that isn't a regular
file (a FIFO, a device, a directory), fails the task.

Keep `--context-file` short, around a few KiB of standing instructions, and at
most `32,768` UTF-8 bytes, or `32 KiB`, against the default live endpoint at
`https://chatgpt.com/realtime/sd`. In live tests on 2026-12-28 UTC, the server
accepted up to `32,768` decoded UTF-8 bytes with full start, middle, and end
marker recall, and rejected `32,769` UTF-8 bytes over the DataChannel before
`session.created` with `invalid_session` on `session.context`. Multibyte UTF-8
characters count by encoded byte length, so non-ASCII files reach the cap in
fewer characters. The client enforces only its `8 MiB` serialized `session`
limit and `10 MiB` offer limit before connecting. It leaves the `32 KiB`
context cap to the server so future server increases and alternate signaling
endpoints stay usable. See
[Bootstrap context limit](protocol.md#bootstrap-context-limit) for the full
measurement results and error messages.

On Linux, register with `--ghost` to start a private desktop for each task.
Set `--ghost-size` and any `--launch` commands at registration. The programs
you launch still have access to your home directory, even in a dry run.

The server reads one JSON-RPC message per line on stdin, writes replies and
notifications to stdout and logs to stderr. By default it offers six tools,
and adding `--allow-control` adds `control`.

- `opendyv_doctor` takes no arguments and returns the
  [doctor JSON report](#opendyv-doctor) with the server's privacy flags applied
  and `privacy.preferences` and `privacy.active_profile` left out. You can call
  it during a task.
- `opendyv_privacy_status` takes no arguments and returns a read-only sanitized
  summary of active privacy enforcement (`policy_valid`, `session_active`,
  `dry_run`, `curtain_active`, `fail_closed`, `app_policy_mode`,
  `has_app_rules`, `has_region_masks`, `has_spotlight`, `has_denied_hotkeys`,
  `has_cli_locks`, `lens`, `shields` and `input_gates`). It omits profile names,
  preferences paths, rule or region names, window titles and custom secret
  patterns. You can call it during a task or a `control` call to see live
  curtain, fail-closed, lens and session-restriction state.
- `opendyv_update_check`, `opendyv_update_dismiss` and `opendyv_update`
  take no arguments and act on the binary that runs the server. See
  [Updates from an MCP client](#updates-from-an-mcp-client).
- `skydive_task` starts one session with a nonblank `prompt`. The encoded
  Skydive event, including the prompt, must fit in 65,536 bytes. Set
  `timeout_secs` to a positive number to limit the session, including
  startup. Optional `privacy` restrictions (`deny_apps`, `deny_titles`,
  `mask_regions`, `spotlight`, `deny_hotkeys`, and enable-only `true` toggles
  for `confirm_on_app_switch`, `confirm_on_password_field`,
  `confirm_on_terminal_type`, `mask_unknown_windows`, `mask_self`,
  `redact_secret_patterns` and `curtain`) only tighten that single session;
  they never persist or weaken local rules or CLI locks. A second task or
  `control` call gets a busy error until the active session ends.
- `control` (available only with `--allow-control`) runs 1 to 50 ordered local
  steps without opening a Skydive session and returns per-step results plus a
  privacy-filtered PNG (`image/png`) in the MCP image content block. Each step
  is a JSON object whose `kind` is `key`, `type`, `click`, `wait` or
  `wait_still`. Optional `timeout_secs` bounds the whole call, and optional
  restrict-only `privacy` uses the same fields as `skydive_task`.

| Step `kind` | Fields | Behavior |
| --- | --- | --- |
| `key` | `key` (string, 1 to 256 bytes) | Press one key (`Return`, `Escape`, `a`) or a `+`-separated chord (`ctrl+alt+t`). |
| `type` | `text` (string, 1 to 4096 bytes, no NUL) | Type text locally without echoing it in results or logs. |
| `click` | `coordinates` (`pixels` or `normalized`), `x`, `y` (`0..=1000000` for `pixels`, `0..=1` for `normalized`), optional `button` (`left`, `right`, `middle`), optional `action` (`single`, `double`, `triple`) | Click at explicit pixel coordinates within `[0, width) x [0, height)` of the returned PNG (or active App Lens frame, or display under `--no-video`), or normalized `0..=1` fractions. Out-of-bounds pixels are rejected before clicking. |
| `wait` | `ms` (integer `1..=30000`) | Pause for `ms` milliseconds. |
| `wait_still` | optional `quiet_ms` (integer `1..=10000`, default `300`), optional `timeout_ms` (integer `1..=30000`, default `5000`, at least `quiet_ms`) | Poll privacy-filtered frames until consecutive frames match for `quiet_ms`, or fail if `timeout_ms` elapses. |

For example, register with `--allow-control` and call `control` with these
arguments.

```sh
claude mcp add opendyv-control -- opendyv mcp --allow-control
```

```json
{
  "steps": [
    {"kind": "key", "key": "ctrl+alt+t"},
    {"kind": "wait_still", "quiet_ms": 300, "timeout_ms": 5000},
    {"kind": "type", "text": "date"},
    {"kind": "key", "key": "Return"},
    {"kind": "wait_still"}
  ]
}
```

`control` validates all 1 to 50 steps before opening capture or sending input
and stops at the first failed or denied step. It enforces the active privacy
profile, CLI locks, display authority checks, App Lens, and local
`--confirm-on-*` elicitation gates before sending input, and fails closed
before step 1 if local privacy settings cannot be enforced. With `--dry-run`,
it injects no input and still enforces non-confirmation privacy rules. With
`--no-video`, it opens no screen capture, returns no PNG, and refuses any call
containing `wait_still` before step 1. `notifications/cancelled`,
`timeout_secs` and stdin EOF interrupt waits, `wait_still`, capture,
elicitation and input, skip later steps, omit the PNG, release held keys and
buttons and stop capture before returning.

For `skydive_task`, call the tool with these arguments.

```json
{"prompt":"Check whether the Settings dialog opens.", "timeout_secs":60}
```

Supply `params._meta.progressToken` on `tools/call` to receive
`notifications/progress` as the session connects, updates the status label,
runs commands, reports safety decisions and stops. During a live session,
opendyv uses `elicitation/create` to ask you to approve a Skydive `confirm` or
a local `--confirm-on-*` privacy gate (without naming the target app or window
title). If the client doesn't support elicitation, opendyv denies the request.

The session ends after opendyv sends the result for `task.finish`, on
`stop`, `hangup`, session close or error, or when you cancel or reach the
timeout. There's no separate STOP window. Send
`notifications/cancelled` with the tool call's request ID to interrupt a
task. Closing stdin stops the session and exits the server after cleanup.

Skydive doesn't always send `task.finish`, so a task can sit quiet until
`timeout_secs`. Start the server with `--idle-finish <SECS>` to end it
sooner. The idle clock starts when the first command completes. Each new
command pauses the clock until its own result arrives. The clock ignores
`wait` and `sleep` entirely. Status labels and safety events restart the
clock only while it is counting. Set `timeout_secs` to limit the whole
session, including the wait for the first command.

A clean idle exit returns `idle` with `isError: false`. If a confirmation or
safety check denied the task, the result stays `denied`. A shutdown failure
returns `error`. Check the work after an idle exit. For example, a file you
asked Skydive to download and open could still be downloading.

The tool returns JSON in `structuredContent` and as text. The `outcome` is
`finished`, `idle`, `cancelled`, `denied`, `error` or `timeout`. Only `finished`
and `idle` return `isError: false`. A remote close
before completion counts as cancellation unless a safety check or
confirmation denied the task. Check `last_label`, `safety_outcomes`,
`close_reason` and any `error` for details. `executed_commands` counts
commands that started. `failed_commands` counts unsuccessful results,
including commands the runner skipped or interrupted.
`ink_text` lists what Skydive wrote with `ink` commands, in order, and is absent
when it wrote nothing.
See the [MCP trust boundary](security.md#mcp-trust-boundary) before you
register a live server.

#### Updates from an MCP client

The server starts a background [update check](#update-notices) when it
starts. When a task's screen notice says a release is out, ask your agent
to dismiss it or to update. Each update tool returns JSON in
`structuredContent` and as text, and one runs at a time.

- `opendyv_update_check` asks GitHub, or `OPENDYV_RELEASES_URL`, for the
  latest stable release now, whatever the saved answer's age, and gives up
  after 10 seconds. It saves the answer unless update checks are off,
  after any background check still running finishes. It returns
  `installed`, `latest`, `update_available`, `notice_dismissed`,
  `install` (`standalone`, `managed` or `unknown`), `manager` for a
  managed installation, `restart_required`, `next_step` and
  `save_error`. `save_error` is `null` unless the answer could not be
  saved, and then says why: the notice and `opendyv_update_dismiss` keep
  using the last saved answer.
- `opendyv_update_dismiss` hides the notice for the newest release opendyv
  knows about, as `opendyv update --dismiss` does, and clears the card of
  a running task. `dismissed` names that release, or is `null` when there
  was no notice to hide, including when it was already hidden.
- `opendyv_update` does what `opendyv update` does, without printing. Its
  `outcome` is `updated`, `managed`, `up_to_date` or `restart_required`.
  A managed installation gets the package manager's instruction in
  `message` and keeps its binary. After `updated`, `provenance` lists the
  provenance check's result, and the server keeps running the old version
  until you restart it. Restart it from your MCP client, for example by
  reconnecting the server. Until then, `opendyv_update` returns
  `restart_required` without contacting GitHub.

A failure returns `isError` with an `error` message. Send
`notifications/cancelled` with the call's request ID, or close stdin, to
interrupt an update. Either way the binary stays as it was and opendyv
removes its scratch files. A signal stops the server at once, which can
leave those files beside the binary. In a Microsoft Store package, the
check and the update return the Store instruction.

### `opendyv fork`

`opendyv fork` checkpoints a saved workspace, runs each instruction as a
branch in its own confined ghost desktop, and exports the one branch you
approve to a new directory. It runs only on Linux and needs the
[confinement prerequisites](security.md#fork-branches). Audio stays off,
and every branch works on its own copy of the checkpoint, so the original
workspace is never written.

```sh
opendyv fork --workspace ~/notes --max-concurrent 3 --ghost-size 1280x720 \
  --launch 'code {workspace}' \
  --branch 'compact=Make the plan compact' --branch 'columns=Put the plan in columns'
```

- `--workspace DIR` names the saved directory to checkpoint. Save and close
  every document in it first, because the checkpoint refuses editor lock
  and swap files such as `.~lock.*`, `~$*`, `.#*` and `*.swp`. It also
  refuses hard links, non-UTF-8 names and a workspace that changes while
  opendyv copies it.
- `--storage DIR` holds the branch copies and defaults to
  `$XDG_STATE_HOME/opendyv/fork`. It must be private to your user and
  outside the workspace.
- `--max-concurrent N` runs at most N branches at once, from 1 to 16, and
  queues the rest. The default is 2.
- `--launch COMMAND` starts an application in each branch's ghost, with
  `{workspace}` replaced by that branch's copy. The same rules as
  [`run --launch`](#ghost-desktop-options) apply, so name a supported
  executable directly.
- `--branch NAME=INSTRUCTION` starts a branch before opendyv reads stdin.
  Repeat it for each branch.
- `--dry-run` opens no EIS connection in any branch, so Skydive's commands
  inject no input. The ghosts and applications still start.

The signaling, discovery and model flags from `run` apply to every branch.
`opendyv fork` does not accept CLI privacy or lens flags, though each branch
loads and enforces the active profile from `preferences.json` inside its
isolated ghost desktop (fork launches started from `opendyv gui` also carry
the launcher's session privacy options; confirmation gates fail closed with
`confirmation_unavailable` in non-interactive fork branches).
Commands arrive as JSON, one per line on stdin, and events leave as JSON
lines on stdout.

| Command | Effect |
| --- | --- |
| `{"cmd":"branch","name":"N","instruction":"..."}` | Adds a branch. An optional `signaling_url` sends it to another endpoint. |
| `{"cmd":"cancel","branch":"N"}` | Cancels a queued or running branch. |
| `{"cmd":"continue","branch":"N","instruction":"..."}` | Runs a completed branch again and clears its approval. |
| `{"cmd":"approve","branch":"N","review":"R"}` | Approves the review that the branch's latest `completed` event names. |
| `{"cmd":"keep","branch":"N","review":"R","destination":"DIR"}` | Exports the approved branch to a new directory, stops every branch and exits. |
| `{"cmd":"discard"}` | Stops every branch, exports nothing and exits. |
| `{"cmd":"stop"}` | Stops every branch and exits. End of input and Ctrl-C do the same. |
| `{"cmd":"status"}` | Repeats the latest event for every branch. |

A command can name a branch by its name or by the `id` its events carry.
The `checkpoint` event lists every file with its size and SHA-256. Each
`branch` event carries the branch's `status`: `queued`, `running`,
`cancelled`, `failed` with an `error`, or `completed`. A completed branch
also carries a `review` token, `approved`, a content `digest`, a `preview`
and a `changes` list. The `preview` holds the frame's size and
`rgba_sha256`, and it is null when you pass `--no-video`. Each change has a
`path`, a `kind` of `added`, `modified` or `deleted`, and a text `diff`.
The `diff` is null for directories, binary files, files over 64 KiB and
changes that leave the text the same, such as a mode change. It is also
null once one branch's diffs reach 1 MiB. Refused commands produce a `rejected` event with a message
and change nothing. The run ends with `kept` when an export succeeds and
with `closed`, whose `reason` is `kept`, `discarded`, `stopped` or `failed`.

An approval holds only for the review it names. `keep` refuses another
branch's review, a branch that has not been approved, and a branch whose
files changed after the review. It also refuses a destination that already
exists, and a failed export leaves no partial directory behind.

In the launcher, **Fork** opens the **Fork a workspace** panel. Fill in
**Workspace**, **Storage**, **App launch** and **Parallel branches**, choose
**Checkpoint**, then **Add branch** for each instruction. Each completed
branch shows its preview and diffs with **Approve** and **Continue**, and
**Keep this one** exports it after approval. **Discard all** stops every
branch and exports nothing.

### `opendyv gui`

The Windows MSIX Start menu entry opens an idle launcher locked in dry
run. To allow live input, explicitly launch `opendyv gui` from a terminal.
Confirm which executable your PATH selects if you also have a portable copy.

The launcher takes the [same flags and optional prompt as `run`](#opendyv-run-prompt),
plus `--curtain-hotkey`. With a prompt, it starts the session as the window
opens. Otherwise, choose Connect or send your first prompt to start a session.

```sh
opendyv gui --dry-run --no-audio --no-video
```

Check the mode before you connect. LIVE CONTROL lets Skydive use your mouse
and keyboard. DRY RUN disables that input, but you still share your screen
and microphone unless you turn them off as in the example. You can change
the mode while disconnected. If you launch with `--dry-run`, the launcher
stays in DRY RUN until you quit.

The window shows the session status, safety decisions, command results and
[privacy audit lines](#privacy-options). In LIVE CONTROL, choose **Approve**
or **Deny** when a **Local privacy check** or **Skydive request** appears.
Clicking outside the dialog or waiting 60 seconds denies the request.
The dialog closes without approval if you close the launcher, disconnect
or Skydive cancels the request. In DRY RUN the launcher simulates approval.

**Curtain** in the header raises the [privacy curtain](#opendyv-run-prompt),
and **CURTAIN ON** lowers it, as `/curtain` does. So do `/curtain` in the
prompt and the launcher's key chord while the window has focus: Ctrl+Shift+P
unless `--curtain-hotkey` names another chord, such as `alt+f9`, or `none`.
The chord needs Ctrl, Cmd or Alt. Raised before you connect, the curtain is
up from the session's first frame. A session that ends with the curtain up
leaves it up for the next one.

**Masks** in the header opens the mask editor, before or during a session.
Drag on the canvas to draw a zone. **Exclude** hides the area you draw, and
**Spotlight** hides everything outside it. A very short drag draws
nothing, and Esc cancels a drag in progress. Esc also stops a running
session, as it always does. Click a zone to select it, and click it again
to deselect it. Drag the selected
zone to move it, or drag its edges or corners to resize it. A drag
anywhere else, even inside another zone, draws a new one. Rename the
selected zone, turn it off, save it to Preferences or delete it.
**Invert** turns your exclusions into spotlights, and back, so the area
an exclusion hid becomes the only visible part of the screen. With more
than one zone, the video and input stay fully masked until every zone
has flipped. **Undo** reverses the last edit, except a save to
Preferences. It forgets edits made under another privacy profile and
edits to a zone saved to Preferences since.

New zones stay for the session unless you choose **Saved** before you
draw. Session zones last until you quit the launcher, so the next session
starts with them too. Each edit applies to the session at once: the next
frame masks the zone behind a keyframe, and the session refuses input
inside it. Zones set by launch flags show a lock and can't be changed.

**Draw on screen** draws a zone over your desktop instead of the canvas,
for the display a session captures or, before you connect, the one it
would capture. It dims the display, and on X11 the pointer becomes a
crosshair. Drag over the area you want, and press Esc or right-click to
cancel. The zone takes the
**Exclude** or **Spotlight** and **Saved** choices above it, as a canvas
drag does. While the selector is open, the video shows the whole display
masked and the session refuses all input, so the model can neither see
the selector nor end it. A cancelled or failed selection adds nothing.

**Outline zones on screen** draws a thin border around each zone that
applies to that display, for you only: red inside an exclusion, green
outside a spotlight, and yellow around the display while the curtain is
up. It follows your edits and reveals, and clicks pass through it. The
video never shows the border: each line lies where the video is masked,
and opendyv masks each line's area itself from before the line appears
until a moment after it goes.

Both tools need a desktop where opendyv can keep its window out of the
video: X11 with a compositing manager, or a Wayland compositor with
`wlr-layer-shell` such as Sway or Hyprland. On GNOME and KDE Plasma under
Wayland, and in `--ghost` sessions, the editor hides them and says why.
A separate `opendyv run` on the same display masks them and refuses input
under them too: opendyv shares what each tool covers through
`$XDG_RUNTIME_DIR`. Without that directory the tools don't open.

**Take snapshot** shows a still picture of the display a session captures
under the zones. On Wayland, your desktop asks you to share a screen
first. If a session then captures another display, the launcher drops
the snapshot. The
picture stays on your computer, and the launcher hides it while a
session shares your screen, because the shared video would show the
launcher's copy. **View as model sees**
draws the zones opaque, as the video sends them, and shows nothing while
the curtain is up. It doesn't draw masks
from app rules, which need live window positions.

During a session you can reveal one mask for a while. Right-click an
enabled Exclude zone on the canvas or in the list under it, or choose
**Reveal** on the selected zone. **Preferences** has the same button for
zones in **Desktop Regions**, and for deny rules and presets in
**Applications**.

- **Reveal for 15 seconds** and **Reveal for 60 seconds** end on a timer.
- **Reveal until its window loses focus** starts at once. Switch to a
  window that the mask hides within 15 seconds. The mask comes back when
  focus goes to any other window, including another window of the same app.
  This choice needs a desktop that reports window focus, so it appears on
  X11 and Sway and not on GNOME or KDE under Wayland. If window tracking
  fails or falls behind, the mask comes back.
- **Mask again now** ends a reveal early.

While a mask is revealed, the model sees the area and can act on it. When
the reveal ends, the next frame masks the area behind a keyframe and the
session refuses input there again, even if the launcher is minimized. A
reveal lifts only the mask you chose: another zone or rule over the same
area stays, and so does the curtain. Raising the curtain, switching
profiles or changing the mask ends its reveal. Reveals are never saved,
end with the session and can't lift a mask set by a launch flag. The
privacy badge shows how many masks are revealed.

The privacy badge counts enabled app rules, zones and spotlights in the
saved profile while disconnected and in the live policy during a session.
It also shows when the curtain is on. Below the badge, and in **Preferences ->
Applications** (as well as the **Ghost preview** header), **Pick window** and
**Windows** provide live application privacy controls:

- **Pick window** targets a window interactively without forwarding the click
  or cancellation to the target app. On X11 and Sway it runs the desktop
  click-to-target picker; during a live `--ghost` session with video, it arms
  a crosshair directly over the launcher's ghost preview canvas. Esc or
  right-click cancels without changing preferences or stopping a running
  session.
- After targeting a window, a local confirmation popover shows the app's name,
  identities (`app_id`, `WM_CLASS`, executable, `bundle_id`), and sanitized
  local title (never sent over the wire) with actions:
  - **Block this app always**: saves a persistent `Deny` rule (with an empty
    mask label) to Preferences, masks the very next frame behind a keyframe,
    and blocks input to the app immediately.
  - **Block this app (this session)**: applies a session-only `Deny` rule
    immediately without modifying `preferences.json`; it does not carry over to
    the next session.
  - **Block windows with this title pattern**: edits a `*`/`?` title glob
    (optionally limited to the targeted app) and saves it permanently or for
    the current session.
  - **Share only this app (App Lens)**: switches a running video session into
    an App Lens for the target app immediately (disabled when locked by
    `--app-lens` / `--workspace-lens` or `--no-video`). Choose **Exit lens** on
    the toolbar to return to the full display.
  - **Always allow this app**: saves a persistent `Allow` rule for Allowlist
    mode or `mask_unknown_windows` (disabled when locked by launch flags; deny
    rules and presets still take precedence).
- **Windows** opens a live searchable running-windows list showing each tracked
  window's icon/name, identifier, sanitized local title, live status badge
  (**Visible**, **Masked**, **Denied**, **Pending**, **Lensed**), and one-click
  **Block always**, **Block session**, **Allow**, **Lens**, and **More…**
  actions. The list updates live as windows open or close and as rules, reveals
  or App Lens change, including inside `--ghost` desktops.
- When a live desktop session shares your screen with **Hide the launcher**
  (`mask_self`) turned off, local window titles and title globs in the picker
  and running-windows list stay hidden by default so the shared video cannot
  reveal them, with a one-click **Hide launcher** button.
- On Wayland compositors that do not expose global window geometry (such as
  GNOME or KDE), **Pick window** and **Windows** return immediately without
  hanging and offer both **Start Portal App Lens** / **Switch to Portal App
  Lens** (watch-only XDG ScreenCast window chooser, usable before or during a
  live session) and a searchable local list of running processes (current user
  executable basenames only) and installed `.desktop` applications.

In **Preferences**, open **Automatic Shields** to mask unknown windows. Select
the pending count to review them.

- **Reveal once (this session)** accepts one window until it closes or
  the session ends.
- **Always allow** and **Always block** save a rule for the app. These
  choices need an app identifier. A deny rule still takes precedence.
- A command-line allowlist or `--mask-unknown-windows` disables both reveal
  options. You can still block an app.

If saving fails, the change applies to the current session. Choose **Retry
save** in the launcher to write it to disk. You can retry after disconnecting
while the launcher stays open. A new session starts from the file on disk.

The annotation preview places pixel coordinates on the picture the session
last sent, which `--max-width` can make smaller than the desktop. Before the
first frame, and with `--no-video`, it treats them as desktop units.

Clear or `/clear` removes the annotations from the preview, the desktop and
the shared video and sends `annotations.clear` when connected. To end the session, choose Disconnect or STOP, press Esc
with the launcher focused, or close the window. The launcher waits for
input release and for capture and audio workers to exit before you can
connect again.

#### Procedures in the launcher

Choose **Record procedure** before connecting, or start with
`opendyv gui --record-procedure --save-as-procedure draft.json`.
After a successful session with actions, **Save as procedure** opens the
draft editor. Check **File** and choose **Save as procedure** there to
write a new file. To load a file while disconnected, choose **Procedures**,
enter its path and select **Open**.

Choose **Review edited draft and bind inputs** after editing. Fill in the
observer port, scope and current inputs for [your mode](#opendyv-procedure).
For **Author validation**, supply the original inputs or session UUID,
then choose **I reviewed the steps. Validate by teaching**. After it
passes, enter a new path and choose **Save verified copy**.

Use **Teach** to see each target in the preview, **Verify** to check an
existing result or **Dry run** to list the steps.
**Preview live run** requires live mode
outside a ghost desktop and asks you to **Allow live control once**.
Choose **STOP (Esc)** or press Esc with the window focused to cancel.

#### Updates in the launcher

When a newer stable release is out, a banner above the launcher's header
names it and the installed version, with **Update** and **Dismiss**. The
banner reads the same saved answer as the [update notice](#update-notices),
and the launcher starts the same background check when it opens. While it
runs, the launcher reads the saved answer and the dismissal again every 2
seconds, so a dismissal from a terminal, an MCP client or another launcher
clears the banner within 2 seconds. The launcher's sessions never show the
screen card, so you see one notice at a time.

- **Dismiss** hides the notice for that release everywhere, as
  `opendyv update --dismiss` does, until a newer release is out.
- **Update** does what `opendyv update` does, and the window stays
  responsive while it runs. On a standalone installation, opendyv
  downloads and verifies the release and replaces the binary. The banner
  then tells you to restart opendyv and shows the result of the
  provenance check. A managed installation gets its package manager's
  instructions and keeps its binary.
- When the saved answer already names the package manager, the banner
  shows its instructions in place of **Update** and looks nothing up.
- **Cancel**, or closing the launcher, stops the update where Ctrl+C
  stops `opendyv update`. The binary is then either the old one or the new
  one, and the launcher waits for the update to stop before it exits.
- **Update** is off during a session, because the session's remote input
  can click the launcher. Disconnect to update.

The banner is off whenever the update notice is: with
`OPENDYV_NO_UPDATE_CHECK` or `CI` set, and in Microsoft Store packages. See
[ADR-0015](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0015-update-from-the-launcher.md).

### `opendyv exec <COMMAND>`

Parses and executes a single Skydive DSL command locally against the primary
display, prints the JSON execution result, and releases any held inputs.

- `--dry-run`: parse and log the command without initializing input backends or
  injecting events.
- The [privacy options](#privacy-options), except `--audit-window-titles`.
  `exec` applies the saved privacy profile with them, even with `--dry-run`,
  and a refused command's `error` gives the reason.

```sh
opendyv exec "move 640,360" --dry-run
```

### `opendyv privacy`

Inspect saved privacy preferences and compositor window-tracking capability, or
persist application rules in `preferences.json`. Every subcommand respects
`OPENDYV_CONFIG_DIR` (when set to an absolute path) and fails closed if the
preferences file is unreadable, invalid, uses an unknown field or newer schema,
or has unsafe permissions on Unix.

```sh
opendyv privacy status --json
opendyv privacy list
opendyv privacy pick
opendyv privacy pick --block --profile Coding
opendyv privacy pick --allow --title "*Docs*" --profile Single-App
opendyv privacy block-app app_id=org.example.Vault
opendyv privacy block-app firefox --title "*Private*" --profile Coding
opendyv privacy allow-app app_id=org.example.Editor --title "*Docs*" --profile Single-App
opendyv privacy unblock-app org.example.Vault
```

- `opendyv privacy status [--profile NAME] [--json]`: print the preferences
  file status, active profile, available profiles, rule and region counts,
  enabled presets, shields, input gates, denied hotkeys, saved lens summary
  (`saved_lens` with kind, children and `profile` source), compositor
  window-tracking capability (`full`, `identity_only`, or `unavailable` with
  its source and limits), App Lens capability (checking desktop tracking and
  passive Wayland ScreenCast portal `SOURCE_TYPE_WINDOW` support; an idle
  portal reports `false` because passive probes do not activate D-Bus
  services), AT-SPI2 availability, and lock monitor availability. `status`
  never prints saved rule names, app identifiers, title patterns, region
  labels, saved lens targets, window titles, or custom secret patterns.
- `opendyv privacy list [--profile NAME] [--json]`: list currently tracked
  windows (when the desktop's window tracker is available) with their
  evaluated status under the saved profile (`visible`, `masked` for windows
  covered by saved exclude regions on any display they overlap, outside
  spotlights, on a Sway output masked by a shown protected window, or
  inheriting protection from a protected owner, `denied`, `not_allowlisted`,
  `pending`, `self_window`, `notification`, or `unknown` when saved regions
  exist but authoritative display geometry cannot be read), followed by saved
  app rules, enabled presets, and saved regions. Because `list` evaluates the
  saved profile in `preferences.json` (`evaluation_scope: "saved_profile"`),
  it does not read in-memory state from a running session such as a live
  curtain, App Lens, command-line overrides, or per-session "Reveal once"
  acknowledgements; under `mask_unknown_windows`, any window without a saved
  allow rule reports `pending`. Tracked window titles and identities stay local
  and are sanitized to strip terminal escape sequences, control characters, and
  Unicode bidirectional override controls. Custom secret patterns are never
  listed.
- `opendyv privacy block-app <NAME> [--title GLOB] [--profile NAME]`: save a
  persistent `deny` rule for `<NAME>` in the selected profile (or the active
  profile by default), preserving unrelated rules, presets, regions, shields,
  and other profiles. `<NAME>` takes `[FIELD=]ID` where `FIELD` is `app_id`,
  `wm_class`, `executable`, or `bundle_id`; without `FIELD=`, opendyv saves
  one rule per identity field. Pass the executable basename without a path
  (for example, `executable=keepassxc`), because Linux window trackers report
  only the executable filename. When `--title GLOB` is given, every generated
  rule requires both the app identity and the title glob together rather than
  broadening the match. Saved or re-enabled deny rules keep their mask label
  empty so shared masks never reveal the app name or title pattern.
- `opendyv privacy allow-app <NAME> [--title GLOB] [--profile NAME]`: save a
  persistent `allow` rule with the same `[FIELD=]ID` and `--title GLOB`
  matching rules. It does not change `app_policy_mode` or remove existing
  `deny` rules; deny rules and presets continue to take precedence over allow
  rules.
- `opendyv privacy unblock-app <NAME> [--title GLOB] [--profile NAME]`: remove
  matching saved `deny` rules for `<NAME>` from the selected profile while
  preserving `allow` rules, title-only rules, presets, unrelated rules, and
  other profiles. Pass `--title GLOB` to remove only rules matching that title
  pattern. Exits nonzero without modifying preferences if no saved block rule
  matches, and notes any enabled preset that still blocks the app.
- `opendyv privacy pick [--block | --allow] [--title GLOB] [--profile NAME] [--json]`:
  interactively click a window to inspect its local identity (`app_id`,
  `wm_class`, `wm_instance`, `executable`, `bundle_id`, and sanitized local
  title) and optionally persist a `deny` (`--block`) or `allow` (`--allow`)
  rule in `preferences.json` using the same locked save and empty deny mask
  label rules as `block-app` and `allow-app`. `--title GLOB` requires `--block`
  or `--allow`. On X11, opendyv grabs the pointer and keyboard with a crosshair
  cursor; on Sway/wlroots (and ghost desktops), it maps a temporary opaque
  `wlr-layer-shell` selection overlay across outputs showing only tracked
  top-level windows (so untracked popups or layer surfaces cannot occlude the
  clicked target, and mid-click layout changes are rejected as ambiguous). In
  both cases the picker consumes both press and release without forwarding the
  click or cancellation to the target window, resolves the clicked top-level
  client via the window tracker, and releases its grabs or overlay on selection,
  Esc, right click, errors, or interruption. Cancellation, empty desktop clicks,
  ambiguous targets, or windows with no stable app identity exit nonzero without
  modifying `preferences.json`. `pick` exits `0` only when a window is picked
  and `1` on cancellation, empty desktop, ambiguous target, or an unsupported
  compositor/platform. On unsupported Wayland compositors (such as
  GNOME or KDE), `pick` exits promptly without hanging or editing preferences
  and offers both XDG ScreenCast portal App Lens
  (`opendyv run --app-lens portal`) and a local list of running processes
  (current user, executable basename only) and installed `.desktop`
  applications. On Windows and macOS, interactive click-to-target `pick` is not
  yet implemented and returns `unsupported` with an empty fallback app list
  (use `block-app` / `allow-app` or **Preferences -> Applications** instead).

## Environment variables

| Variable | Effect |
| --- | --- |
| `OPENDYV_CONFIG_DIR` | Overrides the config directory holding `preferences.json` and update-check cache files (must be an absolute path; defaults to `$XDG_CONFIG_HOME/opendyv` on Linux, `~/Library/Application Support/opendyv` on macOS, `%APPDATA%\opendyv\config` on Windows) |
| `OPENDYV_RELEASES_URL` | Overrides `https://github.com/OttoOps/opendyv/releases`. Use a trusted HTTPS base URL without credentials, query or fragment. HTTP works only on `localhost` or `127.0.0.1`. |
| `OPENDYV_GH` | Selects the GitHub CLI executable for build verification. An empty or unset value uses `gh` on `PATH`. |
| `GH_TOKEN`, `GITHUB_TOKEN` | If you set either variable, opendyv treats a failed `gh` token lookup as an error even if you appear signed out. |
| `OPENDYV_NO_UPDATE_CHECK` | Turns off the [update notice](#update-notices) and its daily release check unless empty, `0` or `false`. |
| `CI` | Turns off the update notice and check the same way. |
| `SNAP`, `FLATPAK_ID` | Identify a Snap or Flatpak installation for `update`. |
| `CARGO_TARGET_DIR` | Identifies Cargo build output that you need to rebuild from source. |
| `LOCALAPPDATA`, `SCOOP`, `SCOOP_GLOBAL` | Help `update` recognize WinGet links and Scoop installations. |
| `ProgramFiles`, `ProgramFiles(x86)`, `ProgramData`, `SystemRoot` | Identify system directories where `update` defers to the original installer. |
| `OPENDYV_ACCESS_TOKEN` | Bearer token override (skips Codex file/RPC discovery) |
| `OPENDYV_ACCOUNT_ID` | Optional ChatGPT account ID used alongside `OPENDYV_ACCESS_TOKEN` |
| `OPENDYV_BACKEND_URL` | Default for `--backend-url` in `probe`, `run` and `gui` |
| `OPENDYV_SIGNALING_URL` | Default for `--signaling-url` in `run` and `gui` |
| `OPENDYV_INPUT_BACKEND` | Set to `perfuncted` on Linux to opt into the [Perfuncted backend](perfuncted.md) |
| `LIBEI_SOCKET` | EIS socket to use for Wayland input before asking the XDG Desktop Portal; see [Platform support](platforms.md#wayland-input-backends) |
| `YDOTOOL_SOCKET` | The only `ydotoold` socket the Wayland `ydotool` backend tries; unset, it tries `$XDG_RUNTIME_DIR/.ydotool_socket`, then `/tmp/.ydotool_socket` |
| `OPENDYV_LAB_LOG` | Default JSONL event log path for `opendyv-lab` |
| `CODEX_HOME` | Directory containing `auth.json` (defaults to `~/.codex`) |
| `CODEX_CLI_PATH` | Explicit path to the `codex` CLI binary |
| `RUST_LOG` | `tracing_subscriber` filter (defaults to `info`) |
