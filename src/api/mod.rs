//! HTTP + WebSocket API for external tool integration.
//!
//! Exposes OpenShield's agent, tools, and diagnostics over a REST + WS API
//! behind the `web-api` feature flag.
//!
//! ## HTTP Endpoints
//!
//! | Method | Path | Description |
//! |--------|------|-------------|
//! | GET    | /api/v1/health | Health check (+ version, active model, theme) |
//! | GET    | /api/v1/models | Providers + models from config.toml (router slots) |
//! | GET    | /api/v1/doctor | Doctor report (reuses `openshield doctor` checks) |
//! | POST   | /api/v1/doctor/fix | Run `openshield doctor --fix` and return the new report |
//! | POST   | /api/v1/pair | Short-lived pairing payload {host, port, token, expires} |
//! | GET    | /api/v1/tools | List available tools |
//! | POST   | /api/v1/tools/:name | Execute a tool |
//! | GET    | /api/v1/tools/catalog | Every tool with source + enabled flag |
//! | PUT    | /api/v1/tools/:name | `{enabled}` — switch a tool on/off (master token) |
//! | GET    | /api/v1/plugins | Hook plugins on disk + enabled flag |
//! | PUT    | /api/v1/plugins/:name | `{enabled}` — switch a plugin on/off (master token) |
//! | GET    | /api/v1/mcp | MCP master switch + servers with live status (connected/error, tool count) and per-tool switches; env/header values redacted |
//! | PUT    | /api/v1/mcp | `{enabled}` — MCP master switch (master token) |
//! | POST   | /api/v1/mcp/servers | Add an MCP server (master token) |
//! | PUT    | /api/v1/mcp/servers/:name | Edit an MCP server; `null` env/header values keep the saved value (master token) |
//! | DELETE | /api/v1/mcp/servers/:name | Remove an MCP server (master token) |
//! | POST   | /api/v1/mcp/servers/:name/test | Connect, handshake, list tools (master token) |
//! | PUT    | /api/v1/mcp/servers/:name/tools/:tool | `{enabled}` — switch one MCP tool on/off (`tools_disabled` entry `mcp:<server>:<tool>`, master token) |
//! | GET    | /api/v1/agents | Agent personas + the selected one |
//! | PUT    | /api/v1/agents/active | `{id}` — select a persona; `null` = configured default (master token) |
//! | GET    | /api/v1/diagnostics | All LSP diagnostics |
//! | GET    | /api/v1/diagnostics/:file | Diagnostics for a file |
//! | GET    | /api/v1/sessions | List sessions |
//! | GET    | /api/v1/sessions/:id | Session details + full history (messages, tool calls) |
//! | GET    | /api/v1/memory | Search persistent memory |
//! | GET    | /api/v1/memory/search | Alias of `/api/v1/memory` (design-doc URL, §3.1) |
//! | GET    | /api/v1/approvals | Pending security-gate approvals (M3, High/Critical risk) |
//! | POST   | /api/v1/approvals/:id | approve / reject / approve-always a pending approval |
//! | GET    | /api/v1/swarm | Swarm state (engine, agents, consensus, last event; offline state when idle) |
//! | POST   | /api/v1/swarm/start | Idempotent swarm start (`{seed, roles, max_agents}` optional) |
//! | POST   | /api/v1/swarm/stop | Idempotent swarm stop |
//! | POST   | /api/v1/chat | Send a chat message (non-streaming) |
//! | GET    | /api/v1/agent | Agent tasks, newest first (+ running count and limits) |
//! | POST   | /api/v1/agent | Run agent task (returns task ID); `yolo` needs the master token |
//! | GET    | /api/v1/agent/:id | Get agent task status |
//! | GET    | /api/v1/replay/status | Replay module status (compiled/enabled) |
//! | GET    | /api/v1/replay/sessions | List recorded sessions (plus token cost estimates) |
//! | GET    | /api/v1/replay/sessions/:id | Session timeline: messages, tool calls, approvals, audit, cost |
//! | POST   | /api/v1/replay/sessions/:id/export | Write/return a share pack; body `{ "redact": true }`
//!
//! ## WebSocket
//!
//! | Path | Description |
//! |------|-------------|
//! | /ws/v1/chat | Streaming chat with real-time events (typed envelope, §4 of the desktop design doc) |
//! | /ws/v1/agent | Streaming agent execution with tool/progress events |
//!
//! ## Auth
//!
//! `openshield serve` attaches bearer-token auth (see `auth`) and enforces it
//! on every request, including loopback. A router whose `AppState::auth` is
//! `None` rejects every request (fail closed); embedders opt out only with
//! `AuthState::insecure_disabled`, which is loopback-only and reported in
//! `/api/v1/health` and an `x-openshield-auth: disabled` response header. The legacy TUI HTTP gateway
//! (`openshield server`, port 9876) uses the same token. CORS is an origin
//! allowlist; `Host` is validated.

pub mod approvals;
pub mod auth;
pub mod handlers;
pub mod swarm;
pub mod toolbox;
pub mod ws;

use axum::Router;
use axum::middleware;
use axum::routing::{get, post, put};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;
#[derive(Clone)]
#[allow(dead_code)]
pub struct AppState {
    pub config: Arc<crate::config::Config>,
    pub running_tasks: Arc<RwLock<Vec<AgentTask>>>,
    /// Explicit config directory for embedded hosts (Android), where
    /// `paths::config_dir()` is None. When set, per-request config reloads
    /// use `Config::load_from_dir` instead of `load_or_default`.
    pub config_dir: Option<std::path::PathBuf>,
    /// Bearer-token auth state. Requests fail closed when this is `None`, and
    /// [`serve`] refuses to start. `openshield serve` always sets an enforced
    /// state and requires the token on every request, including loopback.
    /// Embedders may opt out explicitly with
    /// [`auth::AuthState::insecure_disabled`] (loopback only, loudly logged).
    pub auth: Option<Arc<auth::AuthState>>,
    /// Human-in-the-loop approval bridge (M3): pending High/Critical tool
    /// calls, the `/ws/v1/chat` approval event broadcast, and the WS client
    /// counter that decides whether the human gate engages.
    pub approvals: Arc<approvals::ApprovalsState>,
    /// Swarm engine handle (M5): the engine owned by this API server
    /// process, created on first `POST /api/v1/swarm/start` or attached by
    /// an embedded host. `GET /api/v1/swarm` reports a valid offline state
    /// while no engine exists.
    pub swarm: Arc<swarm::SwarmState>,
    /// Server start time, for real uptime reporting on /api/v1/health.
    pub started: std::time::Instant,
    /// Live MCP connections ([`crate::mcp::pool::McpPool`]). Inactive until
    /// [`AppState::start_background`] runs (`api::serve` does that).
    pub mcp: crate::mcp::pool::McpPool,
}

impl AppState {
    /// Reload config fresh from disk so edits (e.g. provider keys saved
    /// from a host app's config view) apply without a server restart.
    pub fn reload_config(&self) -> anyhow::Result<crate::config::Config> {
        let config = match &self.config_dir {
            Some(dir) => crate::config::Config::load_from_dir(dir),
            None => crate::config::Config::load_or_default(),
        }?;
        // Tool/plugin switches made from the desktop take effect on the next
        // request. Unit tests skip the process-wide registry so parallel
        // tests never see each other's toggles.
        #[cfg(not(test))]
        crate::tools::apply_tool_policy(&config);
        Ok(config)
    }

    /// Path of the config.toml that `reload_config` reads.
    pub fn config_path(&self) -> Option<std::path::PathBuf> {
        match &self.config_dir {
            Some(dir) => Some(dir.join("config.toml")),
            None => crate::paths::config_dir().map(|d| d.join("config.toml")),
        }
    }

    /// Bring the long-running parts in line with config.toml: tool/plugin
    /// switches, the hook plugins on disk, and the live MCP pool.
    pub async fn refresh_runtime(&self) {
        let Ok(config) = self.reload_config() else {
            return;
        };
        self.apply_runtime(&config).await;
    }

    /// [`AppState::refresh_runtime`] with an already loaded config.
    pub async fn apply_runtime(&self, config: &crate::config::Config) {
        #[cfg(not(test))]
        {
            crate::tools::apply_tool_policy(config);
            crate::plugins::refresh_global_plugins();
        }
        self.mcp.sync(config).await;
    }

    /// Start what `serve` keeps alive: MCP connections, hook plugins, and
    /// a watcher that picks up hand edits to config.toml and new plugin
    /// scripts. The returned handle stops the watcher; dropping it does not.
    pub async fn start_background(&self) -> tokio::task::JoinHandle<()> {
        if let Ok(config) = self.reload_config() {
            #[cfg(not(test))]
            {
                crate::tools::apply_tool_policy(&config);
                crate::plugins::refresh_global_plugins();
            }
            self.mcp.acquire(&config).await;
        }
        let state = self.clone();
        tokio::spawn(async move {
            let mut last = state.config_stamp();
            let mut tick = tokio::time::interval(CONFIG_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                #[cfg(not(test))]
                crate::plugins::refresh_global_plugins();
                let now = state.config_stamp();
                if now != last {
                    last = now;
                    state.refresh_runtime().await;
                }
            }
        })
    }

    /// (mtime, length) of config.toml; changes when it is edited.
    fn config_stamp(&self) -> Option<(std::time::SystemTime, u64)> {
        let meta = std::fs::metadata(self.config_path()?).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    /// Write config.toml back to where `reload_config` reads it from.
    pub fn persist_config(&self, config: &crate::config::Config) -> anyhow::Result<()> {
        match &self.config_dir {
            Some(dir) => config.save_to_dir(dir),
            None => config.save(),
        }
    }
}

impl axum::extract::FromRef<AppState> for openshield_sdk::ModuleHost {
    fn from_ref(state: &AppState) -> Self {
        crate::modules::host_from_parts(&state.config, state.config_dir.clone())
    }
}

/// A tracked agent task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTask {
    pub id: String,
    pub task: String,
    pub status: AgentTaskStatus,
    pub result: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskStatus {
    Running,
    Completed,
    Failed,
}

/// Chat request body.
#[derive(Debug, Deserialize)]
pub struct ChatRequest {
    pub message: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Chat response body.
#[derive(Debug, Serialize)]
pub struct ChatResponse {
    pub message: String,
    pub model: String,
    pub session_id: String,
}

/// Agent task request body.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct AgentTaskRequest {
    pub task: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default)]
    pub yolo: bool,
}

fn default_timeout() -> u64 {
    300
}
fn default_max_turns() -> usize {
    50
}

/// Tool execution request.
#[derive(Debug, Deserialize)]
pub struct ToolRequest {
    pub args: String,
}

/// Tool execution response.
#[derive(Debug, Serialize)]
pub struct ToolResponse {
    pub tool: String,
    pub output: String,
    pub success: bool,
}

/// Most agent tasks that may run at once on one server.
pub const MAX_CONCURRENT_AGENT_TASKS: usize = 4;
/// Most agent task records kept (finished ones are evicted oldest first).
pub const MAX_TRACKED_AGENT_TASKS: usize = 100;
/// Upper bound on a client-supplied agent `timeout_secs`.
pub const MAX_AGENT_TIMEOUT_SECS: u64 = 3600;
/// Upper bound on a client-supplied agent `max_turns`.
pub const MAX_AGENT_TURNS: usize = 200;
/// Longest accepted agent task text, in bytes.
pub const MAX_AGENT_TASK_BYTES: usize = 32 * 1024;

/// Whether a client-supplied session id is acceptable: 1–128 characters
/// from `[A-Za-z0-9_.:-]`, and no `..`. Session ids end up in database rows,
/// replay export file names and logs, so separators and traversal are
/// refused at the edge.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

/// Generic API error.
#[derive(Debug, Serialize)]
pub struct ApiError {
    pub error: String,
}

/// Build the complete API router.
pub fn build_router(state: AppState) -> Router {
    let origins = state.config.desktop.allowed_origins.clone();
    let auth_state = state.clone();
    let host_state = state.clone();
    let origin_state = state.clone();
    #[allow(unused_mut)]
    let mut router = Router::new()
        // Health
        .route("/api/v1/health", get(handlers::health))
        // Tools
        .route("/api/v1/tools", get(handlers::list_tools))
        .route("/api/v1/tools/catalog", get(toolbox::tool_catalog))
        .route(
            "/api/v1/tools/{name}",
            post(handlers::execute_tool).put(toolbox::set_tool_enabled),
        )
        // Tool manager (desktop 0.4): plugins, MCP servers, agent personas
        .route("/api/v1/plugins", get(toolbox::list_plugins))
        .route("/api/v1/plugins/{name}", put(toolbox::set_plugin_enabled))
        .route(
            "/api/v1/mcp",
            get(toolbox::get_mcp).put(toolbox::set_mcp_enabled),
        )
        .route("/api/v1/mcp/servers", post(toolbox::create_mcp_server))
        .route(
            "/api/v1/mcp/servers/{name}",
            put(toolbox::update_mcp_server).delete(toolbox::delete_mcp_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/test",
            post(toolbox::test_mcp_server),
        )
        .route(
            "/api/v1/mcp/servers/{name}/tools/{tool}",
            put(toolbox::set_mcp_tool_enabled),
        )
        .route("/api/v1/agents", get(toolbox::list_agents))
        .route("/api/v1/agents/active", put(toolbox::set_active_agent))
        // Diagnostics
        .route("/api/v1/diagnostics", get(handlers::all_diagnostics))
        .route(
            "/api/v1/diagnostics/{*file}",
            get(handlers::file_diagnostics),
        )
        // Stats / Models / Memory
        .route("/api/v1/stats", get(handlers::stats))
        .route("/api/v1/models", get(handlers::list_models))
        .route("/api/v1/memory", get(handlers::memory_search))
        // Alias so the design-doc URL works (§3.1 memory browser)
        .route("/api/v1/memory/search", get(handlers::memory_search))
        // Doctor + pairing (desktop/pocket companions, design doc §3.1)
        .route("/api/v1/doctor", get(handlers::doctor))
        .route("/api/v1/doctor/fix", post(handlers::doctor_fix))
        .route("/api/v1/pair", post(handlers::pair))
        // Chat
        .route("/api/v1/chat", post(handlers::chat))
        // Chat sessions
        .route(
            "/api/v1/sessions",
            get(handlers::list_sessions).post(handlers::create_session),
        )
        .route(
            "/api/v1/sessions/{id}",
            get(handlers::get_session_detail).delete(handlers::close_session),
        )
        .route(
            "/api/v1/sessions/{id}/messages",
            get(handlers::session_messages),
        )
        // Approvals (M3, design doc §3.1/§4): the human gate over WS-held
        // High/Critical tool calls.
        .route("/api/v1/approvals", get(approvals::list_approvals))
        .route("/api/v1/approvals/{id}", post(approvals::resolve_approval))
        // Swarm (M5, design doc §3.1): monitor + start/stop from the GUI
        .route("/api/v1/swarm", get(swarm::get_swarm))
        .route("/api/v1/swarm/start", post(swarm::start_swarm))
        .route("/api/v1/swarm/stop", post(swarm::stop_swarm))
        // Agent
        .route(
            "/api/v1/agent",
            get(handlers::list_agent_tasks).post(handlers::start_agent_task),
        )
        .route("/api/v1/agent/{id}", get(handlers::get_agent_task))
        // WebSocket
        .route("/ws/v1/chat", get(ws::ws_chat))
        .route("/ws/v1/agent", get(ws::ws_agent));

    #[cfg(feature = "replay")]
    if state.config.modules.replay.is_enabled() {
        router = router.nest("/api/v1/replay", openshield_replay::router());
    }

    router
        .with_state(state)
        // Bearer token on every request, including loopback; missing auth fails closed.
        .layer(middleware::from_fn_with_state(
            auth_state,
            auth::require_bearer,
        ))
        // A browser request from a foreign Origin is refused outright, so
        // cross-site form posts and WebSocket upgrades (which CORS does not
        // cover) never reach a handler.
        .layer(middleware::from_fn_with_state(
            origin_state,
            auth::require_allowed_origin,
        ))
        // DNS-rebinding: Host must be loopback, the bind address, or an
        // explicit allowlist entry. Inside CORS so preflight is answered first.
        .layer(middleware::from_fn_with_state(
            host_state,
            auth::require_allowed_host,
        ))
        // Outermost: answers preflight before auth or Host checks.
        .layer(auth::cors_layer(origins))
}

/// Check that `state.auth` is usable for a listener on `addr`.
///
/// * `None` is refused with a migration message (it would only ever 401).
/// * An explicitly disabled state is refused unless `addr` is a loopback
///   socket address, and otherwise returns a warning to print.
///
/// Returns `Ok(Some(warning))` when auth is disabled.
pub fn check_auth_for_bind(state: &AppState, addr: &str) -> anyhow::Result<Option<String>> {
    let Some(auth) = state.auth.as_ref() else {
        anyhow::bail!(
            "refusing to start the API server: AppState::auth is None. \
             Set it to AuthState::new(token, true) (see openshield::embedded_token), \
             or opt out explicitly with AuthState::insecure_disabled(reason). \
             See docs/MIGRATION.md."
        );
    };
    let Some(reason) = auth.disabled_reason() else {
        return Ok(None);
    };
    let loopback = addr
        .parse::<std::net::SocketAddr>()
        .map(|sock| sock.ip().is_loopback())
        .unwrap_or(false);
    if !loopback {
        anyhow::bail!(
            "refusing to start the API server on {addr} with bearer auth disabled: \
             AuthState::insecure_disabled is only allowed on a loopback address \
             (e.g. 127.0.0.1:9310)"
        );
    }
    Ok(Some(format!(
        "SECURITY WARNING: bearer auth is DISABLED on the OpenShield API at {addr} \
         ({reason}). Any local process can drive the agent and its tools."
    )))
}

/// Start the API server on the given address.
///
/// Fails before binding when `state.auth` is `None`, or when auth is
/// explicitly disabled on a non-loopback address (see
/// [`check_auth_for_bind`]).
pub async fn serve(state: AppState, addr: &str) -> anyhow::Result<()> {
    if let Some(warning) = check_auth_for_bind(&state, addr)? {
        tracing::warn!("{warning}");
        eprintln!("⚠ {warning}");
    }
    let app = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("OpenShield API server listening on {}", addr);
    let watcher = state.start_background().await;
    // The server itself listens for Ctrl-C, SIGTERM and SIGHUP. Agent runs
    // install handlers for these too, and once a run has ended nobody would
    // be listening any more: the process then ignored every signal but KILL.
    let result = tokio::select! {
        result = axum::serve(listener, app) => result,
        signal = crate::mcp::session::termination_signal() => {
            tracing::info!("signal {signal}: shutting down");
            Ok(())
        }
    };
    watcher.abort();
    // MCP servers get a moment to end by themselves. One that is busy with a
    // call does not, and is killed with the other child processes.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), state.mcp.release()).await;
    crate::capabilities::web::close_browser_session();
    crate::process::kill_all();
    result?;
    Ok(())
}

/// How often config.toml (and the hook dirs) are checked for edits.
const CONFIG_POLL: std::time::Duration = std::time::Duration::from_secs(2);
