# Security model

`opendyv` handles OAuth bearer tokens, streams screen frames over WebRTC, and
can inject pointer and keyboard input into the active desktop session. The
safeguards below describe its trust boundary and how credentials, endpoints,
and input execution are constrained.

## Trust boundary

`opendyv` runs as the invoking OS user. Other processes running as the same OS
user share the same desktop session and `~/.codex/auth.json` trust boundary.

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

## Output and error redaction

- Response text printed or logged by `opendyv` (`probe` output, session IDs,
  debug answer logs) replaces the access token with `<redacted>` while keeping
  parsed in-memory values intact.
- An HTTP error body is displayed only when it is valid JSON of at most 64 KiB,
  decoded and redacted. Non-JSON or oversized error bodies are withheld.
- Malformed answers are reported by error position, and rejected SDP answers
  are reported without dumping their content.

## Reporting a vulnerability

Report suspected vulnerabilities privately through
[GitHub private vulnerability reporting](https://github.com/OttoOps/opendyv/security/advisories/new).
See the full
[security policy](https://github.com/OttoOps/opendyv/blob/main/.github/SECURITY.md)
for scope, disclosure handling, and what to strip from bug reports.
