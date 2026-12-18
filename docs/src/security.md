# Security model

`opendyv` handles OAuth bearer tokens, streams screen frames over WebRTC, and
can inject pointer and keyboard input into the active desktop session. The
safeguards below describe its trust boundary and how credentials, endpoints,
and input execution are constrained.

## Trust boundary

`opendyv` runs as the invoking OS user. Other processes running as the same OS
user share the same desktop session and `~/.codex/auth.json` trust boundary.

## Local procedures

Treat a [procedure](cli.md#opendyv-procedure) you receive as untrusted
data. Opening a file checks its JSON and resets its status to `draft`,
even if the author saved it as `verified`. Opening and reviewing a file
perform no actions, evaluate no evidence and initialize no input backend.
Review checks completeness. Read the targets, explanations, input names
and checks yourself before you bind any values.

### Private inputs

The recorder keeps action kinds and replaces typed text with private
input names. It omits raw values, coordinates, credentials, approvals,
screen recordings and audio. Validation saves no example data or current
bindings in the procedure. Anything you write into a target or explanation
travels with the file, so keep those fields free of private data.

Supply private values in the masked GUI fields or a local bindings file
at use time. Keep the bindings file out of the copy you share. The target
application receives the text you authorize Run to type. Check the
`private` flag on every text input, since a procedure that types a private
value disables `ydotool`, including the portal fallback, to keep it out
of process arguments. Before the first action, opendyv rejects text
bindings with control characters such as Tab and newline.

### Desktop control

Choose a trusted local observer. The procedure can't pick the port or
scope. opendyv reads a JSON snapshot over TCP on `127.0.0.1` and requires
the exact application/window/ancestor scope you supplied. A process on
that port can report false targets. Loopback and a matching scope alone
can't authenticate it.

Teach and Validate observe the desktop while you operate it. Verify
reads only the final evidence. These modes and `procedure run --dry-run`
never initialize a desktop input backend or inject events. A dry run
lists the actions without checking whether the controls exist.

Live Run previews the actions and scope and asks for fresh consent on
each invocation. The CLI requires an interactive terminal for both input
and output and a matching confirmation code. The GUI offers **Allow live
control once**. Declining or cancelling the prompt leaves the input
backend closed. Approval covers the listed actions on your current
desktop. A saved file carries no authority to approve a run.

Before each action, Run checks the observer's primary display and
coordinate space against the input backend and looks for one control
with the specified role and name. For a click, the observer must check
across windows and report `owns_center: true` for the click point.
For typing, the target must be the only focused control in the snapshot.
Keep the desktop stable because focus and window positions can change
after the observer samples them.

Run checks each step's expected result before continuing. On cancellation
or failure, opendyv shuts down the input executor and attempts to release
held keys and buttons. Cancelling can't undo actions that already ran.
Recording a Skydive session leaves its existing
[confirmation and cancellation rules](cli.md#opendyv-run-prompt) in place.

Procedure Teach, Validate, Run and UI-checked Verify enforce the active
[privacy firewall](#privacy-firewall) from saved preferences, launcher
curtain and mask zones, and CLI privacy flags. If a step target or `ui_visible`
check falls inside a masked region, outside a spotlight, in a denied app, or
behind an active curtain or unavailable mask source, opendyv fails closed
before highlighting, certifying, or injecting input without silently skipping
the step. Recording (`--record-procedure`) shares the session's pre-encoder
masker and input firewall, and refuses to draft a procedure when any action is
blocked by privacy policy.

### Read-only evidence

Version 1 supports three declarative checks. A procedure can't supply a
script to evaluate a result.

| Check | Evidence required to pass |
| --- | --- |
| `ui_visible` | The observer reports a control with the given role and name in scope. |
| `file_exists` | The bound path points to a regular file. This says nothing about its contents. |
| `csv_projection` | The output has exactly the listed columns in order and all matching source rows, with the same values and duplicate counts. Row order can differ. |

For a CSV check, opendyv opens separate source and output files for
reading, each at most 16 MiB. It compares the source's filter column
with the bound string. A missing row or an extra column fails the check.
Unavailable evidence, such as a missing source file, makes the check
unverifiable. Verify exits nonzero in either case. It never repeats the
steps or writes to the files.

Verify can inspect an old export. During Teach, Validate and live Run,
an existing output must change in size or modification time. If a step
expects a control to appear and it's already visible, restore the
starting state before trying again.

## MCP trust boundary

A client registered for [live MCP tasks](cli.md#opendyv-mcp) can start
desktop sessions as your OS user. Choose a client you trust to ask you
about confirmations. Skydive can run commands without asking for a
confirmation, and the client can send status text and diagnostics to its
model provider.

1. You set the input mode, media flags, privacy flags and endpoints when you
   start the server. Every session applies your persisted privacy profile and
   the server's CLI privacy locks. The task accepts only `prompt`,
   `timeout_secs` and optional restrict-only session `privacy` additions. Tool
   arguments and prompts can't change the mode, redirect credentials, persist
   edits, or weaken, disable or remove any local privacy rule or CLI lock.
2. For a live Skydive `confirm` or a local `--confirm-on-*` privacy gate, the
   client must declare elicitation support and return `accept` with `approve`
   set to the boolean `true` for that request. Approval defaults to false. The
   client is responsible for asking you. Local privacy confirmation prompts
   omit app names and window titles. A tool argument or result can't approve an
   action. Dry runs simulate approval unless Skydive cancels the request or a
   safety check blocks it, while still enforcing non-confirmation privacy
   blocks.
3. MCP uses stdin and stdout only. There's no TCP or HTTP listener for MCP.
   Skydive sessions still use the network.
4. Before writing an MCP message, opendyv redacts the access token and
   account ID from resolved credentials and the environment. This includes
   errors, progress, confirmation requests and both forms of the tool result.
5. MCP never returns screen frames. Skydive still receives video unless
   you pass `--no-video`, even in a dry run.
6. The server leaves the microphone and playback off unless you opt in
   with `--audio`.
7. Each server process allows one active task. Separate processes can
   still act on the same desktop.
8. Wayland sessions use the same ScreenCast and RemoteDesktop portal
   consent prompts as other sessions when those portals handle capture
   and input. [Other input backends](#input-consent-on-wayland) can work
   without a portal prompt.
9. Cancellation, timeout and stdin EOF follow the same shutdown path as
   `/quit`. The runner interrupts the current command, releases held keys
   and buttons, and stops capture and audio before the server exits or
   accepts another task.
10. The client can replace the binary that runs the server.
    `opendyv_update` installs only the latest stable release, after the
    same checksum, provenance and version checks as `opendyv update`, and
    leaves a managed installation to its package manager. Tool arguments
    can't choose a version or a download location.

## Ghost desktops

**A ghost uses your real home directory.** In Phase 1, applications run
as your user and can read or change files in `$HOME`. If an editor saves
a file there, the edit survives shutdown. Only launch applications you
trust. With `run` and `gui`, audio still uses your devices unless you pass
`--no-audio`. With `mcp`, audio stays off unless you pass `--audio`.
The applications in an `opendyv fork` branch run confined, as
[Fork branches](#fork-branches) describes.

With `--ghost`, opendyv reads pixels only from the ghost's Wayland socket,
tracks windows only over the ghost's Sway IPC socket (verified against the
ghost Wayland compositor's peer PID), queries accessibility only on the
ghost's private D-Bus session socket, and sends input only through its
private EIS socket. A missing, stale, or disconnected ghost source fails
closed (curtaining both encoded video and the launcher preview, and blocking
input) with zero fallback to host `$SWAYSOCK`, `$DISPLAY`, host
`$DBUS_SESSION_BUS_ADDRESS`, host window pickers, or host desktop capture
and input backends. Ghost sessions also isolate launcher screen guards from
host `$XDG_RUNTIME_DIR` guard files, apply privacy redaction before
publishing live launcher previews and fork branch preview frames, and wire
takeover/hand-back hooks into the live executor, window tracker, and video
keyframe gate (coordinating with interactive preview takeover in #170 so
takeover releases held agent input and keeps privacy masking active, while
hand-back blocks agent input until a fresh post-settle window snapshot and
post-hand-back IDR keyframe write complete).
With `--ghost --dry-run`, opendyv skips the input worker
and EIS bridge, opens no EIS connection and injects no events. It still
starts the applications you request and shares the ghost unless you pass
`--no-video`.

A browser or editor can forward a second launch to an instance on your
desktop. To prevent that, opendyv gives each supported browser or editor
a fresh profile or user data directory. It refuses unknown launchers and
conflicting profile or display options. It removes `OPENDYV_ACCESS_TOKEN`
and `OPENDYV_ACCOUNT_ID` from the environment of the supervisor and its
children. Those changes leave the application's access to your files intact.

The supervisor runs in a systemd user scope when available and acts as
a child subreaper so it can track applications that detach. On shutdown,
opendyv stops the ghost processes and removes the session directory,
including temporary profiles. If `SIGKILL` interrupts cleanup, the next
ghost start checks the directory locks and recorded supervisor identities,
stops abandoned sessions and removes their directories.

## Fork branches

`opendyv fork` runs each branch's applications under confinement and
refuses to start a branch it cannot confine. An application in a branch
can write only to that branch's copy of the workspace, to a private home
and runtime directory inside its ghost, and to `/dev/null`. Landlock
enforces those write rules. It also limits Unix socket connections to the
ghost's own Wayland display and private bus, blocks abstract sockets and
signals to processes outside the branch, and refuses device `ioctl`
requests. A seccomp filter refuses permission, owner, timestamp and
extended attribute changes, System V and POSIX IPC, and `io_uring`. Each
branch's applications run in their own cgroup, which opendyv freezes for
review and kills on cleanup.

The confinement needs Linux on x86_64 or aarch64 with Landlock ABI 9 or
newer. It also needs a cgroup v2 hierarchy in which your user can create a
child cgroup below opendyv's own, with the `cgroup.freeze` and
`cgroup.kill` files that Linux 5.14 added. A systemd user session usually
provides that cgroup. When any of these is missing, the branch fails with
"ghost write confinement is unavailable" and the missing requirement,
and nothing falls back to an unconfined application.

Programs that change a file's mode, owner, timestamps or extended
attributes get `EPERM`, inside the workspace too. An editor that restores a
file's mode on save may report an error, and a program that needs `/tmp`,
`/dev/shm`, your audio server or other local services on Unix sockets
loses those features in a branch.

The confinement limits where a branch can write, and these limits remain:

- Forks work only on local, file-backed work on Linux. A branch cannot fork
  a remote session, a cloud document or a web application's server state.
- Save and close documents first. The checkpoint holds only the files on
  disk, so unsaved application memory never reaches a branch, and opendyv
  refuses a workspace with editor lock files.
- opendyv starts each branch's applications fresh from the checkpoint and
  cannot clone a running process.
- Reads are not confined, so a branch application can read any file your
  user can read. Network access is unchanged, so a branch can reach TCP and
  UDP services, and a local service could write on its behalf.
- No branch can undo an external side effect. A message sent, a purchase
  made or a cloud document edited from a branch stays done after you
  discard that branch.
- You keep exactly one branch. opendyv does not merge the changes of
  several winners.

The original workspace stays unchanged when you keep, discard, cancel or
stop branches, and when a branch fails. After a `SIGKILL`, the next
`opendyv fork` with the same storage removes the abandoned copies and
ghost sessions without touching the workspace.

## Input consent on Wayland

When `opendyv` uses the XDG Desktop Portal `RemoteDesktop` interface for
Wayland input, the compositor asks you before granting control. If you deny or
cancel that prompt, `opendyv` does not fall back to `ydotool`. A direct
`$LIBEI_SOCKET` connection, `ydotool`, and Perfuncted show no such prompt. See
[Platform support](platforms.md#wayland-input-backends).

## Signal keys in opendyv's terminal

A peer's Ctrl+C can land in the terminal that runs `opendyv`, for example
after its click focuses that terminal. The terminal would turn the chord
into SIGINT and stop the session the same way your own Ctrl+C does. To
prevent that, `opendyv` compares what each key or text command could type
with its controlling terminal's signal keys, as `stty` sets them. When one
could match, it turns the signal keys off just before it injects the input
and back on one second after the keys come up. With the default `stty`
settings those keys are Ctrl+C, Ctrl+\\ and Ctrl+Z, plus Ctrl+Y on macOS.
If the chord lands in the terminal, the terminal shows `^C` and the session
goes on. A chord that lands in another application works as before, so copy
still copies.

- A Ctrl+C you type in that second shows `^C` and doesn't stop `opendyv`.
  Press it again after the second passes. `/quit` works throughout, and
  `opendyv` drops the control character, or a printable signal key, from your
  next line.
- ydotool, and the portal when the desktop gives it no keymap, send the key
  that sits in a character's place on a US-QWERTY keyboard. Your layout can
  turn that key into another character, so with these backends any Control
  chord counts as a possible signal key and opens the one-second window.
- The signal keys stay on while the input backend starts, including while a
  desktop consent prompt waits for you. They stay off while the peer holds
  keys that repeat a signal key, until it releases them.
- The signal keys stay off for at most about 10 seconds at a stretch, so a
  peer that holds a signal key or keeps sending them can't keep your Ctrl+C
  from stopping `opendyv`. A stretch ends only once they have been back on
  for 3 seconds, so short gaps between chords count toward it. When a stretch
  reaches 10 seconds, `opendyv` turns the signal keys back on and refuses
  input that could type one until they have been on for 3 seconds, and tells
  the peer each refused command failed. A signal key the peer still holds then
  repeats into the terminal, and if the terminal has focus it stops the
  session the way your own Ctrl+C would.
- If `opendyv` can't turn the signal keys off, it doesn't inject that input
  and tells the peer the command failed. It also refuses text that could
  type a signal key, such as text typed while the peer holds Control, since
  a long text would keep them off for as long as it takes to type. The peer
  can send that key with `press` or `hotkey` instead.
- `opendyv` changes only the terminal's `ISIG` flag, and only while it is
  the terminal's foreground job. It turns the flag back on when the session
  shuts down and when the process exits. If `opendyv` is killed while the
  flag is off and your shell doesn't restore it, run `stty isig`.
- A paste can't be checked, since `opendyv` doesn't read the clipboard.
  Ghost desktops and `--dry-run` leave the terminal alone, since their input
  can't reach it. Windows consoles aren't covered yet.

## Dry-run guarantees

Passing `--dry-run` to `opendyv run`, `gui`, `mcp` or `exec` processes commands
without initializing live input backends or injecting pointer or keyboard
events. Ink and annotation commands still update `opendyv`'s overlay state,
and the shared screen video shows the drawings. On Linux, the desktop overlay
window shows them on your screen too. It only draws and injects nothing.

`--dry-run` does not turn off screen sharing or microphone capture:
`opendyv run --dry-run` streams your screen whenever capture starts unless you
also pass `--no-video`, and streams microphone audio unless you also pass
`--no-audio`. It approves confirmation requests without a prompt,
because nothing is injected; a confirmation that Skydive cancels or a safety
check denies stays refused. Start with `--dry-run` whenever testing a new
prompt, backend, or display configuration.

## Credential-bearing targets

Every backend (`tbo/primary`, `wham/usage`) and WebRTC signaling request
carries the OAuth bearer token:

- **No redirects**: `opendyv` never follows HTTP redirects on backend or
  signaling requests.
- **Transport rules**: `https://` is accepted for any host. Plain `http://` is
  accepted only for loopback hosts (`127.0.0.0/8`, `::1`, and `localhost`).
- **Loopback isolation**: requests to loopback hosts bypass any configured HTTP
  proxy, and `localhost` is pinned to `127.0.0.1` and `::1`.
- **Subprocess scrubbing**: `pf` (Perfuncted) is launched with
  `OPENDYV_ACCESS_TOKEN` and `OPENDYV_ACCOUNT_ID` removed from its environment.
  `ydotool` is not scrubbed: it inherits `opendyv`'s environment, including
  those two variables, plus `YDOTOOL_SOCKET` set to the socket `opendyv`
  found.
- **Bounded requests**: each backend request has a 15-second time budget, and
  a success body larger than 256 KiB after decoding is refused.

## Engine discovery

`opendyv run` sends your token to the signaling URL that `tbo/primary` returns
(see [engine discovery](cli.md#engine-discovery)), so that URL is checked
before anything is sent to it:

- It must pass the same transport rules as any other credential-bearing
  target.
- For a loopback backend, it must have the backend's origin.
- For any other backend, it must use `https://`. When the backend's origin is
  `https://chatgpt.com` on port 443, whether by default or through
  `--backend-url`, it may be `chatgpt.com`, a subdomain of `chatgpt.com`, or a
  subdomain of `openai.com`, on port 443. Otherwise it must have the backend's
  origin.
- A URL that fails these checks stops the run, and nothing is sent to it.
- `--signaling-url` and `OPENDYV_SIGNALING_URL` skip discovery and these
  checks, so set them only to an endpoint you trust with your token.
- When `--backend-url` is set, `opendyv` never falls back to the production
  signaling URL after a discovery failure.

## Output and error redaction

- The backend origin, primary URL, default model, discovery warnings, raw
  `tbo/primary` JSON, plan type, and backend request errors printed by
  `opendyv probe`, the discovery logs and errors from `opendyv run`, the
  connection errors `opendyv run` prints when it cannot connect to the
  signaling endpoint, the session ID lines, and debug answer logs replace the
  access token and the account ID with `<redacted>`. Numeric rate-limit fields
  printed by `probe` do not pass through credential redaction.
- The summary lines `probe` prints for the backend origin, primary URL, default
  model, plan, and discovery warnings, along with the backend origin,
  discovered origin, and default model that `opendyv run` logs, also strip
  `ESC [` CSI sequences and remove or collapse control characters into spaces.
  Other server-supplied text in those messages, including the raw `tbo/primary`
  JSON that `probe` prints, carries no such promise.
- Once a session runs, its status, safety, close, and server error messages,
  along with confirmation prompts, replace the access token with `<redacted>`
  and escape terminal control characters. The echoed initial prompt replaces
  the access token without escaping control characters. Local in-session outputs do
  not promise to redact the account ID, and local session errors or warnings
  carry no redaction promise.
- The auth diagnostics in `opendyv doctor` omit your access token, account ID
  value, and `auth.json` path, reporting authentication state, source type,
  token expiry, readiness summary and hints, and whether an account ID is
  present. Its local auth errors redact `OPENDYV_ACCESS_TOKEN` and
  `OPENDYV_ACCOUNT_ID`, strip `ESC [` CSI sequences, and remove or collapse
  control characters into spaces. Text-mode output applies that `ESC [` and
  control-character cleanup, without credential redaction, to display names;
  platform fields carry no credential redaction promise.
- The privacy section of `opendyv doctor` and `opendyv privacy status` name the
  preferences file, the active profile and any error loading the file. The local
  `/privacy` command also prints the [profile name](cli.md#privacy-profiles), so
  leave sensitive details out of it. A load error can quote text from the file,
  including rule and region IDs. Their summary fields and counts report rule,
  region, and saved/active lens presence, kind, children setting, and source
  (`flag` or `profile`) without naming any rule, region, lens target, window,
  or custom secret pattern.
  `opendyv privacy list` and `opendyv privacy pick` stay local and sanitize
  tracked window titles and identities to strip terminal escape sequences,
  control characters and Unicode bidirectional overrides, and never print
  custom secret patterns. On unsupported Wayland compositors, `pick`'s fallback
  app list reads only current-user executable basenames and installed
  `.desktop` metadata (never process command lines or environments). The MCP
  `opendyv_doctor` and `opendyv_privacy_status` tools leave out the file, its
  status and parse error, the profile name, rule and region names, lens targets,
  window titles and custom secret patterns, and MCP stderr `[privacy]` audit
  lines omit rule labels, region labels and window titles.
- Other output carries no redaction promise, including `opendyv auth status`,
  `opendyv auth login`, URL validation errors from command-line flags or
  environment variables such as `OPENDYV_BACKEND_URL`, and other logs at
  `RUST_LOG=debug`. `opendyv auth status` and `opendyv auth login` print your
  account ID and credential source. Read that output before you share it.
- Signaling logs name only the endpoint's origin, and transport errors from
  backend and signaling requests carry no request URL.
- An HTTP error body is displayed only when it is valid JSON of at most 64 KiB,
  decoded and redacted. Non-JSON or oversized error bodies are withheld, and
  the HTTP status is still reported when the body cannot be read.
- Answer JSON decoding errors report only the error kind, line, and column, and
  an empty or whitespace-only SDP reports a fixed empty-SDP error. Rejected SDP
  answers report an error without dumping their content, though the earlier
  debug answer log at `RUST_LOG=debug` can still contain the redacted SDP.

## Privacy firewall

[ADR-0005](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0005-privacy-firewall.md)
and [epic #180](https://github.com/OttoOps/opendyv/issues/180) describe a
privacy firewall, and part of it ships now. Every session reads the
privacy preferences file that `opendyv doctor` names, adds the
[privacy options](cli.md#privacy-options) you pass, paints the screen
regions and windows that the result protects opaque before H.264 encoding,
and refuses input aimed at them:

- Region masks and spotlights work on every desktop.
- An [App Lens](cli.md#app-lens) crops the video to one app, window or
  workspace, masks every other window in front of it, and refuses input
  outside it. A window, app or workspace lens needs window positions, so it
  runs on X11 and Sway and stops the session elsewhere. `--app-lens portal`
  streams one window from the desktop portal on other Wayland desktops, and
  refuses all input there, since the portal doesn't say where the window is.
- You can [reveal one mask for a while](cli.md#opendyv-gui) from the
  launcher during a session. The area is visible and takes input until the
  timer runs out or its window loses focus. No flag, saved setting or
  remote message can start a reveal, and a mask set by a launch flag can't
  be revealed. Turn on the self shield (`--mask-self`) to keep remote
  input off the launcher's controls.
- The mask editor can [draw a zone on screen](cli.md#opendyv-gui) and
  outline zones on screen on X11 and on `wlr-layer-shell` compositors. The
  video is masked and all input refused while you draw, and the outline is
  masked in the video wherever it shows, in every opendyv session of your
  account that shares your `$XDG_RUNTIME_DIR`. A shared record that can't
  be read masks every display whole and refuses all input. On GNOME and
  KDE Plasma under Wayland both tools are hidden.
- App and title rules, presets, and the unknown-window, notification and
  self shields need window positions. opendyv reads them on X11, on Sway, and
  inside Linux `--ghost` desktops (via the ghost Sway IPC socket). Elsewhere,
  a profile that has them stops the session before it connects.
- Interactive window targeting (**Pick window** and the live **Windows** list
  in the launcher and **Preferences -> Applications**) keeps window titles,
  identities and confirmation popovers local. Deny rules saved from the picker
  leave their mask label empty so shared frames never reveal the blocked app
  or title pattern. While a live desktop session streams your screen without
  `mask_self`, the picker UI hides local window titles by default so the
  launcher itself does not expose them in video. On compositors without global
  window geometry, the launcher offers the XDG ScreenCast window portal App
  Lens and a local list of current-user executable basenames and installed
  `.desktop` entries without hanging or modifying preferences.
- On Linux, `blank_on_screen_lock` watches logind and the desktop's
  ScreenSaver service when available. A lock from either raises the
  curtain. Unlocking leaves it up until you enter `/curtain` locally.
  If a monitor fails, wait for it to recover before resuming.
  Without a working monitor, including on Windows and macOS, a session
  with this shield enabled stops before it connects.
- On Linux, `mask_password_fields` covers visible password fields reported
  by AT-SPI2, with eight desktop pixels of padding on each side. It reads
  roles and geometry without reading field values. A field can appear
  between scans, and an application can omit or mislabel a field. For
  sensitive applications, deny the whole window.
- On Linux, `redact_secret_patterns` scans visible AT-SPI2 text locally
  before and after capture. The Default profile leaves it off. Strict
  and Coding turn it on. It looks for JWTs, Bearer tokens, OpenAI and
  GitHub tokens, AWS access key IDs, PEM private key headers and common
  password, key, token and secret assignments. You can
  [add your own patterns](cli.md#privacy-options).
  The scanner gives the masker the bounds of each match, or the whole
  text box if the application can't locate the match. A PEM private key
  header hides the whole text box because the key can span several lines.
  The scanner discards the text.
  A token split across nodes, drawn as an image or displayed between scans
  can still show through. Deny the window if you need to hide all its contents.
- Both detectors skip processes that own protected windows and cover their
  other visible windows too. On Wayland they need window positions from Sway.
  If several windows share a process, the mask covers each possible position.
  Without a working detector the session stops before connecting.
- Each secret scan allows up to 256 text nodes and 64 KiB of text.
  Exceeding either limit or the 240 ms scan deadline counts as a failure,
  so a large document can prevent the session from starting or pause it.
- When a source the profile needs fails during a session, the video shows
  a curtain that names the failure until the source recovers.
- Before any input reaches the desktop, `--dry-run` included, the client
  refuses a command that would reach a masked area, a denied or hidden
  window, a denied hotkey or anything outside a spotlight. A refusal
  releases held keys and buttons. Skydive gets only a
  [reason code](https://github.com/OttoOps/opendyv/blob/main/docs/protocol.md#privacy-refusals),
  which names no window title, app, rule label or region.
- The confirmation flags ask you on this machine before input switches
  apps or reaches a terminal or password field. The service can't answer them.
- `/curtain`, or the launcher's **Curtain** button or key chord, blanks
  the video and refuses all input until you lower it again. Raising it
  stops input already running and releases held keys and buttons. With the
  `mute_mic_on_curtain` shield on, it mutes the microphone too.
- Each refusal and question prints a `[privacy]` line locally. It names a
  window title only with `--audit-window-titles` and stderr sent to a file
  or a pipe, since a terminal on the shared screen is streamed.

Except for X11 pointer commands, the check
and the input aren't atomic, so one input event can still land on a window
that appears between them. Close or move anything you don't want to share
before you connect, and use `--dry-run` to keep input off.

## Reporting a vulnerability

Report suspected vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
See the full
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md)
for scope, disclosure handling, and what to strip from bug reports.
