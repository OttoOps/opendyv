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
3. **Codex app-server JSON-RPC**: spawns `codex app-server` (found via
   `CODEX_CLI_PATH`, a bundled helper, or `PATH`) and queries `account/read` and
   `getAuthStatus`.

### Legacy environment variables

If `MYDIVE_ACCESS_TOKEN` or `MYDIVE_ACCOUNT_ID` is set while
`OPENDYV_ACCESS_TOKEN` is unset, `opendyv` refuses to fall back to Codex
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

## Probing backend endpoints

`opendyv probe` queries both Skydive backend endpoints using your resolved
credentials:

- `GET <base>/tbo/primary`
- `GET <base>/wham/usage`

By default `<base>` is `https://chatgpt.com/backend-api`. Override it with
`--backend-url <URL>` or `OPENDYV_BACKEND_URL` (for example, when pointing at
[opendyv-mock](mock-server.md)):

```sh
opendyv probe --backend-url http://127.0.0.1:9000/backend-api
```

Plain `http://` is accepted only for loopback hosts (`127.0.0.0/8`, `::1`, and
`localhost`); see [Security model](security.md).
