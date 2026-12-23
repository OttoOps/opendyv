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

## Visual replies without sound

Skydive can answer with text or drawings alone. In an
[isolated test](https://github.com/OttoOps/opendyv/issues/130#issuecomment-7754296584),
a request for speech and a drawing produced ink commands and no incoming
Opus packets in 18 seconds. That result leaves spoken output unverified.
A visual reply alone gives us no evidence of a playback failure.

Add `--audio-summary` to your usual `opendyv run` or `opendyv gui` command
and disconnect after the reply. The `inbound_audio` line covers the whole
session, so a successful decode and a failed one can appear together.

- `disabled` means you passed `--no-audio`. With `not-negotiated`, the SDP
  answer didn't enable receive. With `absent`, the client could receive audio
  but saw zero RTP packets. Check `tracks` for remote track arrivals.
- If `rtp` is positive, check the codec, size, depacketization and queue
  counters for drops. `decode_failures` counts invalid Opus packets.
  `clears` counts local and remote interruptions. The discard and stale
  counters show where the client skipped old packets.
- `decoded-silence` means the output callback received silent samples beyond
  the padding it adds for an empty buffer. `non-silent` means samples reached
  the callback at or above one 16-bit PCM step. Check the system volume and
  output route if you still hear nothing.
- Check `sink` even when `outcome=absent`. The output can be `unavailable`
  or `failed` independently of what the peer sent. With `stalled`, samples
  remained queued across checks at least two seconds apart without a new
  callback or a clear. The summary keeps `stall_observed=true` even if
  callbacks resume or a clear empties the queue before disconnect.
  A short session can end with samples still `queued` before that check
  completes.

## Check outbound audio

If speaking gets no response, start `opendyv run --dry-run --no-video --outbound-audio-summary`
or add `--outbound-audio-summary` to `opendyv gui`. The microphone still sends
audio during a dry run. Look for `Outbound audio` in the terminal. If you set
`RUST_LOG`, make sure it allows info messages.

| Capture state | What to check |
| --- | --- |
| `disabled` | Remove `--no-audio` to use the microphone. |
| `not-negotiated` | The peer did not accept outbound audio. Check `negotiated_send`. |
| `starting` | The device is opening or has yet to produce a full frame. |
| `unavailable` | Capture could not open or ended. Check the default input and permissions. |
| `stalled` | No new 20 ms frame completed over a reporting interval, or the last callback was at least five seconds ago. Check whether `callbacks` and `input_sample_frames` still advance. |
| `privacy-muted` | Callbacks are still arriving, and frames are intentionally discarded by the microphone privacy policy (for example, curtain up with `mute_mic_on_curtain`). |
| `silent` | The latest complete frame was digital silence. Check mute and input selection. |
| `active` | The latest frame had a nonzero peak. Check `silent_frames` and `non_silent_frames` for intermittent input. |

`peak` and `rms` describe the last complete frame before encoding, with 1.0
as full scale. `none` means no measurement. Counts accumulate over the session.
Compare `captured_frames`, `encoded_packets` and `local_writes` across reports.
`callback_drops` counts input chunks and `channel_drops` counts encoded packets,
including those left queued at shutdown. `privacy_chunk_discards` and
`privacy_frame_discards` separate intentional privacy-policy discards from
unintended drops. `gap_events` and `gap_packets` count RTP timestamp gaps
signaled for missing 20 ms frames before a written packet. Check
`encode_failures`, `write_failures` and `canceled_writes` if the counts diverge.
`rtp_packets`, `rtp_bytes`, `rtcp_rr`, `rtcp_lost` and `rtcp_nacks` come from
the local WebRTC audio sender's stats (`none` when unavailable). A successful
local write does not prove remote receipt.

Summaries contain no audio, transcripts, device names or prompts. Other log
lines can contain session details. Review them before sharing.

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

## Drawings show in the video but not on your screen

Run `opendyv doctor` and read `Screen overlay`. When it says `unavailable`,
your desktop cannot show the transparent window that puts drawings on your
screen, and the reason names what is missing. GNOME Wayland needs its
XWayland on `$DISPLAY`, an X11 desktop needs a compositing manager, and
Windows needs a signed-in desktop rather than a service or an SSH session.
Skydive's drawings still reach the shared video, and `opendyv gui` shows
them in its preview. `unknown` means the display server did not answer the check.

The session log says the same once, in a line that starts with
`Annotations stay off your screen` and gives the reason. When the line says
`the window closed`, the window opened and then closed during the session,
and the reason names why, such as a compositing manager that stopped. Start
a new session once the desktop can show the window again. See
[Annotations on the desktop](platforms.md#annotations-on-the-desktop).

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
again. If this started after an update from v0.24.0, see
[Permissions across updates](code-signing.md#permissions-across-updates).

## Reporting a bug

Open an [issue](https://github.com/OttoOps/opendyv/issues) with the
`opendyv doctor` output and the commit or release you ran. Remove tokens, your
account ID, `~/.codex/auth.json` contents, screenshots with private data, other
personal data and machine-specific paths first. `opendyv auth status` prints
the account ID. `doctor` only reports whether one is present.
Report security problems privately through the
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md).
