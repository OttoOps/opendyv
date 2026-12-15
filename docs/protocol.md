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
            "keys": ["f1", "...", "f20", "help"],
            "symbolic_hotkeys": []
          },
          "drawing": {
            "supported": ["canvas", "canvas.list", "ink", "annotations.clear"]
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

## 3. WebRTC Media & DataChannel Configuration

Extracted directly from `SkydiveTransceiver.LocalPeer` (`0x100bd5478` and `0x100bd5cc0..0x100bd5d04`):

- **Video track**: Track ID `"screen"`, codec **H.264** (`profile-level-id`, `packetization-mode=1`, `level-asymmetry-allowed=1`), Annex-B frames.
- **Audio track**: Codec **Opus** (48 kHz stereo PCM).
- **DataChannel**:
  - **Pre-negotiated**: `negotiated = true`, `id = 0`, `ordered = true`, `label = ""` (empty string), paired with `"dcid": 0` in the offer's `transport` object. (Setting `PeerConfig.negotiated_channel_id = None` switches to in-band DCEP negotiation and omits `transport.dcid`.)
  - Startup can fail after a successful SDP exchange. The client reads both nested `error.{code,message,param}` and flat top-level error fields.
  - Message size limit: 65,536 bytes (`64 KiB`) UTF-8 JSON.
- **ICE servers**: opendyv defaults to `stun:stun.l.google.com:19302`. `opendyv run --ice-server stun:<host>[:<port>]` (repeatable, STUN only) replaces it. `--no-ice-servers` (`PeerConfig.ice_servers = vec![]`) uses none and gathers host candidates only, loopback included, for offline local use.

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

### Client -> Server
| `type` | Purpose |
| --- | --- |
| `input.text.append` | Send user prompt/message (`event_id`, `source: "typed"`, `text`, optional `submission_id`) |
| `computer.command.results` | Report executed command outcomes (`event_id`, `results[]` with `command_id`/`status`/optional `code`/optional JSON-object `output`, optional `held_modifiers`) |
| `computer.input.nack` | Reject stale/conflicting command batch (`event_id`, `nack`, optional `held_modifiers`) |
| `tool.result.submit` | Submit tool execution result (`event_id`, `call_id`, `status`, `output`) |
| `audio_clear` | Interrupt/clear queued assistant audio playback (`{"type":"audio_clear"}`) |
| `telemetry.report` | Batched client startup/command/guardian telemetry (`event_id`, `records[]`) |

## 5. Desktop & Drawing Commands (`Command.Kind`)

- **Pointer / Keyboard**: `move`, `click`, `drag`, `scroll`, `press`, `hold`, `hotkey`, `text`, `release`
- **Flow / Control**: `sleep`, `wait`, `stop`, `hangup`, `inspect`, `confirm`, `confirm.cancel`
- **Overlay / Ink**: `box`, `fill`, `rect`, `line`, `platter`, `circle`, `arc`, `polyline`, `label`, `canvas`, `canvas.list`, `ink`, `angle`, `annotations.clear`
- **Tasks**: `task.activate`, `task.dismiss`, `task.finish`
