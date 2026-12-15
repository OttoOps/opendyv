# Authentication

`opendyv` authenticates using the same ChatGPT/Codex OAuth session used by the
Codex CLI.

## Credential resolution order

`opendyv-auth` resolves credentials in this order:

1. **Environment override**: `OPENDYV_ACCESS_TOKEN` (with optional
   `OPENDYV_ACCOUNT_ID`). Blank or whitespace-only values are ignored.
2. **Codex auth file**: `$CODEX_HOME/auth.json` when `CODEX_HOME` is set, or
   `~/.codex/auth.json`. `opendyv` inspects the JWT expiry claim and triggers a
   locked refresh through `codex app-server` when the token is expired or near
   expiry.
3. **Codex app-server JSON-RPC**: spawns `codex app-server` and queries
   `account/read`. If `account/read` reports a non-ChatGPT account (such as an
   API key), `opendyv` stops with an error. When it returns no token without
   reporting sign-out, or fails with a JSON-RPC error, `opendyv` checks
   `auth.json` and skips `getAuthStatus` if `auth.json` has a readable token
   (or, during a refresh, a usable replacement or an
   [identity-check failure](#token-refresh-checks)); otherwise it asks
   `getAuthStatus` (stopping with an error if `getAuthStatus` reports an API
   key). Otherwise, once the RPC exchange completes, `opendyv` waits for
   `codex app-server` to exit, reads `auth.json` again, and selects the final
   credentials from `auth.json` and the RPC responses (on a timeout, early EOF,
   or I/O error while reading an `account/read` or `getAuthStatus` response, it
   checks `auth.json` immediately while supervising the child in the
   background). The `codex` binary is the first that exists of:
   `CODEX_CLI_PATH`, `codex` on `PATH`, `~/.local/bin`, `~/.cargo/bin`,
   `/opt/homebrew/bin`, `/usr/local/bin`, and on macOS the copies bundled in
   `ChatGPT.app` and `Codex.app`.

### Token refresh checks

Automatic refresh requires verifiable user identity for the expiring
credentials; without it, `opendyv` refuses to refresh. A replacement must be a
different, non-malformed, non-expired token whose verifiable user identity and
workspace (`account_id`) match the original credentials. A rotated,
non-malformed candidate for another account or workspace, or without verifiable
user identity, fails this identity check.

- Before spawning `codex app-server` for an expiring `auth.json` token,
  `opendyv` re-checks `auth.json` under the refresh lock (and while waiting on
  an active refresh lease, or if locking fails): a usable replacement is reused
  directly, and an identity-check failure stops with an error.
- When `account/read` returns no token (without reporting sign-out or a
  non-ChatGPT account) or fails with a JSON-RPC error, `opendyv` checks
  `auth.json` and skips `getAuthStatus` if `auth.json` holds a usable
  replacement or fails the identity check.
- Across the candidates returned by `codex app-server` and `auth.json`,
  `opendyv` returns a usable replacement for the original account and workspace
  if one is found, even when another candidate failed the identity check. If no
  usable replacement is found and any candidate failed the identity check (even
  alongside an unrotated, expired, or malformed token), `opendyv` stops with an
  error instead of switching accounts or workspaces.

### Legacy environment variables

If `MYDIVE_ACCESS_TOKEN` or `MYDIVE_ACCOUNT_ID` is set, even to an empty
value, while `OPENDYV_ACCESS_TOKEN` is unset or blank, `opendyv` refuses to fall back to Codex
credentials and prints an error telling you to rename or unset the legacy
variables. `OPENDYV_ACCOUNT_ID` is only used together with a nonblank
`OPENDYV_ACCESS_TOKEN`.

## Commands

Check your current authentication source and account ID:

```sh
opendyv auth status
```

Start an interactive login flow via the Codex CLI:

```sh
opendyv auth login
```

## Checking your Skydive access

`opendyv probe` uses your resolved credentials against both Skydive backend
endpoints:

- `GET <base>/tbo/primary`: the signaling URL and default model assigned to
  your account. `opendyv run` uses the same endpoint for
  [engine discovery](cli.md#engine-discovery).
- `GET <base>/wham/usage`: your plan, rate-limit status, and credits.

By default `<base>` is `https://chatgpt.com/backend-api`. Override it with
`--backend-url <URL>` or `OPENDYV_BACKEND_URL` (for example, when pointing at
[opendyv-mock](mock-server.md)):

```sh
env -u OPENDYV_ACCOUNT_ID OPENDYV_ACCESS_TOKEN=synthetic \
  opendyv probe --backend-url http://127.0.0.1:9000/backend-api
```

Plain `http://` is accepted only for loopback hosts (`127.0.0.0/8`, `::1`, and
`localhost`); see [Security model](security.md).

A 401 means the token is invalid or expired: run `opendyv auth login` or
`codex login`, or update `OPENDYV_ACCESS_TOKEN`. A 403 means the account or
workspace lacks Skydive access, or `OPENDYV_ACCOUNT_ID` names the wrong account.
A 429 means you have reached a rate limit or usage quota. See
[Troubleshooting](troubleshooting.md#backend-401-403-and-429).
