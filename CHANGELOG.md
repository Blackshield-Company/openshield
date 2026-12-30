# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.0.0] - 2026-12-30

OpenShield 2.0.0 collects ten weeks of work since 1.2.2. It is a major version because the Rust API, the HTTP API and some commands changed. Settings, sessions and history from 1.2.2 are used as they are.

**Highlights**

- Calls that need approval (sudo, sensitive paths, destructive commands) open a box in the terminal. Where nobody can answer, they are refused.
- Telegram and Discord work through `openshield serve`, with pairing and approvals.
- MCP servers stay connected, reconnect by themselves and work in the TUI, `serve`, headless, `chat` and `agent`.
- Native tool calling on the Anthropic API, and xAI Grok 4.7 in the default config.
- `/sandbox` keeps file and shell tools inside the current directory.
- `openshield replay` lists and exports recorded sessions; `openshield heatrun` compares harnesses on a task suite.
- Stopping a run stops it: no further model request, no further tool call, and its command is ended.
- A new neon launch screen and theme.

**Before you upgrade**

- Terminal: more calls ask first, `/branch` is about conversations (git is `/git-branch`), and bots run in `openshield serve` and answer only paired or listed users.
- Scripts: `--max-turns` counts model requests, runs that hit a limit exit non-zero, `--yolo` no longer covers sudo and sensitive paths and no longer commits, and headless runs offer only the tools in `tools_enabled` and MCP tools.
- API and desktop clients: foreign browser origins get 403, `turn_done` comes at the end of a turn, `yolo` needs the master token, and agent runs have limits.
- Browser extension: add the origin its settings page shows to `[desktop] allowed_origins`, then restart `openshield serve`. Without it the server now refuses the extension.
- Pocket: the app is disconnected when its pairing token expires, after 120 seconds by default. Raise `[desktop] pair_ttl_secs` before pairing to stay connected longer.
- Embedders: `AppState.auth = None` no longer starts, and some types and fields are gone.
- Source builds: chat gateways need `--features gateways`.

What to change, for each group, and how to go back: [docs/MIGRATION.md](https://github.com/Blackshield-Company/openshield/blob/v2.0.0/docs/MIGRATION.md).

### Breaking changes

- **Held calls are asked about or refused, never run.** This covers sudo, sensitive paths, destructive commands and tools set to `ask`. Headless runs, `/headless`, the MCP server and API runs without an approval client refuse them.
- **`--max-turns` counts model requests** for the whole headless run, tool rounds included. The default of 50 used to allow far more.
- **Runs that hit the request or time limit fail.** Headless exits non-zero, and the API reports such runs as `failed`. `openshield test` exits 1 when tests fail.
- **Headless runs are narrower.** `security.toml` applies, only `tools_enabled` and MCP tools are offered, skills and memory of other sessions are not added, and `--yolo` no longer tests and commits (`--autonomous` does).
- **`/branch` is conversation branching.** The git command is `/git-branch` (`/gb`, `/br`). `/multi` toggles multi-model mode again.
- **An unknown model is an error** that lists the known ones, instead of going to an arbitrary provider. With a single provider, unlisted names are still sent to it.
- **Telegram and Discord bots run in `openshield serve`,** not in the TUI. Empty lists of users, channels or groups now mean nobody and none.
- **Chat gateways are opt-in Cargo features.** Source builds need `--features gateways`, or `discord` or `telegram`, and OpenSSL headers on Linux. Release binaries include them.
- **macOS files move to the XDG folders** (`~/.config`, `~/.local/share`, `~/.cache`) once, on first start. Links stay at the old places, and existing files are never overwritten.
- **HTTP API: status codes and events.** 403 for foreign origins and for `yolo` with a pairing token, 429 and 413 for agent run limits, 400 for bad session ids, 409 for a second swarm. `GET /api/v1/memory` returns at most 200 entries. `/ws/v1/chat` sends `turn_done` once, at the end. `/ws/v1/agent` ends a failed run with `error` and then `complete`.
- **The legacy gateway on port 9876** needs the bearer token, applies the security rules, and is started by the TUI only with `--tui-http` or `[desktop] tui_http = true`.
- **Rust API: no auth state, no server.** `api::serve` refuses `AppState.auth = None`, and `serve_in_process` requires a token. `AuthState::insecure_disabled(reason)` is the explicit way out, on loopback only.
- **Rust API: removed and changed.** `HarnessConfig::require_tool_approval`, `McpManager`, `McpToolAdapter`, `DiscordBot` and `TelegramBot` are gone. `HarnessConfig`, `HeadlessConfig` (with `config_dir`) and `AppState` have new fields. `HarnessEngine::run_turn` returns the text after the last tool round.

### Security

- **The gate checks what will run.** Tool arguments are decoded once and judged in the form the tool gets. Different spellings of a command or path, wrappers around it and nested shells are looked through.
- **Sensitive paths apply to every tool** and include cloud, container, GitHub, npm and PyPI credentials. An untouched list from 1.2.2 is updated; a list you edited is not.
- **sudo, sensitive paths and destructive commands are asked about every time.** "Always" does not cover them, and otherwise holds for one tool in one session. Destructive now includes `git reset --hard`, forced pushes and cleans, writes to disks, and downloads piped into a shell. Yolo mode still runs destructive commands, but not sudo or sensitive paths.
- **OpenShield asks before it changes its own `config.toml`.** Reading it does not ask.
- **Sensitive paths hold on Windows** with backslashes, in any letter case and as `/c/...`, and cover the folder Windows keeps `config.toml` in.
- **An unreadable `security.toml` no longer means the defaults.** The TUI says so and asks before every call; headless runs, the API and the MCP server refuse.
- **The `safe`, `review` and `readonly` profiles cover every tool,** also custom, plugin and MCP tools.
- **API sockets follow their token.** When a pairing token expires or is revoked, its open sockets close and the turns and runs on them stop.
- **Pairing tokens cannot change settings,** neither through the settings routes nor through a direct tool call. Reading `config.toml` over the API needs the master token too.
- **Session ids and export file names** cannot point to other folders.
- **The MCP server and custom tools obey the rules.** `openshield mcp-server` applies the security policy, and the sudo rule covers `code_execution`, custom tools and plugins.
- **API keys stay out of `config.toml`.** 1.2.2 could write keys from the environment into it as plain text. Saves now keep `${VAR}`. Look into your file and replace such keys.
- **Files with private content are owner-only:** `config.toml` (an existing one is closed on the next start), `memory.db`, `security.toml` when it is next saved, tokens, exports, logs, the response cache and undo snapshots.
- **More secrets are hidden in tool output and exports:** current key formats of the large providers, GitHub and Slack, variables with secret names, and passwords in URLs. Ordinary source code and file names are left alone.
- **The web and browser tools refuse cloud metadata and link-local addresses,** also after a redirect. Local and LAN addresses still work.
- **The git and search tools** pass patterns and paths as data and refuse options that run programs or write files. `git checkout` through the tool no longer discards the whole working tree.
- **Text from models, tools and servers cannot control the terminal.** Control characters and characters that hide text are shown as symbols.
- **The demo web terminal** accepts connections from its own page only, at most 8 at a time.
- **Android bridge calls carry a token** (`OPENSHIELD_BRIDGE_TOKEN`, or `~/.config/openshield/bridge.token`) and no longer build shell commands from model text.
- **`install.sh` refuses a download without a valid checksum.** `OPENSHIELD_SKIP_CHECKSUM=1` allows a missing one, never a wrong one.
- **Dependencies** with known advisories were updated or removed.

### Added

- **Approval box in the TUI:** `y` once, `a` and `Enter` for this tool in this session, `n` to refuse. It ignores keys while you are typing, shows both ends of a long call and scrolls.
- **`/sandbox off|ask|strict`** confines file and shell tools to the directory OpenShield was started in. `strict` also refuses commands whose files cannot be told in advance. Off by default. It checks each call and is not operating-system isolation.
- **Telegram and Discord channels in `openshield serve`:** `/pair` with a code from `openshield pair`, one session per chat or thread, approval cards, `/new`, `/status` and `/help`. Long replies are split without loss. See `docs/channels.md`; a systemd unit is in `packaging/systemd`.
- **Live MCP connections:** health checks, reconnects, and changes to `config.toml` without a restart. `openshield mcp status` and `mcp tools` probe the servers, `/mcp` and the status bar show their state, and single servers or tools can be switched off. A call may take up to 10 minutes.
- **MCP over Streamable HTTP** and protocol revision 2025-06-18. Older servers, including HTTP+SSE ones, still work.
- **Native tool calling on the Anthropic API,** with images and thinking. New configs list `claude-sonnet-5-6` and `claude-opus-5-6`; old configs are not changed.
- **xAI Grok 4.7** in the default config, with `XAI_API_KEY` or `openshield auth xai`. `/effort` is sent as `reasoning_effort` to models that support it.
- **`openshield replay`** lists, prints, exports and verifies recorded sessions; `export --redact` removes keys. Tool calls, approvals and audit rows are now stored. The API has `/api/v1/replay/sessions`.
- **`openshield heatrun`** (alias `eval`) runs a task suite against openshield and opencode and reports passes, broken tests, stray files and tokens. See `docs/heatrun.md`.
- **API routes for a settings screen:** tools, plugins, MCP servers and personas can be listed and switched. `GET /api/v1/agent` lists runs and limits, and `POST /api/v1/doctor/fix` repairs the setup. Approval requests say in `allow_always` whether "always" applies.
- **`tools_disabled`, `plugins_disabled` and `agent_persona`** in `config.toml`. `openshield plugins enable|disable` works, and `serve` loads hook plugins.
- **Token counts in headless `complete` events,** and `--stream-stall-retries` for providers that stall.
- **`[modules.replay]` and `[modules.eval]`** in `config.toml` with `enabled = false` switch these commands off.
- **`[edit]` settings** limit undo snapshots by age, number and size.
- **Embedded servers:** `in_process_state`, `embedded_token` and `serve_in_process_with_token`.

### Changed

- **New look:** a neon launch screen that adapts to the window and to terminals with fewer colours, and a `neon` theme, the default for new configs. A theme set in `config.toml` stays. `OPENSHIELD_SPLASH=neon|steel|sunset|classic` picks the launch screen.
- **Fewer needless questions.** Text that is only stored, searched or committed, a project's own `.npmrc`, IP addresses, UUIDs and `git@` hosts are no longer a reason to ask.
- **`security.toml` may name only what it changes,** and accepts `allow`, `ask` and `deny` in lower case. A misspelled setting in such a file is an error, and so is an unknown word for `sandbox`.
- **`Ctrl+C` first stops the running answer** and quits the second time. `/safe` ends autonomous and yolo mode, `/yolo` and `/mode` flip, and an unknown `/command` is reported instead of sent to the model.
- **With `[autonomy] enabled = true`,** an approval nobody answers is refused after the timeout. It used to be approved.
- **Undo snapshots** are kept in the data folder, not beside your files.
- **Checkpoints leave your changes in place.** Restoring one saves the current state first instead of resetting.
- **Memory recall adds only messages that fit the question,** from other sessions, shortened. It no longer rereads the whole history each turn.
- **File reads show numbered windows of 250 lines,** and long output keeps its beginning and end. Headless requests are much smaller.
- **Logs go to stderr.** With `--json`, stdout holds only NDJSON.
- **Saving `config.toml` keeps your comments and layout.** Keys OpenShield does not know are still dropped.
- **An exported API key wins over the env file,** and an empty variable counts as not set. If only another provider's key is set, the error names it.
- **`openshield swarm start|stop|status`** say that a swarm runs in the TUI or through the API. They did nothing before.
- **`install.sh` starts the new binary before it replaces the old one,** and accepts versions without the `v`. Linux binaries need glibc 2.35 and `libssl.so.3`.

### Fixed

Runs, models and tool calls

- **Stop, quit, a closed socket and a time limit end the work,** including the running command. `openshield serve` ends within seconds on Ctrl+C or SIGTERM, also during a turn.
- **Tool calls survive streaming:** fragments, missing ids and repeated ids are handled, and a call cut off half-way never runs. Tool names from MCP servers that providers would refuse are adjusted.
- **A dropped connection is not taken for a complete answer.** Headless runs ask again and keep the results of tools that already ran; elsewhere it is an error. An empty answer fails a headless run.
- **MCP servers that follow the specification connect.** The handshake with them used to fail. The TUI honours `[gateway.mcp] enabled`.
- **Slow answers are not cut.** The 120 s limit counts silence, not length. Opening a request is retried on overload, server and connection errors.
- **`openshield chat`** no longer shows or caches half answers and reports errors inside a stream.
- **Switching provider or reaching the tool limit** no longer leaves a history that the next provider refuses.
- **An env file with several keys** gives each provider its own.
- **The response cache** no longer mixes up endpoints, settings or tools, and does not keep empty replies.
- **Headless runs end after completion,** with a timely `complete` event, and do not leave browsers, commands or MCP servers behind. `chat` and `agent` stop MCP servers on a signal.

Files and tools

- **Edits are written all or nothing.** Permissions, links and line endings are kept.
- **A diff that does not fit is refused** and changes nothing. Ambiguous replacements are refused too.
- **Paths with spaces and text containing ` ||| `** reach `fs` and `edit` whole.
- **`fs`:** patterns with folders work, build folders are skipped, and huge or special files are refused with a message.
- **`search` keeps its matches** when some files cannot be read, and reports real errors.
- **`code_execution`** honours its timeout, and captured output is limited. Plugins stop after 120 s, and `/run` skips blocks that are not code.
- **`vision` with a question** finds its image. Image types with capital extensions are recognised.
- **`browser`** starts again after it crashed or was closed.
- **`refactor` says that its edits are proposals.** It used to report success without changing a file.
- **Several memories saved within a second** are all kept.
- **Language servers** cannot hang OpenShield, are restarted after a crash and stop with it.
- **`openshield watch`** runs on every change, in the watched folder, with quotes and `&&`, and knows npm, Go and Python projects.
- **`/index`, memory search, the repo map and lint results** handle `%` and `_`, Rust constants, Go functions, renamed files and Windows drive letters.
- **`fs glob`** takes Windows paths.
- **Skill triggers** match whole words.

TUI

- **The running answer keeps its spaces and line breaks.** Lines with a `//` comment are shown once, and edit previews are complete.
- **`/vim` works.** The next key used to quit the program.
- **`/help`, `/clear`, `/stats`, `/context`, `/theme`, `/quit`, `/effort`, `/archive`, `/unarchive` and `/unpin`** do what they say. The key lists name only keys that do something.
- **Pasting several lines** arrives as one input. Keys are not doubled on Windows, and the cursor lines up after wide characters.
- **The terminal is restored** after a crash, a closed window or a kill. Very small windows, unusual characters, damaged images and a context length of 0 no longer crash it.
- **`/sprite` and `/motion`** change one setting and leave the rest of `config.toml` alone.

API, data and commands

- **Swarms finish.** Work is reviewed, votes count as the mode says, "cannot be approved" is not an approval, stop stops, and a second start with other settings is no longer answered with the old swarm.
- **Approvals end with their turn.** One that nobody can answer any more is withdrawn.
- **`/api/v1/models` and `/api/v1/health`** follow changes to `config.toml`.
- **`memory.db` upgrades in one step** or not at all, and two processes starting together wait for each other. A large text index is dropped; run `VACUUM` to shrink the file.
- **`openshield doctor --fix`** repairs a config that does not load, and the checks look at the providers and database you configured.
- **Usage statistics** no longer count messages several times, and `openshield learn` works out daily trends from the days that passed.

### Removed

- **Empty Cargo features** `hermes-bridge`, `claw-delegation`, `opencode-delegation`, `claude-delegation` and `github-native`. The integrations are set in `config.toml` as before.
- **The TUI's guess at tools** from the words of an answer, with its own empty approval box. Tool calls of the model are not affected.
- **Unused dependencies** `matrix-sdk`, `slack-morphism`, `octocrab` and `eventsource-stream`. The `slack` and `matrix` features remain; both gateways are stubs that `serve` does not start.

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
