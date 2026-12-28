# Skydive v1 Wire Protocol Specification

Reverse-engineered from `/Applications/ChatGPT.app/Contents/Resources/Skydive.app` (`com.openai.sky.dive`, v26.1213.1002518, commit `8669f6d18f21afd95f8c96c3555a3cce6f89c687`) using REA (`morluto/rea`).

## 1. Authentication & Account Discovery

Skydive authenticates via the local Codex CLI / ChatGPT OAuth session:

1. **Primary (`codex app-server`)**: Spawns `codex app-server` (found via `CODEX_CLI_PATH`, bundled helper, or `PATH`) and exchanges JSON-RPC requests (`initialize`, `account/read`, `account/login/start`, `configRequirements/read`) to obtain `accessToken` and `accountId`.
2. **Fallback (`$CODEX_HOME/auth.json` or `~/.codex/auth.json`)**: Reads `tokens.access_token` and `tokens.account_id`.
3. **Access / Engine / Usage Endpoints**:
   - `GET https://chatgpt.com/backend-api/tbo/primary`
     - Headers: `Authorization: Bearer <token>`, `ChatGPT-Account-ID: <account_id>`, `Accept: application/json`, `OAI-Client-Version: <version>`, `X-OpenAI-Product-Sku: <sku>`
   - `GET https://chatgpt.com/backend-api/wham/usage`
     - Headers: `Authorization: Bearer <token>`, `ChatGPT-Account-ID: <account_id>`
   - opendyv derives both endpoints from the base `https://chatgpt.com/backend-api`. `opendyv probe --backend-url <base>` (or `OPENDYV_BACKEND_URL`) and `BackendClient::with_base_url` replace that base, so requests go to `<base>/tbo/primary` and `<base>/wham/usage`.

## 2. WebRTC Signaling (`SkydiveTransceiver`)

- **Default signaling URL**: `https://chatgpt.com/realtime/sd` (internal scheme `https+skydive-v1://chatgpt.com/realtime/sd`; local/alternate path `/v1/connect`).
- **Credential-bearing targets**: Every backend and signaling request carries the bearer token, so opendyv never follows a redirect. It accepts an `https://` URL for any host and a plain `http://` URL only for a loopback host (`127.0.0.0/8`, `::1`, `localhost`), and requests to a loopback host bypass any configured proxy, with `localhost` pinned to `127.0.0.1` and `::1`. Response text that opendyv prints or logs (`probe` output, session ids, the debug answer log) has the access token replaced with `<redacted>`, and parsed values stay unchanged. An HTTP error body is shown only when it is JSON of at most 64 KiB, decoded and redacted; any other error body is withheld, a malformed answer is reported by error position, and a rejected SDP answer is reported without its content.
- **HTTP Request**:
  - Method: `POST`
  - Headers:
    - `Content-Type: application/json`
    - `User-Agent: Skydive/1.0 (<OS>) SkydiveEvents/1`
    - `Authorization: Bearer <token>`
    - `ChatGPT-Account-Id: <account_id>` (when present)
    - `X-Skydive-Preview: ...` (optional preview header)
  - Body (max 10 MiB total; `session` max 8 MiB):
    ```json
    {
      "session": {
        "type": "skydive",
        "computer": {
          "platform": "macos",
          "reasoning_effort": "medium",
          "command_extensions": ["confirm", "hangup"],
          "timing": {
            "sleep_mode": "relative",
            "client_monotonic": true,
            "client_action_freshness": true
          },
          "keyboard": {
            "keys": ["f1", "...", "f12"],
            "symbolic_hotkeys": []
          },
          "drawing": {
            "supported": ["ink", "annotations.clear"]
          },
          "previews": ["label_text"],
          "inspect": true
        },
        "model": "...",
        "context": "...",
        "frame_telemetry": true
      },
      "transport": {
        "type": "webrtc",
        "dcid": 0,
        "sdp": "v=0\r\n..."
      }
    }
    ```
- The default endpoint requires `session.type`, nested `session.computer` capabilities, and `transport.dcid` matching the pre-negotiated DataChannel stream ID (`0`). Because the live endpoint rejected `"linux"` for `session.computer.platform` during testing on 2026-12-15 (listing only `"macos"` and `"windows"`), Linux builds report `"macos"` for now; macOS and Windows report their build target.
- **HTTP Response** (`200 OK`):
  ```json
  {
    "session": { "id": "..." },
    "transport": { "type": "answer", "sdp": "v=0\r\n..." }
  }
  ```

### Bootstrap context limit

Before sending the HTTP offer, the client enforces two separate JSON size caps on serialized payloads.
`MAX_BOOTSTRAP_BYTES` caps the serialized `session` object at `8 MiB`, or `8,388,608` bytes, and returns `ProtocolError::BootstrapTooLarge`.
`MAX_OFFER_BYTES` caps the full HTTP offer body at `10 MiB`, or `10,485,760` bytes, and returns `ProtocolError::OfferTooLarge`.
Neither local cap is specific to `session.context`.

On 2026-12-28 UTC, live tests against `https://chatgpt.com/realtime/sd` using `opendyv 0.47.0` with `opendyv mcp --dry-run --audio --no-discovery --no-desktop-overlay --context-file` established a live server limit of `32,768` decoded UTF-8 bytes for `session.context`.
All runs used synthetic text, local credentials, no injected input, and an isolated environment with no microphone or speaker devices accessible.
No run hit HTTP `429`.

| Probe | Decoded UTF-8 bytes | Characters | Runs | HTTP signaling | DataChannel and `session.created` | Result |
| --- | --- | --- | --- | --- | --- | --- |
| Control with `--no-audio` | `0` | `0` | 1 | `400` | Never opened | `invalid_offer` with `"Offer did not have an audio media section."` |
| Control with `--audio --no-video` | `0` | `0` | 1 | `200` | `session.created` and `input.accepted` | Timed out at 45 s with zero commands and zero `ink` output |
| ASCII with `--audio --no-video` | `4,096` to `32,768` | `4,096` to `32,768` | 1 each at 4, 8, 16 KiB; 2 at 32 KiB | `200` | `session.created` and `input.accepted` | Accepted with no later error; timed out with zero commands under `--no-video` |
| Multibyte UTF-8 with `--audio --no-video` | `32,768` | `13,172` to `13,184` | 2 | `200` | `session.created` and `input.accepted` | Accepted with no later error |
| ASCII with newlines, `--audio --no-video` | `32,768` | `32,768` chars, `34,819` JSON bytes | 1 | `200` | `session.created` and `input.accepted` | Accepted; limit applies to decoded UTF-8 bytes |
| ASCII prose and repeated `a`, `--audio --no-video` | `32,769` | `32,769` | 3 | `200` | Error before `session.created` | `invalid_session` with `"Invalid value for session.context."` and `param` `"session.context"` |
| Multibyte UTF-8, `--audio --no-video` | `32,769` | `13,185` | 2 | `200` | Error before `session.created` | `invalid_session` with `"session.context exceeds 32768 UTF-8 bytes."` and `param` `"session.context"` |
| Larger ASCII, `--audio --no-video` | `65,536` and `1,048,576` | `65,536` and `1,048,576` | 1 each | `200` | Error before `session.created` | `invalid_session` with `"Invalid value for session.context."` and `param` `"session.context"` |
| Control on blank `1280x720` Xvfb | `0` | `0` | 1 | `200` | `session.created` and `input.accepted` | `ink_text` returned `NONE` |
| Marker recall on blank `1280x720` Xvfb, ASCII | `4,096` and `32,768` | `4,096` and `32,768` | 1 at 4 KiB; 2 at 32 KiB | `200` | `session.created` and `input.accepted` | Start, middle, and end markers recalled verbatim in all runs |
| Marker recall on blank `1280x720` Xvfb, multibyte UTF-8 | `32,768` | `13,190` | 1 | `200` | `session.created` and `input.accepted` | Start, middle, and end markers recalled verbatim |

- **Largest accepted size.** The live server accepted up to `32,768` decoded UTF-8 bytes, or `32 KiB`, across repeated ASCII prose runs, repeated multibyte UTF-8 runs, and a newline-containing ASCII run whose JSON-escaped string reached `34,819` bytes.
- **Smallest rejected size.** The live server rejected `32,769` decoded UTF-8 bytes across repeated ASCII prose runs, a low-token repeated `a` run, and repeated `13,185`-character multibyte UTF-8 runs.
- **Rejection stage and sanitized errors.** Every oversized payload up to `1 MiB` passed the client's local checks, received HTTP `200 OK` with an SDP answer, and opened the WebRTC DataChannel. The server rejected it over the DataChannel before `session.created` with `code` `"invalid_session"` and `param` `"session.context"`. Inputs above `32,768` characters returned `"Invalid value for session.context."`, while multibyte inputs of at most `32,768` characters above `32,768` UTF-8 bytes returned `"session.context exceeds 32768 UTF-8 bytes."`.
- **Unit.** The observed cutoff counts decoded UTF-8 bytes. Low-token repeated `a` failed at `32,769` bytes just as prose did, and `13,185`-character multibyte text failed at `32,769` UTF-8 bytes with the explicit byte message, so `32,768` UTF-8 bytes is the effective ceiling for these inputs. These runs do not test whether an additional token limit applies to higher-token inputs within `32,768` bytes.
- **Marker recall and truncation.** Under `--no-video`, accepted sessions received `input.accepted` and emitted zero commands before timeout. On a blank `1280x720` Xvfb desktop with `--dry-run --audio` and no audio devices, the no-file control returned `NONE`, while `4,096`-byte ASCII, two `32,768`-byte ASCII runs, and one `32,768`-byte multibyte UTF-8 run all returned their start, middle, and end markers verbatim within 12 s. We observed no truncation up to `32,768` UTF-8 bytes. Because model recall is probabilistic, a missed marker in another run would be insufficient on its own to prove server truncation.
- **Client preflight decision.** The client keeps its `8 MiB` `session` limit and `10 MiB` offer limit unchanged and adds no client-side `32 KiB` refusal. The `32,768`-byte cap is an undocumented backend validation rule on `chatgpt.com/realtime/sd`. Keeping enforcement on the server avoids breaking future backend increases or alternate signaling endpoints, while oversized contexts already fail quickly before `session.created` with an `invalid_session` error for `session.context` and execute no prompt or desktop action.

## 3. WebRTC Media & DataChannel Configuration

Extracted directly from `SkydiveTransceiver.LocalPeer` (`0x100bd5478` and `0x100bd5cc0..0x100bd5d04`):

- **Video track**: Track ID `"screen"`, codec **H.264** (`profile-level-id`, `packetization-mode=1`, `level-asymmetry-allowed=1`), Annex-B frames.
- **Audio track**: Codec **Opus** (48 kHz stereo PCM).
- **DataChannel**:
  - **Pre-negotiated**: `negotiated = true`, `id = 0`, `ordered = true`, `label = ""` (empty string), paired with `"dcid": 0` in the offer's `transport` object. (Setting `PeerConfig.negotiated_channel_id = None` switches to in-band DCEP negotiation and omits `transport.dcid`.)
  - Startup can fail after a successful SDP exchange. The client reads both nested `error.{code,message,param}` and flat top-level error fields.
  - Message size limit: 65,536 bytes (`64 KiB`) UTF-8 JSON.
- **ICE servers**: opendyv defaults to `stun:stun.l.google.com:19302`. `opendyv run --ice-server stun:<host>[:<port>]` (repeatable, STUN only) replaces it. `--no-ice-servers` (`PeerConfig.ice_servers = vec![]`) uses none and gathers host candidates only, loopback included, for offline local use.

Skydive can reply with ink commands alone. In the
[18-second probe for issue #130](https://github.com/OttoOps/opendyv/issues/130#issuecomment-7754296584),
the client negotiated bidirectional audio. The client received drawing
commands without a remote audio track callback or a single Opus packet at
the receiver. Spoken replies remain unverified for this interaction mode.

The `--audio-summary` flag on `run` and `gui` reports local receive and playback
counts at disconnect. It adds no DataChannel events.

## 4. DataChannel JSON Events (`SkydiveAppEvent`)

### Server -> Client
| `type` | Purpose |
| --- | --- |
| `session.created` | Confirms session ID matches WebRTC answer and signals readiness |
| `input.accepted` | Confirms receipt of client input / submission |
| `computer.commands` | Batch of desktop/drawing/task commands (`batch_seq`, `updates[]` with `command_id` and `op`: `begin`/`delta`/`ready`/`cancelled`; `command.type` is `"computer.<kind>"`) |
| `computer.label.updated` | Status/label text update (`label_id`, `title`) |
| `computer.safety.started` | Safety/guardian check started (`check_id`) |
| `computer.safety.finished` | Safety/guardian outcome (`check_id`, `outcome`: `allowed`/`blocked`/`cancelled`/`unavailable`, `explanation`) |
| `computer.inspect.started` | Desktop/UI inspection started |
| `tool.call` | Tool invocation (`call_id`, payload) |
| `telemetry.frame` | Inference token & frame timing metrics (`frame_id`, `input_video_capture_ntp_ms`, `metrics`, optional `frame_token_totals`) |
| `memory.update` | Sealed task/history state mutations (inline `update` or chunked `chunk`) |
| `memory.history.request` | Server requests paginated local history |
| `memory.attachment.request` / `.chunk` / `.unavailable` | Sealed attachment transfer |
| `audio_clear` | Interrupt/clear queued assistant audio playback |
| `error` | Protocol or service error (`code`, `message`, optional `param`) |
| `session.closed` | Session termination (`reason`: `client_closed`/`expired`/`protocol_error`/`server_closed`) |

A `delta` in `computer.commands` carries an `append` value whose shape depends on `field`.
For `"points"`, send an array of ink points, even for a single point. For `"text"`,
other fields, or an omitted `field`, send a string. A `ready` update carries the
complete command. If any update fails to decode, the client rejects the whole batch.

```json
{
  "type": "computer.commands",
  "batch_seq": 1,
  "updates": [
    {"command_id": "c", "op": "delta", "field": "points", "append": ["10,20"]},
    {"command_id": "c", "op": "delta", "field": "text", "append": "test"},
    {"command_id": "c", "op": "ready", "command": {"type": "computer.ink", "tool": "text1", "points": ["10,20"], "text": "test"}}
  ]
}
```

### Client -> Server
| `type` | Purpose |
| --- | --- |
| `input.text.append` | Send user prompt/message (`event_id`, `source: "typed"`, `text`, optional `submission_id`) |
| `computer.command.results` | Report executed command outcomes (`event_id`, `results[]` with `command_id`/`status`/`code` (omitted when `succeeded`; required and matching `^[a-z][a-z0-9._-]{0,31}$` when `failed`)/optional JSON-object `output`, optional `held_modifiers`) |
| `computer.input.nack` | Reject stale/conflicting command batch (`event_id`, `nack`, optional `held_modifiers`) |
| `tool.result.submit` | Submit tool execution result (`event_id`, `call_id`, `status`, `output`) |
| `audio_clear` | Interrupt/clear queued assistant audio playback (`{"type":"audio_clear"}`) |
| `telemetry.report` | Batched client startup/command/guardian telemetry (`event_id`, `records[]`) |

### Privacy refusals

The client's privacy firewall (ADR-0005) checks every input command before
any input reaches the desktop, `--dry-run` included. A command it refuses
reports `status: "failed"` in `computer.command.results` with one of the
codes below and no `output`, and the client releases held keys and buttons.
On the client the result's error reads `blocked_by_privacy_policy:<code>`;
the wire `code` is `<code>` alone. No code carries a window title, app ID,
rule label, region or matched text. The client logs those, when it logs
them at all, only on its own machine.

| `code` | The firewall refused the command because |
| --- | --- |
| `curtain_active` | the privacy curtain is up, including after a screen lock |
| `mask_source_unavailable` | a required source failed or is unavailable, including unreadable password focus for `confirm_on_password_field` |
| `lens_paused` | the App Lens that `--app-lens` or `--workspace-lens` set is paused because its target is hidden, closed, on a workspace that isn't shown, or off the display |
| `lens_unanchored` | the App Lens streams a window that the XDG Desktop Portal shares on its own and never places on the desktop, so the session is watch-only and every command except `release` is refused. A refusal that the gate checks first, such as `curtain_active` or `lens_paused`, takes its place while it applies. `--app-lens portal` turns it on |
| `window_tracking_unavailable` | the policy or the App Lens needs window positions and the latest window snapshot is missing, failed, stale, or taken before the previous command's input settled, or the App Lens moved, resized or ended after the command's coordinates were mapped |
| `pointer_unknown` | the command acts at the pointer, a spatial rule is active, and the input backend can't read the pointer |
| `masked_region` | a point the command reaches is in a masked region, notification, hidden workspace or display, or under a mask the last frame drew |
| `outside_geofence` | a point the command reaches is outside the spotlight that `--spotlight` or `--geofence` set, or outside the App Lens, or a keyboard command would reach a focused window the App Lens doesn't hold |
| `denied_app` | the window under the point, or the focused window for keyboard input, is denied, outside the allowlist, or owned by one of those |
| `unknown_window` | that window opened during the session and is masked until the user accepts it |
| `self_window` | that window is the client's own and `mask_self` is on |
| `denied_hotkey` | the chord, with the keys already held, is a denied hotkey |
| `confirmation_denied` | a confirmation gate, `confirm_on_app_switch` or `confirm_on_terminal_type`, asked the user on the client's machine and the user declined |
| `confirmation_unavailable` | a confirmation gate had to ask and couldn't: no terminal or handler to ask, a key still held, too many asks for one command, or the target changed while the user answered |
| `release_uncertain` | an earlier release of held input failed, so every command except `release` is refused until a release succeeds |

The service doesn't take part in a confirmation gate's question, and no
wire event reports one. A refusal ends the batch as any failed command does.

## 5. Desktop & Drawing Commands (`Command.Kind`)

- **Pointer / Keyboard**: `move`, `click`, `drag`, `scroll`, `press`, `hold`, `hotkey`, `text`, `release`
- **Flow / Control**: `sleep`, `wait`, `stop`, `hangup`, `inspect`, `confirm`, `confirm.cancel`
- **Overlay / Ink**: `box`, `fill`, `rect`, `line`, `platter`, `circle`, `arc`, `polyline`, `label`, `canvas`, `canvas.list`, `ink`, `angle`, `annotations.clear`
- **Tasks**: `task.activate`, `task.dismiss`, `task.finish`

For `computer.ink`, each point in `points`, nested `ink.points`, or a point delta
can be a string such as `"10,20"`, a numeric pair such as `[10,20]`, or an object
such as `{"x":10,"y":20}`. The string must contain exactly two finite numbers
separated by one comma. A top-level ink command defaults to the `stroke` gesture
when it omits `gesture`.

An ink command with `tool: "eraser"` removes every drawing its path touches.
It removes each drawing whole and never splits a stroke. The path runs through
the eraser's points, and its width in picture pixels is `size`, else
`style.width`, else 20. The eraser touches a pen stroke, line or polyline along
its line. It touches a label, `text1` included, anywhere in the box its text
fills at the 20-pixel size the video uses. It touches a filled rectangle or
circle anywhere inside the shape, and an outline-only rectangle or circle only
on its outline. Fully transparent drawings never count. The client tests the
newest drawings first and skips any drawing that would take one command past
about 4 million line-segment comparisons, so that one eraser cannot stall the
session. A skipped drawing stays, and the log warns about it. The client
reports `overlay_updated` when the eraser removed a drawing, and succeeds
without a change when it removed none. The tools `bg` and `selection` still
fail with `unsupported_drawing`. This repository holds no reverse-engineered
notes on the macOS Skydive eraser, so whole-drawing erase is opendyv's own
choice, and nobody has checked it against the macOS app.
`session.computer.drawing.supported` is unchanged, since it names command kinds
such as `ink` and no ink tools.

Desktop pointer commands require numeric coordinates. The client rejects coordinate
strings in `move`, `click`, `drag`, and `scroll`, including in `at`, `from`, `to`,
`origin`, and `center`.

Once the client has sent video, `move`, `click`, and `drag` coordinates address
pixels of the last picture it sent, which can be smaller than the desktop. The client
moves the pointer to the desktop point under each pixel and scales relative offsets
by the same ratio. A point with both coordinates between `0` and `1` stays a fraction
of the display. Pixel coordinates in drawing commands address the same picture, and
the launcher preview, the desktop overlay window and the video draw them there. The eraser compares
points in pixels of that picture, so it treats a point between `0` and `1` as the
same fraction of the picture. Before the client sends video, the eraser uses the
display's own size as the picture size.
