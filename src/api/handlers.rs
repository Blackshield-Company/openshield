//! HTTP request handlers for the OpenShield API.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;

use super::{
    AgentTask, AgentTaskStatus, ApiError, AppState, ChatRequest as ApiChatRequest, ChatResponse,
    ToolRequest, ToolResponse,
};

/// Open the persistent memory store using a freshly reloaded config
/// (falls back to the boot config when reload fails).
fn open_memory(
    state: &AppState,
) -> Result<crate::memory::MemoryStore, (StatusCode, Json<ApiError>)> {
    let config = state
        .reload_config()
        .unwrap_or_else(|_| state.config.as_ref().clone());
    crate::memory::MemoryStore::new(&config.memory_db_path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("memory store: {}", e),
            }),
        )
    })
}

/// GET /api/v1/sessions — list open (non-archived) chat sessions.
pub async fn list_sessions(State(state): State<AppState>) -> impl IntoResponse {
    let memory = match open_memory(&state) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    match memory.list_session_summaries(200) {
        Ok(sessions) => Json(json!({ "sessions": sessions })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("list sessions failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// POST /api/v1/sessions — create a new empty chat session.
pub async fn create_session(State(state): State<AppState>) -> impl IntoResponse {
    let memory = match open_memory(&state) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    let model = state
        .reload_config()
        .map(|c| c.default_model.clone())
        .unwrap_or_else(|_| state.config.default_model.clone());
    let id = uuid::Uuid::new_v4().to_string();
    match memory.ensure_session(&id, &model, "chat") {
        Ok(()) => Json(json!({ "id": id })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("create session failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// GET /api/v1/sessions/{id} — session record + full history (messages with
/// timestamps and the tool-call log) from the SQLite memory store. 404 for
/// unknown ids; the desktop GUI's normalizer consumes this shape directly.
pub async fn get_session_detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let memory = match open_memory(&state) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    let session = match memory.get_session(&id) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiError {
                    error: format!("Session not found: {}", id),
                }),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("session lookup failed: {}", e),
                }),
            )
                .into_response();
        }
    };

    let messages: Vec<serde_json::Value> = match memory.get_session_messages(&id) {
        Ok(msgs) => msgs
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "role": m.role,
                    "content": m.content,
                    "created_at": m.created_at.to_rfc3339(),
                    "tokens_used": m.tokens_used,
                })
            })
            .collect(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("session messages failed: {}", e),
                }),
            )
                .into_response();
        }
    };

    let tool_calls: Vec<serde_json::Value> = match memory.search_tool_calls_by_session(&id) {
        Ok(calls) => calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "tool": c.tool_name,
                    "args": serde_json::from_str::<serde_json::Value>(&c.args)
                        .unwrap_or(serde_json::Value::String(c.args.clone())),
                    "result": c.result,
                    "success": c.success,
                    "created_at": c.created_at.to_rfc3339(),
                })
            })
            .collect(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("session tool calls failed: {}", e),
                }),
            )
                .into_response();
        }
    };

    Json(json!({
        "session": {
            "id": session.id,
            "started_at": session.started_at.to_rfc3339(),
            "model": session.model,
            "task_type": session.task_type,
            "project_path": session.project_path,
            "archived": session.archived,
        },
        "messages": messages,
        "tool_calls": tool_calls,
    }))
    .into_response()
}

/// DELETE /api/v1/sessions/{id} — close (archive) a chat session.
pub async fn close_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let memory = match open_memory(&state) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    match memory.archive_session(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("close session failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// GET /api/v1/sessions/{id}/messages — full history of one session.
pub async fn session_messages(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let memory = match open_memory(&state) {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    match memory.get_session_messages(&id) {
        Ok(msgs) => {
            let items: Vec<serde_json::Value> = msgs
                .iter()
                .map(|m| {
                    json!({
                        "role": m.role,
                        "content": m.content,
                        "created_at": m.created_at.to_rfc3339(),
                    })
                })
                .collect();
            Json(json!({ "messages": items })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("session messages failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// Persist a chat exchange (user + assistant) into a session. Best-effort:
/// failures are logged, never fatal to the chat response.
fn persist_chat_exchange(
    state: &AppState,
    session_id: &str,
    model: &str,
    user_text: &str,
    assistant_text: &str,
) {
    let Ok(memory) = open_memory(state) else {
        return;
    };
    let _ = memory.ensure_session(session_id, model, "chat");
    let now = chrono::Utc::now();
    let _ = memory.save_message(&crate::memory::Message {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        role: "user".to_string(),
        content: user_text.to_string(),
        created_at: now,
        tokens_used: None,
    });
    if !assistant_text.is_empty() {
        let _ = memory.save_message(&crate::memory::Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            role: "assistant".to_string(),
            content: assistant_text.to_string(),
            created_at: chrono::Utc::now(),
            tokens_used: None,
        });
    }
}

/// Recent session history as provider messages (oldest first), bounded so
/// long sessions don't blow the context window.
pub(crate) fn session_history_messages(
    memory: &crate::memory::MemoryStore,
    session_id: &str,
    max_messages: usize,
) -> Vec<crate::providers::Message> {
    let Ok(mut msgs) = memory.get_session_messages(session_id) else {
        return Vec::new();
    };
    if msgs.len() > max_messages {
        msgs = msgs.split_off(msgs.len() - max_messages);
    }
    msgs.iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .map(|m| crate::providers::Message {
            role: m.role.clone(),
            content: m.content.clone(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        })
        .collect()
}

/// The config as it is on disk now, so model/theme changes made from the
/// desktop or the CLI show up without restarting `serve`; the boot config
/// when it can't be read. Read-only: unlike `reload_config` this does not
/// re-apply the tool policy, so it is cheap enough for the health probe.
fn current_config(state: &AppState) -> crate::config::Config {
    let loaded = match &state.config_dir {
        Some(dir) => crate::config::Config::load_from_dir(dir),
        None => crate::config::Config::load_or_default(),
    };
    loaded.unwrap_or_else(|_| state.config.as_ref().clone())
}

/// GET /api/v1/health — health + version + active model + theme (design doc §3.1).
pub async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let config = &current_config(&state);
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "active_model": config.default_model,
        "theme": config.theme,
        "lan_mode": config.desktop.lan_mode,
        "auth_required": state.auth.as_ref().is_none_or(|a| !a.is_disabled()),
        "auth": match state.auth.as_ref() {
            Some(a) if a.is_disabled() => "disabled",
            _ => "bearer",
        },
        "uptime_secs": state.started.elapsed().as_secs(),
    }))
}

/// GET /api/v1/tools
pub async fn list_tools() -> Json<serde_json::Value> {
    let tools = crate::tools::get_openai_tool_definitions();
    Json(json!({
        "tools": tools,
        "count": tools.len(),
    }))
}

/// POST /api/v1/tools/:name
///
/// The security engine lets a call read OpenShield's own config.toml. Over
/// HTTP reading and changing it need the master token, as on the settings
/// routes, whatever security.toml says about sensitive paths: the
/// file holds API keys, and an MCP server in it is a command `serve` starts.
pub async fn execute_tool(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    body: Json<ToolRequest>,
) -> impl IntoResponse {
    if crate::security::touches_own_settings(&name, &body.args)
        && let Err(denied) = super::auth::check_master(state.auth.as_ref(), &headers)
    {
        return master_denied_response(denied, StatusCode::FORBIDDEN);
    }
    let security = match crate::security::SecurityConfig::load_effective()
        .and_then(crate::security::SecurityEngine::new)
    {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("Security engine init failed: {}", e),
                }),
            )
                .into_response();
        }
    };

    match security.check_tool_call(&name, &body.args) {
        crate::security::SecurityDecision::Allow => {}
        crate::security::SecurityDecision::RequireApproval { reason, .. } => {
            return (
                StatusCode::FORBIDDEN,
                Json(ApiError {
                    error: format!("Tool '{}' requires approval: {}", name, reason),
                }),
            )
                .into_response();
        }
        crate::security::SecurityDecision::Deny { reason } => {
            return (
                StatusCode::FORBIDDEN,
                Json(ApiError {
                    error: format!("Tool '{}' denied: {}", name, reason),
                }),
            )
                .into_response();
        }
    }

    // The form the policy judged, as in every other caller of a tool.
    let args = crate::tools::normalize_tool_args(&name, &body.args);
    let result = if let Some(async_tool) = crate::tools::find_async_tool(&name) {
        async_tool.execute_async(&args).await
    } else if let Some(tool) = crate::tools::find_tool(&name) {
        // Sync tools may block (reqwest::blocking, child processes). Run them
        // off the async workers; dropping a blocking client on a runtime
        // worker panics.
        match tokio::task::spawn_blocking(move || tool.execute(&args)).await {
            Ok(result) => result,
            Err(e) => Err(anyhow::anyhow!("tool task failed: {}", e)),
        }
    } else {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("Unknown tool: {}", name),
            }),
        )
            .into_response();
    };

    match result {
        Ok(output) => Json(ToolResponse {
            tool: name.clone(),
            output: security.sanitize_output(&name, &output),
            success: true,
        })
        .into_response(),
        Err(e) => Json(ToolResponse {
            tool: name,
            output: e.to_string(),
            success: false,
        })
        .into_response(),
    }
}

/// GET /api/v1/diagnostics
pub async fn all_diagnostics() -> Json<serde_json::Value> {
    let manager = crate::lsp::global_lsp_manager();
    let store = manager.diagnostics_store();
    let all = store.get_all().await;

    let total: usize = all.values().map(|v| v.len()).sum();
    let files: Vec<serde_json::Value> = all
        .iter()
        .map(|(uri, diags)| {
            let issues: Vec<serde_json::Value> = diags
                .iter()
                .map(|d| {
                    json!({
                        "severity": d.severity,
                        "message": d.message,
                        "line": d.line,
                        "character": d.character,
                    })
                })
                .collect();
            json!({
                "uri": uri,
                "count": diags.len(),
                "diagnostics": issues,
            })
        })
        .collect();

    Json(json!({
        "total": total,
        "files": files.len(),
        "diagnostics": files,
    }))
}

/// GET /api/v1/diagnostics/*file
pub async fn file_diagnostics(Path(file): Path<String>) -> Json<serde_json::Value> {
    let manager = crate::lsp::global_lsp_manager();
    let store = manager.diagnostics_store();

    let uri = if file.starts_with("file://") {
        file.clone()
    } else {
        format!("file://{}", file)
    };

    let diags = store.get(&uri).await;
    let issues: Vec<serde_json::Value> = diags
        .iter()
        .map(|d| {
            json!({
                "severity": d.severity,
                "message": d.message,
                "line": d.line,
                "character": d.character,
            })
        })
        .collect();

    Json(json!({
        "uri": uri,
        "count": diags.len(),
        "diagnostics": issues,
    }))
}

// ---------------------------------------------------------------------------
// Stats / Models / Memory — read-only endpoints (used by embedded hosts such
// as the Android app, where there is no CLI binary to shell out to).
// ---------------------------------------------------------------------------

/// GET /api/v1/stats — session/memory statistics summary.
pub async fn stats(State(state): State<AppState>) -> impl IntoResponse {
    let memory = match crate::memory::MemoryStore::new(&state.config.memory_db_path) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("memory store: {}", e),
                }),
            )
                .into_response();
        }
    };
    match memory.get_stats_summary() {
        Ok(s) => Json(json!({
            "total_sessions": s.total_sessions,
            "total_messages": s.total_messages,
            "total_tool_calls": s.total_tool_calls,
            "successful_tool_calls": s.successful_tool_calls,
            "total_tokens": s.total_tokens,
            "unique_models": s.unique_models,
            "tool_success_rate": s.tool_success_rate,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("stats failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// GET /api/v1/models — providers + models parsed from config.toml, plus the
/// router slots (exact-match model names) the desktop model pickers need.
pub async fn list_models(State(state): State<AppState>) -> Json<serde_json::Value> {
    let config = &current_config(&state);
    let models: Vec<serde_json::Value> = config
        .providers
        .iter()
        .flat_map(|(pname, p)| {
            p.models.iter().map(move |m| {
                json!({
                    "provider": pname,
                    "name": m.name,
                    "context_length": m.context_length,
                    "capabilities": m.capabilities,
                })
            })
        })
        .collect();
    Json(json!({
        "active_model": config.default_model,
        "default_model": config.default_model,
        "router": {
            "default": config.default_model,
            "weak": config.weak_model,
            "architect": config.architect_model,
            "editor": config.editor_model,
        },
        "models": models,
    }))
}

/// Render a refused master-only call. `not_master` is the status for a
/// missing/wrong/pairing token (401 for pair, 403 elsewhere).
pub(crate) fn master_denied_response(
    denied: super::auth::MasterDenied,
    not_master: StatusCode,
) -> axum::response::Response {
    match denied {
        super::auth::MasterDenied::NoAuthState => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": super::auth::MISSING_AUTH_STATE_ERROR })),
        )
            .into_response(),
        super::auth::MasterDenied::NotMaster => {
            let error = if not_master == StatusCode::UNAUTHORIZED {
                "unauthorized: master token required"
            } else {
                "forbidden: master token required"
            };
            (not_master, Json(json!({ "error": error }))).into_response()
        }
    }
}

/// GET /api/v1/doctor — doctor report, reusing `openshield doctor`'s checks.
pub async fn doctor() -> impl IntoResponse {
    doctor_report(false).await
}

/// POST /api/v1/doctor/fix — run `openshield doctor --fix`, then re-check
/// so the GUI shows the post-fix status plus `fixes_applied`.
///
/// Only the master desktop token may call this. Pairing tokens receive 403
/// (they are accepted elsewhere, but a Fix must not rewrite config.toml).
pub async fn doctor_fix(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if let Err(denied) = super::auth::check_master(state.auth.as_ref(), &headers) {
        return master_denied_response(denied, StatusCode::FORBIDDEN);
    }
    doctor_report(true).await
}

async fn doctor_report(auto_fix: bool) -> axum::response::Response {
    match crate::doctor::run_checks(auto_fix).await {
        Ok(report) => {
            // After applying fixes, re-run checks so the payload reflects
            // the new state. Keep the list of fixes from the first pass.
            let fixes = report.fixes_applied.clone();
            let report = if auto_fix && !fixes.is_empty() {
                match crate::doctor::run_checks(false).await {
                    Ok(mut fresh) => {
                        fresh.fixes_applied = fixes.clone();
                        fresh
                    }
                    Err(_) => report,
                }
            } else {
                report
            };
            let checks: Vec<serde_json::Value> = report
                .checks
                .iter()
                .map(|c| {
                    let status = match c.status {
                        crate::doctor::CheckStatus::Healthy => "healthy",
                        crate::doctor::CheckStatus::Warning => "warning",
                        crate::doctor::CheckStatus::Critical => "critical",
                    };
                    json!({
                        "component": c.component,
                        "status": status,
                        "message": c.message,
                        "fixable": c.fixable,
                    })
                })
                .collect();
            Json(json!({
                "healthy": report.healthy_count(),
                "warnings": report.warning_count(),
                "critical": report.critical_count(),
                "checks": checks,
                "fixes_applied": report.fixes_applied,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("doctor checks failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// POST /api/v1/pair — issue a short-lived pairing payload `{host, port,
/// token, expires}` for OpenShield Pocket (design doc §3.1). The pairing
/// token is accepted by the bearer-auth middleware until it expires, so a
/// phone can validate it with GET /api/v1/health.
///
/// When auth is configured, only the master token may mint pairing tokens,
/// and the endpoint allows at most 5 requests per 60 seconds.
pub async fn pair(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if let Err(denied) = super::auth::check_master(state.auth.as_ref(), &headers) {
        return master_denied_response(denied, StatusCode::UNAUTHORIZED);
    }
    let Some(auth) = state.auth.as_ref() else {
        return master_denied_response(
            super::auth::MasterDenied::NoAuthState,
            StatusCode::UNAUTHORIZED,
        );
    };
    if auth.is_disabled() {
        // A pairing token means nothing when auth is off, and handing one
        // out would suggest the server is protected.
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "pairing is unavailable: bearer auth is disabled on this server" })),
        )
            .into_response();
    }
    if !auth.allow_pair() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "rate limit exceeded" })),
        )
            .into_response();
    }

    let desktop = &state.config.desktop;
    let ttl = desktop.pair_ttl_secs.max(1);
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let expires = chrono::Utc::now() + chrono::Duration::seconds(ttl as i64);

    auth.store_pair_token(token.clone(), expires);

    let host = pair_host(&desktop.bind);
    Json(json!({
        "host": host,
        "port": desktop.port,
        "token": token,
        "expires": expires.to_rfc3339(),
    }))
    .into_response()
}

/// Host to advertise in a pairing payload. A wildcard bind advertises the
/// machine's LAN address (discovered via a routing-table lookup — no packets
/// are sent); a loopback bind advertises localhost for tunnel setups.
pub(crate) fn pair_host(bind: &str) -> String {
    match bind.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_loopback() => "127.0.0.1".to_string(),
        Ok(ip) if ip.is_unspecified() => lan_ip().unwrap_or_else(|| "127.0.0.1".to_string()),
        Ok(ip) => ip.to_string(),
        Err(_) => lan_ip().unwrap_or_else(|| bind.to_string()),
    }
}

/// Best-effort LAN IP: bind a UDP socket and read its local address after a
/// notional connect. Falls back to None when offline/no route exists.
pub(crate) fn lan_ip() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) => Some(v4.to_string()),
        _ => None,
    }
}

/// Query params for GET /api/v1/memory.
#[derive(Debug, serde::Deserialize)]
pub struct MemoryQueryParams {
    pub q: Option<String>,
    pub limit: Option<usize>,
    pub recent: Option<bool>,
    pub semantic: Option<bool>,
}

/// GET /api/v1/memory?q=&limit=&recent=&semantic= — search persistent memory.
pub async fn memory_search(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<MemoryQueryParams>,
) -> impl IntoResponse {
    let memory = match crate::memory::MemoryStore::new(&state.config.memory_db_path) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("memory store: {}", e),
                }),
            )
                .into_response();
        }
    };
    // Unbounded, a huge value wraps to SQL's "no limit" and returns the
    // whole database in one response.
    let limit = params.limit.unwrap_or(10).clamp(1, 200);

    if params.recent.unwrap_or(false) {
        match memory.get_recent_sessions(limit) {
            Ok(sessions) => {
                let items: Vec<serde_json::Value> = sessions
                    .iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "started_at": s.started_at.format("%Y-%m-%d %H:%M").to_string(),
                            "model": s.model,
                            "task_type": s.task_type,
                        })
                    })
                    .collect();
                return Json(json!({ "kind": "recent", "results": items })).into_response();
            }
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiError {
                        error: format!("recent failed: {}", e),
                    }),
                )
                    .into_response();
            }
        }
    }

    let q = params.q.unwrap_or_default();
    if q.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "pass q= or recent=true".to_string(),
            }),
        )
            .into_response();
    }

    if params.semantic.unwrap_or(false) {
        match memory.semantic_search(&q, limit) {
            Ok(results) => {
                let items: Vec<serde_json::Value> = results
                    .iter()
                    .map(|(msg, score)| {
                        json!({
                            "score": score,
                            "role": msg.role,
                            "content": msg.content,
                            "created_at": msg.created_at.format("%Y-%m-%d %H:%M").to_string(),
                        })
                    })
                    .collect();
                Json(json!({ "kind": "semantic", "query": q, "results": items })).into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("semantic search failed: {}", e),
                }),
            )
                .into_response(),
        }
    } else {
        match memory.search_messages(&q, limit) {
            Ok(messages) => {
                let items: Vec<serde_json::Value> = messages
                    .iter()
                    .map(|msg| {
                        json!({
                            "role": msg.role,
                            "content": msg.content,
                            "created_at": msg.created_at.format("%Y-%m-%d %H:%M").to_string(),
                        })
                    })
                    .collect();
                Json(json!({ "kind": "keyword", "query": q, "results": items })).into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: format!("search failed: {}", e),
                }),
            )
                .into_response(),
        }
    }
}

/// POST /api/v1/chat
pub async fn chat(State(state): State<AppState>, body: Json<ApiChatRequest>) -> impl IntoResponse {
    let config = match state.reload_config() {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to load config".to_string(),
                }),
            )
                .into_response();
        }
    };
    let model = body
        .model
        .clone()
        .unwrap_or_else(|| config.default_model.clone());
    let session_id = body
        .session_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if !super::valid_session_id(&session_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "invalid session_id: use 1-128 characters from A-Z a-z 0-9 _ - . :"
                    .to_string(),
            }),
        )
            .into_response();
    }

    // Route to the provider that owns the requested model. Unlisted models
    // (proxies, passthroughs) only fall back when one provider is configured.
    let (provider_name, provider_config) = match config.require_provider_for_model(&model) {
        Ok(x) => x,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiError {
                    error: e.to_string(),
                }),
            )
                .into_response();
        }
    };

    let provider = crate::providers::Provider::new(
        provider_name,
        provider_config.base_url,
        provider_config.api_key,
        provider_config.kind,
        provider_config.headers,
    );

    // Inject the agent identity as the system prompt — without it the
    // model answers with its training identity instead of the soul.
    let soul = crate::agent::soul::AgentSoul::from_config(config.agent.clone());
    let msg = |role: &str, content: String| crate::providers::Message {
        role: role.to_string(),
        content,
        images: None,
        tool_call_id: None,
        tool_calls: None,
        reasoning_content: None,
    };

    // Replay prior session messages so multi-turn chats have continuity.
    let history = open_memory(&state)
        .map(|m| session_history_messages(&m, &session_id, 40))
        .unwrap_or_default();
    let system_prompt = crate::agent::persona::selected_persona_prompt(&config)
        .unwrap_or_else(|| soul.system_prompt());
    let mut messages = vec![msg("system", system_prompt)];
    messages.extend(history);
    messages.push(msg("user", body.message.clone()));

    let request = crate::providers::ChatRequest::new(model.clone(), messages, false);

    match provider.chat(request).await {
        Ok(response) => {
            let content = response
                .choices
                .first()
                .map(|c| c.message.content.clone())
                .unwrap_or_default();
            persist_chat_exchange(&state, &session_id, &model, &body.message, &content);
            Json(ChatResponse {
                message: content,
                model,
                session_id,
            })
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("Chat failed: {}", e),
            }),
        )
            .into_response(),
    }
}

/// POST /api/v1/agent
///
/// `yolo: true` skips the approval checks for the whole run, so it needs the
/// master token (pairing tokens get 403). `timeout_secs` and `max_turns` are
/// clamped, at most [`super::MAX_CONCURRENT_AGENT_TASKS`] run at once (429
/// beyond that), and only the newest [`super::MAX_TRACKED_AGENT_TASKS`]
/// records are kept.
pub async fn start_agent_task(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: Json<super::AgentTaskRequest>,
) -> impl IntoResponse {
    let task_text = body.task.trim().to_string();
    if task_text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "task must not be empty" })),
        )
            .into_response();
    }
    if task_text.len() > super::MAX_AGENT_TASK_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": format!("task is longer than {} bytes", super::MAX_AGENT_TASK_BYTES) })),
        )
            .into_response();
    }
    if body.yolo
        && let Err(denied) = super::auth::check_master(state.auth.as_ref(), &headers)
    {
        return master_denied_response(denied, StatusCode::FORBIDDEN);
    }

    let task_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();

    let task = AgentTask {
        id: task_id.clone(),
        task: task_text.clone(),
        status: AgentTaskStatus::Running,
        result: None,
        created_at: now.clone(),
        updated_at: now,
    };

    {
        let mut tasks = state.running_tasks.write().await;
        let running = tasks
            .iter()
            .filter(|t| t.status == AgentTaskStatus::Running)
            .count();
        if running >= super::MAX_CONCURRENT_AGENT_TASKS {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": format!(
                        "{} agent tasks are already running; wait for one to finish",
                        running
                    )
                })),
            )
                .into_response();
        }
        tasks.push(task);
        evict_finished_tasks(&mut tasks, super::MAX_TRACKED_AGENT_TASKS);
    }

    // Spawn the headless agent in the background and update the task when done
    let state_clone = state.clone();
    let task_id_clone = task_id.clone();
    let task_str = task_text;
    let model_override = body.model.clone();
    let timeout_secs = body.timeout_secs.clamp(1, super::MAX_AGENT_TIMEOUT_SECS);
    let max_turns = body.max_turns.clamp(1, super::MAX_AGENT_TURNS);
    let yolo = body.yolo;
    tokio::spawn(async move {
        let config = match state_clone.reload_config() {
            Ok(c) => c,
            Err(e) => {
                let mut tasks = state_clone.running_tasks.write().await;
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id_clone) {
                    t.status = AgentTaskStatus::Failed;
                    t.result = Some(format!("Config load failed: {}", e));
                    t.updated_at = chrono::Utc::now().to_rfc3339();
                }
                return;
            }
        };

        let model = model_override.unwrap_or_else(|| config.default_model.clone());

        // Route to the provider that owns the model (single-provider
        // configs also take unlisted model names).
        let (provider_name, provider_config) = match config.require_provider_for_model(&model) {
            Ok(x) => x,
            Err(e) => {
                let mut tasks = state_clone.running_tasks.write().await;
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id_clone) {
                    t.status = AgentTaskStatus::Failed;
                    t.result = Some(e.to_string());
                    t.updated_at = chrono::Utc::now().to_rfc3339();
                }
                return;
            }
        };

        let provider = crate::providers::Provider::new(
            provider_name,
            provider_config.base_url,
            provider_config.api_key,
            provider_config.kind,
            provider_config.headers,
        );

        let headless_config = crate::headless::HeadlessConfig {
            config_dir: state_clone.config_dir.clone(),
            task: task_str,
            yolo,
            autonomous: false,
            json: false,
            timeout_secs,
            max_turns,
            model: Some(model.clone()),
            output_file: None,
            stream_stall_retries: None,
            stream_stall_timeout: None,
            stream_retry_base_delay: None,
        };

        let security = match crate::security::SecurityConfig::load_effective()
            .and_then(crate::security::SecurityEngine::new)
        {
            Ok(s) => s,
            Err(e) => {
                let mut tasks = state_clone.running_tasks.write().await;
                if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id_clone) {
                    t.status = AgentTaskStatus::Failed;
                    t.result = Some(format!("Security engine failed: {}", e));
                    t.updated_at = chrono::Utc::now().to_rfc3339();
                }
                return;
            }
        };

        let result =
            crate::headless::run_headless(headless_config, provider, model, security, None).await;

        let mut tasks = state_clone.running_tasks.write().await;
        if let Some(t) = tasks.iter_mut().find(|t| t.id == task_id_clone) {
            match result {
                Ok(summary) => {
                    t.status = AgentTaskStatus::Completed;
                    t.result = Some(summary);
                }
                Err(e) => {
                    t.status = AgentTaskStatus::Failed;
                    t.result = Some(format!("Error: {}", e));
                }
            }
            t.updated_at = chrono::Utc::now().to_rfc3339();
        }
    });

    (StatusCode::ACCEPTED, Json(json!({ "task_id": task_id }))).into_response()
}

/// Drop the oldest finished tasks until at most `cap` remain. Running tasks
/// are never dropped (their count is bounded separately).
pub(crate) fn evict_finished_tasks(tasks: &mut Vec<AgentTask>, cap: usize) {
    while tasks.len() > cap {
        match tasks
            .iter()
            .position(|t| t.status != AgentTaskStatus::Running)
        {
            Some(i) => {
                tasks.remove(i);
            }
            None => break,
        }
    }
}

/// GET /api/v1/agent — every tracked agent task, newest first, with the
/// running count and the server's limits.
pub async fn list_agent_tasks(State(state): State<AppState>) -> impl IntoResponse {
    let tasks = state.running_tasks.read().await;
    let running = tasks
        .iter()
        .filter(|t| t.status == AgentTaskStatus::Running)
        .count();
    let list: Vec<&AgentTask> = tasks.iter().rev().collect();
    Json(json!({
        "tasks": list,
        "running": running,
        "limits": {
            "max_concurrent": super::MAX_CONCURRENT_AGENT_TASKS,
            "max_timeout_secs": super::MAX_AGENT_TIMEOUT_SECS,
            "max_turns": super::MAX_AGENT_TURNS,
        },
    }))
}

/// GET /api/v1/agent/:id
pub async fn get_agent_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let tasks = state.running_tasks.read().await;
    match tasks.iter().find(|t| t.id == id) {
        Some(t) => Json(t.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("Task not found: {}", id),
            }),
        )
            .into_response(),
    }
}
