# Security model

`opendyv` handles OAuth bearer tokens, streams screen frames over WebRTC, and
can inject pointer and keyboard input into the active desktop session. The
safeguards below describe its trust boundary and how credentials, endpoints,
and input execution are constrained.

## Trust boundary

`opendyv` runs as the invoking OS user. Other processes running as the same OS
user share the same desktop session and `~/.codex/auth.json` trust boundary.

## Input consent on Wayland

On Wayland, `opendyv` controls input through the XDG Desktop Portal
`RemoteDesktop` interface, which asks you before granting control. If you deny
or cancel that prompt, `opendyv` does not fall back to `ydotool`. See
[Platform support](platforms.md#portal-and-eis).

## Dry-run guarantees

Passing `--dry-run` to `opendyv run`, `opendyv gui`, or `opendyv exec` logs
parsed commands without initializing live input backends or injecting pointer
or keyboard events. Start with `--dry-run` whenever testing a new prompt,
backend, or display configuration.

## Credential-bearing targets

Every backend (`tbo/primary`, `wham/usage`) and WebRTC signaling request
carries the OAuth bearer token:

- **No redirects**: `opendyv` never follows HTTP redirects on backend or
  signaling requests.
- **Transport rules**: `https://` is accepted for any host. Plain `http://` is
  accepted only for loopback hosts (`127.0.0.0/8`, `::1`, and `localhost`).
- **Loopback isolation**: requests to loopback hosts bypass any configured HTTP
  proxy, and `localhost` is pinned to `127.0.0.1` and `::1`.
- **Subprocess scrubbing**: external input helpers such as `pf` are launched
  with `OPENDYV_ACCESS_TOKEN` and `OPENDYV_ACCOUNT_ID` removed from their
  environment.
- **Bounded requests**: each backend request has a 15-second time budget, and
  a success body larger than 256 KiB after decoding is refused.

## Engine discovery

`opendyv run` sends your token to the signaling URL that `tbo/primary` returns
(see [engine discovery](cli.md#engine-discovery)), so that URL is checked
before anything is sent to it:

- It must pass the same transport rules as any other credential-bearing
  target.
- For a loopback backend, it must have the backend's origin.
- For any other backend, it must use `https://`. With the default backend,
  `https://chatgpt.com`, it may be `chatgpt.com`, a subdomain of `chatgpt.com`,
  or a subdomain of `openai.com`, on port 443. With a custom backend, it must
  have the backend's origin.
- A URL that fails these checks stops the run. Pass `--signaling-url` to target
  another host deliberately.
- When `--backend-url` is set, `opendyv` never falls back to the production
  signaling URL after a discovery failure.

## Output and error redaction

- Response text printed or logged by `opendyv` (`probe` output, discovery and
  session logs, session IDs, debug answer logs) replaces the access token and
  the account ID with `<redacted>` while keeping parsed in-memory values
  intact. Server-supplied text in diagnostics has terminal escape sequences
  and control characters removed.
- Signaling logs name only the endpoint's origin, and transport errors from
  backend and signaling requests carry no request URL.
- An HTTP error body is displayed only when it is valid JSON of at most 64 KiB,
  decoded and redacted. Non-JSON or oversized error bodies are withheld, and
  the HTTP status is still reported when the body cannot be read.
- Malformed answers are reported by error position, and rejected SDP answers
  are reported without dumping their content.

## Reporting a vulnerability

Report suspected vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
See the full
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md)
for scope, disclosure handling, and what to strip from bug reports.
