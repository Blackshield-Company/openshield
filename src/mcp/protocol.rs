//! JSON-RPC 2.0 protocol types for MCP (Model Context Protocol).
//!
//! MCP uses JSON-RPC 2.0 over stdio (newline-delimited) or SSE (server-sent events).
//! All requests have an `id`, responses match by `id`, and notifications have no `id`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

/// Generate monotonically increasing request IDs.
static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_id() -> u64 {
    REQUEST_ID.fetch_add(1, Ordering::SeqCst)
}

/// A JSON-RPC 2.0 request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: next_id(),
            method: method.into(),
            params,
        }
    }

    pub fn notification(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: 0, // notifications use id=0 (we'll skip serializing or handle specially)
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC 2.0 response (success).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// A JSON-RPC 2.0 error.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("JSON-RPC error {code}: {message}")]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A JSON-RPC 2.0 notification (server → client, no id).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Option<Value>,
}

/// The MCP revision this client asks for. A server that only knows an older
/// one answers with that, and the connection then uses the older revision.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// The revisions this client can talk, newest first.
pub const MCP_SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// MCP Initialize request params.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    #[serde(alias = "protocol_version")]
    pub protocol_version: String,
    pub capabilities: ClientCapabilities,
    #[serde(alias = "client_info")]
    pub client_info: Implementation,
}

/// MCP Initialize response result.
///
/// MCP is camelCase on the wire (`protocolVersion`, `serverInfo`); the
/// snake_case aliases keep older OpenShield-to-OpenShield peers working.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    #[serde(alias = "protocol_version")]
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    #[serde(alias = "server_info")]
    pub server_info: Implementation,
}

/// Client capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<RootsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RootsCapability {
    #[serde(default, alias = "list_changed")]
    pub list_changed: bool,
}

/// Server capabilities.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServerCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PromptsCapability {
    #[serde(default, alias = "list_changed")]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ResourcesCapability {
    #[serde(default)]
    pub subscribe: bool,
    #[serde(default, alias = "list_changed")]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolsCapability {
    #[serde(default, alias = "list_changed")]
    pub list_changed: bool,
}

/// Implementation info (name + version).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Implementation {
    pub name: String,
    pub version: String,
}

/// Tool definition from `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "input_schema"
    )]
    pub input_schema: Option<Value>,
}

/// Result of `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsListResult {
    #[serde(default)]
    pub tools: Vec<McpTool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "next_cursor"
    )]
    pub next_cursor: Option<String>,
}

/// Params for `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallToolParams {
    pub name: String,
    pub arguments: Value,
}

/// Result of `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    #[serde(default)]
    pub content: Vec<ToolContent>,
    /// The result as a JSON value, from servers that declare an output
    /// schema. Such servers usually repeat it as text in `content`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "structured_content"
    )]
    pub structured_content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "is_error")]
    pub is_error: Option<bool>,
}

/// Content returned by a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToolContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType", alias = "mime_type")]
        mime_type: String,
    },
    #[serde(rename = "audio")]
    Audio {
        data: String,
        #[serde(rename = "mimeType", alias = "mime_type")]
        mime_type: String,
    },
    #[serde(rename = "resource")]
    Resource { resource: EmbeddedResource },
    /// A pointer to a resource the server can serve, without its contents.
    #[serde(rename = "resource_link")]
    ResourceLink {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// A kind of content added after this client was written. One such
    /// block must not make the rest of the result unreadable.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedResource {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "mime_type")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

impl CallToolResult {
    /// Extract all text content as a single string.
    #[allow(dead_code)]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|c| match c {
                ToolContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_rpc_request_serialization() {
        let req = JsonRpcRequest::new("tools/list", None);
        let json =
            serde_json::to_string(&req).expect("JSON-RPC request serialization should not fail");
        assert!(json.contains("\"jsonrpc\":\"2.0\""));
        assert!(json.contains("\"method\":\"tools/list\""));
        assert!(json.contains("\"id\":"));
    }

    #[test]
    fn test_json_rpc_response_parsing() {
        let raw = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
        let resp: JsonRpcResponse =
            serde_json::from_str(raw).expect("JSON-RPC response parsing should not fail");
        assert_eq!(resp.id, 1);
        assert!(resp.result.is_some());
        assert!(resp.error.is_none());
    }

    #[test]
    fn test_json_rpc_error_parsing() {
        let raw =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#;
        let resp: JsonRpcResponse =
            serde_json::from_str(raw).expect("JSON-RPC response parsing should not fail");
        assert!(resp.error.is_some());
        let err = resp.error.expect("JSON-RPC response should contain error");
        assert_eq!(err.code, -32601);
        assert_eq!(err.message, "Method not found");
    }

    #[test]
    fn test_call_tool_result_text() {
        let result = CallToolResult {
            content: vec![
                ToolContent::Text {
                    text: "Hello".to_string(),
                },
                ToolContent::Text {
                    text: "World".to_string(),
                },
            ],
            structured_content: None,
            is_error: None,
        };
        assert_eq!(result.text(), "Hello\nWorld");
    }

    #[test]
    fn test_initialize_params_serialization() {
        let params = InitializeParams {
            protocol_version: MCP_PROTOCOL_VERSION.to_string(),
            capabilities: ClientCapabilities::default(),
            client_info: Implementation {
                name: "openshield".to_string(),
                version: crate::VERSION.to_string(),
            },
        };
        let json =
            serde_json::to_string(&params).expect("JSON-RPC params serialization should not fail");
        assert!(json.contains("openshield"));
        assert!(json.contains(MCP_PROTOCOL_VERSION));
        // MCP is camelCase on the wire.
        assert!(json.contains("\"protocolVersion\""));
        assert!(json.contains("\"clientInfo\""));
    }

    #[test]
    fn test_spec_initialize_result_parses() {
        let raw = r#"{"protocolVersion":"2024-11-05","capabilities":{"tools":{},"logging":{}},"serverInfo":{"name":"fake","version":"1.0"}}"#;
        let result: InitializeResult = serde_json::from_str(raw).expect("spec initialize result");
        assert_eq!(result.protocol_version, "2024-11-05");
        assert_eq!(result.server_info.name, "fake");
        let tools = result.capabilities.tools.expect("tools capability");
        assert!(!tools.list_changed);
    }

    #[test]
    fn test_legacy_snake_case_initialize_result_still_parses() {
        let raw = r#"{"protocol_version":"2024-11-05","capabilities":{"tools":{"list_changed":true}},"server_info":{"name":"old","version":"0.1"}}"#;
        let result: InitializeResult = serde_json::from_str(raw).expect("legacy initialize result");
        assert!(result.capabilities.tools.expect("tools").list_changed);
    }

    #[test]
    fn test_spec_tools_list_and_call_result_parse() {
        let raw = r#"{"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object"}}],"nextCursor":"c2"}"#;
        let list: ToolsListResult = serde_json::from_str(raw).expect("tools/list");
        assert_eq!(list.tools[0].name, "echo");
        assert!(list.tools[0].input_schema.is_some());
        assert_eq!(list.next_cursor.as_deref(), Some("c2"));

        let raw =
            r#"{"content":[{"type":"image","data":"AA==","mimeType":"image/png"}],"isError":true}"#;
        let call: CallToolResult = serde_json::from_str(raw).expect("tools/call");
        assert_eq!(call.is_error, Some(true));
        assert!(
            matches!(&call.content[0], ToolContent::Image { mime_type, .. } if mime_type == "image/png")
        );
    }

    #[test]
    fn newer_content_kinds_do_not_spoil_a_result() {
        let raw = r#"{"content":[
            {"type":"text","text":"first"},
            {"type":"resource_link","uri":"file:///a.rs","name":"a.rs"},
            {"type":"audio","data":"AA==","mimeType":"audio/wav"},
            {"type":"hologram","depth":3},
            {"type":"text","text":"last"}],
            "structuredContent":{"n":1}}"#;
        let call: CallToolResult = serde_json::from_str(raw).expect("tools/call");
        assert_eq!(call.content.len(), 5);
        assert!(
            matches!(&call.content[1], ToolContent::ResourceLink { uri, .. } if uri == "file:///a.rs")
        );
        assert!(matches!(&call.content[3], ToolContent::Unknown));
        assert_eq!(call.text(), "first\nlast");
        assert_eq!(call.structured_content, Some(serde_json::json!({"n": 1})));
    }
}
