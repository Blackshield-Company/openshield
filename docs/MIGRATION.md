# Upgrading from 1.2.2 to 2.0.0

Read the section that fits how you use OpenShield:

- [Terminal](#terminal)
- [Scripts and headless runs](#scripts-and-headless-runs)
- [API and desktop clients](#api-and-desktop-clients)
- [Embedders (Rust API)](#embedders-rust-api)
- [Source builds](#source-builds)
- [Going back to 1.2.2](#going-back-to-122)

Your `config.toml`, `security.toml` and `memory.db` are used as they are.
Before you upgrade, keep a copy of them:

```bash
cp -a ~/.config/openshield ~/openshield-config-backup
cp -a ~/.local/share/openshield ~/openshield-data-backup
```

On macOS, 1.2.2 kept both in `~/Library/Application Support/openshield`.

## Terminal

- **Approvals.** sudo, sensitive paths, commands that destroy data and tools
  set to `ask` now open a box before they run: `y` once, `a` and then `Enter`
  for this tool's later calls in this session, `n` or `Esc` to refuse. A key
  counts only after a pause in typing. "Always" is not offered for sudo,
  sensitive paths and destructive commands.
- **Changing OpenShield's own settings asks.** Reading `config.toml` does not.
- **More sensitive paths.** If your `security.toml` still has the list 1.2.2
  wrote, today's list is used: it adds `~/.aws`, `~/.kube`,
  `~/.docker/config.json`, `~/.config/gh`, `~/.netrc`, `~/.git-credentials`,
  `~/.npmrc` and `~/.pypirc`. A list you changed stays as it is; add what you
  need.
- **`security.toml` may be short.** Settings you leave out get their default,
  and `ask` can be written in lower case. A misspelled setting in a short file
  is an error. While the file cannot be read, every tool call asks first and
  `/yolo` stays off.

  ```toml
  [tool_permissions]
  terminal = "ask"
  code_execution = "deny"
  ```

- **`[autonomy] enabled = true` refuses unanswered questions** after
  `approval_timeout_secs`. It used to approve them.
- **Commands.** `/branch` is conversation branching; the git command is
  `/git-branch`. `/multi` toggles multi-model mode. `/safe` turns autonomous
  and yolo mode off. The first `Ctrl+C` stops a running answer, the second one
  quits. `openshield swarm start|stop|status` only point to the TUI and the API.
- **Models.** A model that no provider in `config.toml` lists is an error when
  you have more than one provider. The two Anthropic models in an old config
  (`claude-sonnet-4-20250514`, `claude-opus-4-20250514`) are not updated for
  you; new configs have `claude-sonnet-5-6` and `claude-opus-5-6`:

  ```toml
  [[providers.anthropic.models]]
  name = "claude-sonnet-5-6"
  context_length = 1000000
  cost_per_1k_input = 0.002
  cost_per_1k_output = 0.01
  capabilities = ["code", "chat", "analysis", "vision"]
  ```

- **API keys.** An exported variable now wins over the same key in an env file,
  and an empty one counts as not set. 1.2.2 could copy keys from the
  environment into `config.toml` as plain text. Look for them and put the
  variable back, for example `api_key = "${OPENAI_API_KEY}"`:

  ```bash
  grep -nE '(api_key|bot_token) *=' ~/.config/openshield/config.toml
  ```

- **Telegram and Discord bots run in `openshield serve`,** no longer in the
  TUI. Until you list users or pair with `/pair`, they answer nobody. An empty
  `allowed_channels` (Discord) or `allowed_chats` (Telegram groups) means none;
  it used to mean all. See [channels.md](channels.md).
- **No HTTP gateway on port 9876 from the TUI,** unless you pass `--tui-http`
  or set `[desktop] tui_http = true`. It needs the bearer token now.
- **New look.** New configs use the `neon` theme. A `theme` already in your
  `config.toml` stays; 1.2.2 wrote `blackshield`. The launch screen is new for
  everybody; `OPENSHIELD_SPLASH=classic` shows the earlier one.
- **macOS paths.** Files move once from `~/Library/Application Support/openshield`
  and `~/Library/Caches/openshield` to `~/.config/openshield`,
  `~/.local/share/openshield` and `~/.cache/openshield`. Links stay at the old
  places. A file that exists on both sides is not moved, and a warning names it.
  On Linux nothing moves.

## Scripts and headless runs

- **`-n`/`--max-turns` counts model requests,** tool rounds included, for the
  whole run (default 50). It used to apply twice, so long runs may need a
  higher number.
- **Exit codes.** Reaching the request limit, the time limit or the last failed
  retry exits non-zero. So does `openshield test` when tests fail.
- **`security.toml` applies** to `openshield headless` and `/headless`; the
  defaults were used before. A file that cannot be read stops the run.
- **Refused calls.** Nobody can answer a question here, so calls that need
  approval are refused and the model is told. `--yolo` runs all of them except
  sudo and sensitive paths, which it used to run too.
- **`--yolo` no longer tests and commits.** Use `--autonomous` for that.
- **Tools.** Headless runs offer the tools in `tools_enabled` and the tools of
  your MCP servers, no others. Add names from `openshield tools list` if a
  script needs more:

  ```toml
  tools_enabled = ["fs", "terminal", "git", "search", "edit", "test", "web"]
  ```

- **No skills or memory of other sessions** are added to headless requests.
- **Output.** Logs go to stderr. With `--json`, stdout holds only NDJSON, and
  `complete` events carry token counts.

  ```bash
  openshield headless --json -n 100 -t 1800 "fix the failing test" > run.ndjson
  ```

- **`openshield mcp-server`** applies the security rules. Calls that need
  approval are refused.

## API and desktop clients

These apply to `openshield serve` (port 9310).

- **Browser origins.** A request or WebSocket upgrade with an `Origin` header
  gets `403` unless it comes from the desktop app, from a page on this machine
  (`http://localhost`, `http://127.0.0.1`, any port) or from an entry of
  `[desktop] allowed_origins`. `Origin: null` is refused too. Requests without
  `Origin` (CLI, native apps, curl) are not affected. The OpenShield browser
  extension needs this step: its settings page shows the origin to add, and
  `openshield serve` reads the list when it starts.
- **Sockets end with their token.** The token is checked on every frame, before
  every message the server sends, and every 5 seconds during a run. When a
  pairing token expires or is revoked, the socket gets an error frame, closes,
  and the turn or run started on it stops. Runs started with
  `POST /api/v1/agent` go on.
- **`/ws/v1/chat`.** `turn_done` comes once, at the end of the turn; it used to
  come after the first model reply. `ms` is the time of the whole turn. The full
  text is not sent again as one last `token`. A turn that fails ends with
  `error` and no `turn_done`.
- **`/ws/v1/agent`.** A run that fails sends `error` and then `complete`, so
  `complete` alone does not mean success. Disconnecting stops the run.
- **Failed runs.** Runs that reach the request limit or time out are `failed`,
  not `completed`.
- **Approvals.** Without a connected approval client (desktop app, chat
  channel), a call that needs approval is denied at once. Every held call is
  sent, whatever its `risk`, so expect `low` and `medium` too. The new field
  `allow_always` says whether "always" has any effect: it is false for critical
  calls, which include sudo and sensitive paths. `approve_always` covers one
  tool in one session. When a turn ends before the answer, the request is
  withdrawn with `approval_res` and the decision `rejected`.
- **Master token only.** `yolo: true` on `POST /api/v1/agent` and
  `/ws/v1/agent`, changes to tools, plugins, MCP servers and personas, every MCP
  route, and `POST /api/v1/tools/{name}` calls that read or change OpenShield's
  own `config.toml` return `403` for pairing tokens.
- **Agent run limits.** 4 runs at once (`429`), tasks up to 32 KB (`413`),
  `timeout_secs` 1 to 3600, `max_turns` 1 to 200. On `/ws/v1/agent` the first
  two arrive as an error message. `GET /api/v1/agent` lists runs and limits.
- **Sessions.** A chat session id has 1 to 128 characters from
  `A-Z a-z 0-9 _ . : -` and no `..`; others get `400`, or an error frame on
  a WebSocket.
- **Models.** A model that no provider lists gets `400` from `/api/v1/chat`
  when there are several providers.
- **Swarm.** `POST /api/v1/swarm/start` returns `409` while a different swarm
  runs, and `400` for more than 16 agents or roles. `running` becomes false by
  itself when the work is done.
- **Memory.** `GET /api/v1/memory` returns at most 200 entries.
- **`security.toml` errors.** While the file cannot be read, API tool calls
  fail with the error. The defaults were used before.
- **Port 9876** (`openshield server`). Needs the same bearer token as `serve`.
  `/v1/tools/execute` applies the security rules and answers `403` for a refused
  call and `404` for an unknown tool; it used to answer `200` with
  `success: false`.

## Embedders (Rust API)

### Authentication

`openshield serve` has always required a bearer token. The same rule now
applies to every host that builds the API router itself
(`openshield::api::build_router`, `openshield::api::serve`):

| `AppState::auth` | Behaviour |
|---|---|
| `Some(AuthState::new(token, true))` | **Default.** Every REST and WebSocket request needs `Authorization: Bearer <token>` (WebSocket upgrades may use `?token=`). |
| `Some(AuthState::insecure_disabled(reason))` | **Explicit opt-out.** No token is checked. Loopback only, see below. |
| `None` | **Misconfiguration.** `api::serve` refuses to start; a router built with `build_router` answers every request with `401` and an error that points here. |

In 1.2.2, `auth: None` meant "no auth", and `serve_in_process` used it.

#### Recommended: keep auth on

Use the in-process helpers, which create a token file for the host (mode `0600`)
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

#### Opting out (not recommended)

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
- The `Host` check, the `Origin` check and CORS still apply.
- The legacy HTTP gateway (`openshield server`, port 9876) has no opt-out and
  keeps rejecting every request without a valid token.

`openshield serve` itself has no opt-out flag.

Also changed:

- Master-only routes (pairing, doctor fix, changes to tools, plugins, MCP
  servers and personas) fail closed when `auth` is `None`.
- An empty master token never matches.
- An existing token file shorter than 32 characters is still used, with a
  warning in the log. Delete it to get a new one of 64 characters.
- `serve_in_process` takes an IP address and a port. `localhost:1984` is refused.
- A host with its own WebView origin adds it to `[desktop] allowed_origins`.

### Types and functions

- `HarnessConfig::require_tool_approval` is removed; delete it from struct
  literals. A harness without an approval gate refuses calls that need approval.
  Install one with `set_approval_gate` to let a person answer them.
- `HarnessConfig` and `HeadlessConfig` have new fields. End struct literals with
  `..Default::default()`:

  ```rust
  let harness = openshield::harness::HarnessConfig {
      primary_model: "gpt-4o".to_string(),
      ..Default::default()
  };
  let run = openshield::headless::HeadlessConfig {
      task: "say hello".to_string(),
      config_dir: Some(config_dir.clone()),
      ..Default::default()
  };
  ```

- `HeadlessConfig::config_dir` names the directory with the host's
  `config.toml`. `None` is the user's own directory, as before. Agent runs over
  the API of an embedded server now use the host's directory by themselves.
  `security.toml` is still read from the user's directory.
- `AppState` has a new field `mcp`. Build the state with
  `openshield::in_process_state`, or set `mcp: openshield::mcp::session::shared()`.
- `mcp::McpManager` and `tools::mcp::McpToolAdapter` are removed. Use
  `openshield::mcp::session`, which keeps one set of connections per process.
- `gateway::discord::DiscordBot` and `gateway::telegram::TelegramBot` are
  removed. `serve_in_process` starts the enabled channels.
- `HarnessEngine::run_turn` returns the text after the last tool round. It used
  to return what the model said before its first tool call.
- The `slack` and `matrix` features no longer pull in `slack-morphism` and
  `matrix-sdk`. Depend on them directly if you used them through OpenShield.

## Source builds

- Chat gateways are no longer default features. Ask for them:

  ```bash
  cargo install --git https://github.com/Blackshield-Company/openshield --locked --features gateways
  ```

- `hermes-bridge`, `claw-delegation`, `opencode-delegation`,
  `claude-delegation` and `github-native` are gone. Remove them from build
  commands. They switched nothing on; those integrations are set in
  `config.toml`.
- On Linux, builds with `discord` or `telegram` need the OpenSSL headers and
  pkg-config (`libssl-dev` and `pkg-config` on Debian and Ubuntu).
- The repository is a Cargo workspace. The `openshield` package and library keep
  their names. Rust 1.91 or newer is required, as before.

## Going back to 1.2.2

```bash
curl -fsSL https://raw.githubusercontent.com/Blackshield-Company/openshield/main/install.sh | OPENSHIELD_VERSION=v1.2.2 bash
```

1.2.2 can read and write the database and the `config.toml` that 2.0.0 leaves
behind. Its first start builds a large text index again, which can take a while
with a big history. Check these first:

- **`security.toml`.** 1.2.2 needs a complete file with values such as `Ask`. It
  does not read a short file or lower-case values and then uses its defaults
  without a word. Put your backup back.
- **Settings 1.2.2 does not know** stop working: `tools_disabled`,
  `plugins_disabled`, `enabled = false` on a single MCP server, `/sandbox`, and
  the user allowlists of the channels. Its next save drops them from
  `config.toml`.
- **Bots.** The 1.2.2 TUI starts every enabled bot and does not know who may
  use it. Set `enabled = false` under `[gateway.telegram]` and
  `[gateway.discord]` first.
- **MCP servers without `args` or `env`** (or `headers`, for a URL) keep 1.2.2
  from loading the config. Add `args = []` and `env = {}`, or `headers = {}`.
- **macOS.** The links left at the old places lead 1.2.2 to the moved files.
