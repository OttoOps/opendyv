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
confirmation, and the client can send status text, diagnostics, and (when
started with `--allow-control`) returned PNG screenshots to its model
provider.

1. You set the input mode, media flags, `--allow-control`, privacy flags and
   endpoints when you start the server. Every `skydive_task` and `control`
   session applies your persisted privacy profile and the server's CLI privacy
   locks. `skydive_task` accepts only `prompt`, `timeout_secs` and optional
   restrict-only session `privacy` additions. `control` is exposed only when
   started with `--allow-control` and accepts only `steps` (1 to 50 items),
   optional `timeout_secs` and optional restrict-only session `privacy`
   additions. Tool arguments and prompts can't enable `control`, change the
   mode, redirect credentials, persist edits, or weaken, disable or remove any
   local privacy rule or CLI lock.
2. For a live Skydive `confirm` or a local `--confirm-on-*` privacy gate (in
   both `skydive_task` and `control`), the client must declare elicitation
   support and return `accept` with `approve` set to the boolean `true` for
   that request. Approval defaults to false. The client is responsible for
   asking you. Local privacy confirmation prompts omit app names and window
   titles. A tool argument or result can't approve an action. Dry runs
   simulate approval unless Skydive cancels the request or a safety check
   blocks it, while still enforcing non-confirmation privacy blocks.
3. MCP uses stdin and stdout only. There's no TCP or HTTP listener for MCP.
   Skydive sessions use the network directly. `control` opens no Skydive
   network connection, though the MCP client can still send returned step
   results and screenshots over the network to its model provider.
4. Before writing an MCP message, opendyv redacts the access token and
   account ID from resolved credentials and the environment. This includes
   errors, progress, confirmation requests and both forms of the tool result.
   `control` omits typed text from per-step lines, error messages, progress
   messages and logs.
5. By default, MCP exposes no `control` tool and never returns screen frames.
   Skydive still receives video during `skydive_task` unless you pass
   `--no-video`, even in a dry run. Starting the server with
   `--allow-control` opens an explicit disclosure boundary. `control` returns
   a base64 `image/png` of the captured display or App Lens crop unless
   `--no-video` is set, and the MCP client may forward that image to its model
   provider or save it in transcripts. Every `control` frame passes through
   the same pre-encoder privacy masker (`MaskStage`) before PNG encoding, and
   `wait_still` compares post-redaction frames so changes inside masked areas
   cannot leak timing signals. Unusable preferences, missing required privacy
   sources, non-authoritative display layouts, or `wait_still` under
   `--no-video` fail closed before sending input and return no PNG. See
   [ADR-0028](https://github.com/OttoOps/opendyv/blob/main/docs/adr/0028-opt-in-local-mcp-control.md).
6. The server leaves the microphone and playback off unless you opt in
   with `--audio`.
7. Each server process allows one active desktop session at a time, so
   `skydive_task` and `control` are mutually exclusive. Separate processes can
   still act on the same desktop.
8. Wayland sessions use the same ScreenCast and RemoteDesktop portal
   consent prompts as other sessions when those portals handle capture
   and input. [Other input backends](#input-consent-on-wayland) can work
   without a portal prompt.
9. Cancellation, timeout, idle finish and stdin EOF follow the same
   shutdown path as `/quit`. The runner interrupts active commands, waits,
   `wait_still` polling, capture and elicitation, skips later steps, releases
   held keys and buttons, and stops capture, audio and any ghost desktop
   before the server exits or accepts another session.
10. The client can replace the binary that runs the server.
    `opendyv_update` installs only the latest stable release, after the
    same checksum, provenance and version checks as `opendyv update`, and
    leaves a managed installation to its package manager. Tool arguments
    can't choose a version or a download location.

## Ghost desktops

**A ghost uses your real home directory by default.** Concurrent ghosts
have separate screens and input, but their applications run as your user.
If an editor saves a file in `$HOME`, applications on your desktop and in
other ghosts can read or change it. The edit survives shutdown. Only launch
applications you trust. With `run` and `gui`, audio uses your devices unless
you pass `--no-audio`. With `mcp`, audio stays off unless you pass `--audio`.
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
host `$XDG_RUNTIME_DIR` guard files and apply privacy redaction before
publishing live launcher previews and fork branch preview frames.

**Take over** in `opendyv gui --ghost` pauses agent input. The session
still shares video, so the agent can see what you type wherever the
app displays it outside a mask. The launcher keeps the same privacy
masks on the preview and shared video. It sends key and pointer events
through a separate connection to the ghost's private EIS socket and
does not forward the contents of your desktop clipboard.

Before you drive, opendyv releases the agent's held keys and mouse
buttons. It refuses agent input during take-over and releases your
held inputs on focus loss, a curtain, disconnect or **Hand back**.
Only **Hand back** returns control to the agent. After the ghost confirms
the releases, opendyv waits for focus to settle, a fresh window snapshot
and a new video keyframe to reach the transport before agent input can
resume.

With `--ghost --dry-run`, opendyv skips the input worker
and EIS bridge, opens no EIS connection and injects no events. It still
starts the applications you request and shares the ghost unless you pass
`--no-video`.

A browser or editor can forward a second launch to an instance on your
desktop. To prevent that, opendyv gives each supported browser or editor
a fresh profile or user data directory. It refuses unknown launchers and
conflicting profile or display options. It removes `OPENDYV_ACCESS_TOKEN`
and `OPENDYV_ACCOUNT_ID` from the environment of the supervisor and its
children. Applications can still read your files.

### Copy-on-write home directory

With `opendyv run --ghost --ghost-cow-home`, Bubblewrap mounts a
copy-on-write layer over your live home and mounts the rest of the host
filesystem read-only. The ghost has a writable private runtime directory.
An editor can save a file for another application in the ghost to open
while you still see the original on your desktop. Applications can read
private files, see changes you make on the host and contact services.
Discarding the layer cannot undo actions a service took.

To review edits, keep stdin and stdout connected to a terminal and let
the remote session end successfully. **Ending the session with `/quit`,
`/exit` or Ctrl-C discards pending edits without review.** A failed session
or redirected stdin or stdout also causes opendyv to discard the edits.

After the applications stop, the [terminal review](cli.md#ghost-desktop-options)
lists paths and change types without showing file contents. If a path
contains the session's access token or account ID, opendyv stops the
review and discards the changes. Keep applies the whole list, including
deletions. Even with `--dry-run`, applications can write files and you
can choose to keep them. Review supports regular files and directories
and refuses links, special files and mount crossings.
Keep rechecks the paths and can fail if the host files changed. It copies
file contents and ordinary permission bits, leaves existing directory
metadata alone and omits ACLs and extended attributes.

If a rename fails, opendyv tries to undo earlier renames. A crash during
keep can leave some changes in place and a private `.opendyv-keep-*`
backup directory in your home. Check those files before removing it.

### Ghost recovery

Each ghost has its own supervisor and locked runtime directory. The
supervisor runs in a separate systemd user scope when available and acts
as a child subreaper so it can track applications that detach. On shutdown,
opendyv stops that ghost's processes and removes its directory, including
temporary profiles and any home overlay.

If a client exits on `SIGKILL`, the next ghost you start under the same
runtime root skips directories locked by live siblings or another cleanup.
opendyv locks the abandoned directory and checks that any recorded systemd
scope name matches that directory before it signals the scope. If the scope
is unavailable, opendyv verifies the supervisor's process ID, start time
and command line before signaling the supervisor directly.
Recovery removes the abandoned process tree and directory while the
other ghosts keep streaming and accepting input.

### Concurrent session limits

In [one run of the three-ghost isolation test](https://github.com/OttoOps/opendyv/pull/357),
[per-ghost CPU time](platforms.md#resource-use-per-ghost) ranged from
0.240 to 0.270 seconds of user plus system time. Peak sampled RSS ranged
from 117.88 to 119.17 MiB per ghost. The Linux debug build streamed
1280x720 H.264 on headless Sway without audio or external ICE servers.
Before scripted input, the lab took 21 samples at 100 ms intervals over
2.000 seconds. Each sample covered the client, supervisor shell, D-Bus
daemon, Sway and lab target. The lab excluded the outer desktop and mock
peers. Summing resident memory across processes can count shared pages
more than once, and sampling can miss brief peaks.

The [lab](validation-lab.md#ghost-isolation) uses local mock peers.
We have not verified production Skydive's concurrent session limit per
account or how concurrent sessions count against that account's rate limits.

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
and the shared screen video shows the drawings. On Linux and Windows, the
desktop overlay window shows them on your screen too. It only draws and
injects nothing.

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
and [epic #180](https://github.com/OttoOps/opendyv/issues/180) define a
client-side privacy firewall. Every session loads the privacy preferences file
that `opendyv doctor` names, applies any restrict-only
[privacy options](cli.md#privacy-options) from the command line or MCP task,
masks protected regions and windows before H.264 encoding, and refuses desktop
input aimed at them.

### Outbound pre-encoder pixel masking

Every video frame passes through the masker before YUV 4:2:0 conversion and
OpenH264 encoding:

1. Take an opening accessibility sample (when AT-SPI2 shields are enabled) and
   capture the RGBA frame.
2. When an [App Lens](cli.md#app-lens) is active, crop the frame to the lens
   rectangle in source pixels, rounding inward (`ceil` on left/top, `floor` on
   right/bottom) so the crop never widens past the lens.
3. Resolve the protected set against window snapshots bracketing the capture
   span, plus a closing accessibility sample when enabled, and decide whether
   the frame is clear, partially masked, or full-frame curtained.
4. For a curtain frame, paint the solid curtain directly at the encoded size
   without reading or resampling captured pixels. Otherwise, composite any
   video-side annotations, downscale with a bilinear/triangle filter to the
   encoded dimensions, paint opaque masks at the encoded resolution, convert
   to I420 YUV 4:2:0, and encode with OpenH264 constrained baseline Level 3.1.

- **Resampler margin and YUV 4:2:0 alignment.** Because masking runs after
  downscaling (`k = source / encoded`, kernel radius `r = max(k, 1)`), excluded
  rectangles expand outward by `r` plus one encoded pixel and snap outward to
  even (2x2) pixel boundaries, while spotlights contract inward by the same
  margin and snap inward to even boundaries. This keeps bilinear resampling
  and 2x2 chroma subsampling from bleeding hidden pixels across mask edges.
- **No lossy blur or pixelation.** Only two mask styles exist: `opaque_labeled`
  (solid black `#000000` fill with light gray `#E6E6E6` bitmap text) and
  `solid_black`. Blur, pixelation, mosaics, and content-dependent filters are
  excluded by design because any function of hidden pixels can allow text
  recovery across frames. Built-in default labels (such as
  `[REDACTED: Hidden window]`, `[REDACTED: New window]`, `[REDACTED: Password]`,
  `[REDACTED: Secret]`, and `[REDACTED: Masked region]`) never include window
  titles, app IDs, or matched secret text, and rules created by `--deny-app`,
  `--deny-title`, `opendyv privacy block-app`, or the window picker leave their
  label empty. However, any custom `label` you enter on a region mask or app
  rule is drawn verbatim (up to 64 ASCII characters) into encoded frames under
  `opaque_labeled` without content checking. Keep private names, titles, and
  account details out of custom labels, or use `solid_black`.
- **Forced IDR keyframes and transport epoch barrier.** Raising protection
  (a new or grown mask, curtain activation, App Lens tighten or transition,
  new on-screen guard, focus-reveal expiry, or local ghost takeover) increments
  a monotonic protection epoch, drops any queued pre-epoch frames before send,
  and forces an OpenH264 IDR keyframe so subsequent P-frames cannot reference
  pre-mask macroblocks.
- **Region masks, spotlights, and App Lens.** Exclude regions and spotlights
  work on every desktop. An App Lens crops video to one app, window, or
  workspace, masks bare desktop (for app and window lenses) and non-held
  windows in front of it, and pauses behind a `[LENS PAUSED: ...]` curtain if
  the target closes, hides, switches workspaces, or leaves the display.
  `--app-lens portal` streams one window from the Wayland ScreenCast portal
  watch-only (all input except `release` refused with `lens_unanchored`), is
  irreversible for the session, and curtains with
  `[APP LENS PAUSED: Masks need window positions]` if combined with spatial
  masks or rules.
- **Automatic shields (Linux).**
  - `blank_on_screen_lock` watches `org.freedesktop.login1` and
    `org.freedesktop.ScreenSaver` when available. A lock, source fault, or
    stale reading (> 250 ms) raises the curtain. Unlocking leaves the curtain
    up until you enter `/curtain` or toggle it in the launcher, and lowering is
    refused until the monitor confirms an unlocked screen. When paired with
    `mute_mic_on_curtain`, microphone capture is muted while locked or
    curtained.
  - `mask_password_fields` queries AT-SPI2 for visible `ROLE_PASSWORD_TEXT`
    nodes, reads roles and bounds without reading field values, and pads each
    rectangle by 8 desktop pixels on all sides. On X11 it reads screen
    coordinates (`GetExtents(0)`); on Sway/Wayland it reads window-relative
    coordinates (`GetExtents(1)`) and translates them by matching the D-Bus
    sender PID (`GetConnectionUnixProcessID`) against `SwayWindowTracker`
    `client_origin`.
  - `redact_secret_patterns` scans visible AT-SPI2 `org.a11y.atspi.Text` nodes
    locally (it does not run OCR, pixel scanning, or clipboard inspection). The
    `Default` profile leaves it off; `Strict` and `Coding` turn it on. Built-in
    signatures match PEM private key headers, JWTs, Bearer tokens, OpenAI and
    GitHub tokens, AWS access key IDs (`AKIA...`), and common `password` /
    `*_secret` / `*_token` / `*_key` assignments; you can add up to 16
    [custom patterns](cli.md#privacy-options). PEM headers and nodes with 64 or
    more matches mask the entire text node; otherwise `GetRangeExtents` masks
    each match (+8 px pad), falling back to the full component if range bounds
    fail. Scanned text is discarded immediately.
  - Both AT-SPI2 detectors skip processes that already own protected windows
    and cover those processes' other visible windows instead. Each scan is
    capped at 4096 AT-SPI2 nodes, 256 text nodes, 64 KiB of text, 80 ms per
    D-Bus call, and a 240 ms total budget; exceeding any limit or seeing an
    invalid/defunct/missing-PID node fails closed rather than silently skipping
    content.
- **Temporary reveals and on-screen mask tools.**
  - From the launcher during a session, you can reveal one enabled Exclude
    region, Deny app rule, or preset using either a fixed timer (15 seconds or
    60 seconds) or focus-following mode (**Reveal until its window loses
    focus**, where focus tracking is available). Overlapping masks and the
    curtain stay active. No CLI flag, saved preference, or remote/MCP message
    can start a reveal, and masks set by launch flags cannot be revealed.
    Reveals are never saved and end immediately on **Mask again now**, mask
    edit, profile switch, or panic curtain. A timed reveal lasts until its
    deadline (surviving focus changes and tracker gaps), whereas a
    focus-following reveal also ends immediately on focus loss, window hide or
    movement out of the mask, or a tracker failure or gap. Turn on
    `--mask-self` to keep remote input off the launcher's controls.
  - On X11 (with a compositing manager) and `wlr-layer-shell` Wayland
    compositors, the mask editor's **Draw on screen** and **Outline zones on
    screen** tools coordinate through `$XDG_RUNTIME_DIR/opendyv-screen-guards`
    (`0700` directory, `0600` atomic files, 500 ms linger). The whole display
    is masked and input refused while drawing, and zone borders are masked in
    video across every `opendyv` session sharing `$XDG_RUNTIME_DIR`. If the
    shared guard directory is missing, non-private, or unreadable, opendyv
    fails closed by masking every display whole and refusing desktop input
    other than `release`. Both
    tools are hidden on GNOME Wayland, KDE Plasma Wayland, Windows, macOS, and
    `--ghost` sessions.
- **Interactive window picker.** **Pick window** and the live **Windows** list
  in the launcher (and `opendyv privacy pick` / `list`) keep window titles,
  identities, and confirmation popovers local. Deny rules saved from the picker
  leave their mask label empty so shared frames never expose the blocked app or
  title pattern. While a live desktop session streams without `mask_self`, the
  launcher picker hides local window titles by default so the shared video does
  not reveal them.

### Inbound capability firewall

Before any desktop input reaches an input backend, `--dry-run` included, the
client evaluates every command except `release` synchronously:

- **Fresh snapshots and stability checks.** After a 50 ms post-input settle
  window (`FOCUS_SETTLE`), the gate checks policy, curtain, lens, screen
  guards, and fresh window snapshots across up to four stability passes (and
  re-checks on the input worker thread and before each sub-event; typed text is
  chunked to one grapheme at a time while window rules are active). On X11 with
  window rules active, pointer actions run inside an atomic `GrabServer` +
  `QueryPointer` check.
- **Spatial pointer checks and path clipping.** Pointer commands are checked
  against protected window rects, masked regions, spotlight boundaries, App
  Lens bounds and occluding non-held windows, and the last encoded frame's
  mask:
  - Absolute `move` and coordinate-bearing absolute `click` check the
    destination point `(to, to)` (an absolute move between two exposed points
    on opposite sides of a mask is not refused merely for crossing it).
  - In-place `click`, `scroll`, and button `hold` check the current pointer
    position `(at, at)`.
  - Relative `move` and `drag` check their full pixel-center line segment
    `(from, to)` using exact closed-box Liang-Barsky clipping, so a drag that
    starts in an allowed area and crosses into or across a masked region or
    denied window is refused before any pointer event is sent.
- **Keyboard focus and denied hotkeys.** When window-tracked rules (app/title
  rules, presets, `mask_self`, `mask_unknown_windows`, `mask_notifications`) or
  an App Lens are active, keyboard commands require a known, unprotected
  focused window (and, under an App Lens, a lens-held window with unmasked
  pixels in the last encoded frame). A standalone region mask or spotlight
  without window rules or an App Lens enforces pointer containment only and
  does not block keyboard input into a focused window behind the mask; add
  window rules or an App Lens to isolate keyboard input from hidden apps.
  Denied hotkeys (`--deny-hotkeys` or profile `input_gates.denied_hotkeys`)
  check both direct `hotkey` commands and synthesized chords formed by held
  modifiers combined with `press` or `text`. Any refusal releases all held keys
  and buttons immediately.
- **Local confirmation gates.** `--confirm-on-app-switch`,
  `--confirm-on-terminal-type` (covering text, Enter, `Ctrl+V` / `Super+V` /
  `Shift+Insert`, and middle-button clicks, drags, or holds in terminal
  windows), and `--confirm-on-password-field` (Linux AT-SPI2 focused password
  field) prompt locally with a single-use 6-hex challenge (`[privacy #<code>]`
  in CLI, a 60-second modal in GUI, or `elicitation/create` in MCP). The remote
  service cannot answer them. Non-interactive runs, held keys, or mid-command
  triggers refuse with `confirmation_unavailable`.
- **Panic curtain.** `/curtain`, the launcher's **Curtain** button or
  `--curtain-hotkey`, or a screen lock blanks the video, clears temporary
  reveals, interrupts running input, releases held keys and buttons, refuses
  desktop input commands other than `release` with `curtain_active` (unless a
  higher-priority `release_uncertain` or lock-monitor `mask_source_unavailable`
  failure applies), and mutes the microphone when `mute_mic_on_curtain` is
  enabled. The WebRTC session stays connected.
- **Opaque wire refusals and local audit lines.** Skydive receives only one of
  the 15 fixed reason codes in
  [Privacy refusals](https://github.com/OttoOps/opendyv/blob/main/docs/protocol.md#privacy-refusals)
  with no `output` or `error` text, never a window title, app ID, rule label,
  region, or matched secret. Locally, each refusal or confirmation prints a
  `[privacy]` line to stderr; it includes a window title only with
  `--audit-window-titles` when stderr goes to a file or pipe (never a terminal,
  launcher log, `opendyv exec`, or `opendyv mcp`).

### Fail-closed guarantees

- **Pre-signaling startup checks.** `opendyv` validates `preferences.json`
  (refusing unreadable, unknown-field, newer-schema, symlink, or group/world-
  writable Unix files without falling back to defaults), verifies required
  window tracking, AT-SPI2, lock monitor, and App/Workspace Lens targets, and
  exits nonzero before sending any WebRTC signaling offer if any required
  source is missing or fails.
- **Runtime source faults.** If a required tracker, AT-SPI2 scan, lock monitor,
  or lens target fails, times out, or goes stale (`max(2s / fps, 250 ms)` for
  window/a11y sources; `250 ms` for the lock monitor), or while a protected
  window moves across a capture bracket (`[PROTECTED WINDOW MOVING]`), video
  switches to a full-frame curtain (`[PRIVACY PAUSED: ...]`) and input is
  refused (`mask_source_unavailable` / `window_tracking_unavailable`) until the
  source recovers.
- **Baseline selection and restrict-only layering.** `--privacy-profile`
  selects the session's baseline profile (replacing the saved active profile
  for that session), and `--app-lens` or `--workspace-lens` replaces any saved
  profile lens for that session, without modifying `preferences.json`. All
  other CLI privacy flags and per-task MCP `privacy` arguments are
  restrict-only on top of that selected baseline and lock those settings for
  the session; nothing in-session or remote can loosen a CLI lock or lower a
  CLI/MCP-locked curtain.
- **Release uncertainty latch.** If releasing held keys or buttons fails,
  opendyv latches `release_uncertain` and refuses every command except
  `release` until a release succeeds.

### Exact limits

Privacy enforcement is bounded by what each display server, OS, and input
backend exposes:

- **Compositor geometry.** Global window tracking is implemented on Linux X11
  (`x11`), Linux Sway (`sway`, verifying `$SWAYSOCK` against the Wayland
  compositor's peer PID via `SO_PEERCRED`), Linux `--ghost` (bound strictly to
  the ghost's Sway IPC socket), Windows (`win32`), and macOS (`core_graphics`,
  requiring Screen Recording permission). `opendyv` implements no
  `WindowTracker` backend for GNOME, KDE Plasma, Hyprland, or other non-Sway
  Wayland compositors, and never falls back to XWayland's X11 windows there.
  On those compositors, rules that need window tracking stop startup before
  signaling; use region masks, spotlights, the curtain, `--app-lens portal`
  (watch-only), or `--ghost`. See
  [Privacy capabilities by platform](platforms.md#privacy-capabilities-by-platform).
- **Sway untracked popups.** Sway IPC omits `xdg_popup` menus, tooltips, and
  layer-shell notifications (`popups_known = false`). While any protected
  window other than `mask_self` is shown on Sway, opendyv shields that entire
  output; `mask_notifications` fails closed at startup; and an App or Window
  Lens needs `--lens-children` to stream without output-wide shielding.
- **Wayland cursor readback and `ydotool` relative moves.** Neither Wayland
  EIS, `ydotool`, nor Wayland Perfuncted can read back the current pointer
  position. Whenever any spatial privacy rule, region mask, spotlight, or App
  Lens is active, every cursor-dependent command - relative `move`, in-place
  `click`, `scroll`, button `hold`, and `drag` without explicit `from` - fails
  closed with `pointer_unknown`. On `ydotool`, scaled non-zero-origin displays
  and fractional-scale fallback are also rejected. On Perfuncted, Wayland drags
  and X11/Wayland modifier hotkeys are refused while window rules are active
  because `pf` dispatches them atomically without per-sub-event privacy
  rechecks.
- **Non-atomic input outside X11 pointers.** Except for X11 pointer commands
  (which check under an X11 server grab), the privacy check and OS input
  delivery are not atomic; a window appearing in the window between the final
  check and OS dispatch can still receive one event.
- **Lossy blur exclusion.** Blur and pixelation are intentionally absent;
  masked areas are always opaque fills.
- **AT-SPI2 and lock-monitor scope.** `mask_password_fields`,
  `redact_secret_patterns`, and `blank_on_screen_lock` are Linux-only today and
  fail closed at startup before signaling when unavailable (including on
  Windows and macOS, and for the two AT-SPI2 shields on non-Sway Wayland
  compositors that lack window origins). By contrast,
  `confirm_on_password_field` (`--confirm-on-password-field`) alone does not
  stop startup - the session can still connect and share video - and instead
  refuses keyboard commands at command time with `mask_source_unavailable`
  whenever AT-SPI2 focus cannot be read (including on Windows, macOS, and
  non-Sway Wayland compositors). On Wayland, out-of-process AT-SPI2 services
  whose sender PID does not match a tracked Sway window also fail closed. Text
  drawn as images, split across accessibility nodes, omitted or mislabeled by
  an application, or appearing between scans is not caught by AT-SPI2; large
  documents exceeding 256 text nodes, 64 KiB of text, 4096 nodes, or the 240 ms
  scan budget fail closed. Deny the whole window when you must hide all of its
  contents.
- **Windows and macOS tracker limits.** On macOS, `CGWindowListCopyWindowInfo`
  does not report keyboard focus (`focus_known = false`), so focus-dependent
  gates (`--confirm-on-app-switch`, `--confirm-on-terminal-type`), focus-
  following reveals, and keyboard input under window rules or App Lens fail
  closed; minimized windows and other Spaces are omitted (making
  `--workspace-lens` unavailable), and firm protections inherit across same-PID
  layer-0 windows because parent links are unavailable. On Windows, UIPI can
  hide elevated executable names from an unelevated `opendyv`, virtual desktop
  names are unavailable (making `--workspace-lens` unavailable), and toast
  notifications use heuristic detection.
- **Clipboard and media.** `opendyv` does not read the clipboard, so it cannot
  inspect pasted text for secrets or signal keys. Close or move anything you do
  not want to share before connecting, and use `--dry-run` to keep desktop
  input off.

## Reporting a vulnerability

Report suspected vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
See the full
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md)
for scope, disclosure handling, and what to strip from bug reports.
