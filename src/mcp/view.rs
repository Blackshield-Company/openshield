//! What a long-running front end (the TUI) shows about the live MCP pool.
//!
//! The pool itself ([super::pool::McpPool]) connects, health-checks and
//! reconnects. This module only turns its status into text: a status-bar
//! badge, a `/mcp` report, one-line notices when a server changes state, and
//! a watcher that notices edits to config.toml so the pool can be synced.

use super::pool::{ServerState, ServerStatus};
use crate::config::Config;
use crate::gateway::{McpServerConfig, McpTransport};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

/// Status rows as [super::pool::McpPool::statuses] returns them.
pub type Rows = [(String, ServerStatus)];

fn row<'a>(rows: &'a Rows, name: &str) -> Option<&'a ServerStatus> {
    rows.iter().find(|(n, _)| n == name).map(|(_, s)| s)
}

/// Servers the pool is expected to run: master switch on, server enabled.
fn expected(config: &Config) -> Vec<&McpServerConfig> {
    if !config.gateway.mcp.enabled {
        return Vec::new();
    }
    config
        .gateway
        .mcp
        .servers
        .iter()
        .filter(|s| s.enabled)
        .collect()
}

/// Short status-bar text such as `MCP 2/3` (connected of enabled servers),
/// or None when no server is expected to run.
pub fn badge(config: &Config, rows: &Rows) -> Option<String> {
    let servers = expected(config);
    if servers.is_empty() {
        return None;
    }
    let connected = servers
        .iter()
        .filter(|s| row(rows, &s.name).is_some_and(|r| r.state == ServerState::Connected))
        .count();
    Some(format!("MCP {connected}/{}", servers.len()))
}

/// True when every expected server is connected (badge colour).
pub fn all_connected(config: &Config, rows: &Rows) -> bool {
    expected(config)
        .iter()
        .all(|s| row(rows, &s.name).is_some_and(|r| r.state == ServerState::Connected))
}

fn transport_label(server: &McpServerConfig) -> String {
    match &server.transport {
        McpTransport::Stdio { command, .. } => format!("stdio {command}"),
        McpTransport::Sse { url, .. } => format!("sse {url}"),
    }
}

fn retry_text(status: &ServerStatus, now_ms: u64) -> String {
    match status.next_retry_ms {
        Some(at) => format!(", retry in {}s", at.saturating_sub(now_ms).div_ceil(1000)),
        None => String::new(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Multi-line report for `/mcp`.
pub fn report(config: &Config, rows: &Rows) -> String {
    report_at(config, rows, now_ms())
}

pub(crate) fn report_at(config: &Config, rows: &Rows, now_ms: u64) -> String {
    let mcp = &config.gateway.mcp;
    if !mcp.enabled {
        return "🔌 MCP is off. Set [gateway.mcp] enabled = true in config.toml (the TUI picks it up without a restart).".to_string();
    }
    if mcp.servers.is_empty() {
        return "🔌 MCP is on, but no servers are configured. Add [[gateway.mcp.servers]] entries to config.toml.".to_string();
    }
    let wanted = expected(config).len();
    let connected = mcp
        .servers
        .iter()
        .filter(|s| s.enabled)
        .filter(|s| row(rows, &s.name).is_some_and(|r| r.state == ServerState::Connected))
        .count();
    let mut out = format!("🔌 MCP — {connected}/{wanted} enabled servers connected\n");
    for server in &mcp.servers {
        let transport = transport_label(server);
        if !server.enabled {
            out.push_str(&format!("  ⏸ {} ({transport}) — disabled\n", server.name));
            continue;
        }
        let Some(status) = row(rows, &server.name) else {
            out.push_str(&format!("  … {} ({transport}) — starting\n", server.name));
            continue;
        };
        match status.state {
            ServerState::Connected => {
                out.push_str(&format!(
                    "  ✅ {} ({transport}) — {} tools\n",
                    server.name, status.tool_count
                ));
            }
            ServerState::Connecting => {
                out.push_str(&format!(
                    "  … {} ({transport}) — connecting{}\n",
                    server.name,
                    if status.attempts > 0 {
                        format!(" (attempt {})", status.attempts + 1)
                    } else {
                        String::new()
                    }
                ));
            }
            ServerState::Error => {
                out.push_str(&format!(
                    "  ❌ {} ({transport}) — {} (attempt {}{})\n",
                    server.name,
                    status.error.as_deref().unwrap_or("not connected"),
                    status.attempts,
                    retry_text(status, now_ms)
                ));
            }
        }
    }
    let off: Vec<&String> = config
        .tools_disabled
        .iter()
        .filter(|k| k.starts_with("mcp:"))
        .collect();
    if !off.is_empty() {
        out.push_str("Tools switched off (tools_disabled):\n");
        for key in off {
            out.push_str(&format!("  ✗ {key}\n"));
        }
    }
    out.push_str("Failed servers reconnect on their own; edits to config.toml apply within a couple of seconds.");
    out
}

/// Turns successive status snapshots into one-line notices ("connected",
/// "lost", "stopped"), so the chat feed shows changes once.
#[derive(Default)]
pub struct StatusTracker {
    seen: HashMap<String, ServerState>,
}

impl StatusTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Notices for everything that changed since the previous call.
    pub fn changes(&mut self, rows: &Rows) -> Vec<String> {
        let mut notes = Vec::new();
        for (name, status) in rows {
            let previous = self.seen.get(name).copied();
            if previous == Some(status.state) {
                continue;
            }
            match status.state {
                ServerState::Connected => notes.push(format!(
                    "🔌 MCP server {name} connected — {} tools",
                    status.tool_count
                )),
                ServerState::Error => {
                    let why = status.error.as_deref().unwrap_or("not connected");
                    if previous == Some(ServerState::Connected) {
                        notes.push(format!("🔌 MCP server {name} lost: {why}; reconnecting"));
                    } else {
                        notes.push(format!(
                            "🔌 MCP server {name} failed: {why} (retrying with backoff)"
                        ));
                    }
                }
                // Connecting starts every attempt; only the outcome is worth
                // a line, and it must not reset what was last reported.
                ServerState::Connecting => continue,
            }
            self.seen.insert(name.clone(), status.state);
        }
        let gone: Vec<String> = self
            .seen
            .keys()
            .filter(|n| !rows.iter().any(|(r, _)| r == *n))
            .cloned()
            .collect();
        for name in gone {
            self.seen.remove(&name);
            notes.push(format!("🔌 MCP server {name} stopped"));
        }
        notes
    }
}

/// Notices when config.toml changes on disk. The TUI polls it a few times a
/// second; it costs one `stat` per poll.
pub struct ConfigWatch {
    dir: PathBuf,
    last: Option<(SystemTime, u64)>,
}

impl ConfigWatch {
    /// Watch `<dir>/config.toml` (the current state counts as seen).
    pub fn new(dir: PathBuf) -> Self {
        let mut watch = Self { dir, last: None };
        watch.last = watch.stamp();
        watch
    }

    /// The default location, `~/.config/openshield` or its platform equivalent.
    pub fn default_dir() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("openshield"))
    }

    fn stamp(&self) -> Option<(SystemTime, u64)> {
        let meta = std::fs::metadata(self.dir.join("config.toml")).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    /// The freshly loaded config when the file changed since the last
    /// call. A file that no longer parses is skipped (and retried once it
    /// changes again) so a half-saved edit never stops running servers.
    pub fn poll(&mut self) -> Option<Config> {
        let now = self.stamp();
        if now == self.last {
            return None;
        }
        self.last = now;
        Config::load_from_dir(&self.dir).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::McpGatewayConfig;

    fn server(name: &str, enabled: bool) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            enabled,
            transport: McpTransport::Stdio {
                command: "srv".into(),
                args: vec![],
                env: HashMap::new(),
            },
        }
    }

    fn config(enabled: bool, servers: Vec<McpServerConfig>) -> Config {
        let mut config = Config::default();
        config.gateway.mcp = McpGatewayConfig { enabled, servers };
        config
    }

    fn status(state: ServerState, tools: usize, attempts: u32) -> ServerStatus {
        ServerStatus {
            state,
            error: (state == ServerState::Error).then(|| "boom".to_string()),
            tool_count: tools,
            attempts,
            since_ms: 0,
            next_retry_ms: (state == ServerState::Error).then_some(12_500),
        }
    }

    #[test]
    fn badge_counts_connected_of_enabled_servers() {
        let cfg = config(
            true,
            vec![server("a", true), server("b", true), server("c", false)],
        );
        let rows = vec![
            ("a".to_string(), status(ServerState::Connected, 2, 0)),
            ("b".to_string(), status(ServerState::Error, 0, 3)),
        ];
        assert_eq!(badge(&cfg, &rows).as_deref(), Some("MCP 1/2"));
        assert!(!all_connected(&cfg, &rows));
        let rows = vec![
            ("a".to_string(), status(ServerState::Connected, 2, 0)),
            ("b".to_string(), status(ServerState::Connected, 1, 0)),
        ];
        assert_eq!(badge(&cfg, &rows).as_deref(), Some("MCP 2/2"));
        assert!(all_connected(&cfg, &rows));
    }

    #[test]
    fn no_badge_when_nothing_should_run() {
        assert_eq!(badge(&config(false, vec![server("a", true)]), &[]), None);
        assert_eq!(badge(&config(true, vec![server("a", false)]), &[]), None);
        assert_eq!(badge(&config(true, vec![]), &[]), None);
    }

    #[test]
    fn report_covers_every_state() {
        let mut cfg = config(
            true,
            vec![
                server("up", true),
                server("down", true),
                server("new", true),
                server("off", false),
            ],
        );
        cfg.tools_disabled = vec!["mcp:up:write_file".into(), "android".into()];
        let rows = vec![
            ("up".to_string(), status(ServerState::Connected, 3, 0)),
            ("down".to_string(), status(ServerState::Error, 0, 4)),
        ];
        let text = report_at(&cfg, &rows, 10_000);
        assert!(text.contains("1/3 enabled servers connected"), "{text}");
        assert!(text.contains("✅ up (stdio srv) — 3 tools"), "{text}");
        assert!(
            text.contains("❌ down (stdio srv) — boom (attempt 4, retry in 3s)"),
            "{text}"
        );
        assert!(text.contains("… new (stdio srv) — starting"), "{text}");
        assert!(text.contains("⏸ off (stdio srv) — disabled"), "{text}");
        assert!(text.contains("✗ mcp:up:write_file"), "{text}");
        assert!(
            !text.contains("android"),
            "only MCP keys are listed: {text}"
        );
    }

    #[test]
    fn report_explains_master_switch_and_empty_config() {
        assert!(report_at(&config(false, vec![]), &[], 0).contains("MCP is off"));
        assert!(report_at(&config(true, vec![]), &[], 0).contains("no servers are configured"));
    }

    #[test]
    fn tracker_reports_each_change_once() {
        let mut t = StatusTracker::new();
        let connecting = vec![("a".to_string(), status(ServerState::Connecting, 0, 0))];
        assert!(t.changes(&connecting).is_empty());

        let up = vec![("a".to_string(), status(ServerState::Connected, 2, 0))];
        assert_eq!(t.changes(&up), vec!["🔌 MCP server a connected — 2 tools"]);
        assert!(t.changes(&up).is_empty(), "no repeat");

        let down = vec![("a".to_string(), status(ServerState::Error, 0, 1))];
        assert_eq!(
            t.changes(&down),
            vec!["🔌 MCP server a lost: boom; reconnecting"]
        );
        // still failing through further attempts: quiet
        let again = vec![("a".to_string(), status(ServerState::Connecting, 0, 1))];
        assert!(t.changes(&again).is_empty());
        let down2 = vec![("a".to_string(), status(ServerState::Error, 0, 2))];
        assert!(t.changes(&down2).is_empty());

        assert_eq!(t.changes(&[]), vec!["🔌 MCP server a stopped"]);
        assert!(t.changes(&[]).is_empty());
    }

    #[test]
    fn tracker_says_failed_for_a_server_that_never_connected() {
        let mut t = StatusTracker::new();
        let rows = vec![("x".to_string(), status(ServerState::Error, 0, 1))];
        assert_eq!(
            t.changes(&rows),
            vec!["🔌 MCP server x failed: boom (retrying with backoff)"]
        );
    }

    #[test]
    fn config_watch_sees_edits_and_ignores_broken_files() {
        let dir = std::env::temp_dir().join(format!("openshield-watch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = config(true, vec![server("a", true)]);
        cfg.save_to_dir(&dir).unwrap();
        let mut watch = ConfigWatch::new(dir.clone());
        assert!(watch.poll().is_none(), "unchanged file");

        cfg.gateway.mcp.servers.push(server("b", true));
        cfg.save_to_dir(&dir).unwrap();
        let loaded = watch.poll().expect("edit noticed");
        assert_eq!(loaded.gateway.mcp.servers.len(), 2);
        assert!(watch.poll().is_none(), "reported once");

        std::fs::write(dir.join("config.toml"), "this is = = not toml [").unwrap();
        assert!(watch.poll().is_none(), "unparseable file is skipped");
        assert!(watch.poll().is_none());

        cfg.save_to_dir(&dir).unwrap();
        assert!(watch.poll().is_some(), "recovers after a fix");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
