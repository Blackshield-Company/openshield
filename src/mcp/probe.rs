//! One-shot MCP probe for `openshield mcp status`.
//!
//! Connects to every configured server (in parallel), lists its tools and
//! closes it again, so the command reports what is reachable right now and
//! leaves nothing running. It does not touch the shared live pool.

use crate::config::Config;
use crate::gateway::{McpServerConfig, McpTransport};
use serde::Serialize;
use std::time::Duration;

/// How long one server gets for connect + handshake + `tools/list`.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    Connected,
    Error,
    /// Switched off in config (server `enabled = false` or master switch off).
    Disabled,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbedTool {
    pub name: String,
    /// Name the model is offered (`<server>__<tool>` on a collision).
    pub exposed_name: String,
    /// `tools_disabled` key, `mcp:<server>:<tool>`.
    pub key: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbedServer {
    pub name: String,
    pub transport: String,
    pub state: ProbeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tools: Vec<ProbedTool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    /// `[gateway.mcp] enabled`.
    pub enabled: bool,
    pub servers: Vec<ProbedServer>,
}

fn transport_label(server: &McpServerConfig) -> String {
    match &server.transport {
        McpTransport::Stdio { command, .. } => format!("stdio: {command}"),
        McpTransport::Sse { url, .. } => format!("sse: {url}"),
    }
}

async fn probe_one(
    server: &McpServerConfig,
    timeout: Duration,
) -> (
    ProbeState,
    Option<String>,
    Vec<crate::mcp::protocol::McpTool>,
) {
    let attempt = async {
        let mut conn = super::McpConnection::connect(server).await?;
        let tools = if conn.supports_tools() {
            conn.discover_tools().await?
        } else {
            Vec::new()
        };
        let _ = conn.close().await;
        Ok::<_, anyhow::Error>(tools)
    };
    match tokio::time::timeout(timeout, attempt).await {
        Ok(Ok(tools)) => (ProbeState::Connected, None, tools),
        Ok(Err(e)) => (ProbeState::Error, Some(format!("{e:#}")), Vec::new()),
        Err(_) => (
            ProbeState::Error,
            Some(format!("timed out after {}s", timeout.as_secs())),
            Vec::new(),
        ),
    }
}

/// Probe every configured server.
pub async fn probe(config: &Config, timeout: Duration) -> ProbeReport {
    let master = config.gateway.mcp.enabled;
    let disabled = crate::tools::disabled_set(config);
    let mut handles = Vec::new();
    for server in &config.gateway.mcp.servers {
        let server = server.clone();
        let run = master && server.enabled;
        handles.push(tokio::spawn(async move {
            if run {
                probe_one(&server, timeout).await
            } else {
                (ProbeState::Disabled, None, Vec::new())
            }
        }));
    }

    // Exposed names follow the pool's rule: prefix on collision with a
    // built-in or an earlier server's tool.
    let mut taken: std::collections::HashSet<String> =
        crate::tools::builtin_tool_names().into_iter().collect();
    let mut servers = Vec::new();
    for (server, handle) in config.gateway.mcp.servers.iter().zip(handles) {
        let (state, error, tools) = handle.await.unwrap_or((
            ProbeState::Error,
            Some("probe task failed".into()),
            Vec::new(),
        ));
        let mut probed = Vec::new();
        for tool in tools {
            let plain = super::pool::model_safe_name(&tool.name);
            let exposed_name = if taken.contains(&plain) {
                super::pool::model_safe_name(&format!("{}__{}", server.name, tool.name))
            } else {
                plain
            };
            taken.insert(exposed_name.clone());
            let key = crate::tools::mcp_tool_key(&server.name, &tool.name);
            probed.push(ProbedTool {
                enabled: !disabled.contains(&key) && !disabled.contains(&tool.name),
                name: tool.name,
                exposed_name,
                key,
                description: tool.description,
            });
        }
        servers.push(ProbedServer {
            name: server.name.clone(),
            transport: transport_label(server),
            state,
            error,
            tools: probed,
        });
    }
    ProbeReport {
        enabled: master,
        servers,
    }
}

/// Human-readable report.
pub fn render_text(report: &ProbeReport) -> String {
    let mut out = String::from("🔌 MCP Status\n");
    out.push_str(&"─".repeat(60));
    out.push('\n');
    if !report.enabled {
        out.push_str("  MCP is disabled in config.\n");
        out.push_str("  Set [gateway.mcp] enabled = true to enable.\n");
    }
    if report.servers.is_empty() {
        if report.enabled {
            out.push_str("  MCP enabled but no servers configured.\n");
            out.push_str("  Add servers under [[gateway.mcp.servers]] in config.\n");
        }
        return out;
    }
    let connected = report
        .servers
        .iter()
        .filter(|s| s.state == ProbeState::Connected)
        .count();
    let probed = report
        .servers
        .iter()
        .filter(|s| s.state != ProbeState::Disabled)
        .count();
    out.push_str(&format!(
        "  {connected}/{probed} probed servers connected\n\n"
    ));
    for server in &report.servers {
        let (icon, label) = match server.state {
            ProbeState::Connected => ("✅", "connected"),
            ProbeState::Error => ("❌", "error"),
            ProbeState::Disabled => ("⏸", "disabled"),
        };
        out.push_str(&format!(
            "  {icon} {} ({}) — {label}\n",
            server.name, server.transport
        ));
        if let Some(error) = &server.error {
            out.push_str(&format!("      {error}\n"));
        }
        for tool in &server.tools {
            let mark = if tool.enabled { "•" } else { "✗" };
            let off = if tool.enabled { "" } else { " (switched off)" };
            let alias = if tool.exposed_name != tool.name {
                format!(" (as {})", tool.exposed_name)
            } else {
                String::new()
            };
            out.push_str(&format!("      {mark} {}{alias}{off}\n", tool.name));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::McpGatewayConfig;
    use std::collections::HashMap;
    use std::path::PathBuf;

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("openshield-probe-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("fake.py"), crate::mcp::FAKE_SERVER_SCRIPT).unwrap();
            Self { dir }
        }
        fn server(&self, name: &str, enabled: bool) -> McpServerConfig {
            McpServerConfig {
                name: name.into(),
                enabled,
                transport: McpTransport::Stdio {
                    command: "python3".into(),
                    args: vec![self.dir.join("fake.py").display().to_string()],
                    env: HashMap::new(),
                },
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn config(master: bool, servers: Vec<McpServerConfig>) -> Config {
        let mut c = Config::default();
        c.gateway.mcp = McpGatewayConfig {
            enabled: master,
            servers,
        };
        c
    }

    fn broken(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            enabled: true,
            transport: McpTransport::Stdio {
                command: "/nonexistent/mcp-server".into(),
                args: vec![],
                env: HashMap::new(),
            },
        }
    }

    #[tokio::test]
    async fn probes_connected_failed_and_disabled_servers() {
        let fx = Fixture::new();
        let mut cfg = config(
            true,
            vec![
                fx.server("fake", true),
                broken("broken"),
                fx.server("off", false),
            ],
        );
        cfg.tools_disabled = vec!["mcp:fake:other".into()];
        let report = probe(&cfg, Duration::from_secs(10)).await;
        assert!(report.enabled);
        assert_eq!(report.servers.len(), 3);

        let fake = &report.servers[0];
        assert_eq!(fake.state, ProbeState::Connected);
        let names: Vec<&str> = fake.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["echo", "other"]);
        assert!(fake.tools[0].enabled);
        assert!(!fake.tools[1].enabled, "mcp:fake:other is switched off");

        assert_eq!(report.servers[1].state, ProbeState::Error);
        assert!(report.servers[1].error.is_some());
        assert_eq!(report.servers[2].state, ProbeState::Disabled);

        let text = render_text(&report);
        assert!(text.contains("1/2 probed servers connected"), "{text}");
        assert!(text.contains("❌ broken"), "{text}");
        assert!(text.contains("✗ other (switched off)"), "{text}");

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["servers"][0]["state"], "connected");
        assert_eq!(json["servers"][1]["state"], "error");
        assert_eq!(json["servers"][2]["state"], "disabled");
    }

    #[tokio::test]
    async fn master_switch_off_probes_nothing() {
        let fx = Fixture::new();
        let report = probe(
            &config(false, vec![fx.server("fake", true)]),
            Duration::from_secs(5),
        )
        .await;
        assert!(!report.enabled);
        assert_eq!(report.servers[0].state, ProbeState::Disabled);
        assert!(render_text(&report).contains("MCP is disabled in config."));
    }
}
