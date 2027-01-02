//! Managed pool of live MCP server connections.
//!
//! `openshield serve` is long-running, so it keeps every enabled MCP server
//! connected instead of probing on demand. One supervisor task per server
//! connects (handshake + `tools/list`), watches the link with a periodic
//! `tools/list` (or `ping`), and reconnects with exponential backoff when
//! the process dies, the stream stalls, or the connect fails. [McpPool::sync]
//! reconciles the pool with `config.toml`: new servers start, removed or
//! edited ones stop, and unchanged ones are left alone.
//!
//! Live status (connecting / connected / error, tool count, last error) is
//! read straight from the pool by `GET /api/v1/mcp`.

use super::McpConnection;
use super::protocol::{CallToolResult, McpTool};
use crate::config::Config;
use crate::gateway::{McpServerConfig, McpTransport};
use crate::tools::Tool;
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Timing knobs. Tests shrink them; `serve` uses the defaults.
#[derive(Debug, Clone)]
pub struct PoolOptions {
    /// Handshake + first `tools/list` must finish within this.
    pub connect_timeout: Duration,
    /// A health check on a live connection.
    pub request_timeout: Duration,
    /// One tool call. Tools may work for minutes (a build, a browser).
    pub call_timeout: Duration,
    /// How often a healthy connection is checked (and its tools refreshed).
    pub health_interval: Duration,
    /// First reconnect delay; doubles per consecutive failure.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// A connection that stayed up this long resets the failure count.
    pub stable_after: Duration,
    /// Publish connected servers' tools into the process-wide tool
    /// registry. On for `serve`; off in unit tests so parallel tests never
    /// see each other's tools.
    pub register_global: bool,
}

impl Default for PoolOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(20),
            request_timeout: Duration::from_secs(60),
            call_timeout: Duration::from_secs(600),
            health_interval: Duration::from_secs(20),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            stable_after: Duration::from_secs(30),
            register_global: true,
        }
    }
}

/// Delay before reconnect attempt number `failures` (1 = first retry).
pub fn backoff_delay(failures: u32, initial: Duration, max: Duration) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    initial.saturating_mul(1u32 << shift).min(max)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Connecting,
    Connected,
    Error,
}

/// Live status of one pooled server.
#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub state: ServerState,
    /// Last failure, kept while reconnecting.
    pub error: Option<String>,
    pub tool_count: usize,
    /// Consecutive failed attempts since the last stable connection.
    pub attempts: u32,
    /// Unix ms of the last state change.
    pub since_ms: u64,
    /// Unix ms of the next reconnect attempt (state `error` only).
    pub next_retry_ms: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct Shared {
    status: RwLock<ServerStatus>,
    tools: RwLock<Vec<McpTool>>,
    conn: tokio::sync::Mutex<Option<McpConnection>>,
    /// Poked when a call saw the link die, so the supervisor reconnects now
    /// instead of at the next health tick.
    broken: Notify,
}

impl Shared {
    fn new() -> Self {
        Self {
            status: RwLock::new(ServerStatus {
                state: ServerState::Connecting,
                error: None,
                tool_count: 0,
                attempts: 0,
                since_ms: now_ms(),
                next_retry_ms: None,
            }),
            tools: RwLock::new(Vec::new()),
            conn: tokio::sync::Mutex::new(None),
            broken: Notify::new(),
        }
    }

    fn set(&self, f: impl FnOnce(&mut ServerStatus)) {
        if let Ok(mut s) = self.status.write() {
            f(&mut s);
            s.since_ms = now_ms();
        }
    }

    fn status(&self) -> ServerStatus {
        self.status
            .read()
            .map(|s| s.clone())
            .unwrap_or(ServerStatus {
                state: ServerState::Error,
                error: Some("status unavailable".into()),
                tool_count: 0,
                attempts: 0,
                since_ms: 0,
                next_retry_ms: None,
            })
    }

    fn tools(&self) -> Vec<McpTool> {
        self.tools.read().map(|t| t.clone()).unwrap_or_default()
    }

    /// Store a fresh tool list. Returns true when it changed.
    fn set_tools(&self, tools: Vec<McpTool>) -> bool {
        let Ok(mut guard) = self.tools.write() else {
            return false;
        };
        let same = guard.len() == tools.len()
            && guard.iter().zip(&tools).all(|(a, b)| {
                a.name == b.name
                    && a.description == b.description
                    && a.input_schema == b.input_schema
            });
        if same {
            return false;
        }
        *guard = tools;
        true
    }
}

struct Entry {
    fingerprint: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

struct Inner {
    opts: PoolOptions,
    active: AtomicBool,
    entries: Mutex<HashMap<String, Entry>>,
    sync_lock: tokio::sync::Mutex<()>,
    handle: Mutex<Option<tokio::runtime::Handle>>,
    /// Front ends using this pool (see [McpPool::acquire]). Tokio mutex:
    /// it is held across the awaits that start or stop the servers.
    users: tokio::sync::Mutex<usize>,
}

/// Cheap to clone; all clones share one pool.
#[derive(Clone)]
pub struct McpPool {
    inner: Arc<Inner>,
}

/// A connected server's tool as the model sees it.
#[derive(Debug, Clone)]
pub struct ExposedTool {
    pub server: String,
    pub tool: McpTool,
    /// Name offered to the model: the tool's own name, or `<server>__<tool>`
    /// when that would shadow a built-in or another server's tool.
    pub exposed_name: String,
    /// Deny-list key (`mcp:<server>:<tool>`).
    pub key: String,
}

/// Providers take tool names of letters, digits, `_` and `-` (64 at most) and
/// refuse the whole request otherwise; MCP also allows `.` and `/`.
pub fn model_safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

/// The name `tool` of `server` gets in front of the model: its own, with the
/// server in front when that is in use, and a number behind it when even that
/// is (`a.b` and `a/b` of one server look the same). Adds it to `taken`.
pub fn exposed_name(server: &str, tool: &str, taken: &mut HashSet<String>) -> String {
    let mut name = model_safe_name(tool);
    if name.is_empty() || taken.contains(&name) {
        name = model_safe_name(&format!("{server}__{tool}"));
    }
    let base = name.clone();
    let mut number = 2;
    while !taken.insert(name.clone()) {
        let suffix = format!("_{number}");
        name = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
        number += 1;
    }
    name
}

impl Default for McpPool {
    fn default() -> Self {
        Self::new(PoolOptions::default())
    }
}

impl McpPool {
    pub fn new(opts: PoolOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                opts,
                active: AtomicBool::new(false),
                entries: Mutex::new(HashMap::new()),
                sync_lock: tokio::sync::Mutex::new(()),
                handle: Mutex::new(None),
                users: tokio::sync::Mutex::new(0),
            }),
        }
    }

    /// Turn the pool on and connect everything `config` enables. Until this
    /// is called [McpPool::sync] does nothing, so embedders and tests that
    /// never start a pool never spawn MCP servers.
    pub async fn start(&self, config: &Config) {
        self.inner.active.store(true, Ordering::SeqCst);
        self.sync(config).await;
    }

    /// Claim this pool for one front end (TUI, `serve`, headless, chat,
    /// agent). Starts it on the first claim; later claims just re-sync with
    /// `config`. Pair with [McpPool::release], which stops the pool when the
    /// last claim is gone. Front ends in the same process therefore share
    /// one set of connections.
    pub async fn acquire(&self, config: &Config) {
        let mut users = self.inner.users.lock().await;
        if *users == 0 || !self.is_active() {
            self.start(config).await;
        } else {
            self.sync(config).await;
        }
        *users += 1;
    }

    /// Give back a claim taken with [McpPool::acquire]. Stops every server
    /// when it was the last one.
    pub async fn release(&self) {
        let mut users = self.inner.users.lock().await;
        *users = users.saturating_sub(1);
        if *users == 0 {
            self.shutdown().await;
        }
    }

    /// True once [McpPool::start] ran (and [McpPool::shutdown] has not).
    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Reconcile the pool with `config`: servers that are enabled (master
    /// switch and per-server) and unchanged keep their connection, changed
    /// ones restart, everything else stops. Returns quickly; connecting
    /// happens in the background.
    pub async fn sync(&self, config: &Config) {
        if !self.is_active() {
            return;
        }
        let _serial = self.inner.sync_lock.lock().await;
        if let Ok(mut h) = self.inner.handle.lock() {
            *h = Some(tokio::runtime::Handle::current());
        }
        let desired: Vec<&McpServerConfig> = if config.gateway.mcp.enabled {
            config
                .gateway
                .mcp
                .servers
                .iter()
                .filter(|s| s.enabled)
                .collect()
        } else {
            Vec::new()
        };
        let wanted: HashMap<&str, String> = desired
            .iter()
            .map(|s| (s.name.as_str(), fingerprint(s)))
            .collect();

        let mut retired: Vec<Arc<Shared>> = Vec::new();
        {
            let Ok(mut entries) = self.inner.entries.lock() else {
                return;
            };
            let names: Vec<String> = entries.keys().cloned().collect();
            for name in names {
                let keep = wanted
                    .get(name.as_str())
                    .is_some_and(|fp| entries.get(&name).is_some_and(|e| &e.fingerprint == fp));
                if !keep && let Some(entry) = entries.remove(&name) {
                    entry.task.abort();
                    retired.push(entry.shared);
                }
            }
            for server in desired {
                if entries.contains_key(&server.name) {
                    continue;
                }
                let shared = Arc::new(Shared::new());
                let task = tokio::spawn(supervise(
                    Arc::clone(&shared),
                    server.clone(),
                    Arc::downgrade(&self.inner),
                ));
                entries.insert(
                    server.name.clone(),
                    Entry {
                        fingerprint: wanted[server.name.as_str()].clone(),
                        shared,
                        task,
                    },
                );
            }
        }
        for shared in retired {
            close_shared(&shared).await;
        }
        self.register_tools();
    }

    /// Stop every connection and deactivate the pool.
    pub async fn shutdown(&self) {
        self.inner.active.store(false, Ordering::SeqCst);
        let _serial = self.inner.sync_lock.lock().await;
        let retired: Vec<Arc<Shared>> = match self.inner.entries.lock() {
            Ok(mut entries) => entries
                .drain()
                .map(|(_, e)| {
                    e.task.abort();
                    e.shared
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        for shared in retired {
            close_shared(&shared).await;
        }
        self.register_tools();
    }

    fn shared(&self, name: &str) -> Option<Arc<Shared>> {
        self.inner
            .entries
            .lock()
            .ok()?
            .get(name)
            .map(|e| Arc::clone(&e.shared))
    }

    /// Live status, or None when the pool is not managing `name` (disabled,
    /// not configured, or the pool is inactive).
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub fn status(&self, name: &str) -> Option<ServerStatus> {
        self.shared(name).map(|s| s.status())
    }

    /// Live status of every managed server, sorted by name.
    pub fn statuses(&self) -> Vec<(String, ServerStatus)> {
        let mut rows: Vec<(String, ServerStatus)> = match self.inner.entries.lock() {
            Ok(entries) => entries
                .iter()
                .map(|(n, e)| (n.clone(), e.shared.status()))
                .collect(),
            Err(_) => Vec::new(),
        };
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Tools reported by a connected server (empty unless connected).
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub fn tools(&self, name: &str) -> Vec<McpTool> {
        match self.shared(name) {
            Some(s) if s.status().state == ServerState::Connected => s.tools(),
            _ => Vec::new(),
        }
    }

    /// Tools of every connected server with the names the model sees.
    pub fn exposed_tools(&self) -> Vec<ExposedTool> {
        let mut servers: Vec<(String, Arc<Shared>)> = match self.inner.entries.lock() {
            Ok(entries) => entries
                .iter()
                .map(|(n, e)| (n.clone(), Arc::clone(&e.shared)))
                .collect(),
            Err(_) => return Vec::new(),
        };
        servers.sort_by(|a, b| a.0.cmp(&b.0));
        let mut taken: HashSet<String> = crate::tools::builtin_tool_names().into_iter().collect();
        let mut out = Vec::new();
        for (server, shared) in servers {
            if shared.status().state != ServerState::Connected {
                continue;
            }
            for tool in shared.tools() {
                let exposed_name = exposed_name(&server, &tool.name, &mut taken);
                out.push(ExposedTool {
                    key: crate::tools::mcp_tool_key(&server, &tool.name),
                    server: server.clone(),
                    exposed_name,
                    tool,
                });
            }
        }
        out
    }

    /// Call `tool` on `server`. Fails fast when the server is not connected.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<CallToolResult> {
        let shared = self
            .shared(server)
            .ok_or_else(|| anyhow::anyhow!("MCP server '{server}' is not running"))?;
        let status = shared.status();
        if status.state != ServerState::Connected {
            anyhow::bail!(
                "MCP server '{server}' is not connected ({}){}",
                match status.state {
                    ServerState::Connecting => "connecting",
                    _ => "reconnecting",
                },
                status.error.map(|e| format!(": {e}")).unwrap_or_default()
            );
        }
        let mut guard = shared.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("MCP server '{server}' is not connected"))?;
        let outcome = tokio::time::timeout(
            self.inner.opts.call_timeout,
            conn.call_tool(tool, arguments),
        )
        .await;
        match outcome {
            Ok(result) => {
                if !conn.is_connected() {
                    shared.broken.notify_one();
                }
                result
            }
            Err(_) => {
                conn.mark_broken();
                shared.broken.notify_one();
                anyhow::bail!(
                    "MCP server '{server}' did not answer within {}s",
                    self.inner.opts.call_timeout.as_secs()
                )
            }
        }
    }

    /// Publish connected servers' tools to the process-wide tool registry.
    fn register_tools(&self) {
        if !self.inner.opts.register_global {
            return;
        }
        let handle = self.inner.handle.lock().ok().and_then(|h| h.clone());
        let Some(handle) = handle else { return };
        crate::tools::register_mcp_tools(self.make_tools(handle));
    }

    /// Tool adapters for every connected server's tools.
    fn make_tools(&self, handle: tokio::runtime::Handle) -> Vec<Arc<dyn Tool>> {
        self.exposed_tools()
            .into_iter()
            .map(|t| {
                let description = format!(
                    "{} [via MCP server: {}]",
                    t.tool.description.as_deref().unwrap_or("MCP tool"),
                    t.server
                );
                Arc::new(PoolTool {
                    exposed_name: t.exposed_name,
                    description,
                    server: t.server,
                    tool_name: t.tool.name,
                    key: t.key,
                    input_schema: t.tool.input_schema,
                    pool: Arc::downgrade(&self.inner),
                    handle: handle.clone(),
                }) as Arc<dyn Tool>
            })
            .collect()
    }
}

/// A pooled MCP tool as an OpenShield [Tool]. `execute` is synchronous (the
/// tool trait is), so it hands the call to the pool's runtime and waits on
/// a channel; callers already run tools inside `spawn_blocking`.
struct PoolTool {
    exposed_name: String,
    description: String,
    server: String,
    tool_name: String,
    key: String,
    input_schema: Option<serde_json::Value>,
    pool: Weak<Inner>,
    handle: tokio::runtime::Handle,
}

impl Tool for PoolTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn policy_key(&self) -> Option<String> {
        Some(self.key.clone())
    }

    fn input_schema(&self) -> Option<serde_json::Value> {
        self.input_schema.clone()
    }

    fn execute(&self, args: &str) -> Result<String> {
        let arguments = crate::tools::mcp::parse_tool_arguments(args);
        let inner = self
            .pool
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("MCP pool is shut down"))?;
        let (server, tool) = (self.server.clone(), self.tool_name.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        self.handle.spawn(async move {
            let result = McpPool { inner }.call_tool(&server, &tool, arguments).await;
            let _ = tx.send(result);
        });
        let result = rx
            .recv()
            .map_err(|_| anyhow::anyhow!("MCP call was cancelled"))??;
        Ok(crate::tools::mcp::format_call_result(&result))
    }
}

fn fingerprint(server: &McpServerConfig) -> String {
    match &server.transport {
        McpTransport::Stdio { command, args, env } => {
            let mut env: Vec<_> = env.iter().collect();
            env.sort();
            format!("stdio|{}|{command}|{args:?}|{env:?}", server.name)
        }
        McpTransport::Sse { url, headers } => {
            let mut headers: Vec<_> = headers.iter().collect();
            headers.sort();
            format!("sse|{}|{url}|{headers:?}", server.name)
        }
    }
}

async fn close_shared(shared: &Shared) {
    let taken = shared.conn.lock().await.take();
    if let Some(mut conn) = taken {
        let _ = tokio::time::timeout(Duration::from_secs(3), conn.close()).await;
    }
}

/// Connect, handshake and list tools.
async fn open(server: &McpServerConfig) -> Result<(McpConnection, Vec<McpTool>)> {
    let mut conn = McpConnection::connect(server).await?;
    let tools = if conn.supports_tools() {
        conn.discover_tools().await?
    } else {
        Vec::new()
    };
    Ok((conn, tools))
}

async fn supervise(shared: Arc<Shared>, server: McpServerConfig, pool: Weak<Inner>) {
    let Some(opts) = pool.upgrade().map(|i| i.opts.clone()) else {
        return;
    };
    let republish = |pool: &Weak<Inner>| {
        if let Some(inner) = pool.upgrade() {
            McpPool { inner }.register_tools();
        }
    };
    let mut failures: u32 = 0;
    loop {
        shared.set(|s| {
            s.state = ServerState::Connecting;
            s.next_retry_ms = None;
        });

        let failure: String = match tokio::time::timeout(opts.connect_timeout, open(&server)).await
        {
            Ok(Ok((conn, tools))) => {
                info!(
                    "MCP server '{}' connected ({} tools)",
                    server.name,
                    tools.len()
                );
                *shared.conn.lock().await = Some(conn);
                shared.set_tools(tools.clone());
                shared.set(|s| {
                    s.state = ServerState::Connected;
                    s.error = None;
                    s.tool_count = tools.len();
                    s.attempts = failures;
                });
                republish(&pool);
                let up_since = Instant::now();
                let reason = monitor(&shared, &opts, &pool).await;
                warn!("MCP server '{}' lost: {reason}", server.name);
                close_shared(&shared).await;
                shared.set_tools(Vec::new());
                if up_since.elapsed() >= opts.stable_after {
                    failures = 0;
                }
                reason
            }
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => format!(
                "connect timed out after {}s",
                opts.connect_timeout.as_secs()
            ),
        };

        failures = failures.saturating_add(1);
        let delay = backoff_delay(failures, opts.initial_backoff, opts.max_backoff);
        shared.set(|s| {
            s.state = ServerState::Error;
            s.error = Some(failure.clone());
            s.tool_count = 0;
            s.attempts = failures;
            s.next_retry_ms = Some(now_ms() + delay.as_millis() as u64);
        });
        republish(&pool);
        if pool.upgrade().is_none() {
            return;
        }
        tokio::time::sleep(delay).await;
    }
}

/// Watch a live connection until it fails; returns why.
async fn monitor(shared: &Arc<Shared>, opts: &PoolOptions, pool: &Weak<Inner>) -> String {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(opts.health_interval) => {}
            _ = shared.broken.notified() => {
                return "connection lost during a call".to_string();
            }
        }
        let mut guard = shared.conn.lock().await;
        let Some(conn) = guard.as_mut() else {
            return "connection closed".to_string();
        };
        let check = async {
            if conn.supports_tools() {
                conn.discover_tools().await.map(Some)
            } else {
                conn.ping().await.map(|_| None)
            }
        };
        match tokio::time::timeout(opts.request_timeout, check).await {
            Ok(Ok(fresh)) => {
                if !conn.is_connected() {
                    return "connection lost".to_string();
                }
                if let Some(tools) = fresh {
                    let count = tools.len();
                    if shared.set_tools(tools) {
                        shared.set(|s| s.tool_count = count);
                        drop(guard);
                        if let Some(inner) = pool.upgrade() {
                            McpPool { inner }.register_tools();
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                if !conn.is_connected() {
                    return format!("{e:#}");
                }
                // A JSON-RPC error reply still proves the server is alive.
            }
            Err(_) => {
                conn.mark_broken();
                return format!(
                    "no answer to the health check within {}s",
                    opts.request_timeout.as_secs()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::McpGatewayConfig;
    use std::path::PathBuf;

    const FAKE_SERVER: &str = crate::mcp::FAKE_SERVER_SCRIPT;

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("openshield-pool-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("fake.py"), FAKE_SERVER).unwrap();
            Self { dir }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.path("log"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }

        fn server(&self, name: &str, enabled: bool) -> McpServerConfig {
            let mut env = HashMap::new();
            env.insert(
                "FAKE_LOG".to_string(),
                self.path("log").display().to_string(),
            );
            env.insert(
                "FAKE_DIE".to_string(),
                self.path("die").display().to_string(),
            );
            env.insert(
                "FAKE_TOOLS".to_string(),
                self.path("tools.json").display().to_string(),
            );
            McpServerConfig {
                name: name.to_string(),
                enabled,
                transport: McpTransport::Stdio {
                    command: "python3".to_string(),
                    args: vec![self.path("fake.py").display().to_string()],
                    env,
                },
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn config(servers: Vec<McpServerConfig>) -> Config {
        let mut config = Config::default();
        config.gateway.mcp = McpGatewayConfig {
            enabled: true,
            servers,
        };
        config
    }

    fn fast_pool() -> McpPool {
        McpPool::new(PoolOptions {
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
            call_timeout: Duration::from_secs(10),
            health_interval: Duration::from_millis(100),
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            stable_after: Duration::from_secs(30),
            register_global: false,
        })
    }

    async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    fn state_of(pool: &McpPool, name: &str) -> Option<ServerState> {
        pool.status(name).map(|s| s.state)
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let (i, m) = (Duration::from_secs(1), Duration::from_secs(60));
        let secs: Vec<u64> = (1..=9).map(|n| backoff_delay(n, i, m).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(backoff_delay(0, i, m), i);
        assert_eq!(backoff_delay(u32::MAX, i, m), m);
    }

    #[tokio::test]
    async fn inactive_pool_never_spawns_anything() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.sync(&config(vec![fx.server("a", true)])).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!pool.is_active());
        assert!(pool.status("a").is_none());
        assert_eq!(fx.starts(), 0);
    }

    #[tokio::test]
    async fn connects_enabled_servers_and_skips_disabled_ones() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![
            fx.server("on", true),
            fx.server("off", false),
        ]))
        .await;
        wait_for("connected", || {
            state_of(&pool, "on") == Some(ServerState::Connected)
        })
        .await;
        let status = pool.status("on").unwrap();
        assert_eq!(status.tool_count, 2);
        assert_eq!(status.error, None);
        let names: Vec<String> = pool.tools("on").into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["echo", "other"]);
        assert!(
            pool.status("off").is_none(),
            "disabled server is not pooled"
        );
        assert!(pool.tools("off").is_empty());
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn master_switch_off_stops_everything() {
        let fx = Fixture::new();
        let pool = fast_pool();
        let mut cfg = config(vec![fx.server("a", true)]);
        pool.start(&cfg).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        cfg.gateway.mcp.enabled = false;
        pool.sync(&cfg).await;
        assert!(pool.status("a").is_none());
        assert!(pool.exposed_tools().is_empty());
        cfg.gateway.mcp.enabled = true;
        pool.sync(&cfg).await;
        wait_for("reconnected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn reconnects_with_backoff_after_the_server_dies() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        assert_eq!(fx.starts(), 1);

        // The next health check makes the fake server exit mid-request.
        std::fs::write(fx.path("die"), "x").unwrap();
        wait_for("second process", || fx.starts() == 2).await;
        wait_for("connected again", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        assert_eq!(pool.status("a").unwrap().tool_count, 2);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn failed_connect_reports_the_error_and_keeps_retrying() {
        let pool = fast_pool();
        let server = McpServerConfig {
            name: "broken".into(),
            enabled: true,
            transport: McpTransport::Stdio {
                command: "/nonexistent/openshield-test-mcp-server".into(),
                args: vec![],
                env: HashMap::new(),
            },
        };
        pool.start(&config(vec![server])).await;
        wait_for("two failed attempts", || {
            pool.status("broken").is_some_and(|s| s.attempts >= 2)
        })
        .await;
        let status = pool.status("broken").unwrap();
        assert!(matches!(
            status.state,
            ServerState::Error | ServerState::Connecting
        ));
        assert!(
            status
                .error
                .as_deref()
                .unwrap_or("")
                .contains("Failed to spawn"),
            "error was {:?}",
            status.error
        );
        assert_eq!(status.tool_count, 0);
        assert!(pool.tools("broken").is_empty());
        let err = pool
            .call_tool("broken", "echo", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not connected"), "{err}");
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn sync_restarts_changed_servers_and_drops_removed_ones() {
        let fx = Fixture::new();
        let pool = fast_pool();
        let a = fx.server("a", true);
        pool.start(&config(vec![a.clone()])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        assert_eq!(fx.starts(), 1);

        // Same config: no restart.
        pool.sync(&config(vec![a.clone()])).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(fx.starts(), 1);

        // Edited config: restarted.
        let mut edited = a.clone();
        if let McpTransport::Stdio { env, .. } = &mut edited.transport {
            env.insert("EXTRA".into(), "1".into());
        }
        pool.sync(&config(vec![edited.clone()])).await;
        wait_for("restart", || fx.starts() == 2).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;

        // Removed: gone.
        pool.sync(&config(vec![])).await;
        assert!(pool.status("a").is_none());
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn call_tool_round_trips_through_noisy_output() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        let result = pool
            .call_tool("a", "echo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        let text = crate::tools::mcp::format_call_result(&result);
        assert_eq!(text, r#"echo:{"x": 1}"#);
        let missing = pool.call_tool("nope", "echo", serde_json::json!({})).await;
        assert!(missing.unwrap_err().to_string().contains("not running"));
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn health_check_refreshes_the_tool_list() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        std::fs::write(fx.path("tools.json"), r#"["echo","other","third"]"#).unwrap();
        wait_for("3 tools", || {
            pool.status("a").is_some_and(|s| s.tool_count == 3)
        })
        .await;
        assert_eq!(pool.tools("a").len(), 3);
        assert_eq!(fx.starts(), 1, "a refresh must not reconnect");
        pool.shutdown().await;
    }

    #[test]
    fn exposed_names_are_ones_a_provider_takes_and_all_different() {
        let mut taken = HashSet::from(["terminal".to_string()]);
        let long = "x".repeat(80);
        let mut names = Vec::new();
        for tool in [
            "files.read",
            "files/read",
            "files read",
            "terminal",
            "",
            &long,
            &long,
            &long,
        ] {
            names.push(exposed_name("my server", tool, &mut taken));
        }
        assert_eq!(
            &names[..5],
            [
                "files_read",
                "my_server__files_read",
                "my_server__files_read_2",
                "my_server__terminal",
                "my_server__",
            ]
        );
        for name in &names {
            assert!((1..=64).contains(&name.len()), "{name}");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{name}"
            );
        }
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), names.len());
    }

    #[tokio::test]
    async fn a_tool_with_a_dot_in_its_name_is_offered_called_and_switched_off() {
        let fx = Fixture::new();
        std::fs::write(fx.path("tools.json"), r#"["files.read"]"#).unwrap();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        let exposed = pool.exposed_tools();
        assert_eq!(exposed[0].exposed_name, "files_read");
        // The server is asked by the name it knows.
        assert_eq!(exposed[0].tool.name, "files.read");
        for off in ["files.read", "files_read", "mcp:a:files.read"] {
            let tools = pool.make_tools(tokio::runtime::Handle::current());
            assert_eq!(tools.len(), 1);
            let kept = crate::tools::filter_disabled(tools, &[off.to_string()]);
            assert!(kept.is_empty(), "{off}");
        }
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn colliding_tool_names_get_a_server_prefix() {
        let fx = Fixture::new();
        std::fs::write(fx.path("tools.json"), r#"["terminal","echo"]"#).unwrap();
        let pool = fast_pool();
        pool.start(&config(vec![
            fx.server("one", true),
            fx.server("two", true),
        ]))
        .await;
        wait_for("both connected", || {
            state_of(&pool, "one") == Some(ServerState::Connected)
                && state_of(&pool, "two") == Some(ServerState::Connected)
        })
        .await;
        let exposed: Vec<(String, String, String)> = pool
            .exposed_tools()
            .into_iter()
            .map(|t| (t.server, t.exposed_name, t.key))
            .collect();
        let find = |server: &str, tool_key: &str| {
            exposed
                .iter()
                .find(|(s, _, k)| s == server && k == tool_key)
                .map(|(_, n, _)| n.clone())
                .unwrap()
        };
        // "terminal" is a built-in tool: both servers' copies are prefixed.
        assert_eq!(find("one", "mcp:one:terminal"), "one__terminal");
        assert_eq!(find("two", "mcp:two:terminal"), "two__terminal");
        // "echo" is free on the first server and taken on the second.
        assert_eq!(find("one", "mcp:one:echo"), "echo");
        assert_eq!(find("two", "mcp:two:echo"), "two__echo");
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn disabled_mcp_tool_is_filtered_by_namespaced_key_only() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        let tools = pool.make_tools(tokio::runtime::Handle::current());
        assert_eq!(tools.len(), 2);
        let kept = crate::tools::filter_disabled(tools, &["mcp:a:other".to_string()]);
        let names: Vec<&str> = kept.iter().map(|t| t.name()).collect();
        assert_eq!(names, vec!["echo"]);
        // A bare "echo" in the deny list also hides it (older configs).
        let tools = pool.make_tools(tokio::runtime::Handle::current());
        let kept = crate::tools::filter_disabled(tools, &["echo".to_string()]);
        assert_eq!(kept.len(), 1);
        // Another server's key does not touch this server's tools.
        let tools = pool.make_tools(tokio::runtime::Handle::current());
        let kept = crate::tools::filter_disabled(tools, &["mcp:b:other".to_string()]);
        assert_eq!(kept.len(), 2);
        pool.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_tool_runs_synchronously_from_a_blocking_thread() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        let tools = pool.make_tools(tokio::runtime::Handle::current());
        let echo = tools.into_iter().find(|t| t.name() == "echo").unwrap();
        assert_eq!(echo.policy_key().as_deref(), Some("mcp:a:echo"));
        assert!(echo.description().contains("via MCP server: a"));
        assert!(echo.input_schema().is_some());
        let out = tokio::task::spawn_blocking(move || echo.execute(r#"{"q":"hi"}"#))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out, r#"echo:{"q": "hi"}"#);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn status_serializes_for_the_api() {
        let fx = Fixture::new();
        let pool = fast_pool();
        pool.start(&config(vec![fx.server("a", true)])).await;
        wait_for("connected", || {
            state_of(&pool, "a") == Some(ServerState::Connected)
        })
        .await;
        let json = serde_json::to_value(pool.status("a").unwrap()).unwrap();
        assert_eq!(json["state"], "connected");
        assert_eq!(json["tool_count"], 2);
        assert!(json["error"].is_null());
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn statuses_lists_managed_servers_sorted() {
        let fx = Fixture::new();
        let pool = fast_pool();
        assert!(pool.statuses().is_empty());
        pool.start(&config(vec![
            fx.server("zeta", true),
            fx.server("alpha", true),
            fx.server("off", false),
        ]))
        .await;
        let names: Vec<String> = pool.statuses().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            vec!["alpha", "zeta"],
            "disabled servers are not managed"
        );
        pool.shutdown().await;
        assert!(pool.statuses().is_empty());
    }

    /// What the TUI does, minus the terminal: start the pool, follow
    /// config.toml edits through a ConfigWatch, and report status changes.
    #[tokio::test]
    async fn tui_flow_follows_config_edits_and_server_deaths() {
        use crate::mcp::view::{ConfigWatch, StatusTracker, badge};
        let fx = Fixture::new();
        let cfg_dir = fx.path("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let mut cfg = config(vec![fx.server("a", true)]);
        cfg.save_to_dir(&cfg_dir).unwrap();

        let pool = fast_pool();
        let mut watch = ConfigWatch::new(cfg_dir.clone());
        let mut tracker = StatusTracker::new();
        let mut notes: Vec<String> = Vec::new();
        pool.start(&cfg).await;

        // Collect notices until one matches, like the event loop would.
        macro_rules! until_note {
            ($needle:expr) => {
                until_note!($needle, 1)
            };
            ($needle:expr, $count:expr) => {{
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    notes.extend(tracker.changes(&pool.statuses()));
                    if notes.iter().filter(|n| n.contains($needle)).count() >= $count {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "no note with {:?}: {:?}",
                        $needle,
                        notes
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }};
        }

        until_note!("server a connected — 2 tools");
        assert_eq!(badge(&cfg, &pool.statuses()).as_deref(), Some("MCP 1/1"));

        // The server dies: the feed says so, the pool reconnects on its own.
        std::fs::write(fx.path("die"), "x").unwrap();
        until_note!("server a lost");
        until_note!("server a connected", 2);

        // Hand edit: add a second server and switch one tool of "a" off.
        cfg.gateway.mcp.servers.push(fx.server("b", true));
        cfg.tools_disabled = vec!["mcp:a:echo".to_string()];
        cfg.save_to_dir(&cfg_dir).unwrap();
        let fresh = watch.poll().expect("edit seen");
        pool.sync(&fresh).await;
        until_note!("server b connected");
        assert_eq!(badge(&fresh, &pool.statuses()).as_deref(), Some("MCP 2/2"));

        // Per-tool switch is honoured for the pool's tools.
        let tools = pool.make_tools(tokio::runtime::Handle::current());
        let kept = crate::tools::filter_disabled(tools, &crate::tools::disabled_set(&fresh));
        let policy_keys: Vec<String> = kept.iter().filter_map(|t| t.policy_key()).collect();
        assert!(
            !policy_keys.contains(&"mcp:a:echo".to_string()),
            "{policy_keys:?}"
        );
        assert!(policy_keys.contains(&"mcp:a:other".to_string()));
        assert!(policy_keys.contains(&"mcp:b:echo".to_string()));

        // Master switch off in the file: everything stops and is reported.
        cfg.gateway.mcp.enabled = false;
        cfg.save_to_dir(&cfg_dir).unwrap();
        let fresh = watch.poll().expect("edit seen");
        pool.sync(&fresh).await;
        until_note!("server b stopped");
        assert!(pool.statuses().is_empty());
        assert_eq!(badge(&fresh, &pool.statuses()), None);
        pool.shutdown().await;
    }
}
