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
- `Host` (DNS-rebinding) checks, the `Origin` check and CORS still apply.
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

## Behaviour changes clients may notice (unreleased)

- **Browser origins.** A request (or WebSocket upgrade) carrying an `Origin`
  header that is not an allowed desktop origin gets `403`, including
  `Origin: null`. Requests without `Origin` (CLI, native apps, curl) are
  unaffected. A host with its own WebView origin adds it to
  `[desktop] allowed_origins` in `config.toml`.
- **Open sockets re-check their token.** Each WebSocket frame is checked
  against the current token set; when a pairing token expires or is revoked,
  the socket gets an error frame and is closed. Reconnect with a valid token.
- **Approvals fail closed.** When no approval client (desktop app, channel)
  is connected, a tool call that needs approval is denied instead of waiting.
  `approve_always` now covers one tool in one session, not the tool
  everywhere. The TUI asks before running such a call: yes, always for
  that tool in this session, or no. Reading its own `config.toml` and replacing
  exact text in it is not held; `security.toml` and key files still are.
  The gate asks about every call the policy flags, whatever its risk (it
  used to pass anything below High), and `approve_always` does not cover
  Critical-risk calls. A `tool_permissions` entry of `ask` always asks.
- **`HarnessConfig::require_tool_approval` is removed.** Delete the field
  from struct literals. A harness without an approval gate now always refuses
  calls that need approval; install a gate to let a human answer them.
- **Auto-approve needs the master token.** `yolo: true` on
  `POST /api/v1/agent` or `/ws/v1/agent` returns `403` for pairing tokens.
- **Agent run limits.** `POST /api/v1/agent` allows 4 concurrent runs (`429`
  beyond that), tasks up to 32 KB (`413`), and clamps `timeout_secs` to
  1-3600 and `max_turns` to 1-200. `GET /api/v1/agent` lists runs and these
  limits.
- **Session ids.** Chat session ids must be 1-128 characters from
  `A-Z a-z 0-9 _ . : -` with no `..`; others get `400`.
- **`security.toml` errors are not ignored.** A file that does not parse makes
  API tool calls fail with the parse error (it used to fall back to the
  permissive defaults silently). Fix or remove the file.
- **Tools refuse some targets.** Web fetch and browser tools refuse
  non-http(s) URLs and metadata/link-local addresses; the git tool refuses
  options that write files or run programs (`--output`, `-c`, `--ext-diff`,
  `--upload-pack` and similar).
- **Cargo features.** `slack` and `matrix` no longer pull in `slack-morphism`
  or `matrix-sdk` (they were unused). Code that imported those crates through
  OpenShield must depend on them directly.
