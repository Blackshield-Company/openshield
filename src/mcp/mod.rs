//! Native MCP (Model Context Protocol) client for OpenShield.
//!
//! Provides stdio + SSE transport, JSON-RPC 2.0 framing, tool discovery,
//! and tool execution. Integrates with OpenShield's tool system.
//!
//! [pool::McpPool] is the one way OpenShield keeps servers connected: the
//! TUI and `openshield serve` both run on it. [view] turns its status into
//! text for the TUI.

pub mod pool;
pub mod probe;
pub mod session;
pub mod view;

/// Scriptable stdio MCP server (python3) used by pool and API tests.
#[cfg(test)]
pub const FAKE_SERVER_SCRIPT: &str = include_str!("fake_server_for_tests.py");

pub mod protocol;
pub mod transport;

use anyhow::{Context, Result};
use serde_json::json;
use tracing::{debug, info, warn};

use crate::gateway::McpServerConfig;

use protocol::*;
use transport::{SseTransport, StdioTransport, TransportMessage, parse_transport_message};

/// Most pages of `tools/list` read from one server.
const MAX_TOOL_LIST_PAGES: usize = 50;

/// An active MCP server connection.
pub struct McpConnection {
    pub name: String,
    transport: transport::McpTransport,
    server_capabilities: Option<ServerCapabilities>,
    connected: bool,
    /// True once the last request got a well-formed reply.
    rpc_ok: bool,
}

impl McpConnection {
    /// Connect to an MCP server using the given config.
    pub async fn connect(config: &McpServerConfig) -> Result<Self> {
        info!("Connecting to MCP server: {}", config.name);

        let transport = match &config.transport {
            crate::gateway::McpTransport::Stdio { command, args, env } => {
                debug!("Spawning stdio MCP server: {} {:?}", command, args);
                transport::McpTransport::Stdio(Box::new(
                    StdioTransport::new(command, args, env).await?,
                ))
            }
            crate::gateway::McpTransport::Sse { url, headers } => {
                debug!("Connecting to SSE MCP server: {}", url);
                transport::McpTransport::Sse(SseTransport::new(url.clone(), headers.clone()))
            }
        };

        let mut conn = Self {
            name: config.name.clone(),
            transport,
            server_capabilities: None,
            connected: false,
            rpc_ok: false,
        };

        // Initialize handshake
        conn.initialize().await?;

        info!("MCP server '{}' connected successfully", config.name);
        Ok(conn)
    }

    /// Perform the MCP initialize handshake.
    async fn initialize(&mut self) -> Result<()> {
        let params = InitializeParams {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            capabilities: ClientCapabilities::default(),
            client_info: Implementation {
                name: "openshield".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        };

        let request = JsonRpcRequest::new("initialize", Some(json!(params)));
        let response = self.send_request(&request).await?;

        if let Some(error) = response.error {
            anyhow::bail!("MCP initialize failed: {}", error);
        }

        let result: InitializeResult = serde_json::from_value(
            response
                .result
                .context("Initialize response missing result")?,
        )
        .context("Failed to parse initialize result")?;

        // The server answers with the revision it will speak. An unknown
        // one is most likely newer and close enough, so it is not refused.
        if !MCP_SUPPORTED_VERSIONS.contains(&result.protocol_version.as_str()) {
            warn!(
                "MCP server '{}' speaks protocol revision {}, which this client does not know",
                self.name, result.protocol_version
            );
        }
        self.server_capabilities = Some(result.capabilities);
        self.transport
            .set_protocol_version(&result.protocol_version);

        // Send initialized notification
        let notification = JsonRpcRequest::notification("notifications/initialized", None);
        self.transport.send_notification(&notification).await?;

        self.connected = true;
        Ok(())
    }

    /// Send a JSON-RPC request and wait for the matching response. A
    /// transport or framing failure marks the connection dead so a pool
    /// reconnects; a JSON-RPC error reply does not.
    async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        let result = self.send_request_inner(request).await;
        if result.is_err() && !self.rpc_ok {
            self.connected = false;
        }
        result
    }

    async fn send_request_inner(&mut self, request: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        self.rpc_ok = false;
        let raw = self.transport.send_request(request).await?;

        // Some stdio servers echo the request before the response; skip it
        if raw.contains(&format!("\"method\":\"{}\"", request.method))
            && !raw.contains("\"result\"")
        {
            // Read the next line which should be the actual response
            debug!("Skipping echoed request, reading next line for response");
        }

        let msg = parse_transport_message(&raw)
            .with_context(|| format!("Failed to parse MCP response: {}", raw))?;

        match msg {
            TransportMessage::Response(resp) => {
                self.rpc_ok = true;
                Ok(resp)
            }
            TransportMessage::Notification(n) => {
                warn!("Received unexpected notification: {:?}", n);
                anyhow::bail!("Expected response, got notification: {}", n.method)
            }
            TransportMessage::Error(e) => {
                anyhow::bail!("Transport error: {}", e)
            }
        }
    }

    /// Discover available tools from the server.
    pub async fn discover_tools(&mut self) -> Result<Vec<McpTool>> {
        if !self.connected {
            anyhow::bail!("MCP connection not initialized");
        }

        // A server may hand the list out in pages.
        let mut tools: Vec<McpTool> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_LIST_PAGES {
            let params = cursor.as_ref().map(|cursor| json!({ "cursor": cursor }));
            let request = JsonRpcRequest::new("tools/list", params);
            let response = self.send_request(&request).await?;

            if let Some(error) = response.error {
                anyhow::bail!("tools/list failed: {}", error);
            }

            let result: ToolsListResult = serde_json::from_value(
                response
                    .result
                    .context("tools/list response missing result")?,
            )
            .context("Failed to parse tools/list result")?;
            tools.extend(result.tools);
            cursor = result.next_cursor.filter(|next| !next.is_empty());
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            warn!(
                "MCP server '{}' has more than {MAX_TOOL_LIST_PAGES} pages of tools; the rest are left out",
                self.name
            );
        }

        info!(
            "Discovered {} tools from MCP server '{}'",
            tools.len(),
            self.name
        );
        for tool in &tools {
            debug!("  - {}", tool.name);
        }

        Ok(tools)
    }

    /// Call a tool on the MCP server.
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<CallToolResult> {
        if !self.connected {
            anyhow::bail!("MCP connection not initialized");
        }

        let params = CallToolParams {
            name: name.to_string(),
            arguments,
        };

        let request = JsonRpcRequest::new("tools/call", Some(json!(params)));
        let response = self.send_request(&request).await?;

        if let Some(error) = response.error {
            anyhow::bail!("tools/call failed: {}", error);
        }

        let result: CallToolResult = serde_json::from_value(
            response
                .result
                .context("tools/call response missing result")?,
        )
        .context("Failed to parse tools/call result")?;

        Ok(result)
    }

    /// Liveness check. Any well-formed reply (even "method not found")
    /// proves the server is alive; a transport failure is an error.
    pub async fn ping(&mut self) -> Result<()> {
        if !self.connected {
            anyhow::bail!("MCP connection not initialized");
        }
        let request = JsonRpcRequest::new("ping", None);
        self.send_request(&request).await.map(|_| ())
    }

    /// False once a transport failure or timeout has been seen.
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Mark the connection unusable (e.g. a request timed out mid-flight,
    /// leaving the stream out of step).
    pub fn mark_broken(&mut self) {
        self.connected = false;
    }

    /// Check if the server supports tools.
    pub fn supports_tools(&self) -> bool {
        self.server_capabilities
            .as_ref()
            .and_then(|c| c.tools.as_ref())
            .is_some()
    }

    /// Close the connection gracefully.
    pub async fn close(&mut self) -> Result<()> {
        self.connected = false;
        self.transport.close().await
    }
}
