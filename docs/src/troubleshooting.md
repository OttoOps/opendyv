# Troubleshooting

Start with `opendyv doctor`. It names the display server and input backend it
detected, and its notes say what each backend needs. Set `RUST_LOG=debug` on
any command for more detail, and read that log before you share it.

## Live session rejected before `session.created`

On December 15, 2026, the default Skydive endpoint accepted only `"macos"` and
`"windows"` for `session.computer.platform`, rejecting `"linux"` with
`Invalid value for session.computer.platform. Supported values are macos, windows.`
Linux builds currently report `"macos"` as a temporary workaround; if the
endpoint changes its accepted values or schema again, startup errors now show
the server's `code`, `message`, and `param`, and you can use the
[mock server](mock-server.md) to test the client offline.

The same endpoint rejected offers without an audio media section with HTTP 400.
`--no-audio` intentionally omits that section and remains suitable for the lab.

## No Wayland input backend

`opendyv doctor` reports the input backend as `Unavailable` with the note
`No Wayland input backend available`, and every input command fails. Enable
one of the backends in
[Wayland input backends](platforms.md#wayland-input-backends):

- Run an XDG Desktop Portal whose backend for your compositor implements
  `RemoteDesktop` version 2 or later, with a session bus `opendyv` can reach.
- Or start `ydotoold` with access to `/dev/uinput`, and put a `ydotool` 1.x on
  `PATH`. If its socket is not `$XDG_RUNTIME_DIR/.ydotool_socket` or
  `/tmp/.ydotool_socket`, set `YDOTOOL_SOCKET` to it.
- Or, on a wlroots compositor such as Sway, set
  `OPENDYV_INPUT_BACKEND=perfuncted`; see
  [Perfuncted input backend](perfuncted.md).

`--dry-run` works without any of them.

## Wayland input errors

| Error contains | What to do |
| --- | --- |
| `RemoteDesktop Start denied or cancelled` | The remote-control prompt was denied or closed. Start the session again and allow it. |
| `no EIS absolute pointer device advertises a region covering the selected display` | The compositor gave `opendyv` no absolute pointer over the primary display, so absolute moves cannot be placed safely. Check the compositor's output layout, then restart the session. |
| `multiple EIS absolute pointer devices match ambiguously` | More than one EIS pointer matches the primary display, so `opendyv` cannot tell which one reaches it. Check the compositor's output layout, then restart the session. |
| `EIS display/pointer layout changed after startup` | A monitor or pointer device changed during the session. Restart the session. |
| `ydotoold 1.x datagram socket is not reachable` | Start `ydotoold`, or set `YDOTOOL_SOCKET` to its socket. |
| `ydotool text only supports printable ASCII` | `ydotool` cannot type this text. Use the portal backend, which follows your keyboard layout. |
| `cannot run ydotool text while Shift is held` | Release Shift before typing. |
| `ydotool cannot reliably map absolute coordinates for scaled display` | Mixed-DPI layouts need the portal backend. |

## Backend 401, 403, and 429

`opendyv probe` calls `tbo/primary` and `wham/usage`. `opendyv run` calls
`tbo/primary` for engine discovery, unless a signaling URL is set or you pass
`--no-discovery`, and then the signaling endpoint. Both commands classify these
responses and print a redacted summary with a hint:

| Status | Meaning | What to do |
| --- | --- | --- |
| 401 | The token is invalid or expired. | Run `opendyv auth login` or `codex login`, or update `OPENDYV_ACCESS_TOKEN`. |
| 403 | The account lacks Skydive access, or the workspace or account does not match. | Run `opendyv probe` to see your plan, and check `OPENDYV_ACCOUNT_ID`. |
| 429 | A rate limit or usage quota is reached. | Wait, then run `opendyv probe` to see when the limit resets. |

A 401, 403, or 429 during engine discovery stops `opendyv run` rather than
falling back to another endpoint.

## Engine discovery stops the run

| Error contains | What to do |
| --- | --- |
| `tbo/primary returned a rejected signaling URL` | The backend returned a signaling URL outside the [allowed origins](security.md#engine-discovery), so `opendyv` sent nothing to it. Check the backend you pointed at. Pass `--signaling-url` only for an endpoint you have verified and trust with your token. |
| `refusing to fall back to the default production signaling URL while --backend-url is set` | Your custom backend returned no signaling URL. Pass `--signaling-url`. |
| `tbo/primary discovery failed at` | A 401, 403, or 429 always stops the run, and with `--backend-url` set any failure does. Fix the cause, or pass `--signaling-url`. |

Without `--backend-url`, a discovery failure other than 401, 403, or 429 only
logs a warning and connects to `https://chatgpt.com/realtime/sd`.
`--no-discovery` skips discovery entirely.

## macOS capture or input does nothing

Grant **Screen Recording** and **Accessibility** to your terminal or the
`opendyv` binary in **System Settings > Privacy & Security**, then start it
again.

## Reporting a bug

Open an [issue](https://github.com/OttoOps/opendyv/issues) with the
`opendyv doctor` output and the commit or release you ran. Remove tokens, your
account ID, `~/.codex/auth.json` contents, screenshots with private data, other
personal data and machine-specific paths first. `opendyv auth status` prints
the account ID. `doctor` only reports whether one is present.
Report security problems privately through the
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md).
