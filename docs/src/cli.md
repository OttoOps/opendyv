# CLI and GUI

The `opendyv` binary provides diagnostic, authentication, local execution, live
session, and GUI subcommands.

## Subcommands

### `opendyv doctor`

Inspects your OS, architecture, detected display server (`Wayland`, `X11`,
`Windows`, `MacOS`, or `Headless`), display coordinate space, input backend,
connected monitors, audio devices, and authentication status, and prints notes
on what each detected backend needs. On Wayland with no usable input backend,
the notes say how to enable one; see [Platform support](platforms.md).

- `--json`: emit structured JSON output. The input backend is one of `enigo`,
  `linux_wayland_portal`, `linux_ydotool`, `linux_perfuncted`, `unavailable`,
  or `dry_run`.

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

A 401, 403, or 429 from either endpoint is printed with a short summary and
what to do next; see [Troubleshooting](troubleshooting.md#backend-401-403-and-429).

- `--backend-url <URL>` (env: `OPENDYV_BACKEND_URL`): override the backend base
  URL (defaults to `https://chatgpt.com/backend-api`). Plain `http://` is
  accepted only for loopback hosts.

### `opendyv run [PROMPT]`

Connects to Skydive over WebRTC, streams H.264 screen video (unless
`--no-video` is set), and runs an interactive desktop session over the
DataChannel.

- `PROMPT`: optional initial prompt sent as soon as `session.created` arrives.
- `--signaling-url <URL>` (env: `OPENDYV_SIGNALING_URL`): connect to this
  WebRTC SDP signaling endpoint and skip engine discovery.
- `--backend-url <URL>` (env: `OPENDYV_BACKEND_URL`): backend base URL for
  engine discovery (defaults to `https://chatgpt.com/backend-api`). Plain
  `http://` is accepted only for loopback hosts.
- `--no-discovery`: skip engine discovery and connect to the default signaling
  URL, `https://chatgpt.com/realtime/sd`.
- `--model <MODEL>`: model override. Takes precedence over the default model
  from engine discovery.
- `--reasoning <LEVEL>`: reasoning effort (`none`, `xlow`, `low`, `medium`,
  `high`, `xhigh`, `2xhigh`, `3xhigh`, or `max`; default `medium`). Any other
  value means `medium`.
- `--fps <N>`: target capture frames per second (default `4`).
- `--max-width <PX>`: maximum encoded screen width in pixels (default `1280`).
- `--dry-run`: log incoming commands without executing real pointer or keyboard
  actions.
- `--no-video`: disable screen capture and video streaming (signaling and
  DataChannel only).
- `--ice-server <URL>`: repeatable `stun:host[:port]` URL replacing the default
  `stun:stun.l.google.com:19302`. TURN URLs are rejected because `opendyv` does
  not pass TURN credentials.
- `--no-ice-servers`: use no ICE servers (host candidates only, including
  loopback) for offline local runs. Conflicts with `--ice-server`.

Interactive stdin while a session is active:

- Any other line is sent to Skydive as a prompt.
- `/clear`: clear active overlay annotations.
- `/quit` or `/exit`: end the session cleanly.

When Skydive cancels a command batch, `opendyv` stops the command that is
running, skips the commands it has not started and reports them as cancelled,
and releases any keys or buttons it holds.

#### Engine discovery

Unless you pass `--signaling-url` or `--no-discovery`, `opendyv run` first asks
`<backend-url>/tbo/primary` which signaling endpoint and default model your
account uses:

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

### `opendyv gui`

Launches the cross-platform floating `egui` launcher and overlay UI.

- `--signaling-url <URL>` (env: `OPENDYV_SIGNALING_URL`): override the signaling
  URL.
- `--dry-run`: start sessions in dry-run mode.

### `opendyv exec <COMMAND>`

Parses and executes a single Skydive DSL command locally against the primary
display, prints the JSON execution result, and releases any held inputs.

- `--dry-run`: parse and log the command without initializing input backends or
  injecting events.

```sh
opendyv exec "move 640,360" --dry-run
```

## Environment variables

| Variable | Effect |
| --- | --- |
| `OPENDYV_ACCESS_TOKEN` | Bearer token override (skips Codex file/RPC discovery) |
| `OPENDYV_ACCOUNT_ID` | Optional ChatGPT account ID used alongside `OPENDYV_ACCESS_TOKEN` |
| `OPENDYV_BACKEND_URL` | Default for `--backend-url` in `probe` and `run` |
| `OPENDYV_SIGNALING_URL` | Default for `--signaling-url` in `run` and `gui` |
| `OPENDYV_INPUT_BACKEND` | Set to `perfuncted` on Linux to opt into the [Perfuncted backend](perfuncted.md) |
| `LIBEI_SOCKET` | EIS socket to use for Wayland input before asking the XDG Desktop Portal; see [Platform support](platforms.md#wayland-input-backends) |
| `YDOTOOL_SOCKET` | The only `ydotoold` socket the Wayland `ydotool` backend tries; unset, it tries `$XDG_RUNTIME_DIR/.ydotool_socket`, then `/tmp/.ydotool_socket` |
| `OPENDYV_LAB_LOG` | Default JSONL event log path for `opendyv-lab` |
| `CODEX_HOME` | Directory containing `auth.json` (defaults to `~/.codex`) |
| `CODEX_CLI_PATH` | Explicit path to the `codex` CLI binary |
| `RUST_LOG` | `tracing_subscriber` filter (defaults to `info`) |
