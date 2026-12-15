# CLI and GUI

The `opendyv` binary provides diagnostic, authentication, local execution, live
session, and GUI subcommands.

## Subcommands

### `opendyv doctor`

Inspects your OS, architecture, detected display server (`wayland`, `x11`,
`windows`, `macos`, or `headless`), display coordinate space, input backend,
connected monitors, audio devices, and authentication status.

- `--json`: emit structured JSON output.

### `opendyv auth [status | login]`

- `opendyv auth` / `opendyv auth status`: report whether credentials resolve,
  their source, and the account ID (if present). Never prints the access token.
- `opendyv auth login`: run the Codex CLI login flow and then print the
  resulting auth status.

### `opendyv probe`

Probes the Skydive backend `tbo/primary` and `wham/usage` endpoints with the
resolved credentials and prints redacted output.

- `--backend-url <URL>` (env: `OPENDYV_BACKEND_URL`): override the backend base
  URL (defaults to `https://chatgpt.com/backend-api`).

### `opendyv run [PROMPT]`

Connects to Skydive over WebRTC, streams H.264 screen video (unless
`--no-video` is set), and runs an interactive desktop session over the
DataChannel.

- `PROMPT`: optional initial prompt sent as soon as `session.created` arrives.
- `--signaling-url <URL>` (env: `OPENDYV_SIGNALING_URL`): override the WebRTC
  SDP signaling endpoint (defaults to `https://chatgpt.com/realtime/sd`).
- `--model <MODEL>`: optional model override.
- `--reasoning <LEVEL>`: reasoning effort (`none`, `xlow`, `low`, `medium`,
  `high`, `xhigh`, `2xhigh`, `3xhigh`, `max`; default `medium`).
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

Interactive stdin commands while a session is active:

- `/clear`: clear active overlay annotations.
- `/quit` or `/exit`: end the session cleanly.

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
| `OPENDYV_BACKEND_URL` | Default for `opendyv probe --backend-url` |
| `OPENDYV_SIGNALING_URL` | Default for `--signaling-url` in `run` and `gui` |
| `OPENDYV_INPUT_BACKEND` | Set to `perfuncted` on Linux to opt into the [Perfuncted backend](perfuncted.md) |
| `OPENDYV_LAB_LOG` | Default JSONL event log path for `opendyv-lab` |
| `CODEX_HOME` | Directory containing `auth.json` (defaults to `~/.codex`) |
| `CODEX_CLI_PATH` | Explicit path to the `codex` CLI binary |
| `RUST_LOG` | `tracing_subscriber` filter (defaults to `info`) |
