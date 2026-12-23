//! Helpers for running MCP tools as OpenShield tools: argument parsing and
//! result formatting. The tools themselves are built by
//! [crate::mcp::pool::McpPool], which owns every MCP connection.

use serde_json::Value;

use crate::mcp::protocol::{CallToolResult, McpTool};

/// Turn a tool-call argument string into the MCP `arguments` object:
/// JSON passes through, anything else becomes `{"input": <text>}`.
pub(crate) fn parse_tool_arguments(args: &str) -> Value {
    if args.trim().is_empty() {
        return Value::Object(serde_json::Map::new());
    }
    serde_json::from_str(args).unwrap_or_else(|_| {
        let mut map = serde_json::Map::new();
        map.insert("input".to_string(), Value::String(args.to_string()));
        Value::Object(map)
    })
}

/// Format a CallToolResult into a human-readable string.
pub(crate) fn format_call_result(result: &CallToolResult) -> String {
    let mut output = String::new();

    for content in &result.content {
        match content {
            crate::mcp::protocol::ToolContent::Text { text } => {
                output.push_str(text);
                output.push('\n');
            }
            crate::mcp::protocol::ToolContent::Image { data, mime_type } => {
                output.push_str(&format!("[Image: {} ({} bytes)]\n", mime_type, data.len()));
            }
            crate::mcp::protocol::ToolContent::Audio { data, mime_type } => {
                output.push_str(&format!("[Audio: {} ({} bytes)]\n", mime_type, data.len()));
            }
            crate::mcp::protocol::ToolContent::Resource { resource } => {
                output.push_str(&format!("[Resource: {}]\n", resource.uri));
                if let Some(text) = &resource.text {
                    output.push_str(text);
                    output.push('\n');
                }
            }
            crate::mcp::protocol::ToolContent::ResourceLink {
                uri,
                name,
                description,
            } => {
                output.push_str(&format!("[Resource link: {uri}"));
                for part in [name, description].into_iter().flatten() {
                    output.push_str(&format!(" - {part}"));
                }
                output.push_str("]\n");
            }
            crate::mcp::protocol::ToolContent::Unknown => {
                output.push_str("[Content of a kind this client cannot show]\n");
            }
        }
    }

    // A server with an output schema may send the value alone.
    if output.trim().is_empty()
        && let Some(value) = &result.structured_content
    {
        output.push_str(&serde_json::to_string_pretty(value).unwrap_or_default());
        output.push('\n');
    }

    if result.is_error == Some(true) {
        output.push_str("\n[Tool reported an error]\n");
    }

    output.trim().to_string()
}

/// Build OpenShield ToolDefinition schemas from MCP tools for LLM tool calling.
#[allow(dead_code)]
pub fn mcp_tool_to_definition(tool: &McpTool) -> super::ToolDef {
    super::ToolDef {
        name: tool.name.clone(),
        description: tool.description.clone().unwrap_or_default(),
        parameters: tool.input_schema.clone().unwrap_or_else(|| {
            serde_json::json!({
                "type": "object",
                "properties": {}
            })
        }),
    }
}
