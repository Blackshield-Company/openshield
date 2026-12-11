//! Tool manager API (desktop 0.4): tools, hook plugins, MCP servers and
//! agent personas.
//!
//! Everything here reads and writes the real `config.toml` (through
//! `AppState::reload_config` / `AppState::persist_config`), so the desktop,
//! the TUI and the CLI all see the same switches. Mutations are serialized
//! behind one lock and require the master token: an MCP stdio server is a
//! command the harness will run, so paired companions (Pocket) may read but
//! never change it. MCP reads also need the master token because server
//! commands and URLs can carry credentials; env and header values are never
//! returned at all.

use super::AppState;
use crate::config::Config;
use crate::gateway::{McpServerConfig, McpTransport};
use crate::tools::{ToolCatalogEntry, ToolSource};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Serializes read-modify-write cycles on config.toml.
static CONFIG_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long the "Test connection" probe may take end to end.
const MCP_TEST_TIMEOUT: Duration = Duration::from_secs(15);

const MAX_NAME_LEN: usize = 64;

/// A handler error: status + message, rendered as `{"error": ...}`.
#[derive(Debug)]
pub struct ApiErr {
    status: StatusCode,
    message: String,
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> ApiErr {
    ApiErr {
        status,
        message: message.into(),
    }
}

fn require_master(state: &AppState, headers: &HeaderMap) -> Result<(), ApiErr> {
    match super::auth::check_master(state.auth.as_ref(), headers) {
        Ok(()) => Ok(()),
        Err(super::auth::MasterDenied::NoAuthState) => Err(error(
            StatusCode::UNAUTHORIZED,
            super::auth::MISSING_AUTH_STATE_ERROR,
        )),
        Err(super::auth::MasterDenied::NotMaster) => Err(error(
            StatusCode::FORBIDDEN,
            "forbidden: master token required",
        )),
    }
}

fn load(state: &AppState) -> Result<Config, ApiErr> {
    state.reload_config().map_err(|e| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to load config: {e}"),
        )
    })
}

/// Load config, apply `f`, write it back, and refresh the tool policy.
async fn mutate<T>(
    state: &AppState,
    f: impl FnOnce(&mut Config) -> Result<T, ApiErr>,
) -> Result<(T, Config), ApiErr> {
    let _guard = CONFIG_WRITE.lock().await;
    let mut config = load(state)?;
    let out = f(&mut config)?;
    state.persist_config(&config).map_err(|e| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save config: {e}"),
        )
    })?;
    // Tool policy, hook plugins and the live MCP pool follow the new config.
    state.apply_runtime(&config).await;
    Ok((out, config))
}

#[derive(Debug, Deserialize)]
pub struct EnabledBody {
    pub enabled: bool,
}

// ── Tools ────────────────────────────────────────────────────────────────

/// Hook plugins found in the hook dirs (the same scan `serve` publishes
/// to the tool registry, so the list shows what is on disk right now).
fn disk_plugins() -> Vec<crate::plugins::PluginTool> {
    let mut registry = crate::plugins::PluginRegistry::new();
    let _ = registry.load_from_disk();
    let mut plugins: Vec<_> = registry.list().into_iter().cloned().collect();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    plugins
}

fn full_catalog(state: &AppState) -> Vec<ToolCatalogEntry> {
    let mut entries = crate::tools::tool_catalog();
    // Live MCP tools straight from the pool (the process-wide registry
    // holds the same ones under `serve`, but not in embedded hosts).
    for t in state.mcp.exposed_tools() {
        if !entries.iter().any(|e| e.name == t.exposed_name) {
            entries.push(ToolCatalogEntry {
                name: t.exposed_name,
                description: format!(
                    "{} [via MCP server: {}]",
                    t.tool.description.as_deref().unwrap_or("MCP tool"),
                    t.server
                ),
                source: ToolSource::Mcp,
                key: Some(t.key),
            });
        }
    }
    for p in disk_plugins() {
        if !entries.iter().any(|e| e.name == p.name) {
            let key = Some(crate::tools::plugin_key(&p.name));
            entries.push(ToolCatalogEntry {
                name: p.name,
                description: p.description,
                source: ToolSource::Plugin,
                key,
            });
        }
    }
    entries
}

fn tool_enabled(config: &Config, entry: &ToolCatalogEntry) -> bool {
    let listed = |list: &[String]| {
        list.iter()
            .any(|n| n == &entry.name || entry.key.as_deref() == Some(n.as_str()))
    };
    match entry.source {
        ToolSource::Plugin => {
            !config.plugins_disabled.iter().any(|n| n == &entry.name)
                && !listed(&config.tools_disabled)
        }
        _ => !listed(&config.tools_disabled),
    }
}

fn tool_json(config: &Config, entry: &ToolCatalogEntry) -> Value {
    json!({
        "name": entry.name,
        "description": entry.description,
        "source": entry.source,
        "key": entry.key,
        "enabled": tool_enabled(config, entry),
    })
}

fn catalog_json(state: &AppState, config: &Config) -> Value {
    let entries = full_catalog(state);
    let tools: Vec<Value> = entries.iter().map(|e| tool_json(config, e)).collect();
    let enabled = entries.iter().filter(|e| tool_enabled(config, e)).count();
    json!({
        "tools": tools,
        "count": entries.len(),
        "enabled": enabled,
    })
}

/// GET /api/v1/tools/catalog — every tool, its source and whether it is on.
pub async fn tool_catalog(State(state): State<AppState>) -> Response {
    match load(&state) {
        Ok(config) => Json(catalog_json(&state, &config)).into_response(),
        Err(r) => r.into_response(),
    }
}

/// PUT /api/v1/tools/:name — `{enabled}`. Plugins toggle `plugins_disabled`,
/// everything else `tools_disabled`.
pub async fn set_tool_enabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let Some(entry) = full_catalog(&state).into_iter().find(|e| e.name == name) else {
        return error(StatusCode::NOT_FOUND, format!("Unknown tool '{name}'")).into_response();
    };
    let result = mutate(&state, |config| {
        if entry.source == ToolSource::Plugin {
            crate::tools::set_name_enabled(&mut config.plugins_disabled, &name, body.enabled);
            if body.enabled {
                crate::tools::set_name_enabled(&mut config.tools_disabled, &name, true);
            }
        } else {
            // MCP tools are keyed `mcp:<server>:<tool>`; the rest by name.
            let key = entry.key.as_deref().unwrap_or(&name);
            crate::tools::set_name_enabled(&mut config.tools_disabled, key, body.enabled);
        }
        Ok(())
    })
    .await;
    match result {
        Ok(((), config)) => Json(tool_json(&config, &entry)).into_response(),
        Err(r) => r.into_response(),
    }
}

// ── Plugins ──────────────────────────────────────────────────────────────

fn hook_dirs() -> Vec<String> {
    let mut dirs_out = Vec::new();
    if let Some(d) = crate::paths::config_dir() {
        dirs_out.push(d.join("hooks").display().to_string());
    }
    let local = std::env::current_dir()
        .map(|cwd| cwd.join(".openshield").join("hooks"))
        .unwrap_or_else(|_| std::path::PathBuf::from(".openshield/hooks"));
    dirs_out.push(local.display().to_string());
    dirs_out
}

fn plugins_json(config: &Config) -> Value {
    let plugins: Vec<Value> = disk_plugins()
        .into_iter()
        .map(|p| {
            let enabled = !config.plugins_disabled.iter().any(|n| n == &p.name);
            json!({
                "name": p.name,
                "description": p.description,
                "path": p.path.display().to_string(),
                "interpreter": p.interpreter,
                "enabled": enabled,
            })
        })
        .collect();
    json!({ "plugins": plugins, "dirs": hook_dirs() })
}

/// GET /api/v1/plugins — hook plugins found on disk.
pub async fn list_plugins(State(state): State<AppState>) -> Response {
    match load(&state) {
        Ok(config) => Json(plugins_json(&config)).into_response(),
        Err(r) => r.into_response(),
    }
}

/// PUT /api/v1/plugins/:name — `{enabled}`.
pub async fn set_plugin_enabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    if !disk_plugins().iter().any(|p| p.name == name) {
        return error(StatusCode::NOT_FOUND, format!("Unknown plugin '{name}'")).into_response();
    }
    match mutate(&state, |config| {
        crate::tools::set_name_enabled(&mut config.plugins_disabled, &name, body.enabled);
        Ok(())
    })
    .await
    {
        Ok(((), config)) => Json(plugins_json(&config)).into_response(),
        Err(r) => r.into_response(),
    }
}

// ── MCP servers ──────────────────────────────────────────────────────────

fn sorted_keys(map: &HashMap<String, String>) -> Vec<String> {
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

/// Public view of one server. Env and header VALUES are never returned.
pub fn server_view(server: &McpServerConfig) -> Value {
    match &server.transport {
        McpTransport::Stdio { command, args, env } => json!({
            "name": server.name,
            "enabled": server.enabled,
            "transport": "stdio",
            "command": command,
            "args": args,
            "env_keys": sorted_keys(env),
        }),
        McpTransport::Sse { url, headers } => json!({
            "name": server.name,
            "enabled": server.enabled,
            "transport": "sse",
            "url": url,
            "header_keys": sorted_keys(headers),
        }),
    }
}

/// Live connection state of one configured server, as the pool sees it.
/// `disabled`: switched off (server or master). `stopped`: should be
/// running but this host keeps no pool. Otherwise `connecting`,
/// `connected` or `error` straight from the pool.
fn live_status(state: &AppState, config: &Config, server: &McpServerConfig) -> Value {
    let idle = |label: &str| {
        json!({
            "state": label,
            "error": null,
            "tool_count": 0,
            "attempts": 0,
            "since_ms": null,
            "next_retry_ms": null,
        })
    };
    if !config.gateway.mcp.enabled || !server.enabled {
        return idle("disabled");
    }
    match state.mcp.status(&server.name) {
        Some(s) => json!(s),
        None => idle("stopped"),
    }
}

/// Tools a connected server offers, each with its own on/off switch.
fn live_tools(state: &AppState, config: &Config, server: &McpServerConfig) -> Vec<Value> {
    state
        .mcp
        .exposed_tools()
        .into_iter()
        .filter(|t| t.server == server.name)
        .map(|t| {
            let enabled = !config.tools_disabled.iter().any(|k| k == &t.key);
            json!({
                "name": t.tool.name,
                "exposed_name": t.exposed_name,
                "description": t.tool.description,
                "enabled": enabled,
                "key": t.key,
            })
        })
        .collect()
}

/// Config view of a server plus its live status and tools.
fn server_json(state: &AppState, config: &Config, server: &McpServerConfig) -> Value {
    let mut view = server_view(server);
    view["status"] = live_status(state, config, server);
    view["tools"] = Value::Array(live_tools(state, config, server));
    view
}

fn mcp_json(state: &AppState, config: &Config) -> Value {
    let servers: Vec<Value> = config
        .gateway
        .mcp
        .servers
        .iter()
        .map(|s| server_json(state, config, s))
        .collect();
    json!({
        "enabled": config.gateway.mcp.enabled,
        // False when this host keeps no live pool (statuses read "stopped").
        "live": state.mcp.is_active(),
        "servers": servers,
    })
}

/// Drop `mcp:<server>:*` switches (the server is gone).
fn forget_server_tools(config: &mut Config, server: &str) {
    config
        .tools_disabled
        .retain(|k| crate::tools::parse_mcp_tool_key(k).is_none_or(|(s, _)| s != server));
}

/// Carry `mcp:<old>:*` switches over to a renamed server.
fn rename_server_tools(config: &mut Config, old: &str, new: &str) {
    for key in config.tools_disabled.iter_mut() {
        if let Some((server, tool)) = crate::tools::parse_mcp_tool_key(key)
            && server == old
        {
            *key = crate::tools::mcp_tool_key(new, tool);
        }
    }
    config.tools_disabled.sort();
    config.tools_disabled.dedup();
}

/// Body for creating or editing an MCP server. On edit, a `null` env or
/// header value keeps the value already saved under that key; keys left
/// out are removed.
#[derive(Debug, Deserialize)]
pub struct McpServerBody {
    pub name: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    pub transport: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, Option<String>>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, Option<String>>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn valid_header_name(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Merge submitted values with saved ones (`None` = keep saved).
fn merge_values(
    submitted: &HashMap<String, Option<String>>,
    saved: Option<&HashMap<String, String>>,
    what: &str,
    key_ok: fn(&str) -> bool,
) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    for (key, value) in submitted {
        let key = key.trim();
        if !key_ok(key) {
            return Err(format!("Invalid {what} name '{key}'"));
        }
        let value = match value {
            Some(v) => v.clone(),
            None => saved
                .and_then(|m| m.get(key))
                .cloned()
                .ok_or_else(|| format!("{what} '{key}' has no saved value; enter one"))?,
        };
        if value.contains('\0') || value.contains('\n') || value.contains('\r') {
            return Err(format!("{what} '{key}' contains a control character"));
        }
        out.insert(key.to_string(), value);
    }
    Ok(out)
}

/// Validate a submitted server and turn it into config, reusing secret
/// values from `existing` where the body sent `null`.
pub fn build_server(
    body: &McpServerBody,
    existing: Option<&McpServerConfig>,
) -> Result<McpServerConfig, String> {
    let name = body.name.trim();
    if !valid_name(name) {
        return Err(format!(
            "Server name must be 1-{MAX_NAME_LEN} letters, digits, '-', '_' or '.'"
        ));
    }
    let transport = match body.transport.trim() {
        "stdio" => {
            let command = body.command.trim();
            if command.is_empty() {
                return Err("A stdio server needs a command".to_string());
            }
            if command.contains('\0') || body.args.iter().any(|a| a.contains('\0')) {
                return Err("Command and args may not contain NUL bytes".to_string());
            }
            let saved = match existing.map(|e| &e.transport) {
                Some(McpTransport::Stdio { env, .. }) => Some(env),
                _ => None,
            };
            McpTransport::Stdio {
                command: command.to_string(),
                args: body.args.clone(),
                env: merge_values(&body.env, saved, "Env var", valid_env_key)?,
            }
        }
        "sse" => {
            let url = body.url.trim();
            let parsed = reqwest::Url::parse(url).map_err(|_| format!("Invalid URL '{url}'"))?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err("An SSE server URL must be http:// or https://".to_string());
            }
            let saved = match existing.map(|e| &e.transport) {
                Some(McpTransport::Sse { headers, .. }) => Some(headers),
                _ => None,
            };
            McpTransport::Sse {
                url: url.to_string(),
                headers: merge_values(&body.headers, saved, "Header", valid_header_name)?,
            }
        }
        other => return Err(format!("Unknown transport '{other}' (use stdio or sse)")),
    };
    Ok(McpServerConfig {
        name: name.to_string(),
        enabled: body
            .enabled
            .unwrap_or_else(|| existing.map(|e| e.enabled).unwrap_or(true)),
        transport,
    })
}

/// GET /api/v1/mcp — master switch + servers.
pub async fn get_mcp(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    match load(&state) {
        Ok(config) => Json(mcp_json(&state, &config)).into_response(),
        Err(r) => r.into_response(),
    }
}

/// PUT /api/v1/mcp — `{enabled}` master switch (`[gateway.mcp] enabled`).
pub async fn set_mcp_enabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<EnabledBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    match mutate(&state, |config| {
        config.gateway.mcp.enabled = body.enabled;
        Ok(())
    })
    .await
    {
        Ok(((), config)) => Json(mcp_json(&state, &config)).into_response(),
        Err(r) => r.into_response(),
    }
}

/// POST /api/v1/mcp/servers — add a server.
pub async fn create_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<McpServerBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let result = mutate(&state, |config| {
        let server = build_server(&body, None).map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
        if config
            .gateway
            .mcp
            .servers
            .iter()
            .any(|s| s.name == server.name)
        {
            return Err(error(
                StatusCode::CONFLICT,
                format!("An MCP server named '{}' already exists", server.name),
            ));
        }
        let name = server.name.clone();
        config.gateway.mcp.servers.push(server);
        Ok(name)
    })
    .await;
    match result {
        Ok((name, config)) => match config.gateway.mcp.servers.iter().find(|s| s.name == name) {
            Some(server) => (
                StatusCode::CREATED,
                Json(server_json(&state, &config, server)),
            )
                .into_response(),
            None => StatusCode::CREATED.into_response(),
        },
        Err(r) => r.into_response(),
    }
}

/// PUT /api/v1/mcp/servers/:name — edit (and optionally rename) a server.
pub async fn update_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<McpServerBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let result = mutate(&state, |config| {
        let servers = &mut config.gateway.mcp.servers;
        let Some(idx) = servers.iter().position(|s| s.name == name) else {
            return Err(error(
                StatusCode::NOT_FOUND,
                format!("Unknown MCP server '{name}'"),
            ));
        };
        let server = build_server(&body, Some(&servers[idx]))
            .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
        if server.name != name && servers.iter().any(|s| s.name == server.name) {
            return Err(error(
                StatusCode::CONFLICT,
                format!("An MCP server named '{}' already exists", server.name),
            ));
        }
        let new_name = server.name.clone();
        servers[idx] = server;
        if new_name != name {
            rename_server_tools(config, &name, &new_name);
        }
        Ok(new_name)
    })
    .await;
    match result {
        Ok((new_name, config)) => {
            match config
                .gateway
                .mcp
                .servers
                .iter()
                .find(|s| s.name == new_name)
            {
                Some(server) => Json(server_json(&state, &config, server)).into_response(),
                None => StatusCode::OK.into_response(),
            }
        }
        Err(r) => r.into_response(),
    }
}

/// DELETE /api/v1/mcp/servers/:name — remove a server from config.
pub async fn delete_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let result = mutate(&state, |config| {
        let before = config.gateway.mcp.servers.len();
        config.gateway.mcp.servers.retain(|s| s.name != name);
        if config.gateway.mcp.servers.len() == before {
            return Err(error(
                StatusCode::NOT_FOUND,
                format!("Unknown MCP server '{name}'"),
            ));
        }
        forget_server_tools(config, &name);
        Ok(())
    })
    .await;
    match result {
        Ok(((), _)) => Json(json!({ "deleted": name })).into_response(),
        Err(r) => r.into_response(),
    }
}

/// PUT /api/v1/mcp/servers/:name/tools/:tool — `{enabled}`. Writes
/// `mcp:<server>:<tool>` to `tools_disabled`; a disabled tool is hidden from
/// the model and refuses to run, while the server stays connected.
pub async fn set_mcp_tool_enabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((server, tool)): Path<(String, String)>,
    Json(body): Json<EnabledBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    if tool.is_empty() || tool.len() > 256 || tool.chars().any(char::is_control) {
        return error(StatusCode::BAD_REQUEST, "Invalid tool name").into_response();
    }
    let known: Vec<String> = state
        .mcp
        .tools(&server)
        .into_iter()
        .map(|t| t.name)
        .collect();
    let key = crate::tools::mcp_tool_key(&server, &tool);
    let result = mutate(&state, |config| {
        if !config.gateway.mcp.servers.iter().any(|s| s.name == server) {
            return Err(error(
                StatusCode::NOT_FOUND,
                format!("Unknown MCP server '{server}'"),
            ));
        }
        let already_off = config.tools_disabled.iter().any(|k| k == &key);
        // Switching a tool off needs a tool the server really offers;
        // switching one back on is always allowed so stale entries can go.
        if !body.enabled && !already_off && !known.iter().any(|t| t == &tool) {
            return Err(error(
                StatusCode::NOT_FOUND,
                format!("MCP server '{server}' has no connected tool '{tool}'"),
            ));
        }
        crate::tools::set_name_enabled(&mut config.tools_disabled, &key, body.enabled);
        Ok(())
    })
    .await;
    match result {
        Ok(((), config)) => match config.gateway.mcp.servers.iter().find(|s| s.name == server) {
            Some(s) => Json(server_json(&state, &config, s)).into_response(),
            None => StatusCode::OK.into_response(),
        },
        Err(r) => r.into_response(),
    }
}

/// Connect, handshake, list tools, disconnect.
async fn probe(server: &McpServerConfig) -> anyhow::Result<Vec<crate::mcp::protocol::McpTool>> {
    let mut conn = crate::mcp::McpConnection::connect(server).await?;
    let tools = if conn.supports_tools() {
        conn.discover_tools().await
    } else {
        Ok(Vec::new())
    };
    let _ = conn.close().await;
    tools
}

/// POST /api/v1/mcp/servers/:name/test — live connection check. Always 200
/// once the server is found; `ok` and `error` carry the outcome.
pub async fn test_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let config = match load(&state) {
        Ok(c) => c,
        Err(r) => return r.into_response(),
    };
    let Some(server) = config
        .gateway
        .mcp
        .servers
        .iter()
        .find(|s| s.name == name)
        .cloned()
    else {
        return error(
            StatusCode::NOT_FOUND,
            format!("Unknown MCP server '{name}'"),
        )
        .into_response();
    };
    let started = Instant::now();
    let outcome = tokio::time::timeout(MCP_TEST_TIMEOUT, probe(&server)).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let body = match outcome {
        Ok(Ok(tools)) => {
            let tools: Vec<Value> = tools
                .iter()
                .map(|t| json!({ "name": t.name, "description": t.description }))
                .collect();
            json!({
                "name": name,
                "ok": true,
                "tool_count": tools.len(),
                "tools": tools,
                "elapsed_ms": elapsed_ms,
            })
        }
        Ok(Err(e)) => json!({
            "name": name,
            "ok": false,
            "error": format!("{e:#}"),
            "tools": [],
            "tool_count": 0,
            "elapsed_ms": elapsed_ms,
        }),
        Err(_) => json!({
            "name": name,
            "ok": false,
            "error": format!("Timed out after {}s", MCP_TEST_TIMEOUT.as_secs()),
            "tools": [],
            "tool_count": 0,
            "elapsed_ms": elapsed_ms,
        }),
    };
    Json(body).into_response()
}

// ── Agents ───────────────────────────────────────────────────────────────

fn agents_json(config: &Config) -> Value {
    let mut registry = crate::agent::persona::PersonaRegistry::new(&config.agent);
    let default_id = registry.active().id.clone();
    if let Some(id) = config.agent_persona.as_deref() {
        let _ = registry.switch_to(id);
    }
    let active_id = registry.active().id.clone();
    let personas: Vec<Value> = registry
        .list()
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "display_name": p.display_name,
                "emoji": p.emoji,
                "tagline": p.tagline,
                "soul": p.soul,
                "voice": p.voice.to_string(),
                "is_default": p.is_default,
                "active": p.id == active_id,
            })
        })
        .collect();
    json!({
        "active": active_id,
        "default": default_id,
        "personas": personas,
        "swarm": {
            "enabled": config.swarm.enabled,
            "roles": config.swarm.roles,
            "max_agents": config.swarm.max_agents,
        },
    })
}

/// GET /api/v1/agents — personas and which one new turns use.
pub async fn list_agents(State(state): State<AppState>) -> Response {
    match load(&state) {
        Ok(config) => Json(agents_json(&config)).into_response(),
        Err(r) => r.into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct ActiveAgentBody {
    #[serde(default)]
    pub id: Option<String>,
}

/// PUT /api/v1/agents/active — `{id}`; `null` or the default persona clears
/// the selection so the configured `[agent]` identity is used.
pub async fn set_active_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ActiveAgentBody>,
) -> Response {
    if let Err(r) = require_master(&state, &headers) {
        return r.into_response();
    }
    let result = mutate(&state, |config| {
        let wanted = body.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        config.agent_persona = match wanted {
            None => None,
            Some(id) => {
                let mut registry = crate::agent::persona::PersonaRegistry::new(&config.agent);
                let Some(persona) = registry.switch_to(id) else {
                    return Err(error(
                        StatusCode::NOT_FOUND,
                        format!("Unknown agent persona '{id}'"),
                    ));
                };
                if persona.is_default {
                    None
                } else {
                    Some(persona.id.clone())
                }
            }
        };
        Ok(())
    })
    .await;
    match result {
        Ok(((), config)) => Json(agents_json(&config)).into_response(),
        Err(r) => r.into_response(),
    }
}

#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod tests;
