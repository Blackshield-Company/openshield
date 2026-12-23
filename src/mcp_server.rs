//! MCP Server Mode — Act as an MCP (Model Context Protocol) server
//!
//! Other tools can call OpenShield as an MCP server via stdio JSON-RPC.
//! Implements: initialize, tools/list, tools/call

#![allow(dead_code)]

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Clone, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub version: String,
}

impl McpServer {
    pub fn new() -> Self {
        Self {
            name: "openshield".to_string(),
            version: crate::VERSION.to_string(),
        }
    }

    pub async fn run_stdio(self) -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).split(b'\n');
        let mut stdout = tokio::io::stdout();

        // Stdout carries nothing but JSON-RPC, one message per line.
        while let Some(line) = lines
            .next_segment()
            .await
            .context("Failed to read from stdin")?
        {
            // A line that is not UTF-8 gets a parse error, not a dead server.
            let line = String::from_utf8_lossy(&line);
            if line.trim().is_empty() {
                continue;
            }
            let Some(response) = self.handle_request(&line).await else {
                continue;
            };
            let mut out = serde_json::to_vec(&response)?;
            out.push(b'\n');
            stdout
                .write_all(&out)
                .await
                .context("Failed to write response")?;
            stdout.flush().await?;
        }

        Ok(())
    }

    /// Answer one message. `None` for a notification, which gets no reply.
    async fn handle_request(&self, request_json: &str) -> Option<serde_json::Value> {
        let request: JsonRpcRequest = match serde_json::from_str(request_json) {
            Ok(r) => r,
            Err(e) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {}", e)
                    },
                    "id": null
                }));
            }
        };

        let outcome: std::result::Result<serde_json::Value, (i64, String)> =
            match request.method.as_str() {
                "initialize" => Ok(self.handle_initialize(request.params.as_ref())),
                "ping" => Ok(json!({})),
                "tools/list" => Ok(self.handle_tools_list()),
                "tools/call" => self.handle_tool_call(request.params).await,
                other => Err((-32601, format!("Method not found: {}", other))),
            };

        // No id means a notification (`notifications/initialized`, ...).
        let id = request.id?;
        Some(match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "result": result, "id": id }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "error": { "code": code, "message": message },
                "id": id
            }),
        })
    }

    fn handle_initialize(&self, params: Option<&serde_json::Value>) -> serde_json::Value {
        // Speak the client's protocol version when it is one we know.
        const SUPPORTED: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
        let version = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(|v| v.as_str())
            .filter(|v| SUPPORTED.contains(v))
            .unwrap_or(SUPPORTED[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": { "name": self.name, "version": self.version }
        })
    }

    fn handle_tools_list(&self) -> serde_json::Value {
        let tools = vec![
            json!({
                "name": "terminal",
                "description": "Execute a shell command",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to run" }
                    },
                    "required": ["command"]
                }
            }),
            json!({
                "name": "read_file",
                "description": "Read a file",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path" }
                    },
                    "required": ["path"]
                }
            }),
            json!({
                "name": "write_file",
                "description": "Write to a file",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }
            }),
            json!({
                "name": "search_files",
                "description": "Search files with regex",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Regex pattern" },
                        "path": { "type": "string", "description": "Directory to search" }
                    },
                    "required": ["pattern"]
                }
            }),
            json!({
                "name": "git",
                "description": "Run git commands",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Git subcommand" }
                    },
                    "required": ["command"]
                }
            }),
            json!({
                "name": "repo_map",
                "description": "Build a code graph of the repository",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Root directory" }
                    }
                }
            }),
        ];

        json!({ "tools": tools })
    }

    async fn handle_tool_call(
        &self,
        params: Option<serde_json::Value>,
    ) -> std::result::Result<serde_json::Value, (i64, String)> {
        let params = params.ok_or((-32602, "Missing params".to_string()))?;
        let tool_name = params
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or((-32602, "Missing tool name".to_string()))?;
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let text = |key: &str| args.get(key).and_then(|v| v.as_str()).unwrap_or("");

        // Each MCP tool maps onto one built-in tool and its arguments.
        let (builtin, builtin_args) = match tool_name {
            "terminal" => ("terminal", text("command").to_string()),
            "read_file" => (
                "fs",
                json!({ "operation": "read", "path": text("path") }).to_string(),
            ),
            "write_file" => (
                "fs",
                json!({ "operation": "write", "path": text("path"), "content": text("content") })
                    .to_string(),
            ),
            "search_files" => {
                let path = match text("path") {
                    "" => ".",
                    path => path,
                };
                (
                    "search",
                    json!({ "query": text("pattern"), "path": path }).to_string(),
                )
            }
            "git" => ("git", text("command").to_string()),
            "repo_map" => ("repo_map", text("path").to_string()),
            other => return Err((-32602, format!("Unknown tool: {}", other))),
        };

        let failed = |message: String| {
            Ok(json!({ "isError": true, "content": [{ "type": "text", "text": message }] }))
        };

        // The client on the other end of the pipe is a model. Its calls pass
        // the same policy as the agent's own: security.toml, the sensitive
        // paths, the disabled-tool list. Nobody is here to approve anything,
        // so a call that needs approval is refused.
        let security = match security_engine() {
            Ok(engine) => engine,
            Err(message) => return failed(message),
        };
        match security.check_tool_call(builtin, &builtin_args) {
            crate::security::SecurityDecision::Allow => {}
            crate::security::SecurityDecision::RequireApproval { reason, risk_level } => {
                security.audit(builtin, &builtin_args, false, risk_level, &reason);
                return failed(format!(
                    "Not run: {reason}. This needs approval, and the MCP server has no one to ask."
                ));
            }
            crate::security::SecurityDecision::Deny { reason } => {
                security.audit(
                    builtin,
                    &builtin_args,
                    false,
                    crate::security::RiskLevel::Critical,
                    &reason,
                );
                return failed(format!("Denied: {reason}"));
            }
        }

        let output = if builtin == "repo_map" {
            let path = match text("path") {
                "" => ".".to_string(),
                path => path.to_string(),
            };
            tokio::task::spawn_blocking(move || {
                crate::repo_map::build_repo_map(&path)
                    .map(|map| crate::repo_map::format_repo_map_compact(&map))
            })
            .await
        } else {
            let Some(tool) = crate::tools::find_tool(builtin) else {
                return failed(format!(
                    "Tool '{builtin}' is turned off in the configuration."
                ));
            };
            let run_args = crate::tools::normalize_tool_args(builtin, &builtin_args);
            tokio::task::spawn_blocking(move || tool.execute(&run_args)).await
        };
        security.audit(
            builtin,
            &builtin_args,
            true,
            crate::security::RiskLevel::Low,
            "mcp-server call",
        );
        match output {
            Ok(Ok(output)) => {
                let output = security.sanitize_output(builtin, &output);
                Ok(json!({ "content": [{ "type": "text", "text": output }] }))
            }
            Ok(Err(e)) => failed(e.to_string()),
            Err(e) => failed(format!("tool task failed: {e}")),
        }
    }
}

/// The user's security policy, loaded once. A policy file that cannot be read
/// refuses every call instead of falling back to the defaults.
fn security_engine() -> std::result::Result<&'static crate::security::SecurityEngine, String> {
    static ENGINE: std::sync::OnceLock<
        std::result::Result<crate::security::SecurityEngine, String>,
    > = std::sync::OnceLock::new();
    ENGINE
        .get_or_init(|| {
            crate::security::SecurityConfig::load_effective()
                .and_then(crate::security::SecurityEngine::new)
                .map_err(|e| format!("security policy could not be loaded: {e:#}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    method: String,
    #[serde(default)]
    params: Option<serde_json::Value>,
    id: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_server_new() {
        let server = McpServer::new();
        assert_eq!(server.name, "openshield");
    }

    #[test]
    fn test_handle_initialize() {
        let server = McpServer::new();
        let result = server.handle_initialize(None);
        assert_eq!(result["serverInfo"]["name"], "openshield");
        assert!(result.get("capabilities").is_some());
        let asked = json!({ "protocolVersion": "2024-11-05" });
        assert_eq!(
            server.handle_initialize(Some(&asked))["protocolVersion"],
            "2024-11-05"
        );
    }

    #[test]
    fn test_handle_tools_list() {
        let server = McpServer::new();
        let result = server.handle_tools_list();
        let tools = result
            .get("tools")
            .expect("tools list should contain tools key")
            .as_array()
            .expect("tools should be an array");
        assert!(!tools.is_empty());
    }

    #[tokio::test]
    async fn replies_follow_json_rpc() {
        let server = McpServer::new();
        // A notification gets no reply at all.
        assert!(
            server
                .handle_request(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        // An unknown method is a top-level error, never a result.
        let reply = server
            .handle_request(r#"{"jsonrpc":"2.0","method":"nope","id":7}"#)
            .await
            .expect("a request gets a reply");
        assert_eq!(reply["error"]["code"], -32601);
        assert_eq!(reply["id"], 7);
        assert!(reply.get("result").is_none());

        let reply = server
            .handle_request(r#"{"jsonrpc":"2.0","method":"ping","id":"a"}"#)
            .await
            .expect("ping is answered");
        assert_eq!(reply["result"], json!({}));

        let reply = server
            .handle_request("not json")
            .await
            .expect("parse error");
        assert_eq!(reply["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn tool_calls_go_through_the_security_policy() {
        let server = McpServer::new();
        let reply = server
            .handle_tool_call(Some(json!({
                "name": "read_file",
                "arguments": { "path": "~/.ssh/id_ed25519" }
            })))
            .await
            .expect("a tool result");
        assert_eq!(reply["isError"], true, "{reply}");
        assert!(
            reply["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("approval"),
            "{reply}"
        );
    }
}
