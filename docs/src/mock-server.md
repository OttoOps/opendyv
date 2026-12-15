# Mock Skydive server

`opendyv-mock` (in the `opendyv-lab` crate) serves the Skydive backend and
signaling endpoints on `127.0.0.1`, letting you exercise `opendyv probe` and
`opendyv run` end to end with no ChatGPT account and no external network.

## Full loopback WebRTC peer

Start the mock server with `--peer` to attach a real loopback WebRTC peer
behind the signaling endpoint:

```sh
cargo run -p opendyv-lab --bin opendyv-mock -- --peer
```

With `--peer`, the mock peer:

- answers incoming WebRTC offers,
- sends `session.created` over the pre-negotiated DataChannel,
- records client DataChannel events,
- decodes the client's H.264 `"screen"` track with OpenH264,
- prints frame, keyframe, and size counts as they change, and prints a summary
  on Ctrl-C.

`opendyv-mock` prints its backend base URL and signaling URL when it starts.
Point `opendyv run` at the signaling URL:

```sh
OPENDYV_ACCESS_TOKEN=synthetic cargo run -- run \
  --signaling-url <URL> \
  --no-ice-servers \
  --dry-run
```

Or let `opendyv run` find the signaling URL through
[engine discovery](cli.md#engine-discovery): the mock's default `tbo/primary`
response points at its own signaling endpoint, with the model
`synthetic-model`.

```sh
OPENDYV_ACCESS_TOKEN=synthetic cargo run -- run \
  --backend-url http://127.0.0.1:<PORT>/backend-api \
  --no-ice-servers \
  --dry-run
```

You can also point `opendyv probe` at the mock's backend base URL:

```sh
OPENDYV_ACCESS_TOKEN=synthetic cargo run -- probe \
  --backend-url http://127.0.0.1:<PORT>/backend-api
```

## Signaling-only mode

Without `--peer`, `opendyv-mock` answers every `POST /realtime/sd` offer with a
canned SDP answer (override with `--answer-sdp <FILE>`) for HTTP signaling
tests.

## Options

| Flag | Default | Purpose |
| --- | --- | --- |
| `--port <PORT>` | `0` | Port to bind on `127.0.0.1` (`0` picks a free port) |
| `--peer` | off | Answer offers with a live loopback WebRTC peer (conflicts with `--answer-sdp`) |
| `--answer-sdp <FILE>` | built-in canned SDP | SDP file returned as the answer to every `POST /realtime/sd` offer |
| `--tbo-json <FILE>` | points at the mock's own signaling endpoint | JSON payload served from `GET /backend-api/tbo/primary` |
| `--usage-json <FILE>` | built-in default | JSON payload served from `GET /backend-api/wham/usage` |
| `--session-id <ID>` | built-in default | Session ID returned in every signaling answer |

The same mock server and loopback peer are exposed in-process as
`opendyv_lab::mock` for integration tests with scriptable HTTP faults and
DataChannel server events.
