# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- **Security gate checks what the tool will actually run** — risk, sudo and sensitive-path checks now look at the decoded arguments (JSON string escapes such as `\u0072m`), the normalized tool arguments, and a de-obfuscated shell view (`${IFS}`, quotes, backslashes, backticks, `$HOME`/`~`, `/./` and `//`). `rm` with any recursive flag, `find -delete`/`-exec rm`, `dd of=`, `shred`, `wipefs`, `mkfs*`, `fdisk`/`sfdisk`/`parted` are Critical in every spelling; `doas`, `su`, `pkexec`, `run0` and `sudoedit` count as sudo, including behind `env`/`nohup`/`nice`/`exec`. Sensitive paths are checked for every tool, not just fs/terminal/edit. `format` on its own is no longer Critical (`git log --format` was blocked).
- **API: Origin check and socket re-auth** — requests with an `Origin` that is not an allowed desktop origin (including `Origin: null`) get 403, on WebSocket upgrades too. Open sockets re-check their token on every frame, so a pairing token that expires or is revoked stops working on an already-open `/ws/v1/chat` or `/ws/v1/agent`.
- **API: auto-approve needs the master token** — `yolo: true` on `POST /api/v1/agent` and `/ws/v1/agent` is refused (403) for pairing tokens.
- **API: approval gate fails closed** — when no approval client is connected, tool calls that need approval are denied instead of waiting; `approve_always` applies to one (session, tool) pair, not to the tool everywhere; approval log lines are redacted and truncated.
- **API: bounded agent runs and swarm starts** — at most 4 agent runs at once (429), tasks up to 32 KB (413), timeout clamped to 1–3600 s and turns to 1–200, at most 100 finished runs kept; swarm starts are serialised, with at most 16 agents and bounded seed/role sizes.
- **Path traversal via session ids** — chat session ids must match `[A-Za-z0-9_.:-]{1,128}` without `..`, and replay export file names are sanitised.
- **SSRF guard for web and browser tools** — fetches and browser navigation refuse non-http(s) URLs (browser: `about:blank` allowed), cloud metadata endpoints, link-local, multicast and unspecified addresses (after DNS resolution and on every redirect). Loopback and LAN stay reachable by design.
- **Unsafe git options blocked** — the git tool refuses `--output`, `-o`, `--no-index`, `--ext-diff`, `--textconv`, `--exec-path`, `--upload-pack`, `--receive-pack`, `--config-env` and `-c`.
- **Legacy `/v1/tools/execute` goes through the security engine** — the 127.0.0.1:9876 gateway ran tools without the policy check; it now applies the same engine (approval-needing calls get 403) and audits the call.
- **Gateways** — single-use pairing codes (a code posted in a group is revoked and the message deleted; the master token is never accepted as a code); approval cards go only to the platform the session belongs to; Telegram no longer downloads attachments from unpaired users and stores files under safe generated names; Discord honours `allowed_channels` for threads (by parent) and slash commands, and slash commands other than `/pair` need a paired user. Channel turns run concurrently (bounded), so an approval reply can no longer deadlock behind the turn waiting for it.
- **Files written owner-only and atomically** — config writes go through a 0600 temp file, fsync and rename (symlinked configs keep their link); `security.toml` is saved 0600; the debug log `openshield.log` is 0600 and redacted. Secret redaction covers `sk-ant-`, `sk-proj-`, `github_pat_`, `gh?_`, Slack `xox?-`, Google `AIza` keys and `Authorization: Bearer` headers.
- **No silent security fallback** — a `security.toml` that fails to parse no longer falls back to the permissive defaults without a word: API requests fail with the parse error, and other front ends log an error and warn on stderr.
- **install.sh verifies downloads** — a missing or unreadable checksum now fails the install (set `OPENSHIELD_SKIP_CHECKSUM=1` to override, loudly); a mismatch always fails. Release workflow permissions are least-privilege and `SHA256SUMS` is built from the uploaded artifacts.
- **Dependency advisories** — `cargo audit` reports 0 vulnerabilities (was 15), after dropping unused crates and updating `rusqlite`, `serde_json`, `url`, `webpki-roots` and `quinn-udp`.

- **config.toml no longer collects resolved API keys** — the first-run config copied any `OPENAI_API_KEY`, `KIMI_API_KEY`, `ANTHROPIC_API_KEY` and so on from the environment into `config.toml` as plain text, and every later save (`/sprite`, `/motion`, `openshield setup`, the doctor's Config fix) wrote back whatever keys and bot tokens had been resolved from the environment or `*.env` files. Saves now write the original `${VAR}` text, and config.toml (and its `.bak`) is written owner-only (0600) on Unix.
- **Legacy TUI HTTP gateway requires the bearer token and is opt-in** — the 127.0.0.1:9876 API (`openshield server`, and the listener the TUI used to start automatically) now requires the same `Authorization: Bearer` token as `openshield serve` (`[desktop] token_path`, usually `~/.config/openshield/desktop.token`). Non-loopback binds need `[desktop] lan_mode = true`. The TUI no longer starts this gateway by default; enable it with `openshield --tui-http` or `[desktop] tui_http = true`. Desktop and Pocket should keep using `openshield serve` on port 9310.
- **`search` could run a program** — the pattern was passed to ripgrep unprotected, so a pattern such as `--pre=<command>` executed that command. Patterns and paths are now passed as data (`--regexp … -- <path>`).
- **MCP server applies the security policy** — `openshield mcp-server` ran `terminal`, file and git tools for any client with no policy check. Calls now go through the security engine (approval-needing ones are refused), disabled tools stay disabled, and output is redacted. Replies follow JSON-RPC (no reply to notifications, errors as `error` objects, `ping`, protocol version negotiation).
- **Sensitive paths are caught however they are spelled** — `..` segments, `~user`, globs (`~/.ss?/id_*`), `/proc/<pid>/root/…`, symlinks and a relative path after `cd` no longer get past the check. Default sensitive paths now include `~/.aws`, `~/.kube`, `~/.docker/config.json`, `~/.config/gh`, `~/.netrc`, `~/.git-credentials`, `~/.npmrc` and `~/.pypirc`. Command wrappers with options (`env -i`, `nice -n 5`, `timeout 5`, `xargs`, `sh -c`) no longer hide the command from the risk check.
- **Demo web terminal refuses other sites** — any web page could open a WebSocket to `openshield demo` on localhost and drive the terminal. The socket now requires the page's own origin, a loopback `Host` when bound to loopback (DNS rebinding), allows 8 sessions, and reaps closed sessions. A non-loopback bind prints a warning.
- **Git tool** — `--exec` is refused; `checkout`, `show` and `push` go through the same option filter as the other subcommands (`checkout -f` and `checkout .` are refused); git never stops to prompt for credentials.
- **Code execution and plugins are bounded** — `code_execution` honours its `--timeout` (it was parsed and ignored) and no longer mistakes text inside the code for options; plugin hooks time out after 120 s; captured output is capped at 16 MiB; `/run` works in a private 0700 directory and skips fenced blocks that are not code.
- **Terminal escape sequences from models and tools are not obeyed** — control characters in chat content are shown as symbols instead of reaching the terminal (cursor moves, title changes, clipboard writes, bidirectional overrides).
- **Data files are owner-only** — `memory.db` (with its journal files), session exports and `response_cache.json` are 0600. `openshield config` masks keys and tokens typed into the file.
- **`/sandbox` sees the paths a call really touches** — the check looked for words that look like paths, so quoting (`\/etc`), attached options (`-f/etc/x`, `@/etc/x`), redirections (`</etc/x`), `$HOME`, `cd`, wildcards and symlinks inside the project got past it, and `grep`, `test`, `lsp`, `refactor`, `vision`, `repo_map`, custom commands and `code_execution` were not checked at all. File tools are now read the way the tool reads them, and shell commands are parsed, including nested ones (`sh -c`, `$(…)`, `find -exec`). When the paths cannot be told in advance (other variables, `xargs`, inline Python, …) `strict` refuses the call and `ask` asks each time; expect both modes to stop more calls than before. A sandbox question no longer hides a higher risk or a disabled tool. Still off by default. It checks the call, not what a program does once it runs: it is not operating-system isolation.
- **WebSocket pushes re-check the token** — `/ws/v1/chat` and `/ws/v1/agent` checked it only when the client sent something, so a socket kept receiving agent output after its pairing token expired or was revoked. The token is now checked before every message the server sends; a stale one gets the error frame and the socket closes.
- **More secrets are hidden in output** — variables whose name says they are secret (`AWS_SECRET_ACCESS_KEY=`, `SECRET_KEY=`, quoted values too) and passwords inside URLs (`postgres://user:***@host`), in tool output and in replay exports. Personal-data redaction no longer panics or removes neighbouring text when two patterns match the same place. Template slots (`{password}`, `${DB_PASS}`, `$TOKEN`, `%s`) are left as written.
- **`vision` with a question finds its image** — the question was joined to the file name, so the file was never found.
- **File edits are all-or-nothing** — `edit` (write, replace, patch, diff, lines, rewrite), undo and `fs write` wrote straight into the file, so a crash, a kill or a full disk part-way left it cut short. The new text now goes to a temporary file beside it and is renamed into place. Permissions are kept, a symlink stays a symlink (its target is replaced), and a file with other hard links, another owner or in a read-only directory is written in place as before.
- **`memory.db` schema changes are versioned and transactional** — the schema version is kept in the file (`user_version`). An older database, or one from before versions were kept, is brought up inside one transaction: a failure leaves it exactly as it was. Before, errors from the column updates were ignored and the legacy `messages` rebuild could stop half-way. Two processes starting at once wait for each other (10 s busy timeout) instead of failing with "database is locked". A database from a newer build is used as it is.
- **Legacy databases get their message index back** — after the old `messages` table was set aside, its indexes stayed on the old table and the new one had none.
- **MCP servers over HTTP work** — the HTTP transport sent no `Accept` header (servers answer 406), could not read a reply sent as an event stream, and never sent the session id back. It now follows Streamable HTTP: `Accept: application/json, text/event-stream`, replies as JSON or as an event stream, `Mcp-Session-Id` and `MCP-Protocol-Version` on every later request, the session closed with `DELETE` on shutdown, replies capped at 32 MiB, and errors that say what happened (credentials refused, session ended). A server that only speaks the older HTTP+SSE transport is used through that; the address it announces must be on the configured host.
- **MCP: server requests are answered and long tool lists are read whole** — a `ping` from the server gets its reply and other server requests get "method not found" (they went unanswered, and a server can wait forever); `tools/list` follows `nextCursor` instead of stopping at the first page.
- **Language servers cannot hang or outlive OpenShield** — every LSP request has a time limit (30 s; 60 s for `initialize`; 3 s per step at shutdown) and a timed-out request is cancelled. Requests from the server (`workspace/configuration`, `client/registerCapability`, …) are answered; they were taken for replies to our own requests when the ids matched, and otherwise left waiting. A server that crashed is started again on the next use instead of failing every later call. Server processes are stopped when OpenShield exits, when start-up fails and when two calls start one at the same moment. Messages over 64 MiB are refused.
- **Unrelated old messages are no longer put into the conversation** — memory recall took the five most "similar" past messages with any similarity above zero, so one shared word ("tests", "file") or a hash collision was enough, and the running conversation's own messages came back a second time. A recalled message must now reach a similarity floor and share at least two meaningful words with the question; the current session is left out; a question with nothing to go on ("ok", "thanks") recalls nothing; a long recalled message is shortened to 2,000 bytes.
- **Recall no longer rereads the whole history every turn** — each turn parsed the 1000-number vector of every stored message from JSON. The vectors are now kept in memory in sparse form and only rows added since the last turn are read.
- **Swarm: reviews happen and votes count** — finished work was marked "review requested" and then never reviewed: the reviewer stayed "reviewing" for good and every entry stayed pending. Work is now reviewed (by the agents with the Reviewer role, or one peer when there is no other), outside the reviewer's own conversation and with a time limit. The author's own approval is no longer a vote, which had made `majority`, `unanimous` and `leader_decides` pass anything on the first approval and left a rejection undecided; the three modes now do what their names say. Verdicts are read in the forms models write them ("**APPROVED**: …", "NOT APPROVED"). Rejected work goes back to its author with the feedback, at most twice.
- **Swarm: stop stops, and a stopped swarm starts again** — stopping left the agents' model calls running, and left a shutdown message behind that ended the next start at once. A stop now ends the tasks and reviews in flight and returns when they have ended; so does replacing or dropping the engine. The swarm ends by itself when all work is decided or the cycle limit is reached (it stayed "running" for ever), tells subscribers, and a new start counts cycles from zero. Completed cycles and errors were counted twice per agent.
- **Swarm API: a start is no longer answered with another swarm** — `POST /api/v1/swarm/start` reused whatever engine existed, so a second start with a new seed or other roles ran the old one and reported success. A request that matches the running swarm is still a success ("already running"); one that asks for another is refused with 409 while a swarm runs, and builds a new swarm once it is stopped. Limits on roles and `max_agents` are checked on every start.
- **`openshield swarm start|stop|status` say what they are** — each built an empty engine in a process about to exit and printed success. They now point to the TUI and the API, where a swarm can run.
- **`--max-turns` is one limit, not a limit squared** — a headless run applied `--max-turns N` to its turns and again to the tool rounds inside each turn, so the default of 50 allowed 2,500 model requests. It is now the number of model requests for the whole run: each turn takes one, plus one per round of tool calls. A run that needs more than 50 requests must now ask for them with `-n`.
- **Discord: one thread, one session** — `/shield` in a channel opened a thread and keyed the session by the parent channel, while messages typed in the thread were keyed by the thread itself: the first reply in the thread started a second session that had not seen the first turn. `/new` and `/status` used inside a thread looked at yet another key, so `/new` did not reset the conversation. A thread is now keyed by its own id from every entry point, and `/shield` inside a session thread continues it instead of failing to open a thread in a thread.
- **Long replies arrive whole on Telegram and Discord** — replies were cut every 4,096 (Telegram) or 2,000 (Discord) characters, but both platforms count UTF-16 units: a part with emoji or other wide characters was over the limit, refused, and lost, and Telegram send failures were logged and reported as sent. Parts are now measured the way the platforms measure, end at a paragraph, line or word where one is near, keep a code block closed and reopened across parts, and a refused part is reported to the caller.
- **`openshield watch` runs when files change** — a change seen less than the debounce time after the start or after the last run was forgotten instead of waited for; the command ran in the current directory, not the watched one; `test`, `lint` and `build` were cargo commands whatever the project (now also npm, Go and Python, by the project's files); a command of your own was split at spaces, so quotes and `&&` did not work; a file written by the command itself could start it again without end; a link to a parent directory recursed for ever, and a folder removed during a scan ended the watch. A path that is not a directory is now an error instead of a silent wait.
- **Packaging drafts name the current release** — the AUR and Homebrew drafts were at 1.1.1 while 1.2.2 was released; they now carry 1.2.2 and its published checksums. Nothing was published.
- **An env file with several keys gives each provider its own** — every provider took the last `*_API_KEY` line of its `env_file`, so one vendor's key could be sent to another vendor's endpoint.
- **A revoked token ends the run it started** — a chat turn or agent run that was busy and sending nothing (a slow model request, a long tool) went on until its next message before the socket noticed that its pairing token had expired or been revoked. `/ws/v1/chat` and `/ws/v1/agent` now check every 5 seconds while a run is in progress, close the socket and stop the run: no further model request is made and no further tool is started. A chat client that only lost its connection is unchanged: its turn finishes and can be read from the session.
- **`/sandbox strict` reads `for` loops over known words** — `for f in src/*.rs; do wc -l "$f"; done` and `for d in src tests; do ls $d; done` were refused because `$f` could be anything. Inside the body of a `for name in words` loop the variable is now read as each of the words. It stays refused when anything in the command could give the variable another value (`read`, `eval`, `printf -v`, arithmetic, functions, `case`, an assignment), when the variable would choose the program to run, when an unquoted use loops over file names found by a pattern, and outside the loop body. A loop over an exported variable (`for PATH in …`) now has its words checked as paths.
- **MCP client speaks the 2025-06-18 revision** — it asked for 2024-11-05. A server that only knows an older revision still gets that one. Tool results with content kinds added since (`audio`, `resource_link`, anything newer) were rejected whole; they are now shown as a short note next to the rest of the result, and a result that carries only `structuredContent` is shown as JSON.
- **`HarnessEngine::run_turn` returns the final answer** — for a turn with tool calls, the non-streaming call returned what the model said before its first tool, with that message's finish reason. It now returns the text after the last tool round, and `tool_calls` as the finish reason when the turn stopped at the tool limit with calls unanswered, like the streaming call.

### Changed

- **The index on whole message texts is dropped** (`idx_messages_content`) — it was as large as the messages and could not serve the one search that reads them. Space is reused by new rows; run `VACUUM` to shrink the file.

- **BREAKING for embedders: no auth state means no API** — `api::serve` refuses to start with `AppState.auth = None`, and the router answers every request without auth state with 401 and a pointer to `docs/MIGRATION.md`. Master-only routes (pairing, doctor fix, tool manager) no longer fail open in that case. Embedders that really want no auth on loopback must say so with `AuthState::insecure_disabled(reason)` or `openshield::in_process_state_insecure_no_auth(...)`; this is refused on non-loopback addresses, warns loudly at startup, reports `"auth": "disabled"` in `/api/v1/health`, sets `x-openshield-auth: disabled` on every response, and refuses pairing. See `docs/MIGRATION.md`.
- **Approval-needing tool calls never run unanswered** — a call the policy marks RequireApproval (sudo, sensitive paths, a tool set to "ask") is refused with an explanation wherever nobody can answer: the TUI, headless runs, `/headless`, the MCP server and API runs without an approval client. The `require_tool_approval` switch on `HarnessConfig` is gone (**BREAKING for embedders**: remove the field); the refusal is unconditional and audited.
- **Tools set to "ask" really ask** — a `tool_permissions` entry of `ask` used to be decided by the risk score, so most such calls ran without a question. It now always requires approval. On `serve`, the approval gate shows every flagged call to the human, not only High and Critical ones; `approve_always` no longer covers Critical-risk calls.
- **Headless runs use your security config** — `openshield headless`/`run` and the TUI's `/headless` built their engine from defaults and ignored `security.toml`. `/headless` no longer claims to work in a git worktree (it never did); it says it works in the current checkout.
- **A run that hits its turn limit fails** — headless exits non-zero with "stopped at the limit of N turn(s)" instead of reporting success. Replies are no longer taken as finished because they contain "Done!" or "All done". `openshield test` exits 1 when tests fail.
- **`/branch` is conversation branching again; git moved to `/git-branch`** (`/gb`, `/br`) — the git command shadowed it. `/multi` toggles multi-model mode again instead of starting a swarm. `/safe` turns autonomous mode off (it turned it on); bare `/mode` and `/yolo` flip the current state, and `/yolo` now reaches the security engine. An unknown `/command` is reported instead of being sent to the model.
- **`edit rewrite` ends new files with a newline**, and line edits keep the file's own line endings (CRLF stays CRLF) and its final newline.
- **Checkpoints no longer take work away** — the checkpoint tool stashed the working tree and left it stashed; it now records the stash and puts the changes straight back. Restoring a checkpoint first saves the current state as `openshield-before-restore` instead of `git reset --hard`.
- **Logs go to stderr** — `tracing` output and the `mcp-server` banner no longer land on stdout, where they corrupted `--json` output and the MCP protocol stream.
- **Releases are drafts until every archive is uploaded** — a tag no longer publishes an empty "latest" release while (or if) the builds are still running.
- **CORS allows PUT** — the desktop's tool manager writes (`PUT /api/v1/tools/...`, `/mcp`, `/agents/active`) failed preflight from the Tauri origin.
- **`/api/v1/models` and `/api/v1/health` follow config edits** — they read `config.toml` per request instead of the snapshot taken when `serve` started.

- **BREAKING: Chat gateways are opt-in Cargo features** — Discord, Telegram, Slack, and Matrix are no longer default features. Use `cargo install ... --features gateways`, or select individual `discord`, `telegram`, `slack`, and `matrix` features. The other default features (`web-api`, `replay`, `eval`, `armory`, and `guard`) are unchanged. Release binaries still include all four gateways, and every gateway remains disabled unless enabled in config. A startup warning identifies gateways enabled in config but absent from the binary.
- **XDG paths on macOS** — macOS now uses XDG paths (`~/.config/openshield`, `~/.local/share/openshield`, `~/.cache/openshield`, overridable with `XDG_*_HOME`) instead of `~/Library`. Existing files are auto-migrated once, with symlinks left behind at the old locations.

### Added

- **Native tool calling on the Anthropic API** — the `anthropic` provider dropped the tool list, so models could only answer in text. Requests now go to the Messages API (`/messages`; they went to `/chat/completions`) with tools, `tool_use`/`tool_result` blocks, images in the right shape, and thinking blocks replayed within a running tool loop. A call cut off by the token limit is never run; refusals and provider errors are shown.
- **`/sandbox [off|ask|strict]`** — choose whether file and shell tools are confined to the directory OpenShield was started in. Off by default; saved as `sandbox` and `external_access` in `security.toml`.

- **`GET /api/v1/agent`** — lists tracked agent runs (newest first) with the running count and the server's limits (`max_concurrent`, `max_timeout_secs`, `max_turns`). Used by the desktop's Runs tab.

- **Configurable edit-undo snapshot pruning** — `[edit]` now supports `undo_retention_days` (14), `undo_max_snapshots_per_file` (20), and `undo_max_total_bytes` (512 MiB), each independently disabled by zero. Best-effort pruning runs before the first backup and after backup writes, oldest first, while always protecting pending undo and protecting each file's newest in-retention snapshot from the size pass. Unknown files and symlinks are untouched, and empty key directories are removed. See README configuration docs.

- **`openshield heatrun` eval arena** — `openshield heatrun` (alias `eval`) lists, runs, and reports a task suite against the openshield and opencode harnesses with the same model, the same limits, and a fresh checkout. Hidden tests are copied in only after the agent finishes; files outside the task scope count as collateral, and a regression command run before and after records whether existing tests broke. `results.json` is rewritten after each run so a partial suite survives; `report` prints a markdown summary and writes `summary.md` and `results.csv`. Other `heatrun` commands exit 2 when `[modules.eval]` is disabled. Headless `--json` complete events now include token usage (`input_tokens`, `output_tokens`, `reasoning_tokens`, `cache_read_tokens`, `cost_usd`). See `docs/heatrun.md`.

- **Tool manager API for Desktop 0.4** — `openshield serve` exposes the tool, plugin, MCP and persona settings the desktop app manages. `GET /api/v1/tools/catalog` lists every tool with its source (native, capability, MCP, custom, plugin) and an enabled flag; `PUT /api/v1/tools/{name}` and `PUT /api/v1/plugins/{name}` (`{ "enabled": bool }`) switch them. `GET /api/v1/plugins` lists hook plugins found on disk. `GET/PUT /api/v1/mcp` reads and sets the `[gateway.mcp]` master switch and servers; `POST /api/v1/mcp/servers`, `PUT`/`DELETE /api/v1/mcp/servers/{name}` add, edit and remove servers; `POST /api/v1/mcp/servers/{name}/test` connects, runs the MCP handshake and lists the server's tools (15s limit). `GET /api/v1/agents` lists personas and `PUT /api/v1/agents/active` (`{ "id": ... }`) selects one for new chat turns. Everything reads and writes `config.toml`. Mutations and all MCP routes need the master token; pairing tokens get 403. Env var and header values for MCP servers are never returned, and a `null` value on edit keeps the saved one.
- **Tool and plugin switches** — new `tools_disabled`, `plugins_disabled` and `agent_persona` keys in `config.toml`. Disabled tools are hidden from the model and refuse to run in the TUI, `serve`, channels and the embedded server. `openshield plugins enable|disable <name>` now actually works (it was a no-op) and `plugins list` marks disabled plugins. MCP servers accept a per-server `enabled = false`, and `args`, `env` and `headers` are optional.

- **Live MCP connections in `openshield serve`** — `serve` now keeps every enabled MCP server connected instead of probing on demand. A managed pool connects at startup, checks each link every 20 seconds (a `tools/list` that also refreshes the tool list, or `ping`), and reconnects with exponential backoff (1s doubling to 60s) when the server exits, stalls or fails to connect. It follows `config.toml` — API edits apply at once and hand edits within about 2 seconds: new servers start, removed or edited ones restart, the `[gateway.mcp] enabled` master switch stops them all. Connected servers' tools reach the model and `POST /api/v1/tools/{name}`; a tool whose name collides with a built-in or another server's tool is offered as `<server>__<tool>`, and MCP tools now bring their own JSON schema. `GET /api/v1/mcp` adds `live` and, per server, `status` (`state` connecting / connected / error / disabled / stopped, `error`, `tool_count`, `attempts`, `since_ms`, `next_retry_ms`) and `tools`. `POST /api/v1/mcp/servers/{name}/test` still does a one-off probe.
- **Per-tool switches for MCP servers** — `PUT /api/v1/mcp/servers/{name}/tools/{tool}` (`{ "enabled": bool }`, master token) writes `mcp:<server>:<tool>` to `tools_disabled`. A disabled tool is hidden from the model and refuses to run while its server stays connected; renaming a server carries its switches over and removing it drops them. `GET /api/v1/tools/catalog` entries now carry the namespaced `key`, and `PUT /api/v1/tools/{name}` on an MCP tool uses it. The TUI honors the same keys.
- **Hook plugins load in `serve`** — `serve` scans `~/.config/openshield/hooks` and `./.openshield/hooks` at startup and every 2 seconds, offers the scripts to the model as tools, and honors `plugins_disabled` at runtime. A disabled plugin is switched off by its own `plugin:<name>` key, so it can no longer hide a built-in tool with the same name; a plugin named like a built-in tool is skipped.
- **The TUI runs MCP on the same live pool as `serve`** — the TUI's separate one-shot connection path (`McpManager`, `McpToolAdapter`) is gone. The TUI now reconnects servers with backoff, health-checks them every 20 seconds, honors per-tool `mcp:<server>:<tool>` switches, and picks up edits to `config.toml` (new servers, the `[gateway.mcp] enabled` master switch, `tools_disabled`) within about a second without a restart. The feed reports each server as it connects, fails, is lost or stops; the status bar shows `MCP 2/3` (connected of enabled); `/mcp` prints each server's state, tool count, last error and retry time, and the tools switched off. All servers are stopped when the TUI exits. A tool name that collides with a built-in or another server's tool is offered as `<server>__<tool>`, as in `serve`.
- **Headless, chat and agent runs use the live MCP pool too** — `openshield headless`, `openshield chat` and `openshield agent` now attach to the process-wide MCP pool (new `mcp::session`), so their models can call MCP tools, per-tool `mcp:<server>:<tool>` switches are honored, and edits to `config.toml` are picked up while a headless run is going. A run started inside `serve` or the TUI reuses the connections already open. The pool is reference-counted: it stops when the last front end lets go, including when headless is stopped by Ctrl+C, SIGTERM or SIGHUP, so no MCP server is left behind.
- **`openshield mcp status` probes the servers** — it connects to every configured server, lists its tools, reports failures, and closes everything before it exits. `--json` prints the same report as JSON. Switched-off tools are marked. `openshield mcp tools` lists the discovered tools.
- **Splash screen shows MCP status** — the splash now shows the MCP badge (`MCP 1/2`) and recent MCP notices above its prompt, so they are visible before the first keypress.
- **Config writes keep your comments** — the API and CLI now merge changes into the existing `config.toml` with `toml_edit` instead of rewriting it, so comments, quoting and layout survive, entries are matched by name (removing one MCP server leaves its neighbours' comments alone), and only real differences are written. The merged text is verified against a fresh serialization and falls back to it if they ever disagree. Keys the config does not know are still dropped.

### Fixed

- **Tool calls survive real-world streaming** — fragments are assembled per call (ids and names set, not appended; a reused index starts a new call; a missing index or id is handled), a stream cut off mid-call never runs a half-written call, a dropped connection is retried instead of being taken as the end of the reply, and opening a stream retries on 429/5xx/connect errors (honouring `Retry-After`). Long tool-call arguments no longer trip the stall watchdog, and the 300 s total timeout no longer cuts long streams.
- **History stays valid at the tool-loop limit** — tool calls left unanswered when a turn runs out of tool rounds now get a result, so the next request is not rejected by the provider. A provider error reply is no longer stored as an assistant message.
- **Paths with spaces and text containing ` ||| `** — native tool calls to `fs` and `edit` are run from their JSON fields instead of a space-separated string, so such paths and contents arrive whole; `~` expands in `edit` paths.
- **A stale diff is refused** — `edit patch` checked no context and could edit the wrong lines; it now verifies every context and removed line first and changes nothing if one does not match.
- **`fs read` on huge or special files** — a directory, a device or a file over 64 MB is refused with a message instead of being read into memory.
- **Test results** — totals are added up across all `test result:` lines (a workspace run reported only the last, often 0), a build that does not compile or a pytest collection error counts as a failure, and current Rust panic messages yield the file, line and message.
- **`fs glob`** — patterns with directories (`src/**/*.rs`, `*/mod.rs`) work; `.git`, `target`, `node_modules` and virtualenvs are skipped by `glob` and `find`; results are in a stable order.
- **Response cache** — the key now covers the endpoint, sampling settings and tools (it was model and messages only), streamed and whole replies no longer share entries, replies to tool-using requests, empty replies and stall notices are not cached, an unreadable entry is a miss, and the file is written atomically.
- **TUI** — the terminal is restored after a panic or an early error; multi-line paste arrives as one input (bracketed paste) instead of being submitted line by line; no crash on a very small terminal or on non-ASCII text in vim visual mode; the cursor lines up after wide characters; Ctrl/Alt chords no longer type their letter; key releases are ignored (double input on Windows); resize redraws. `/help`, `/clear`, `/stats`, `/context`, `/theme` and `/quit` work instead of being sent to the model. An unknown `TOOL:` name no longer exits the TUI.
- **`serve` stops on Ctrl-C and SIGTERM** after an agent run (it ignored them from then on). `/ws/v1/agent` shares the limits of `POST /api/v1/agent` and stops the run when the client disconnects. `GET /api/v1/memory` clamps `limit` to 200.
- **Doctor** — checks the providers and the memory database the config actually names, reports the state after `--fix` rather than before, and honours `--component`.
- **Smaller fixes** — no divide-by-zero when a model's context length is 0; usage statistics no longer multiply messages by tool calls; memory search treats `%` and `_` literally; skill triggers match whole words in a stable order; the refactor tool says its edits are proposals (it reported success without changing a file); a failed headless turn repeats the task instead of replacing it with the error text; `extract_json` no longer panics on a stray `}`; redaction leaves checksums and long paths readable.

- **Stream stall timer now measures inactivity** — the 120 s stream timeout was a fixed deadline from the start of the response, so a slow but live reasoning stream could be cut (and every retry would hit the same cap). The timer now restarts on each non-empty content, reasoning or tool-call chunk; keep-alive frames and empty deltas do not restart it. This applies to interactive chat as well as headless.

- **Headless stalled streams retry without repeating tools** — provider stream timeouts are typed stalls rather than fake assistant output. Headless retries the identical request three attempts total by default (configurable with `autonomy.headless_stream_stall_retries` and `--stream-stall-retries`), with deadline-bounded exponential backoff and a configurable stream deadline. Partial output and undispatched calls from a failed attempt are discarded, while prior tool results are reused without re-execution. Exhaustion and run deadlines now emit failure events and exit nonzero; Heatrun preserves those errors even when a complete event is present. Interactive behavior is unchanged.

- **Tool results support cheaper investigation** — filesystem reads now share numbered 250-line windows with visible continuations, search preserves structured queries and reports real path/process failures, and oversized search/test output retains final diagnostics. Edit misses provide local numbered recovery context and reject ambiguous replacements, Git flags and quoted paths are parsed without a shell, and follow-up tool-call arguments are recorded. Compact headless guidance encourages batching, reusing unchanged results, targeted ranges, and one targeted post-edit test. The measured default first request is 4,390 bytes, below the 6,000-byte budget.

- **Headless scope discipline and fewer wasted calls** — the live headless prompt now requires minimal API-compatible diffs, relevant files only, no unsolicited commits, and stopping after verification. Final post-tool stop reasons no longer trigger an extra turn. Filesystem range arguments now reach the existing pager, multi-word search patterns remain intact, broad output is bounded, and failed shell commands report their exit status.
- **Headless token accounting and request size** — complete events now expose `uncached_input_tokens` alongside the legacy cache-inclusive total, and Heatrun uses the comparable uncached metric (with a legacy fallback). Headless coding requests use a stable concise prompt, honor the configured tool allowlist, skip unrelated memory and skill injection, avoid re-saving old history, and preserve the tail of truncated command and test diagnostics.
- **Edit undo snapshots stay out of user worktrees** — overwriting an existing file now saves a unique, path-keyed snapshot under OpenShield's data directory instead of creating an adjacent `.openshield_backup` file. `/undo` restores the same snapshot, failed restores remain retryable, and legacy in-tree backups are left untouched and ignored.
- **Headless runs exit after completion and deadlines** — timed-out blocking work no longer prevents the final `complete` event or keeps the runtime alive. Headless-owned browser and command process groups are terminated on completion and signals, MCP cleanup is bounded, and `--yolo` now only controls approvals rather than triggering autonomous tests and commits.
- **`chat` and `agent` stop MCP servers on Ctrl+C, SIGTERM or SIGHUP** — a one-shot `openshield chat` or `openshield agent` that was killed by a signal exited without shutting down its MCP servers. It now stops them first (5 second limit) and exits with 128 + the signal number, the same way `openshield headless` already did.
- **Splash MCP status stays clear of the banner on small terminals** — on short terminals the MCP badge and notices above the splash prompt could be drawn over the bottom of the banner or the mascot sprite. The block now only uses rows between the bottom of the banner/sprite and the prompt, shows fewer notices when space is tight (the badge is kept), and is not drawn when there is no free row.
- **Plugin script test no longer depends on bash** — `plugins::tests::registered_plugin_runs_its_script_with_args_on_stdin` ran its script with `bash`, which on Windows CI is the WSL launcher and fails when no distribution is installed. The test now runs a Python script with whichever of `python3` or `python` is available.

- **MCP stdio replies are matched by request id** — a long-lived connection no longer breaks when a server prints a log line, sends a notification (`notifications/message`, `tools/list_changed`) or a server request between answers, and an exited server is reported as such instead of as a JSON parse error. Notifications no longer carry a bogus `"id": 0`.
- **Native MCP client speaks the MCP wire format** — initialize, `tools/list` and `tools/call` payloads now use the spec's camelCase fields (`protocolVersion`, `serverInfo`, `inputSchema`, `isError`, `mimeType`) and accept an empty `tools: {}` capability. Before this, real MCP servers failed the handshake. Snake_case is still accepted.
- **MCP stdio servers shut down cleanly** — closing a connection now closes the server's stdin and kills it after 2 seconds if it has not exited, and servers are killed if a connection is dropped. Before this, disconnecting waited forever on any server that kept running.
- **TUI honors `[gateway.mcp] enabled`** — the TUI connected every configured MCP server even with the documented master switch off.

- **Channels on `openshield serve`** — Telegram (long polling) and Discord (Gateway websocket) talk to the same harness, sessions, pairing tokens and approval gate as Pocket. An empty user allowlist denies everyone except `/pair`. The TUI no longer starts bots. See `docs/channels.md`. `openshield pair` mints a short-lived code from a running serve process. A systemd unit is in `packaging/systemd/openshield.service`.
- **`openshield replay` list/open/export and `/api/v1/replay/sessions`** — `openshield replay list`, `open [session-id|export.json|memory.db]`, `export [--redact] <id> [-o path]`, and `verify` read `memory.db` (or a drop-in export file) and print a timeline of messages, tool calls, approvals and audit rows. `export --redact` writes a share pack that scrubs API keys, PEM private keys, `~/.ssh` paths, and a `--deny` denylist (the pack includes a replacement count, never the secret values). `GET /api/v1/replay/sessions`, `GET /api/v1/replay/sessions/{id}`, and `POST /api/v1/replay/sessions/{id}/export` (body `{ "redact": true }`) are mounted next to the existing status route, still behind the serve bearer token. Cost continues to be a blended estimate labelled as such. `openshield replay` other than `status` still exits 2 when `[modules.replay]` is disabled.
- **Persisted approvals, audit log, and richer session export** — approval decisions (including the 120s timeout-deny) and security audit rows are written to `memory.db` (`approvals` and `audit_log` tables) so they survive process exit. `SessionExport` now includes `tool_calls`, persisted approvals, audit rows, and an estimated USD cost (blended from the model's per-1k input/output rates and labelled `cost_is_estimate`). Older export files still load.
- **Cargo workspace and built-in modules** — the repo is a Cargo workspace with `crates/openshield-sdk` (module contract: `[modules]` config, hook types, `BuiltinModule`) and `extensions/replay`. `config.toml` accepts a `[modules.<id>]` table (`replay`, `eval`, `armory`, `guard`; default enabled). Cargo features `replay` (default on), `eval`, `armory` and `guard` (the last three are reserved no-ops until those crates land). `openshield replay status`, `GET /api/v1/replay/status`, and `openshield doctor` report compiled/enabled state. The `openshield` package name and library path are unchanged, so desktop and Pocket still talk to `openshield serve` and in-process `openshield::serve_in_process` the same way.
- **xAI Grok 4.7 out of the box** — the default config now has an `xai` provider (`https://api.x.ai/v1`) with `grok-4.7` (500,000-token context, $2 / $6 per 1M tokens). It uses `XAI_API_KEY` (or `XAI_API_KEY=` in `~/.config/openshield/xai.env`) when set, and the SuperGrok token from `openshield auth xai` otherwise. Before this, `XAI_API_KEY` was documented but no provider read it, and `openshield auth xai` stored a token that nothing used unless the provider was written by hand.
- **`reasoning_effort` for Grok** — `effort_level` (`/effort low|medium|high|xhigh`) is now sent as `reasoning_effort` to models that declare the `reasoning_effort` capability (the default `grok-4.7` does). Other models never receive the field. Before this, `/effort` only changed a line in the system prompt.
- **`POST /api/v1/doctor/fix`** — runs `openshield doctor --fix` and returns the post-fix report plus `fixes_applied`, for the Desktop doctor panel.


- **Embedded server requires the bearer token** — `serve_in_process` (the Android/Pocket in-app server) no longer runs with `auth: None`. Every REST request, and every WebSocket upgrade, must present the token from `config_dir/desktop.token` (created with mode 0600 on first start; read it with `openshield::embedded_token`) as `Authorization: Bearer`, or `?token=` on `/ws/` upgrades. Non-loopback binds are refused unless `[desktop] lan_mode = true`. `serve_in_process_with_token` accepts a token supplied by the host.
- **Sandbox path checks cover traversal and compact JSON** — tool arguments such as `{"path":"/etc/passwd"}`, nested JSON values, `--file=/x`, `../x` and `..` are now checked against the working area. `..` is resolved before the allow check, so `<workdir>/missing/../../etc/passwd` no longer passes as inside the working directory. `~` is expanded before the check.
- **Dependency advisories** — serenity now uses its native-tls backend, which removes `rustls` 0.22 / `rustls-webpki` 0.102.8 (GHSA-82j2-j2ch-gfr8 and related advisories) from the tree. The remaining `rustls-webpki` is 0.103.17 (RUSTSEC-2026-0382). `wayland-scanner` 0.31.11 brings `quick-xml` 0.41.0 (RUSTSEC-2026-0194, RUSTSEC-2026-0195).
- **Source and release builds need OpenSSL 3** — `discord` now uses native TLS, so gateway-enabled source builds on Linux need the OpenSSL development headers and pkg-config (`libssl-dev` and `pkg-config` on Debian/Ubuntu). The Linux release binaries now link `libssl.so.3`.

### Fixed

- **An unknown model no longer goes to a random provider** — when `--model` / `default_model` / a WS or REST `model` named a model that no provider lists, the harness, `openshield chat`, `/api/v1/chat`, `/api/v1/agent` and the WS agent picked "the first" provider of a HashMap, which is effectively random. The prompt could go to a provider nobody chose, or fail with an unrelated `OPENROUTER_API_KEY is undefined`. It is now an error that lists the known models. A config with exactly one provider still sends unlisted model names to it (proxies, Ollama).
- **`/ws/v1/chat` sends `turn_done` once, at the end of the turn** — it was sent after the first model response, before any tool ran, so clients treated the turn as finished while tools, approvals and the final answer were still streaming. The full answer was also re-sent as one extra `token` after `turn_done`. `turn_done` now comes last, its `ms` is the real turn duration (it was always 0), and the final text is only sent again if it was never streamed.
- **`headless --json` stdout is pure NDJSON** — the `🛡 OpenShield Headless Mode` banner went to stdout ahead of the JSON events, and with `--yolo` / `--autonomous` the self-improvement report printed its tables there too, so line-by-line JSON parsing failed. In `--json` mode the banner goes to stderr and the report is skipped.
- **`openshield doctor --fix` works on a broken config** — `doctor` used to load `config.toml` before running, so an invalid or empty config made `doctor --fix` fail with the same parse error it is meant to repair. It now runs before the config is loaded. The Config check also deserializes into the real config type, so valid TOML of the wrong shape (for example `default_model = 5`) is reported instead of passing as healthy. Other commands that hit a bad config now point at `openshield doctor --fix`.
- **Package author** — `Cargo.toml` `authors` uses the GitHub noreply address.
- **CI and installer** — three `clippy::needless_bool` errors in `src/providers/mod.rs` are fixed, the test runner tool checks the command before validating paths (and checks blocked prefixes for paths that do not exist), and `install.sh` points at `Blackshield-Company/openshield`.

### Removed

- **Unused dependencies** — `matrix-sdk`, `slack-morphism`, `octocrab` and `eventsource-stream` were never used by the code (the Slack and Matrix gateways talk to their APIs directly); the `slack` and `matrix` features remain and behave the same.
- **BREAKING: Empty integration feature flags removed** — `hermes-bridge`, `claw-delegation`, `opencode-delegation`, `claude-delegation`, and `github-native` no longer exist. These integrations remain runtime-configured; remove the obsolete flags from build commands.

## [1.2.2] - 2026-10-20

### Fixed

- **xAI/OpenAI streaming errors are visible** — API errors and non-SSE response bodies from xAI or OpenAI-compatible endpoints now surface as errors instead of producing an empty reply. The shared stream parser has tests that run without an xAI login.

## [1.2.1] - 2026-10-17

### Added

- **Reduced motion for the knight** — The terminal knight can show a still frame (the first frame of its current state) instead of animating. Turn it on with `reduced_motion = true` in `config.toml`, by setting `NO_MOTION` or `REDUCE_MOTION` (any value except `0`, `false`, `no` or `off`), or at runtime with `/motion off` (`/motion on` animates again, `/motion toggle` flips it, `/motion` shows the setting; the choice is saved to config). Switching it on mid-animation settles the knight on its still frame. With this, every OpenShield app respects reduced motion: the desktop app and the browser extension already show a still knight under `prefers-reduced-motion`.

## [1.2.0] - 2026-10-16

### Added

- **Web terminal demo** — `openshield demo` serves the full TUI in a browser terminal against a built-in mock model, with an isolated config and no API keys. `openshield mock-provider` runs the mock OpenAI-compatible API on its own.

### Changed

- **Black Steel look** — New brand system in `docs/brand` (shield, wordmark, tokens). The TUI theme and launch screen use the Black Steel palette and a flat shield with a plain Greek cross.
- **Launch screen** — No more "Press any key to start": the first typed character goes straight into the prompt.
- **Default sprite is now `none`** — The launch screen shows the Black Steel shield beside the wordmark by default. The knight is still available: set `sprite = "blackshield-mercenary"` in `config.toml` or run `/sprite blackshield-mercenary`. Configs that already set `sprite` explicitly keep their choice.
- **Knight sprite redrawn** — `blackshield-mercenary` is a new Black Steel knight: great helm with a blood plume, pauldrons, crimson cloak, longsword and a heater shield with a plain Greek cross, drawn in truecolor half-blocks (32×14 cells, two frames). Regenerate it with `scripts/knight-sprite.py`; the old `scripts/petdex-to-ans.py` converter is removed.
- **Sprite animation states** — Sprite files can group frames under `---state:<name>---` markers (`idle`, `thinking`, `working`, `success`, `error`); files without markers still load as a single idle animation. The knight ships all five states, and the splash picks the state from agent activity.

### Security

- **Dependencies** — Updated vulnerable crates in `Cargo.lock`, including rustls 0.23.46.

## [1.1.1] - 2026-10-14

### Security

- **Serve auth** — Bearer token is now required on every `openshield serve` request, including loopback binds. CORS is an allowlist (Tauri and localhost origins, plus `[desktop] allowed_origins`). `Host` is validated against loopback names, the bind address, the LAN address on wildcard binds, and `[desktop] allowed_hosts` (DNS rebinding). Token comparison is constant-time. `POST /api/v1/pair` requires the master token, is limited to 5 requests per 60s, and stores at most 32 pairing tokens.

### Changed

- **Clients must send the token** — Desktop reads `~/.config/openshield/desktop.token`. HTTP requests use `Authorization: Bearer`. WebSocket upgrades may pass `?token=` because browsers cannot set headers on the handshake.

## [1.1.0] - 2026-10-11

### Release engineering

- **Prebuilt binaries** — Release workflow builds Linux x86_64/aarch64, macOS x86_64/arm64 and Windows x86_64 archives on every `v*` tag, with per-asset `.sha256` files and an aggregate `SHA256SUMS`.
- **Installer** — `install.sh` now installs from `synthalorian/openshield`: downloads the release binary for your OS/arch, verifies the checksum, and falls back to `cargo install --git`. Supports `OPENSHIELD_VERSION`, `BIN_DIR`, `OPENSHIELD_FROM_SOURCE` and `DRY_RUN`.
- **CI** — rustfmt, clippy (`-D warnings`), shellcheck and tests on Ubuntu, macOS and Windows.
- **Tests** — Integration tests for the agent plan/execute/verify loop against a mocked OpenAI-compatible provider, the tool approval gate, and the SQLite memory store and search.
- **SECURITY.md** — Vulnerability reporting policy.

### Fixed

- **License metadata** — README badge and `Cargo.toml` now say Apache-2.0, matching `LICENSE` (previously mislabelled MIT).
- **Repository links** — README, `Cargo.toml` and the installer point at `synthalorian/openshield`.


### Added

- **Command Palette** — Fuzzy-searchable command overlay triggered by `Ctrl+P` or typing `/` in input. 16 commands with keyboard navigation (↑/↓, Enter to execute, Esc to close, Backspace to filter).
- **Session Bookmarks / Checkpoints** — Save and restore named session checkpoints. `Ctrl+Shift+B` toggles the bookmark manager. Ctrl+N to create, Enter to load, Esc to close. Persistent per-session JSON storage.
- **Inline Image Display** — Rich metadata indicators for pasted/attached images: format (PNG/JPEG/GIF/WebP/BMP), dimensions, file size. ASCII art placeholder boxes rendered in chat area.
- **Streaming Markdown Renderer** — Inline markdown parsing for assistant messages: **bold**, *italic*, `code`, [links](url), ~~strikethrough~~. Applied to all non-code-block content in real-time.
- **Connection Pooling** — `reqwest` client with `pool_max_idle_per_host(10)`, TCP keepalive, 15s connect timeout, HTTP/2 support. Reduces connection overhead for repeated API calls.
- **Async Cache Persistence** — Cache `set()` now spawns disk write via `tokio::spawn`, eliminating synchronous fs blocking on the hot path.
- **Cache Key Optimization** — Eliminated double JSON serialization in `chat_stream` by reusing `build_chat_body()` output for cache keys.

### Changed

- **Compiler warnings** — 40 → 0. Systematic cleanup across all modules.
- **Test count** — 337 → 363 tests (added image_display dimension detection, format indicator, ASCII placeholder, human_size tests).

### Fixed

- **Test compilation** — Added missing `keybindings` field to all test `Config` struct initializers (config, router, self_improve modules).

## [1.0.0] - 2026-06-01

### Added

- **Swarm Mode** — Multi-agent orchestration with 8 built-in roles (Architect, Implementer, Reviewer, Tester, DevOps, Security, Documentation, PM). Consensus memory, autonomous event-driven loops, real LLM integration per agent with isolated context. `openshield swarm init/start/stop/status` CLI commands.
- **Swarm Real-Time Streaming** — Per-agent chunk streaming with role-colored headers in the TUI. Agent internal monologue visible in real-time, filtered for persona-preamble noise. Broadcast channel architecture for live TUI updates.
- **Swarm Persona Filter** — Strips "I am the X agent" self-convincing preamble from agent responses. 500+ pattern coverage across all roles, applied per-chunk and to final results.
- **Swarm Inspector Sidebar** — Fourth sidebar tab (Ctrl+S) showing all active agents with status, content preview, and expandable tool results. Enter to toggle expansion. 📄 icon when code detected.
- **Swarm Staggered Starts** — Agents start with 2s delays between them to avoid provider contention. Timeout bumped to 180s for parallel agent execution.
- **24 Native Capability Tools** — Zero-external-dependency tool suite: web search, browser automation, X/Twitter search, vision, image generation, video, TTS, memory, session search, todo, cronjob, skills, messaging, Home Assistant, Spotify, Yuanbao, computer use, Mixture of Agents, delegation, clarifying questions, and Python code execution. 32 total tools.
- **Syntax Highlighting** — Full syntax highlighting for code blocks in TUI and swarm streaming. Supports Rust, Python, JavaScript/TypeScript, JSON, TOML, YAML, Bash. Keywords (magenta), types (cyan), strings (green), numbers (yellow), comments (gray italic). Code blocks render with `┌─ code ─` / `└─────────` borders.
- **Context Compression** — Token-aware context compression with semantic summarization. Keeps long conversations within model context limits automatically.
- **Evolution Engine** — Self-adaptive behavior engine that tracks tool outcomes, model performance, and session quality to evolve routing weights and behavior over time.
- **Matrix Gateway** — Full sync loop scaffold with `MatrixReplySender`, homeserver validation, and unified router integration.
- **Slack Gateway** — Socket Mode scaffold with `SlackReplySender`, ready event emission, and full Socket Mode connection structure.
- **Swarm CLI** — Terminal commands for multi-agent orchestration: `init`, `start`, `stop`, `status`.
- **`openshield tools` CLI** — `openshield tools list` shows all native and capability tools with descriptions.

### Changed

- **Version bump** — 0.4.0 → 1.0.0 (production-ready release).
- **Test count** — 246 → 337 comprehensive tests across all modules.
- **Token estimation** — Switched from word-count to char/4 heuristic for more accurate context usage tracking.
- **Swarm config gate removed** — `openshield swarm init` no longer requires `enabled = true` in config. Swarm is always available.

### Fixed

- **Test compilation errors** — Added missing `context_compression` field to all test Config struct initializers.
- **TUI cursor positioning** — Word-wrap cursor position now matches Paragraph widget rendering exactly. No more drift on wrapped lines.
- **Swarm config reload** — `/swarm init` now reloads config from disk so runtime edits take effect immediately.

## [0.4.0] - 2026-05-30

### Added

- **Multi-model comparison overlay** — `Ctrl+V` toggles a 90%×85% popup showing primary + all secondary model responses with navigation (↑/↓), model names, latency, and token counts.
- **Multi-model response attachment** — Secondary responses attach to the primary assistant message instead of creating truncated system messages.
- **Chat area multi-model indicator** — "📊 3 alternate responses — Ctrl+V to compare" appears on assistant messages with secondary responses.
- **Multi-platform gateway reply paths** — Telegram, Slack, and Matrix gateways now send responses back to their respective platforms (was previously log-only stubs).
- **Telegram reply sender** — `TelegramReplySender` with `Bot` instance; messages chunked at Telegram's 4096 char limit.
- **Slack Socket Mode scaffold** — Real connection structure with `SlackReplySender`; emits `Ready` event; full Socket Mode TODO documented.
- **Matrix sync loop scaffold** — Real connection structure with `MatrixReplySender`; validates homeserver, user_id, access_token config; full sync loop TODO documented.
- **Unified router reply wiring** — All three platforms now pass `ReplySender` to `UnifiedRouter`, which spawns reply tasks that actually call platform APIs.

### Changed

- **Version bump** — 0.1.0 → 0.4.0 (reflecting substantial feature maturity).

### Fixed

- **Telegram responses** — No longer "fire and forget"; replies stream back to the originating chat.

## [0.3.0] - 2026-05-30

### Added

- **Security architecture** — 4-layer security: sandbox, identity, PII, guardrails. Wired into all 5 tool execution paths.
- **Autonomous mode toggle** — `Ctrl+A` switches between safe and full-send security modes.
- **Personalized chat names** — Configurable `user_name` and `agent.display_name` in TUI.
- **Natural language control words** — Pre-filter stop/wait/continue/cancel/go before hitting the model API.
- **3 TUI themes** — Blackshield default, Steel Blue, and High Contrast. `Ctrl+T` cycling.
- **Native MCP client** — stdio + SSE transport, JSON-RPC 2.0, tool discovery/execution.
- **Multi-platform gateway** — Discord ✅, Telegram ✅, Slack 🟡, Matrix 🟡.
- **Optional multi-model mode** — Off by default, toggleable at runtime via `/multi` or `!multi`.

### Changed

- **MAX_ITERATIONS** — 88 (was 888 in early dev).
- **Hermes runtime dependency removed** — Setup/config transfer preserved, but no runtime bridges.

### Fixed

- **128 compiler warnings** → 0. Systematic dead code cleanup.

## [0.2.0] - 2026-05-29

### Added

- **Discord gateway** — Native serenity 0.12 bot with 15 slash commands, free-form chat, keyword commands, memory recall.
- **Skills system** — YAML frontmatter + markdown, trigger-based auto-load, 5 built-in skills.
- **Agent identity** — Config-based name, personality, emoji, TUI branding.
- **Streaming TUI** — True streaming responses, async background tasks, responsive input.

## [0.1.0] - 2026-05-28

### Added

- **Core engine** — Chat, SQLite memory, basic tools, provider routing.
- **TUI interface** — ratatui-based, keyboard-driven.
- **Tool system** — File system, git, search, terminal, edit tools.
- **Memory hierarchy** — Session → Project → Global layers with embeddings.
