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
   `account/read`. When that returns no token and does not say you are signed
   out, `opendyv` uses a usable token from `auth.json` if there is one, and
   otherwise asks `getAuthStatus`. During a token refresh, `opendyv` accepts
   only credentials for the same account and workspace; when it finds only
   another account's, it stops with an error instead of switching accounts.
   The `codex` binary is the first that exists of: `CODEX_CLI_PATH`, `codex` on
   `PATH`, `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin`,
   `/usr/local/bin`, and on macOS the copies bundled in `ChatGPT.app` and
   `Codex.app`.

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
