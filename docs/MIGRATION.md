# Migration notes

## API authentication for embedders (unreleased)

`openshield serve` has always required a bearer token. Since the bearer-token
hardening (PR #61), the same rule applies to every host that builds the API
router itself (`openshield::api::build_router`, `openshield::api::serve`):

| `AppState::auth` | Behaviour |
|---|---|
| `Some(AuthState::new(token, true))` | **Default.** Every REST and WebSocket request needs `Authorization: Bearer <token>` (WebSocket upgrades may use `?token=`). |
| `Some(AuthState::insecure_disabled(reason))` | **Explicit opt-out.** No token is checked. Loopback only, loud, see below. |
| `None` | **Misconfiguration.** `api::serve` refuses to start; a router built with `build_router` answers every request with `401` and an error that points here. |

Before #61, `auth: None` meant "no auth". An embedder that still leaves it
`None` now gets a startup error (or `401`s if it drives the router directly)
instead of an open server.

### Recommended: keep auth on

Use the in-process helpers, which create a per-host token file (mode `0600`)
and enforce it:

```rust
let token = openshield::embedded_token(&config_dir)?;      // config_dir/desktop.token
// hand `token` to your client (WebView, app, test)
openshield::serve_in_process_with_token(&config_dir, "127.0.0.1:1984", token).await?;
```

or, when building the state yourself:

```rust
let token = openshield::api::auth::ensure_token_file("~/.config/myhost/api.token")?;
state.auth = Some(openshield::api::auth::AuthState::new(token, true));
```

Clients send `Authorization: Bearer <token>` on every HTTP request and append
`?token=<token>` to `/ws/v1/chat` and `/ws/v1/agent` upgrade URLs.

`AuthState::enforce` is informational only. A state built with
`AuthState::new` is always enforced, even with `enforce = false`.

### Opting out (not recommended)

If the listener is already private to your process (a sandboxed loopback
bridge, an integration test) and you cannot pass a token yet:

```rust
let state = openshield::in_process_state_insecure_no_auth(
    &config_dir,
    "127.0.0.1:1984",
    "android bridge: socket is app-private",
)?;
// or: state.auth = Some(AuthState::insecure_disabled("why this is safe"));
```

What you get:

- `api::serve` refuses any non-loopback address (`0.0.0.0`, LAN IPs, host
  names), regardless of `[desktop] lan_mode`.
- A `SECURITY WARNING` with your reason is printed to stderr and logged at
  `warn` when the server starts.
- `GET /api/v1/health` reports `"auth": "disabled"` and `"auth_required": false`,
  and every response carries `x-openshield-auth: disabled`.
- Master-only routes (doctor fix, config writes) accept any caller.
- `POST /api/v1/pair` returns `409 Conflict`: there is no token to pair with.
- `Host` (DNS-rebinding) and CORS origin checks still apply.
- The legacy HTTP gateway (`openshield server`, port 9876) has no opt-out and
  keeps rejecting every request without a valid token.

`openshield serve` itself has no opt-out flag.

### Other auth changes in the same release

- Master-only checks (`/api/v1/pair`, `/api/v1/doctor/fix`, tool/plugin/MCP/
  agent writes) fail closed when `auth` is `None`; they used to skip the check.
- An empty master token never matches, even an empty presented token.
- CORS now allows `PUT`, which the desktop tool manager uses. Before this the
  desktop app's tool, plugin, MCP and agent switches failed their preflight.
- An existing token file shorter than 32 characters is still used but logs a
  warning; delete it to generate a new 64-character token.
