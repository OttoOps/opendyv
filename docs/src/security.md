# Security model

`opendyv` handles OAuth bearer tokens, streams screen frames over WebRTC, and
can inject pointer and keyboard input into the active desktop session. The
safeguards below describe its trust boundary and how credentials, endpoints,
and input execution are constrained.

## Trust boundary

`opendyv` runs as the invoking OS user. Other processes running as the same OS
user share the same desktop session and `~/.codex/auth.json` trust boundary.

## Input consent on Wayland

When `opendyv` uses the XDG Desktop Portal `RemoteDesktop` interface for
Wayland input, the compositor asks you before granting control. If you deny or
cancel that prompt, `opendyv` does not fall back to `ydotool`. A direct
`$LIBEI_SOCKET` connection, `ydotool`, and Perfuncted show no such prompt. See
[Platform support](platforms.md#wayland-input-backends).

## Dry-run guarantees

Passing `--dry-run` to `opendyv run` or `opendyv exec` logs parsed commands
without initializing live input backends or injecting pointer or keyboard
events. Ink and annotation commands still update `opendyv`'s overlay state.

`--dry-run` does not turn off screen sharing: `opendyv run --dry-run` streams
your screen whenever capture starts, unless you also pass `--no-video`. It
approves confirmation requests without a prompt,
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

- `probe` output, the discovery messages `opendyv run` prints, the errors it
  prints when it cannot connect to the signaling endpoint, the session ID
  line, and debug answer logs replace the access token and the account ID with
  `<redacted>`.
- The summary lines `probe` prints (URLs, model, plan, warnings), and the
  backend origin, discovered origin and default model `opendyv run` logs, also
  have terminal escape sequences and control characters removed. Other
  server-supplied text in those messages, including the raw `tbo/primary`
  JSON that `probe` prints, carries no such promise.
- Once a session runs, its status lines, error messages, and confirmation
  prompts replace the access token with `<redacted>` and escape terminal
  control characters. They do not promise to redact the account ID.
- Other output, including `opendyv doctor` (which prints your account ID),
  errors about URLs you pass on the command line, and logs at
  `RUST_LOG=debug`, carries no such promise. Read it before you share it.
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
