<p align="center">
  <img src=".github/preview.png" alt="OpenShield: AI coding agent in your terminal" width="100%">
</p>

<h1 align="center">OpenShield</h1>

<p align="center">AI coding agent in your terminal. Rust. Open source. Any provider.</p>

<p align="center">
  <a href="https://github.com/Blackshield-Company/openshield/releases"><img alt="Release" src="https://img.shields.io/github/v/release/Blackshield-Company/openshield?sort=semver&display_name=tag&label=release&color=C1121F&labelColor=17171D&cacheSeconds=3600"></a>
  <a href="https://github.com/Blackshield-Company/openshield/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Blackshield-Company/openshield/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-9AA0A8?labelColor=17171D"></a>
  <a href="https://rust-lang.org"><img alt="Rust 1.91+" src="https://img.shields.io/badge/rust-1.91%2B-D4A72C?labelColor=17171D"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#first-run">First run</a> ·
  <a href="#local-models-ollama-llamacpp">Local models</a> ·
  <a href="#commands">Commands</a> ·
  <a href="docs/brand/README.md">Brand</a>
</p>

## What It Does

- **Persistent memory** — SQLite-backed sessions with keyword and semantic search. Close the terminal, come back next week, it still knows what you were doing.
- **Any model provider** — Works with any OpenAI-compatible API. OpenRouter, llama-swap, xAI, local servers. Not locked to anyone.
- **Autonomous agent mode** — Plans, executes, verifies, retries. You approve the plan, it does the work.
- **Neon TUI** — A neon pixel shield and wordmark on a launch screen you can start typing into, and a matching chat theme. The earlier Black Steel look is `theme = "blackshield"`.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/Blackshield-Company/openshield/main/install.sh | bash
```

Downloads the prebuilt binary for your platform (Linux x86_64/aarch64, macOS x86_64/arm64) from [GitHub Releases](https://github.com/Blackshield-Company/openshield/releases), verifies its SHA-256 checksum, and installs it to `~/.local/bin/openshield`. If no prebuilt binary matches, it falls back to `cargo install --git` with `--features gateways`.

Options: `OPENSHIELD_VERSION=v2.0.0` pins a release, `BIN_DIR=/path` changes the install directory, `OPENSHIELD_FROM_SOURCE=1` forces a source build, `DRY_RUN=1` prints the plan without installing. The installer refuses a download whose checksum is missing or wrong; `OPENSHIELD_SKIP_CHECKSUM=1` skips a *missing* checksum (with a warning) but never a mismatch. It also starts the downloaded binary once before it replaces the one you have; if it does not start, nothing is installed.

Windows: download `openshield-x86_64-pc-windows-msvc.zip` from the releases page. From source: `cargo install --git https://github.com/Blackshield-Company/openshield --locked --features gateways` (drop `--features gateways` for a smaller build without Discord and Telegram). Gateway-enabled source builds on Linux need the OpenSSL development headers and pkg-config (see [Development](#development)). The Linux release binaries need glibc 2.35 or newer and link `libssl.so.3`.

Upgrading from 1.2.2 or earlier: read [docs/MIGRATION.md](docs/MIGRATION.md) first.

## First Run

```bash
openshield setup    # Configure providers and models
openshield          # Start TUI session
```

For cloud models, set the API key environment variable of your provider and choose one of its models as `default_model`. A new config uses `gpt-4o` (`OPENAI_API_KEY`), or `k3` when `KIMI_API_KEY` is set. For Anthropic (`ANTHROPIC_API_KEY`) or xAI (`XAI_API_KEY`), set `default_model` in `config.toml` or pass `--model` to `chat`, `agent` or `headless`; `openshield models` lists the names. To run fully local with no API key, see [Local models (Ollama, llama.cpp)](#local-models-ollama-llamacpp).

## Local models (Ollama, llama.cpp)

OpenShield talks to any OpenAI-compatible server, so it can run fully local with no cloud API key. Ollama, llama.cpp `llama-server` and llama-swap all work.

**Context size matters.** The system prompt and tool list of a TUI session are about 5k tokens, and Ollama defaults to a 4096-token context. Give the model at least 16k:

```bash
printf 'FROM qwen2.5:7b\nPARAMETER num_ctx 16384\n' > Modelfile   # or FROM /path/to/model.gguf
ollama create qwen-local -f Modelfile
```

If the context is too small, OpenShield reports `Context window exceeded` and exits non-zero.

In `~/.config/openshield/config.toml`, keep the generated non-provider sections, replace the `[providers.*]` tables, and set `default_model`:

```toml
default_model = "qwen-local"

[providers.ollama]
base_url = "http://127.0.0.1:11434/v1"
api_key = "ollama"            # any non-empty dummy value; no env var needed

[[providers.ollama.models]]
name = "qwen-local"
context_length = 32768
cost_per_1k_input = 0.0
cost_per_1k_output = 0.0
capabilities = ["code", "chat"]
```

Then:

```bash
openshield models                   # qwen-local [default]
openshield chat "What is 2+2?"
openshield agent "summarize src/"   # uses default_model; override with --model
openshield headless -m qwen-local "..."
```

For llama.cpp `llama-server` or llama-swap, use the same layout with `base_url = "http://127.0.0.1:8080/v1"`. The model names must match what the server serves. The built-in `local` provider written by `openshield setup` uses example model names (`local-35b-128k`, ...), so edit them to match your server. Very small models (under ~3B parameters) work for chat but often choose bad tools in agent mode.

## Commands

| Command | Description |
|---------|-------------|
| `openshield` | Start TUI session |
| `openshield setup` | Configure providers, models, preferences |
| `openshield agent "<task>"` | Execute task autonomously |
| `openshield chat "<message>"` | One-shot chat |
| `openshield headless "<task>"` | Run a task without questions, for scripts and CI. Calls that need approval are refused. `--json` prints NDJSON, `-n` limits model requests (default 50), `--yolo` runs everything but sudo and sensitive paths |
| `openshield memory <query>` | Search persistent memory |
| `openshield memory <query> --semantic` | Semantic memory search |
| `openshield stats` | Token usage and model performance |
| `openshield models` | List available models |
| `openshield config` | Show configuration (keys masked) |
| `openshield doctor [--fix]` | Check the setup, or repair it |
| `openshield mcp status` | Connect to the configured MCP servers and list their tools |
| `openshield replay list` | Recorded sessions; `replay open <id>` prints one, `replay export --redact <id>` writes it without keys |
| `openshield heatrun` | Compare harnesses on a task suite, see [docs/heatrun.md](docs/heatrun.md) |
| `openshield serve` | Desktop/Pocket API, and the host for Telegram/Discord channels. Bearer token required on every request, including loopback (`~/.config/openshield/desktop.token`; WebSocket may use `?token=`). Web pages other than the desktop app and pages served from this machine (`http://localhost`, `http://127.0.0.1`, any port) get 403. Embedding the server in your own program: see [docs/MIGRATION.md](docs/MIGRATION.md) |
| `openshield pair` | Mint a short-lived pairing code from a running `openshield serve`. Paste `/pair <code>` in a Telegram or Discord DM. |
| `openshield server` | Legacy HTTP gateway on 127.0.0.1:9876. Same bearer token as `serve`. The TUI does not start this unless you pass `--tui-http` or set `[desktop] tui_http = true`. Prefer `openshield serve`. |

Telegram and Discord setup, systemd, and Termux:Boot notes are in [docs/channels.md](docs/channels.md).

## TUI Keybindings

| Key | Action |
|-----|--------|
| `y` / `a` / `n` | Answer the approval box: once, always for this tool in this session (then `Enter`), no. `↑/↓` scroll a long call |
| `Ctrl+C` | Stop the running answer; again to quit (`Ctrl+D` or `Esc` quit at once) |
| `Ctrl+K` | List all keys |
| `Ctrl+P` | Command palette |
| `Ctrl+A` | Toggle autonomous mode |
| `Ctrl+T` | Cycle themes |
| `/sandbox [off\|ask\|strict]` | Confine file and shell tools to the current directory (off by default). It checks each call; it is not operating-system isolation |
| `/multi` | Toggle multi-model mode |
| `/branch <name>`, `/branches`, `/switch <n>` | Conversation branches (`/git-branch` is the git one) |
| `/safe`, `/fullsend` | Autonomous mode off / on; `/mode` flips it |
| `/yolo` | Run tools without asking, except sudo and sensitive paths; again to stop |
| `/help` | List commands |
| `/compare` | Show multi-model comparison |
| `↑/↓` | Navigate history |

Themes: `neon` (default for new configs), `blackshield`, `steel_blue`, `high_contrast`. `OPENSHIELD_SPLASH=neon|steel|sunset|classic` picks the launch screen.

## Tools

9 core tools: `edit`, `fs`, `git`, `lsp`, `refactor`, `search`, `grep`, `terminal`, `test`. Capability tools such as `web`, `browser`, `vision`, `memory` and `code_execution` come on top (`openshield tools list` shows all), and so do the tools of your MCP servers (`[gateway.mcp]`).

Headless runs offer only the tools in `tools_enabled` (by default `fs`, `terminal`, `git`, `search`, `edit`) and MCP tools.

### Approvals

sudo, sensitive paths (`~/.ssh`, `~/.aws` and others, and changes to OpenShield's own config) and commands that destroy data (`rm -r`, `git reset --hard`, a download piped into a shell) need your approval, whatever the mode; `/yolo` skips the question for the last group only. In the TUI a box asks, over the API and in Telegram or Discord the client asks. Where nobody can answer, the call is refused.

Rules live in `~/.config/openshield/security.toml`. The file may name only what it changes:

```toml
[tool_permissions]
terminal = "ask"        # allow, ask or deny
code_execution = "deny"
```

If the file cannot be read, the TUI asks before every call, and headless runs and the API refuse to run tools.

## Config

Config lives at `~/.config/openshield/config.toml`. Run `openshield setup` for interactive generation.

<details>
<summary>Example config</summary>

```toml
version = "2.0.0"
default_model = "gpt-4o"
memory_db_path = "~/.local/share/openshield/memory.db"
tools_enabled = ["fs", "terminal", "git", "search", "edit"]
auto_route = true
cost_limit_usd = 10.0
theme = "neon"
# Mascot sprite on the splash screen. Default "none" shows the shield alone;
# "blackshield-mercenary" brings back the knight.
# Custom sprites: ~/.config/openshield/sprites/*.ans|*.txt
sprite = "none"
# Reduced motion: the knight shows a still frame instead of animating.
# NO_MOTION=1 or REDUCE_MOTION=1 does the same; /motion on|off toggles it.
reduced_motion = false

[edit]
undo_retention_days = 14
undo_max_snapshots_per_file = 20
undo_max_total_bytes = 536870912

[providers.openai]
base_url = "https://api.openai.com/v1"
api_key = "${OPENAI_API_KEY}"

[[providers.openai.models]]
name = "gpt-4o"
context_length = 128000
cost_per_1k_input = 0.0025
cost_per_1k_output = 0.01
capabilities = ["code", "chat", "analysis"]
```

</details>

## File locations

Linux and macOS follow the XDG Base Directory spec. A relative `XDG_*_HOME` is ignored. Windows keeps the standard per-user config, data, and cache folders.

| | Unix default | Override |
|---|---|---|
| Config | `~/.config/openshield` | `$XDG_CONFIG_HOME/openshield` |
| Data | `~/.local/share/openshield` | `$XDG_DATA_HOME/openshield` |
| Cache | `~/.cache/openshield` | `$XDG_CACHE_HOME/openshield` |

On Linux with `XDG_CONFIG_HOME` set, a path such as `~/.config/openshield/x` in `config.toml` means the file in that directory, unless it exists only at the literal place.

The desktop token defaults to `~/.config/openshield/desktop.token` (resolved against the config dir at runtime). `memory.db` and `sessions/` live in the data dir; the response cache lives in the cache dir.

On macOS, files that 1.2.2 and earlier kept under `~/Library/Application Support/openshield` and `~/Library/Caches/openshield` are moved once, on first launch. A file that exists on both sides stays where it is and is named in a warning. The old path is left as a symlink (or a `MOVED_TO_XDG.txt` note if the symlink cannot be created). On Linux nothing is moved.

### Edit undo snapshot pruning

Overwriting an existing file creates a one-step undo snapshot under OpenShield's
data directory. Snapshots are pruned opportunistically once before the process's
first backup and after every successful backup write. Pruning is metadata-only,
best-effort, and never makes an edit fail.

- `undo_retention_days` (default 14) removes snapshots strictly older than the
  retention cutoff, using the creation timestamp in the filename. A snapshot
  exactly at the cutoff is retained. Zero disables age pruning and the age-based
  newest-snapshot protection below.
- `undo_max_snapshots_per_file` (default 20) keeps the newest N snapshots for
  each canonical source path. Zero disables count pruning. If pending undo is
  older than those N, it survives in addition to them, so this is a soft cap.
- `undo_max_total_bytes` (default 536870912, or 512 MiB) removes managed
  snapshots globally oldest first until their total fits. Zero disables size
  pruning. The newest snapshot of a file is protected from the size pass when
  it is within the enabled age window. Protected snapshots can keep the total
  above the cap.

The in-memory pending-undo snapshot is always protected from age, count, and
size pruning, regardless of its age or size. This protection is process-local;
another process cannot see it. With age retention disabled, there is no age
window and therefore no newest-within-age protection during the size pass.

Only regular files with valid snapshot names immediately inside valid path-hash
key directories are managed. Unknown files, nested directories, temporary
files, and symlinks are ignored and do not count toward the size cap. Pruning
never follows links outside the backup root and removes only empty recognized
key directories, never the root itself.

## Development

The `discord` and `telegram` features use the system TLS library (native-tls). Gateway-enabled source builds on Linux therefore need the OpenSSL development headers and pkg-config: `pkg-config` and `libssl-dev` on Debian/Ubuntu, or `pkgconf-pkg-config` and `openssl-devel` on Fedora. macOS and Windows use the platform TLS stack and do not need those packages.

The Linux release binaries (and gateway-enabled Linux builds) link `libssl.so.3`. The runtime library ships with current Debian, Ubuntu, Fedora and similar distributions (`libssl3` or `openssl-libs`).

```bash
git clone https://github.com/Blackshield-Company/openshield
cd openshield
cargo build --release --features gateways
cargo test --workspace --all-targets --all-features
```

Default features are `web-api`, `replay`, `eval`, `armory`, and `guard`. Chat gateways are opt-in cargo features and stay off unless `enabled = true` in config (default `false`):

```bash
cargo build --release --features gateways          # Discord and Telegram (slack and matrix are stubs)
cargo build --release --features discord           # or telegram
cargo build --release --no-default-features        # no web-api, no gateways
```

`cargo install` does not include gateways unless you pass `--features gateways` (or one gateway feature). Release binaries are built with `--features gateways`. If config enables a gateway this binary was not built with, startup prints a warning to rebuild with `--features <name>`.

```toml
[gateway.discord]
enabled = true
bot_token = "${DISCORD_BOT_TOKEN}"
```

The release profile uses fat LTO, and its link step can need more than 15 GB of RAM. On smaller machines, turn LTO off for a local build (the binary is slightly larger and slower; the shipped profile is unchanged):

```bash
CARGO_PROFILE_RELEASE_LTO=false cargo build --release --features gateways -j4
```

## More

- [CHANGELOG.md](CHANGELOG.md) — Version history
- [docs/MIGRATION.md](docs/MIGRATION.md) — What to change when you upgrade
- [docs/planning/](docs/planning/) — Notes from the 1.1 cycle: roadmap, status, audits
- [docs/brand/](docs/brand/README.md) — Logo, wordmark, colors and type

## License

Apache License 2.0. See [LICENSE](LICENSE).

Security issues: see [SECURITY.md](SECURITY.md).

---

## ☕ Support the Developer

If this project saved you time, solved a problem, or kept your terminal a little more steel-forged, you can fuel the next one:

[![Buy Me A Coffee](https://cdn.buymeacoffee.com/buttons/v2/default-yellow.png)](https://buymeacoffee.com/synthalorian)

## xAI (Grok)

The default config includes an `xai` provider with `grok-4.7` (500k context). Sign in one of two ways:

- **API key:** export `XAI_API_KEY`, or put `XAI_API_KEY=...` in `~/.config/openshield/xai.env` (chmod 600).
- **SuperGrok subscription:** run `openshield auth xai`, open the URL it prints, and enter the code. The token is stored in `~/.config/openshield/xai-auth.json` and refreshed automatically. It is used whenever no API key is set.

Then set `default_model = "grok-4.7"`, pick it with `/model grok-4.7` in the TUI, or pass `--model grok-4.7` to `openshield agent`, `chat` or `headless`. `/effort low|medium|high|xhigh` sets Grok's `reasoning_effort` (`effort_level` in config).

A config written by an older version has no `xai` provider. Add it:

```toml
[providers.xai]
base_url = "https://api.x.ai/v1"
api_key = "${XAI_API_KEY}"
kind = "xai_oauth"
env_file = "xai.env"

[[providers.xai.models]]
name = "grok-4.7"
context_length = 500000
cost_per_1k_input = 0.002
cost_per_1k_output = 0.006
capabilities = ["code", "chat", "analysis", "reasoning", "reasoning_effort", "vision"]
```

## Demo: web terminal + mock provider (no API keys)

```bash
cargo run --release -- demo                 # open http://127.0.0.1:7681
cargo run --release -- demo --bind 0.0.0.0 --port 8080
cargo run --release -- mock-provider        # mock OpenAI-compatible API only, http://127.0.0.1:7682/v1
```

`openshield demo` starts a built-in mock model (canned replies, no network), writes an
isolated config whose only provider is that mock, and serves a browser terminal
(xterm.js over WebSocket) running the full TUI. Your own `~/.config/openshield` is not used.

| Env var | Default | Purpose |
|---|---|---|
| `OPENSHIELD_DEMO_PORT` | `7681` | Web terminal port (`--port` overrides) |
| `OPENSHIELD_DEMO_BIND` | `127.0.0.1` | Bind address (`--bind` overrides) |
| `OPENSHIELD_DEMO_DIR` | `$TMPDIR/openshield-demo` | Isolated config/data/workspace dir |
| `OPENSHIELD_MOCK_PORT` | `7682` | Port for `mock-provider` |

The web terminal has no authentication and gives a shell-capable agent session, so only
expose it beyond loopback on a sandboxed host. It accepts WebSocket connections from its
own page only; bound to loopback it also requires a loopback `Host`, so to put it behind a
reverse proxy bind it to the proxy-facing address instead of 127.0.0.1. At most 8 sessions run at once.
