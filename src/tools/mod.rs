pub mod android;
pub mod r#async;
pub mod checkpoint;
pub mod custom;
pub mod detection;
pub mod edit;
pub mod fs;
pub mod git;
pub mod lsp;
pub mod mcp;
pub mod refactor;
pub mod search;
pub mod terminal;
pub mod test_runner;

pub use r#async::AsyncToolExecutor;
pub use checkpoint::{CheckpointStack, restore_checkpoint, save_checkpoint};
pub use detection::{ToolBatch, ToolSuggestion, detect_tool_suggestions};
pub use git::GitTool;

use anyhow::Result;
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[allow(dead_code)]
/// Tool definition for schema-based tools (e.g., MCP tools).
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn execute(&self, args: &str) -> Result<String>;

    /// Namespaced key the deny list matches in addition to `name()`:
    /// `mcp:<server>:<tool>` for MCP tools, `plugin:<name>` for hook
    /// plugins. Keeps a plugin or MCP tool from switching off a native tool
    /// that happens to share its name.
    fn policy_key(&self) -> Option<String> {
        None
    }

    /// JSON schema of the tool's arguments, when the tool declares one
    /// (MCP tools do). `None` uses the built-in per-name schemas.
    fn input_schema(&self) -> Option<Value> {
        None
    }
}

/// Deny-list key of one tool on an MCP server (`tools_disabled` entry).
pub fn mcp_tool_key(server: &str, tool: &str) -> String {
    format!("mcp:{server}:{tool}")
}

/// Split an `mcp:<server>:<tool>` key. Server names never contain ':'.
#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
pub fn parse_mcp_tool_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix("mcp:")?;
    let (server, tool) = rest.split_once(':')?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// Deny-list key of a hook plugin (the process-wide set; `plugins_disabled`
/// itself holds bare plugin names).
pub fn plugin_key(name: &str) -> String {
    format!("plugin:{name}")
}

/// Async tool trait for tools that need async I/O (LSP, network, etc.)
#[async_trait::async_trait]
#[allow(clippy::double_must_use)]
pub trait AsyncTool: Send + Sync {
    fn name(&self) -> &str;
    #[allow(dead_code)]
    fn description(&self) -> &str;
    async fn execute_async(&self, args: &str) -> anyhow::Result<String>;
}

/// Global cache for MCP-discovered tools, populated after MCP initialization.
static MCP_TOOLS: Mutex<Vec<Arc<dyn Tool>>> = Mutex::new(Vec::new());

/// Global cache for plugin tools, populated when PluginRegistry loads.
static PLUGIN_TOOLS: Mutex<Vec<Arc<dyn Tool>>> = Mutex::new(Vec::new());

/// Register MCP tools into the global cache. Called after MCP discovery.
pub fn register_mcp_tools(tools: Vec<Arc<dyn Tool>>) {
    if let Ok(mut guard) = MCP_TOOLS.lock() {
        guard.clear();
        guard.extend(tools);
    }
}

/// Register plugin tools into the global cache. Called after plugin discovery.
pub fn register_plugin_tools(tools: Vec<Arc<dyn Tool>>) {
    if let Ok(mut guard) = PLUGIN_TOOLS.lock() {
        guard.clear();
        guard.extend(tools);
    }
}

/// Tool names switched off in config (`tools_disabled` + `plugins_disabled`).
static DISABLED_TOOLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Apply the config's tool/plugin switches to the process-wide registry.
/// Called after every config load so a toggle from the desktop app takes
/// effect on the next turn without a restart.
pub fn apply_tool_policy(config: &crate::config::Config) {
    set_disabled_tools(disabled_set(config));
    edit::set_edit_config(&config.edit);
}

/// The deny list a config implies: `tools_disabled` as written (bare names
/// and `mcp:<server>:<tool>` keys) plus `plugin:<name>` for every disabled
/// plugin, so switching a plugin off never hides a built-in tool that
/// shares its name.
pub fn disabled_set(config: &crate::config::Config) -> Vec<String> {
    config
        .tools_disabled
        .iter()
        .cloned()
        .chain(config.plugins_disabled.iter().map(|p| plugin_key(p)))
        .collect()
}

/// Replace the disabled-tool set.
pub fn set_disabled_tools(names: impl IntoIterator<Item = String>) {
    if let Ok(mut guard) = DISABLED_TOOLS.lock() {
        guard.clear();
        guard.extend(names.into_iter().filter(|n| !n.trim().is_empty()));
        guard.sort();
        guard.dedup();
    }
}

/// True when `name` is switched off in config.
pub fn is_tool_disabled(name: &str) -> bool {
    DISABLED_TOOLS
        .lock()
        .map(|g| g.iter().any(|n| n == name))
        .unwrap_or(false)
}

/// Turn `name` on (remove from the deny list) or off (add it). Returns true
/// when the list changed. Used for both `tools_disabled` and
/// `plugins_disabled`.
pub fn set_name_enabled(disabled: &mut Vec<String>, name: &str, enabled: bool) -> bool {
    let present = disabled.iter().any(|n| n == name);
    if enabled && present {
        disabled.retain(|n| n != name);
        true
    } else if !enabled && !present {
        disabled.push(name.to_string());
        disabled.sort();
        true
    } else {
        false
    }
}

/// Drop every tool whose name is in `disabled`.
pub fn filter_disabled(tools: Vec<Arc<dyn Tool>>, disabled: &[String]) -> Vec<Arc<dyn Tool>> {
    if disabled.is_empty() {
        return tools;
    }
    tools
        .into_iter()
        .filter(|t| {
            let key = t.policy_key();
            !disabled.iter().any(|d| {
                d == t.name()
                    || key.as_deref() == Some(d.as_str())
                    // An MCP tool such as `files.read` is offered as
                    // `files_read`; its own name still turns it off.
                    || crate::mcp::pool::model_safe_name(d) == t.name()
            })
        })
        .collect()
}

/// Names every built-in (native + capability) tool answers to; MCP tools
/// that collide with one are exposed as `<server>__<tool>`.
pub fn builtin_tool_names() -> Vec<String> {
    get_native_tools()
        .iter()
        .chain(get_capability_tools().iter())
        .map(|t| t.name().to_string())
        .collect()
}

/// Where a tool comes from, for the desktop tool manager.
#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Native,
    Capability,
    Mcp,
    Custom,
    Plugin,
}

/// One row of the tool catalog: every registered tool, enabled or not.
#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolCatalogEntry {
    pub name: String,
    pub description: String,
    pub source: ToolSource,
    /// Namespaced deny-list key, when the tool has one (MCP, plugins).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Every registered tool with its source, ignoring the disabled set.
#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
pub fn tool_catalog() -> Vec<ToolCatalogEntry> {
    fn push(out: &mut Vec<ToolCatalogEntry>, tools: &[Arc<dyn Tool>], source: ToolSource) {
        for t in tools {
            if out.iter().any(|e| e.name == t.name()) {
                continue;
            }
            out.push(ToolCatalogEntry {
                name: t.name().to_string(),
                description: t.description().to_string(),
                source,
                key: t.policy_key(),
            });
        }
    }
    let mut out = Vec::new();
    push(&mut out, &get_native_tools(), ToolSource::Native);
    push(&mut out, &get_capability_tools(), ToolSource::Capability);
    if let Ok(mcp) = MCP_TOOLS.lock() {
        push(&mut out, &mcp, ToolSource::Mcp);
    }
    push(
        &mut out,
        &crate::tools::custom::get_custom_tools(),
        ToolSource::Custom,
    );
    if let Ok(plugins) = PLUGIN_TOOLS.lock() {
        push(&mut out, &plugins, ToolSource::Plugin);
    }
    out
}

/// Get all enabled native + capability + MCP + custom + plugin tools.
pub fn get_tools() -> Vec<Arc<dyn Tool>> {
    let disabled = DISABLED_TOOLS.lock().map(|g| g.clone()).unwrap_or_default();
    filter_disabled(get_all_tools(), &disabled)
}

/// Every registered tool, including ones switched off in config.
pub fn get_all_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(android::AndroidTool),
        Arc::new(edit::EditTool),
        Arc::new(fs::FsTool),
        Arc::new(git::GitTool),
        Arc::new(lsp::LspTool),
        Arc::new(refactor::RefactorTool),
        Arc::new(search::SearchTool),
        Arc::new(search::GrepTool),
        Arc::new(terminal::TerminalTool),
        Arc::new(test_runner::TestTool),
    ];

    // Add all capability tools (web, media, memory, productivity, etc.)
    for cap_tool in crate::capabilities::get_capability_tools() {
        tools.push(cap_tool);
    }

    // Add MCP-discovered tools
    if let Ok(mcp) = MCP_TOOLS.lock() {
        for tool in mcp.iter() {
            tools.push(Arc::clone(tool));
        }
    }

    // Add custom user-defined tools
    for tool in crate::tools::custom::get_custom_tools() {
        tools.push(tool);
    }

    // Add plugin tools
    if let Ok(plugins) = PLUGIN_TOOLS.lock() {
        for tool in plugins.iter() {
            tools.push(Arc::clone(tool));
        }
    }
    tools
}

/// Convert all available tools to OpenAI-compatible tool definitions for function calling.
pub fn get_openai_tool_definitions() -> Vec<crate::providers::ToolDefinition> {
    use crate::providers::{ToolDefinition, ToolFunction};
    use serde_json::json;

    get_tools()
        .iter()
        .map(|tool| {
            let name = tool.name().to_string();
            let description = tool.description().to_string();

            // MCP tools bring their own JSON schema; everything else gets a
            // simple one based on the tool name.
            let own_schema = tool.input_schema().filter(|s| s.get("type").is_some());
            let parameters = match own_schema {
                Some(schema) => schema,
                None => match name.as_str() {
                "terminal" => json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The shell command to execute"
                        }
                    },
                    "required": ["command"]
                }),
                "fs" => json!({
                    "type": "object",
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": ["read", "write", "list", "tree", "stat", "glob", "find", "cat"],
                            "description": "The filesystem operation to perform"
                        },
                        "path": {
                            "type": "string",
                            "description": "The file or directory path"
                        },
                        "content": {
                            "type": "string",
                            "description": "Content to write (for write operation)"
                        },
                        "offset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Zero-based first line for read/cat pagination"
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Lines to return for read/cat (default 250, max 1000)"
                        }
                    },
                    "required": ["operation", "path"]
                }),
                "android" => json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The Android operation to perform. Format: '<category> <operation> <args>'. Categories: files (list/read/write/delete), sms (list/send), contacts (list), calendar (list), clipboard (get/set), camera (capture), location, battery, wifi, apps (list/open/screenshot/info), notifications, device (info/storage/display). Examples: 'files list /sdcard', 'sms list 10', 'clipboard get', 'device info'"
                        }
                    },
                    "required": ["command"]
                }),
                "git" => json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The git subcommand to run (e.g., 'status', 'log', 'diff')"
                        },
                        "args": {
                            "type": "string",
                            "description": "Optional flags/paths; quoted arguments supported, shell operators rejected"
                        },
                        "repo": {
                            "type": "string",
                            "description": "Path to the repository to run against. REQUIRED whenever the target repo is not the current working directory."
                        }
                    },
                    "required": ["command"]
                }),
                "search" => json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Regex pattern; multi-word patterns are preserved"
                        },
                        "path": {
                            "type": "string",
                            "description": "Existing file/directory, relative to the current checkout (default .)"
                        },
                        "ext": {
                            "type": "string",
                            "description": "Optional ripgrep file type, such as rust or python"
                        },
                        "ignore_case": {
                            "type": "boolean",
                            "description": "Case-insensitive matching (default false)"
                        }
                    },
                    "required": ["query"]
                }),
                "grep" => json!({
                    "type": "object",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "The regex pattern to search for"
                        },
                        "path": {
                            "type": "string",
                            "description": "The file or directory to search in"
                        }
                    },
                    "required": ["pattern", "path"]
                }),
                "test" => json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The project directory to run tests in"
                        },
                        "framework": {
                            "type": "string",
                            "enum": ["auto", "cargo", "jest", "pytest", "go"],
                            "description": "The test framework to use (auto-detect if not specified)"
                        }
                    },
                    "required": ["path"]
                }),
                "edit" => json!({
                    "type": "object",
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": ["write", "replace", "patch"],
                            "description": "write overwrites; replace/patch require unique exact old_string and new_string. Use fs to read"
                        },
                        "file": {
                            "type": "string",
                            "description": "The file path to edit"
                        },
                        "old_string": {
                            "type": "string",
                            "description": "Exact unique text to replace, including whitespace and newlines"
                        },
                        "new_string": {
                            "type": "string",
                            "description": "For write/replace/patch: the new content or replacement text"
                        }
                    },
                    "required": ["operation", "file"]
                }),
                "refactor" => json!({
                    "type": "object",
                    "properties": {
                        "operation": {
                            "type": "string",
                            "enum": ["extract_function", "rename_symbol", "inline_variable"],
                            "description": "The refactoring operation"
                        },
                        "file": {
                            "type": "string",
                            "description": "The file path to refactor"
                        },
                        "line": {
                            "type": "integer",
                            "description": "Line number (LSP convention, 0-based)"
                        },
                        "column": {
                            "type": "integer",
                            "description": "Column number (LSP convention, 0-based)"
                        },
                        "new_name": {
                            "type": "string",
                            "description": "New symbol name (required for rename_symbol)"
                        }
                    },
                    "required": ["operation", "file", "line", "column"]
                }),
                // Matches the positional interface in tools/lsp.rs:
                //   lsp <symbols|def|hover|diagnostics> <file> [line] [col]
                "lsp" => json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "enum": ["symbols", "def", "hover", "diagnostics"],
                            "description": "The LSP command: symbols (list document symbols), def (go to definition), hover (type info), diagnostics (file issues)"
                        },
                        "file": {
                            "type": "string",
                            "description": "The file path (use \"/all\" with diagnostics for all files)"
                        },
                        "line": {
                            "type": "integer",
                            "description": "Line number (required for def/hover)"
                        },
                        "column": {
                            "type": "integer",
                            "description": "Column number (required for def/hover)"
                        }
                    },
                    "required": ["command", "file"]
                }),
                // Web & Search capabilities
                "web" | "web_search" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["search", "scrape"],
                            "description": "search = DuckDuckGo query, scrape = fetch a URL's text",
                            "default": "search"
                        },
                        "query": {
                            "type": "string",
                            "description": "The search query (for action=search)"
                        },
                        "url": {
                            "type": "string",
                            "description": "The URL to scrape (for action=scrape)"
                        }
                    },
                    "required": []
                }),
                "browser" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["navigate", "snapshot", "click", "type"],
                            "description": "navigate = open URL and read text, snapshot = screenshot PNG, click = click CSS selector, type = type text into CSS selector"
                        },
                        "url": {
                            "type": "string",
                            "description": "The URL (required for navigate, optional for snapshot)"
                        },
                        "selector": {
                            "type": "string",
                            "description": "CSS selector (for click/type)"
                        },
                        "text": {
                            "type": "string",
                            "description": "Text to type (for type action)"
                        }
                    },
                    "required": ["action"]
                }),
                "x_search" => json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The X/Twitter search query"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of posts to return",
                            "default": 10
                        }
                    },
                    "required": ["query"]
                }),
                // Media capabilities
                "vision" => json!({
                    "type": "object",
                    "properties": {
                        "image_path": {
                            "type": "string",
                            "description": "Path to the image file to analyze"
                        },
                        "prompt": {
                            "type": "string",
                            "description": "What to look for in the image"
                        }
                    },
                    "required": ["image_path"]
                }),
                "image_gen" => json!({
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "The image generation prompt"
                        },
                        "aspect_ratio": {
                            "type": "string",
                            "enum": ["landscape", "portrait", "square"],
                            "description": "Aspect ratio of the generated image",
                            "default": "landscape"
                        }
                    },
                    "required": ["prompt"]
                }),
                "video" => json!({
                    "type": "object",
                    "properties": {
                        "video_path": {
                            "type": "string",
                            "description": "Path to the video file to analyze"
                        },
                        "prompt": {
                            "type": "string",
                            "description": "What to analyze in the video"
                        }
                    },
                    "required": ["video_path"]
                }),
                "video_gen" => json!({
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "The video generation prompt"
                        },
                        "duration": {
                            "type": "integer",
                            "description": "Duration in seconds",
                            "default": 5
                        }
                    },
                    "required": ["prompt"]
                }),
                "tts" => json!({
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "description": "The text to convert to speech"
                        },
                        "output_path": {
                            "type": "string",
                            "description": "Optional output file path"
                        }
                    },
                    "required": ["text"]
                }),
                // Memory & Context capabilities
                "memory" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["add", "search", "list"],
                            "description": "add = save a memory, search = find memories, list = show all"
                        },
                        "content": {
                            "type": "string",
                            "description": "The memory text to save (for action=add)"
                        },
                        "query": {
                            "type": "string",
                            "description": "Search terms (for action=search)"
                        },
                        "target": {
                            "type": "string",
                            "enum": ["user", "memory"],
                            "description": "user = facts about the user, memory = agent notes (for action=add)",
                            "default": "memory"
                        }
                    },
                    "required": ["action"]
                }),
                "session_search" => json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The session search query"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum sessions to return",
                            "default": 5
                        }
                    },
                    "required": ["query"]
                }),
                "context_engine" => json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The context query"
                        },
                        "target": {
                            "type": "string",
                            "enum": ["session", "project", "global"],
                            "description": "Which memory layer to query",
                            "default": "session"
                        }
                    },
                    "required": ["query"]
                }),
                // Productivity capabilities
                "todo" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "add", "complete", "cancel", "clear"],
                            "description": "The todo action"
                        },
                        "task": {
                            "type": "string",
                            "description": "The task description (for add)"
                        },
                        "id": {
                            "type": "string",
                            "description": "Task ID (for complete/cancel)"
                        }
                    },
                    "required": ["action"]
                }),
                "cronjob" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "create", "remove"],
                            "description": "The cronjob action"
                        },
                        "schedule": {
                            "type": "string",
                            "description": "Cron schedule expression (for create, e.g. '0 9 * * *')"
                        },
                        "prompt": {
                            "type": "string",
                            "description": "The prompt or task to schedule (for create)"
                        },
                        "job_id": {
                            "type": "string",
                            "description": "Job name (for create: optional name; for remove: the job to remove)"
                        }
                    },
                    "required": ["action"]
                }),
                "skills" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "view", "create", "delete"],
                            "description": "list = all skills, view = read one skill, create = write a new skill, delete = remove a skill"
                        },
                        "name": {
                            "type": "string",
                            "description": "Skill name (for view/create/delete)"
                        },
                        "content": {
                            "type": "string",
                            "description": "Skill markdown content (for create)"
                        }
                    },
                    "required": ["action"]
                }),
                // Communication capabilities
                "messaging" => json!({
                    "type": "object",
                    "properties": {
                        "platform": {
                            "type": "string",
                            "enum": ["discord", "telegram", "slack", "matrix"],
                            "description": "The messaging platform"
                        },
                        "channel": {
                            "type": "string",
                            "description": "The channel or user to message"
                        },
                        "message": {
                            "type": "string",
                            "description": "The message content"
                        }
                    },
                    "required": ["platform", "channel", "message"]
                }),
                // Smart Home capabilities
                "homeassistant" | "home_assistant" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "toggle", "set"],
                            "description": "list = show devices, toggle = flip a device, set = set device state"
                        },
                        "entity": {
                            "type": "string",
                            "description": "Device/entity ID (for toggle/set)"
                        },
                        "state": {
                            "type": "string",
                            "description": "Desired state (for set)"
                        }
                    },
                    "required": ["action"]
                }),
                "spotify" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["play", "pause", "resume", "queue", "now-playing"],
                            "description": "play also handles search (free-text query). No next/previous support."
                        },
                        "query": {
                            "type": "string",
                            "description": "Track/search query (for play/queue)"
                        }
                    },
                    "required": ["action"]
                }),
                // Platform capabilities
                "yuanbao" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["query", "send"],
                            "description": "The Yuanbao action"
                        },
                        "group": {
                            "type": "string",
                            "description": "The group name or ID"
                        },
                        "message": {
                            "type": "string",
                            "description": "The message to send"
                        }
                    },
                    "required": ["action"]
                }),
                "computer_use" => json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["click", "type", "screenshot", "scroll", "key"],
                            "description": "The computer action"
                        },
                        "x": {
                            "type": "integer",
                            "description": "X coordinate (for click)"
                        },
                        "y": {
                            "type": "integer",
                            "description": "Y coordinate (for click)"
                        },
                        "text": {
                            "type": "string",
                            "description": "Text to type (for type action)"
                        }
                    },
                    "required": ["action"]
                }),
                // Agentic capabilities
                "moa" => json!({
                    "type": "object",
                    "properties": {
                        "task": {
                            "type": "string",
                            "description": "The task for the Mixture of Agents"
                        },
                        "agents": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "List of agent roles to use",
                            "default": ["architect", "implementer", "reviewer"]
                        }
                    },
                    "required": ["task"]
                }),
                "delegation" => json!({
                    "type": "object",
                    "properties": {
                        "agent": {
                            "type": "string",
                            "enum": ["claw", "opencode", "claude", "codex"],
                            "description": "The external agent to delegate to"
                        },
                        "task": {
                            "type": "string",
                            "description": "The task to delegate"
                        }
                    },
                    "required": ["agent", "task"]
                }),
                "clarify" => json!({
                    "type": "object",
                    "properties": {
                        "question": {
                            "type": "string",
                            "description": "The clarifying question to ask the user"
                        }
                    },
                    "required": ["question"]
                }),
                // Execution capabilities
                "code_execution" => json!({
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "The Python code to execute"
                        },
                        "language": {
                            "type": "string",
                            "enum": ["python"],
                            "description": "Only python is supported; safe to omit",
                            "default": "python"
                        },
                        "timeout": {
                            "type": "integer",
                            "description": "Timeout in seconds",
                            "default": 30
                        }
                    },
                    "required": ["code"]
                }),
                _ => json!({
                    "type": "object",
                    "properties": {
                        "args": {
                            "type": "string",
                            "description": "Arguments for the tool"
                        }
                    },
                    "required": ["args"]
                }),
                },
            };

            ToolDefinition {
                r#type: "function".to_string(),
                function: ToolFunction {
                    name,
                    description,
                    parameters,
                },
            }
        })
        .collect()
}

pub fn get_openai_tool_definitions_for(
    enabled: &[String],
) -> Vec<crate::providers::ToolDefinition> {
    get_openai_tool_definitions()
        .into_iter()
        // The list names OpenShield's own tools. An MCP server is switched on
        // in its own section, and its tools by `tools_disabled`.
        .filter(|definition| {
            enabled.is_empty()
                || enabled.contains(&definition.function.name)
                || MCP_TOOLS
                    .lock()
                    .is_ok_and(|mcp| mcp.iter().any(|t| t.name() == definition.function.name))
        })
        .collect()
}

/// Get only native tools (no capabilities, no MCP).
pub fn get_native_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(android::AndroidTool),
        Arc::new(edit::EditTool),
        Arc::new(fs::FsTool),
        Arc::new(git::GitTool),
        Arc::new(lsp::LspTool),
        Arc::new(refactor::RefactorTool),
        Arc::new(search::SearchTool),
        Arc::new(search::GrepTool),
        Arc::new(terminal::TerminalTool),
        Arc::new(test_runner::TestTool),
    ]
}

/// Get only capability tools.
pub fn get_capability_tools() -> Vec<Arc<dyn Tool>> {
    crate::capabilities::get_capability_tools()
}

/// Get all tool names and descriptions for system prompts.
#[allow(dead_code)]
pub fn get_all_tool_descriptions() -> Vec<(String, String)> {
    get_tools()
        .iter()
        .map(|t| (t.name().to_string(), t.description().to_string()))
        .collect()
}

/// Get all async-native tools (LSP, refactor).
pub fn get_async_tools() -> Vec<std::sync::Arc<dyn AsyncTool>> {
    let manager = crate::lsp::global_lsp_manager();
    vec![
        std::sync::Arc::new(lsp::LspAsyncTool::new(manager.clone())),
        std::sync::Arc::new(refactor::RefactorAsyncTool::new(manager)),
    ]
}

/// Find an async tool by name.
pub fn find_async_tool(name: &str) -> Option<std::sync::Arc<dyn AsyncTool>> {
    if is_tool_disabled(name) {
        return None;
    }
    get_async_tools().into_iter().find(|t| t.name() == name)
}

pub fn find_tool(name: &str) -> Option<Arc<dyn Tool>> {
    get_tools().into_iter().find(|tool| tool.name() == name)
}

/// Normalize JSON-formatted tool arguments to the CLI-style strings that tools expect.
/// When the model uses native function calling, arguments come as JSON objects like
/// `{"query": "fn main", "path": "src"}`. This converts them to the space-separated
/// format each tool's `execute()` method expects.
///
/// Running it on its own result changes nothing: the security checks and the
/// tool may each call it, and both have to end up with the same text.
pub fn normalize_tool_args(tool_name: &str, args: &str) -> String {
    let trimmed = args.trim();
    if !trimmed.starts_with('{') {
        return args.to_string();
    }

    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return args.to_string(),
    };

    let obj = match parsed.as_object() {
        Some(o) => o,
        None => return args.to_string(),
    };

    let get_str = |key: &str| -> Option<String> {
        obj.get(key).and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else {
                v.as_i64().map(|n| n.to_string())
            }
        })
    };

    // Models that fill in every field send "" for an option they do not want.
    let get_opt = |key: &str| get_str(key).filter(|value| !value.trim().is_empty());

    let has_space = |path: &str| path.contains(char::is_whitespace);

    let result = match tool_name {
        "terminal" => get_str("command"),
        "fs" => {
            if let (Some(operation), Some(path)) = (get_str("operation"), get_str("path")) {
                // The text form is split on spaces again by the tool: a path
                // with a space would be cut, and the rest written into the
                // wrong file. Such a call stays JSON and runs from its fields.
                if has_space(&path)
                    && matches!(
                        operation.as_str(),
                        "read" | "cat" | "write" | "list" | "stat"
                    )
                {
                    return args.to_string();
                }
                // Paging belongs to reads. Anywhere else it would be glued to
                // the path or, for a write, to the end of the file.
                let paged = matches!(operation.as_str(), "read" | "cat");
                let offset = get_opt("offset").filter(|_| paged);
                let limit = get_opt("limit").filter(|_| paged);
                // `fs find <path> <name>` gets its name in this field too.
                let operation_takes_content = matches!(operation.as_str(), "write" | "find");
                let operation = if operation == "read" && (offset.is_some() || limit.is_some()) {
                    "cat".to_string()
                } else {
                    operation
                };
                let mut result = format!("{} {}", operation, path);
                if let Some(content) = get_str("content").filter(|_| operation_takes_content) {
                    result.push(' ');
                    result.push_str(&content);
                }
                if let Some(offset) = offset {
                    result.push(' ');
                    result.push_str(&offset);
                    if let Some(limit) = limit {
                        result.push(' ');
                        result.push_str(&limit);
                    }
                } else if let Some(limit) = limit {
                    result.push_str(" 0 ");
                    result.push_str(&limit);
                }
                Some(result)
            } else {
                None
            }
        }
        "search" => {
            if let Some(query) = get_str("query") {
                let path = get_opt("path");
                if path.as_deref().is_some_and(has_space) {
                    return args.to_string();
                }
                let mut result = String::new();
                if let Some(path) = path {
                    result.push_str("--path ");
                    result.push_str(&path);
                    result.push(' ');
                }
                if let Some(ext) = get_opt("ext") {
                    result.push_str("--ext ");
                    result.push_str(&ext);
                    result.push(' ');
                }
                if obj.get("ignore_case").and_then(Value::as_bool) == Some(true) {
                    result.push_str("--ignore-case ");
                }
                result.push_str("-- ");
                result.push_str(&query);
                Some(result)
            } else {
                None
            }
        }
        "grep" => {
            if let (Some(pattern), Some(path)) = (get_str("pattern"), get_str("path")) {
                if has_space(&path) {
                    return args.to_string();
                }
                Some(format!("{} {}", pattern, path))
            } else {
                None
            }
        }
        "git" => {
            if let Some(command) = get_str("command") {
                let mut result = String::new();
                // Repo targeting: {"command":"status","repo":"/path/to/repo"}
                if let Some(repo) = get_opt("repo").or_else(|| get_opt("path")) {
                    if has_space(&repo) {
                        return args.to_string();
                    }
                    result.push_str(&format!("--repo {} ", repo));
                }
                result.push_str(&command);
                if let Some(args_str) = get_str("args") {
                    result.push(' ');
                    result.push_str(&args_str);
                }
                Some(result)
            } else {
                None
            }
        }
        "test" => {
            if let Some(path) = get_str("path") {
                let mut result = format!("run {}", path);
                if let Some(framework) = get_opt("framework") {
                    result.push(' ');
                    result.push_str(&framework);
                }
                Some(result)
            } else {
                None
            }
        }
        "edit" => (|| {
            // Accepts both {"file","old_string","new_string"} (implies replace)
            // and {"operation":"read|write|replace","file"/"path",...}.
            // Emits the exact CLI syntax EditTool::execute expects,
            // including the " ||| " delimiter for replace.
            let file = get_str("file").or_else(|| get_str("path"))?;
            // Same as fs: what the ` ||| `-separated text form would cut
            // stays JSON (the tool reads the fields itself).
            let ambiguous = file.contains(char::is_whitespace)
                || file.starts_with('~')
                || get_str("old_string")
                    .or_else(|| get_str("old_lines"))
                    // With the space that follows it in the text form, so
                    // that text ending in ` |||` counts as well.
                    .is_some_and(|old| format!("{old} ").contains(" ||| "));
            if ambiguous {
                return None;
            }
            let operation = get_str("operation").unwrap_or_else(|| {
                if get_str("old_string").is_some() {
                    "replace".to_string()
                } else if get_str("content").is_some() || get_str("new_string").is_some() {
                    "write".to_string()
                } else {
                    "read".to_string()
                }
            });
            match operation.as_str() {
                "read" => Some(format!("read {}", file)),
                "write" => {
                    let content = get_str("content").or_else(|| get_str("new_string"))?;
                    Some(format!("write {} {}", file, content))
                }
                "replace" | "patch" => {
                    let old = get_str("old_string").or_else(|| get_str("old_lines"))?;
                    let new = get_str("new_string")
                        .or_else(|| get_str("content"))
                        .or_else(|| get_str("new_lines"))?;
                    Some(format!("{} {} {} ||| {}", operation, file, old, new))
                }
                _ => None,
            }
        })(),
        "refactor" => {
            // Positional interface (tools/refactor.rs):
            //   refactor <operation> <file> <line> <col> [new_name]
            if let (Some(operation), Some(file)) = (get_str("operation"), get_str("file")) {
                let line = get_opt("line").unwrap_or_else(|| "0".to_string());
                let col = get_opt("column").unwrap_or_else(|| "0".to_string());
                let mut result = format!("{} {} {} {}", operation, file, line, col);
                if let Some(name) = get_opt("new_name") {
                    result.push(' ');
                    result.push_str(&name);
                }
                Some(result)
            } else {
                None
            }
        }
        "lsp" => (|| {
            // Positional interface (tools/lsp.rs):
            //   lsp <symbols|def|hover|diagnostics> <file> [line] [col]
            let command = get_str("command")?;
            // Tolerate alternate spellings the implementation accepts.
            let command = match command.as_str() {
                "definition" | "goto_definition" => "def",
                other => other,
            };
            let file = get_str("file")?;
            let mut result = format!("{} {}", command, file);
            if let Some(line) = get_opt("line") {
                result.push(' ');
                result.push_str(&line);
                if let Some(col) = get_opt("column").or_else(|| get_opt("col")) {
                    result.push(' ');
                    result.push_str(&col);
                }
            }
            Some(result)
        })(),
        "memory" => (|| {
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let action = get_str("action").unwrap_or_else(|| {
                if get_str("content").is_some() {
                    "add".to_string()
                } else if get_str("query").is_some() {
                    // Ambiguous: memory schema says query = "search query OR content
                    // to add". K3 uses query for both; default to add when the
                    // content is long/sentence-like, else search.
                    "add".to_string()
                } else {
                    "list".to_string()
                }
            });
            match action.as_str() {
                "add" | "save" => {
                    let content = get_str("content")
                        .or_else(|| get_str("query"))
                        .or_else(|| get_str("text"))?;
                    let target = get_str("target").unwrap_or_else(|| "memory".to_string());
                    Some(format!("--add {} --target {}", content, target))
                }
                "search" | "find" | "semantic" => {
                    let q = get_str("query").or_else(|| get_str("content"))?;
                    Some(format!("--search {}", q))
                }
                "list" => Some("--list".to_string()),
                _ => None,
            }
        })(),
        "session_search" => (|| {
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let query = get_str("query")?;
            let mut result = query;
            if let Some(limit) = get_opt("limit") {
                result.push_str(&format!(" --limit {}", limit));
            }
            Some(result)
        })(),
        "context_engine" => (|| {
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let query = get_str("query")?;
            let mut result = query;
            if let Some(skill) = get_opt("inject").or_else(|| get_opt("skill")) {
                result.push_str(&format!(" --inject {}", skill));
            }
            Some(result)
        })(),
        "todo" => {
            // TodoTool (capabilities/productivity.rs):
            //   todo --add <task> | --complete <id> | --cancel <id> | --list | --clear
            if let Some(args_str) = get_str("args") {
                Some(args_str)
            } else {
                let action = get_str("action").unwrap_or_else(|| {
                    if get_str("task").is_some() {
                        "add".to_string()
                    } else {
                        "list".to_string()
                    }
                });
                match action.as_str() {
                    "add" => get_str("task").map(|task| format!("--add {}", task)),
                    "complete" => get_str("id").map(|id| format!("--complete {}", id)),
                    "cancel" => get_str("id").map(|id| format!("--cancel {}", id)),
                    "clear" => Some("--clear".to_string()),
                    "list" => Some("--list".to_string()),
                    _ => None,
                }
            }
        }
        "cronjob" => (|| {
            // CronjobTool (capabilities/productivity.rs):
            //   cronjob --create --schedule <cron> --prompt <task> [--name <name>] | --list | --remove <name>
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let action = get_str("action").unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "create" => {
                    // Matches CronjobTool defaults: schedule is optional,
                    // prompt is required.
                    let schedule = get_opt("schedule").unwrap_or_else(|| "0 9 * * *".to_string());
                    let prompt = get_str("prompt")?;
                    let mut result =
                        format!("--create --schedule {} --prompt {}", schedule, prompt);
                    if let Some(name) = get_opt("name").or_else(|| get_opt("job_id")) {
                        result.push_str(&format!(" --name {}", name));
                    }
                    Some(result)
                }
                "remove" => {
                    let name = get_str("job_id").or_else(|| get_str("name"))?;
                    Some(format!("--remove {}", name))
                }
                "list" => Some("--list".to_string()),
                _ => None,
            }
        })(),
        "skills" => (|| {
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let action = get_str("action").unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "list" | "reload" => Some("--list".to_string()),
                "view" | "get" | "show" | "trigger" => {
                    let name = get_str("name")
                        .or_else(|| get_str("skill"))
                        .or_else(|| get_str("query"))?;
                    Some(format!("--view {}", name))
                }
                "create" | "add" => {
                    let name = get_str("name")?;
                    let content = get_str("content").unwrap_or_default();
                    Some(format!("--create {} {}", name, content))
                }
                "delete" | "remove" => {
                    let name = get_str("name")?;
                    Some(format!("--delete {}", name))
                }
                _ => None,
            }
        })(),
        // Web & Search capabilities
        "web" | "web_search" => (|| {
            // Scrape mode: explicit scrape action/url. Otherwise plain query —
            // NOTE: WebSearchTool treats the entire arg string as the query,
            // so never append flags here or they pollute the search terms.
            let action = get_str("action").unwrap_or_else(|| "search".to_string());
            if action == "scrape" {
                let url = get_str("url").or_else(|| get_str("query"))?;
                return Some(format!("--scrape {}", url));
            }
            get_str("query")
        })(),
        "browser" => (|| {
            let action = get_str("action").unwrap_or_else(|| {
                if get_str("url").is_some() {
                    "navigate".to_string()
                } else {
                    "snapshot".to_string()
                }
            });
            match action.as_str() {
                "navigate" | "visit" | "goto" | "open" | "extract" => {
                    let url = get_str("url")?;
                    Some(format!("--navigate {}", url))
                }
                "snapshot" | "screenshot" => {
                    let url = get_str("url").unwrap_or_default();
                    Some(format!("--snapshot {}", url).trim().to_string())
                }
                "click" => {
                    let sel = get_str("selector")?;
                    Some(format!("--click {}", sel))
                }
                "type" => {
                    let sel = get_str("selector")?;
                    let text = get_str("text")?;
                    Some(format!("--type {} {}", sel, text))
                }
                _ => None,
            }
        })(),
        "x_search" => (|| {
            let query = get_str("query")?;
            let mut result = query;
            if let Some(from) = get_opt("from_date").or_else(|| get_opt("from-date")) {
                result.push_str(&format!(" --from-date {}", from));
            }
            if let Some(to) = get_opt("to_date").or_else(|| get_opt("to-date")) {
                result.push_str(&format!(" --to-date {}", to));
            }
            Some(result)
        })(),
        // Media capabilities
        "vision" => {
            if let Some(image_path) = get_str("image_path") {
                let mut result = image_path;
                // The tool takes the question after `--question`; joined with
                // a space it became part of the file name.
                if let Some(prompt) = get_opt("prompt") {
                    result.push_str(&format!(" --question {}", prompt));
                }
                Some(result)
            } else {
                None
            }
        }
        "image_gen" => {
            if let Some(prompt) = get_str("prompt") {
                let mut result = prompt;
                if let Some(ratio) = get_opt("aspect_ratio") {
                    result.push_str(&format!(" --aspect-ratio {}", ratio));
                }
                Some(result)
            } else {
                None
            }
        }
        "video" => {
            if let Some(video_path) = get_str("video_path") {
                let mut result = video_path;
                if let Some(prompt) = get_opt("prompt") {
                    result.push_str(&format!(" {}", prompt));
                }
                Some(result)
            } else {
                None
            }
        }
        "video_gen" => {
            if let Some(prompt) = get_str("prompt") {
                let mut result = prompt;
                if let Some(duration) = get_opt("duration") {
                    result.push_str(&format!(" --duration {}", duration));
                }
                Some(result)
            } else {
                None
            }
        }
        "tts" => {
            if let Some(text) = get_str("text") {
                let mut result = text;
                if let Some(path) = get_opt("output_path") {
                    result.push_str(&format!(" --output {}", path));
                }
                Some(result)
            } else {
                None
            }
        }
        // Communication capabilities
        "messaging" => {
            if let (Some(platform), Some(channel), Some(message)) =
                (get_str("platform"), get_str("channel"), get_str("message"))
            {
                Some(format!("{} {} {}", platform, channel, message))
            } else {
                None
            }
        }
        // Smart Home capabilities
        "homeassistant" | "home_assistant" => (|| {
            if let Some(args_str) = get_str("args") {
                return Some(args_str);
            }
            let action = get_str("action").unwrap_or_else(|| "list".to_string());
            match action.as_str() {
                "list" | "status" => Some("--list".to_string()),
                "toggle" | "turn_on" | "turn_off" => get_str("entity")
                    .or_else(|| get_str("device_id"))
                    .map(|e| format!("--toggle {}", e)),
                "set" => {
                    let entity = get_str("entity").or_else(|| get_str("device_id"))?;
                    let state = get_str("state").or_else(|| get_str("value"))?;
                    Some(format!("--set {} {}", entity, state))
                }
                _ => None,
            }
        })(),
        "spotify" => (|| {
            let action = get_str("action")?;
            let query = get_str("query").or_else(|| get_str("track"));
            match action.as_str() {
                // No dedicated search subcommand — --play takes a free-text query.
                "play" | "search" | "next" | "previous" => query.map(|q| format!("--play {}", q)),
                "pause" => Some("--pause".to_string()),
                "resume" => Some("--resume".to_string()),
                "queue" => query.map(|q| format!("--queue {}", q)),
                "now-playing" | "now_playing" | "nowplaying" => Some("--now-playing".to_string()),
                _ => None,
            }
        })(),
        // Platform capabilities
        "yuanbao" => {
            if let Some(action) = get_str("action") {
                let mut result = action;
                if let Some(group) = get_opt("group") {
                    result.push_str(&format!(" --group {}", group));
                }
                if let Some(message) = get_str("message") {
                    result.push_str(&format!(" {}", message));
                }
                Some(result)
            } else {
                None
            }
        }
        "computer_use" => {
            if let Some(action) = get_str("action") {
                let mut result = action;
                if let (Some(x), Some(y)) = (get_str("x"), get_str("y")) {
                    result.push_str(&format!(" {} {}", x, y));
                }
                if let Some(text) = get_str("text") {
                    result.push_str(&format!(" {}", text));
                }
                Some(result)
            } else {
                None
            }
        }
        // Agentic capabilities
        "moa" => get_str("task"),
        "delegation" => {
            if let (Some(agent), Some(task)) = (get_str("agent"), get_str("task")) {
                Some(format!("{} {}", agent, task))
            } else {
                None
            }
        }
        "clarify" => get_str("question"),
        // Execution capabilities
        "code_execution" => (|| {
            // Emit bare code only — the tool is python3-only and treats the whole
            // arg string as source (a "python <code>" prefix lands IN the file).
            let code = get_str("code")?;
            let mut result = code;
            if let Some(timeout) = get_opt("timeout") {
                result.push_str(&format!(" --timeout {}", timeout));
            }
            if let Some(venv) = get_opt("venv") {
                result.push_str(&format!(" --venv {}", venv));
            }
            Some(result)
        })(),
        "android" => (|| {
            // Schema exposes a single "command" string ('<category> <operation> <args>');
            // also tolerate split fields.
            if let Some(command) = get_str("command") {
                return Some(command);
            }
            let category = get_str("category")?;
            let mut result = category;
            if let Some(op) = get_str("operation").or_else(|| get_str("action")) {
                result.push_str(&format!(" {}", op));
            }
            if let Some(rest) = get_str("args").or_else(|| get_str("value")) {
                result.push_str(&format!(" {}", rest));
            }
            Some(result)
        })(),
        _ => get_str("args"),
    };

    match result {
        // A value that is itself a JSON call: decode it here, to the end. The
        // next caller would, into something nobody has checked.
        Some(text) if text != args => normalize_tool_args(tool_name, &text),
        _ => args.to_string(),
    }
}

/// Find a tool by name and execute it with the given arguments,
/// automatically normalizing JSON-formatted args to CLI format.
pub fn execute_tool(name: &str, args: &str) -> Option<Result<String>> {
    let tool = find_tool(name)?;
    let normalized = normalize_tool_args(name, args);
    Some(tool.execute(&normalized))
}

/// Heuristic: does a tool's `Ok(...)` output actually report a failure?
/// Many tools return usage/error text as `Ok(String)` instead of `Err`,
/// which used to make every failed call record `success = true` in the DB.
/// Conservative: only matches on the *start* of the output to avoid
/// false positives from file contents that merely contain these phrases.
pub fn tool_output_indicates_failure(output: &str) -> bool {
    let head = output.trim_start();
    const FAILURE_PREFIXES: &[&str] = &[
        "Usage:",
        "Unknown ",
        "String not found",
        "String matched",
        "Patch context matched",
        "Invalid edit arguments",
        "old_string must",
        "Failed to",
        "Tool execution failed",
        "Command exited with status",
        "Command terminated by signal",
        "Security denied",
        "Approval required",
        "Not a git repository",
        "fatal:",
        "Error:",
        "error:",
        "No FAL_KEY",
        "No test framework detected",
        "No Python code provided",
        "No session database found",
        "No results found",
        "[stderr]: error",
    ];
    FAILURE_PREFIXES.iter().any(|p| head.starts_with(p))
}

#[cfg(test)]
mod normalize_tests {
    use super::*;

    #[test]
    fn edit_json_operation_write() {
        let args = r#"{"operation":"write","file":"/tmp/demo.txt","new_string":"hello world"}"#;
        assert_eq!(
            normalize_tool_args("edit", args),
            "write /tmp/demo.txt hello world"
        );
    }

    #[test]
    fn edit_json_operation_write_with_content_key() {
        let args = r#"{"operation":"write","path":"/tmp/demo.txt","content":"line1\nline2"}"#;
        assert_eq!(
            normalize_tool_args("edit", args),
            "write /tmp/demo.txt line1\nline2"
        );
    }

    #[test]
    fn edit_json_replace_uses_delimiter() {
        let args = r#"{"file":"/tmp/demo.txt","old_string":"foo bar","new_string":"baz"}"#;
        assert_eq!(
            normalize_tool_args("edit", args),
            "replace /tmp/demo.txt foo bar ||| baz"
        );
    }

    #[test]
    fn edit_json_operation_read() {
        let args = r#"{"operation":"read","file":"/tmp/demo.txt"}"#;
        assert_eq!(normalize_tool_args("edit", args), "read /tmp/demo.txt");
    }

    #[test]
    fn edit_plain_args_pass_through() {
        let args = "replace /tmp/demo.txt foo ||| bar";
        assert_eq!(normalize_tool_args("edit", args), args);
    }

    #[test]
    fn fs_json_read_range_maps_to_cat() {
        let args = r#"{"operation":"read","path":"/tmp/demo.txt","offset":90,"limit":140}"#;
        assert_eq!(normalize_tool_args("fs", args), "cat /tmp/demo.txt 90 140");
    }

    #[test]
    fn fs_json_cat_limit_defaults_offset_to_zero() {
        let args = r#"{"operation":"cat","path":"/tmp/demo.txt","limit":25}"#;
        assert_eq!(normalize_tool_args("fs", args), "cat /tmp/demo.txt 0 25");
    }

    #[test]
    fn paging_fields_stay_out_of_a_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        let call = |operation: &str, path: &std::path::Path| {
            let args = serde_json::json!({
                "operation": operation, "path": path, "content": "hello\n", "offset": 0, "limit": 250
            });
            execute_tool("fs", &args.to_string()).unwrap().unwrap()
        };
        call("write", &file);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
        assert!(call("list", dir.path()).contains("f.txt"));
        assert!(call("stat", &file).contains("6 bytes"));
        assert!(call("glob", &dir.path().join("*.txt")).contains("Found 1"));
        assert!(call("read", &file).contains("| hello"));
    }

    #[test]
    fn empty_optional_fields_count_as_missing() {
        for (tool, args, text) in [
            (
                "search",
                r#"{"query":"x","path":"","ext":"","ignore_case":false}"#,
                "-- x",
            ),
            ("git", r#"{"command":"status","repo":""}"#, "status"),
            ("test", r#"{"path":".","framework":""}"#, "run ."),
            (
                "lsp",
                r#"{"command":"symbols","file":"a.rs","line":""}"#,
                "symbols a.rs",
            ),
        ] {
            assert_eq!(normalize_tool_args(tool, args), text);
        }
    }

    /// The checks and the tool may each turn the call into text; a call packed
    /// inside another one must not come out one layer further for the tool.
    #[test]
    fn normalizing_twice_gives_the_same_text() {
        let inner = r#"{"command":"\u0073udo id"}"#;
        let nested = serde_json::json!({ "command": inner }).to_string();
        assert_eq!(normalize_tool_args("terminal", &nested), "sudo id");
        let deeper = serde_json::json!({ "command": nested }).to_string();
        for args in [nested.as_str(), &deeper, r#"{"command":"ls"}"#] {
            let once = normalize_tool_args("terminal", args);
            assert_eq!(normalize_tool_args("terminal", &once), once);
        }
    }

    #[test]
    fn search_json_preserves_query_path_extension_and_case() {
        let args = r#"{"query":"class Pow","path":"sympy/core","ext":"python","ignore_case":true}"#;
        assert_eq!(
            normalize_tool_args("search", args),
            "--path sympy/core --ext python --ignore-case -- class Pow"
        );
        assert_eq!(
            normalize_tool_args("search", r#"{"query":"class Pow"}"#),
            "-- class Pow"
        );
    }

    #[test]
    fn failure_heuristic_catches_usage_errors() {
        assert!(tool_output_indicates_failure(
            "Unknown edit command: {\"operation\":\"write\"}"
        ));
        assert!(tool_output_indicates_failure("Usage: edit read <path>"));
        assert!(tool_output_indicates_failure(
            "String not found in /tmp/x. Use 'edit read' to see exact content."
        ));
        assert!(!tool_output_indicates_failure(
            "Tool 'terminal' timed out after 120s"
        )); // doesn't start with a known prefix — acceptable
    }

    #[test]
    fn failure_heuristic_passes_real_output() {
        assert!(!tool_output_indicates_failure(
            "Written 57 bytes to /tmp/demo.txt"
        ));
        assert!(!tool_output_indicates_failure("Replaced in /tmp/demo.txt"));
        assert!(!tool_output_indicates_failure("   1| fn main() {}"));
    }

    // ── 2026-07-27 protocol-test regressions ─────────────────────────────
    // Every case below is a real failure observed in memory.db when K3 ran
    // "test all of your toolcalls" — raw JSON leaking into CLI-style tools.

    #[test]
    fn web_query_does_not_leak_json() {
        let args = r#"{"query":"openshield protocol"}"#;
        assert_eq!(normalize_tool_args("web", args), "openshield protocol");
    }

    #[test]
    fn web_scrape_maps_to_flag() {
        let args = r#"{"action":"scrape","url":"https://example.com"}"#;
        assert_eq!(
            normalize_tool_args("web", args),
            "--scrape https://example.com"
        );
    }

    #[test]
    fn browser_visit_maps_to_navigate() {
        let args = r#"{"action":"visit","url":"https://example.com"}"#;
        assert_eq!(
            normalize_tool_args("browser", args),
            "--navigate https://example.com"
        );
    }

    #[test]
    fn browser_url_only_implies_navigate() {
        let args = r#"{"url":"https://example.com"}"#;
        assert_eq!(
            normalize_tool_args("browser", args),
            "--navigate https://example.com"
        );
    }

    #[test]
    fn browser_type_needs_selector_and_text() {
        let args = r##"{"action":"type","selector":"#q","text":"hello"}"##;
        assert_eq!(normalize_tool_args("browser", args), "--type #q hello");
    }

    #[test]
    fn spotify_search_falls_back_to_play() {
        let args = r#"{"action":"search","query":"synthwave"}"#;
        assert_eq!(normalize_tool_args("spotify", args), "--play synthwave");
    }

    #[test]
    fn spotify_now_playing_variants() {
        assert_eq!(
            normalize_tool_args("spotify", r#"{"action":"now_playing"}"#),
            "--now-playing"
        );
    }

    #[test]
    fn memory_add_accepts_query_key() {
        let args = r#"{"action":"add","query":"the grid is endless"}"#;
        assert_eq!(
            normalize_tool_args("memory", args),
            "--add the grid is endless --target memory"
        );
    }

    #[test]
    fn memory_search_and_list() {
        assert_eq!(
            normalize_tool_args("memory", r#"{"action":"search","query":"neon"}"#),
            "--search neon"
        );
        assert_eq!(
            normalize_tool_args("memory", r#"{"action":"list"}"#),
            "--list"
        );
    }

    #[test]
    fn session_search_extracts_query_and_limit() {
        let args = r#"{"limit":3,"query":"protocol test tools"}"#;
        assert_eq!(
            normalize_tool_args("session_search", args),
            "protocol test tools --limit 3"
        );
    }

    #[test]
    fn skills_action_list() {
        assert_eq!(
            normalize_tool_args("skills", r#"{"action":"list"}"#),
            "--list"
        );
    }

    #[test]
    fn skills_view_uses_name() {
        assert_eq!(
            normalize_tool_args("skills", r#"{"action":"view","name":"rust"}"#),
            "--view rust"
        );
    }

    #[test]
    fn homeassistant_toggle_and_default_list() {
        assert_eq!(
            normalize_tool_args(
                "homeassistant",
                r#"{"action":"toggle","entity":"light.living_room"}"#
            ),
            "--toggle light.living_room"
        );
        assert_eq!(
            normalize_tool_args("homeassistant", r#"{"action":"list"}"#),
            "--list"
        );
        // args passthrough still works (observed working in the wild)
        assert_eq!(
            normalize_tool_args("homeassistant", r#"{"args":"--list"}"#),
            "--list"
        );
    }

    #[test]
    fn android_command_passes_through() {
        let args = r#"{"command":"device info"}"#;
        assert_eq!(normalize_tool_args("android", args), "device info");
    }

    #[test]
    fn android_split_fields() {
        let args = r#"{"category":"files","operation":"list","args":"/sdcard"}"#;
        assert_eq!(normalize_tool_args("android", args), "files list /sdcard");
    }

    #[test]
    fn code_execution_without_language() {
        let args = r#"{"code":"print(2+2)"}"#;
        assert_eq!(normalize_tool_args("code_execution", args), "print(2+2)");
    }

    #[test]
    fn code_execution_strips_language_prefix() {
        // Language must NOT end up inside the temp .py file
        let args = r#"{"language":"python","code":"print(2+2)"}"#;
        assert_eq!(normalize_tool_args("code_execution", args), "print(2+2)");
    }

    // ── lsp/refactor/todo/cronjob schema-alignment regressions ───────────
    // Schemas must describe the positional interfaces the tools implement.

    #[test]
    fn lsp_symbols_without_line_col() {
        // symbols takes no line/col — old normalizer demanded all four fields
        let args = r#"{"command":"symbols","file":"src/main.rs"}"#;
        assert_eq!(normalize_tool_args("lsp", args), "symbols src/main.rs");
    }

    #[test]
    fn lsp_def_with_position() {
        let args = r#"{"command":"def","file":"src/main.rs","line":10,"column":5}"#;
        assert_eq!(normalize_tool_args("lsp", args), "def src/main.rs 10 5");
    }

    #[test]
    fn lsp_tolerates_goto_definition_spelling() {
        let args = r#"{"command":"goto_definition","file":"a.rs","line":3,"column":1}"#;
        assert_eq!(normalize_tool_args("lsp", args), "def a.rs 3 1");
    }

    #[test]
    fn refactor_json_maps_to_positional_order() {
        // Implementation expects: <operation> <file> <line> <col> [new_name]
        let args = r#"{"operation":"rename_symbol","file":"src/lib.rs","line":42,"column":7,"new_name":"new_name"}"#;
        assert_eq!(
            normalize_tool_args("refactor", args),
            "rename_symbol src/lib.rs 42 7 new_name"
        );
    }

    #[test]
    fn refactor_defaults_position_to_zero() {
        let args = r#"{"operation":"extract_function","file":"src/lib.rs"}"#;
        assert_eq!(
            normalize_tool_args("refactor", args),
            "extract_function src/lib.rs 0 0"
        );
    }

    #[test]
    fn cronjob_create_uses_cron_flags() {
        // Old arm copy-pasted todo: emitted "--add <task>" which CronjobTool
        // cannot parse (it only understands --create/--list/--remove).
        let args =
            r#"{"action":"create","schedule":"0 9 * * *","prompt":"run tests","job_id":"morning"}"#;
        assert_eq!(
            normalize_tool_args("cronjob", args),
            "--create --schedule 0 9 * * * --prompt run tests --name morning"
        );
    }

    #[test]
    fn cronjob_list_and_remove() {
        assert_eq!(
            normalize_tool_args("cronjob", r#"{"action":"list"}"#),
            "--list"
        );
        assert_eq!(
            normalize_tool_args("cronjob", r#"{"action":"remove","job_id":"morning"}"#),
            "--remove morning"
        );
    }

    #[test]
    fn todo_complete_uses_id_not_task() {
        // Old arm ignored "action" and only looked at "task"
        let args = r#"{"action":"complete","id":"3"}"#;
        assert_eq!(normalize_tool_args("todo", args), "--complete 3");
    }

    #[test]
    fn todo_add_and_cancel() {
        assert_eq!(
            normalize_tool_args("todo", r#"{"action":"add","task":"write docs"}"#),
            "--add write docs"
        );
        assert_eq!(
            normalize_tool_args("todo", r#"{"action":"cancel","id":"2"}"#),
            "--cancel 2"
        );
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    struct FakeTool(&'static str);

    impl Tool for FakeTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "fake"
        }
        fn execute(&self, _args: &str) -> Result<String> {
            Ok(String::new())
        }
    }

    #[test]
    fn filter_disabled_drops_only_named_tools() {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(FakeTool("alpha")),
            Arc::new(FakeTool("beta")),
            Arc::new(FakeTool("gamma")),
        ];
        let kept = filter_disabled(tools, &["beta".to_string()]);
        let names: Vec<&str> = kept.iter().map(|t| t.name()).collect();
        assert_eq!(names, vec!["alpha", "gamma"]);
    }

    #[test]
    fn set_name_enabled_toggles_deny_list() {
        let mut list = Vec::new();
        assert!(set_name_enabled(&mut list, "web", false));
        assert!(!set_name_enabled(&mut list, "web", false));
        assert_eq!(list, vec!["web".to_string()]);
        assert!(set_name_enabled(&mut list, "web", true));
        assert!(list.is_empty());
        assert!(!set_name_enabled(&mut list, "web", true));
    }

    struct KeyedTool(&'static str, &'static str);

    impl Tool for KeyedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "keyed"
        }
        fn execute(&self, _args: &str) -> Result<String> {
            Ok(String::new())
        }
        fn policy_key(&self) -> Option<String> {
            Some(self.1.to_string())
        }
    }

    #[test]
    fn filter_disabled_matches_policy_key_as_well_as_name() {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(KeyedTool("read_file", "mcp:fs:read_file")),
            Arc::new(KeyedTool("read_file2", "mcp:fs:read_file2")),
            Arc::new(FakeTool("read_file")),
        ];
        let kept = filter_disabled(tools, &["mcp:fs:read_file".to_string()]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].policy_key().as_deref(), Some("mcp:fs:read_file2"));
        assert!(kept[1].policy_key().is_none(), "the native tool survives");
    }

    #[test]
    fn disabled_plugin_never_hides_a_native_tool_with_the_same_name() {
        let config = crate::config::Config {
            tools_disabled: vec!["terminal".into(), "mcp:fs:read_file".into()],
            plugins_disabled: vec!["deploy".into(), "fs".into()],
            ..Default::default()
        };
        let set = disabled_set(&config);
        assert!(set.contains(&"terminal".to_string()));
        assert!(set.contains(&"mcp:fs:read_file".to_string()));
        assert!(set.contains(&"plugin:deploy".to_string()));
        assert!(set.contains(&"plugin:fs".to_string()));
        assert!(
            !set.contains(&"fs".to_string()),
            "bare plugin name stays out"
        );

        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(FakeTool("fs")),               // native
            Arc::new(KeyedTool("fs", "plugin:fs")), // plugin of the same name
            Arc::new(KeyedTool("deploy", "plugin:deploy")),
        ];
        let kept = filter_disabled(tools, &set);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].policy_key().is_none());
    }

    #[test]
    fn parse_mcp_tool_key_splits_server_and_tool() {
        assert_eq!(mcp_tool_key("fs", "read_file"), "mcp:fs:read_file");
        assert_eq!(
            parse_mcp_tool_key("mcp:fs:read_file"),
            Some(("fs", "read_file"))
        );
        // Tool names may contain ':'; server names never do.
        assert_eq!(
            parse_mcp_tool_key("mcp:fs:ns:tool"),
            Some(("fs", "ns:tool"))
        );
        assert_eq!(parse_mcp_tool_key("terminal"), None);
        assert_eq!(parse_mcp_tool_key("mcp:fs"), None);
        assert_eq!(parse_mcp_tool_key("mcp::tool"), None);
        assert_eq!(parse_mcp_tool_key("plugin:fs"), None);
    }

    #[test]
    fn filter_disabled_is_noop_for_empty_set() {
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(FakeTool("alpha"))];
        assert_eq!(filter_disabled(tools, &[]).len(), 1);
    }

    #[test]
    fn catalog_lists_native_tools_with_source() {
        let catalog = tool_catalog();
        let terminal = catalog
            .iter()
            .find(|e| e.name == "terminal")
            .expect("terminal is a native tool");
        assert_eq!(terminal.source, ToolSource::Native);
        // No duplicates by name.
        let mut names: Vec<&str> = catalog.iter().map(|e| e.name.as_str()).collect();
        let before = names.len();
        names.sort();
        names.dedup();
        assert_eq!(before, names.len());
    }

    #[test]
    fn disabled_set_round_trips_and_ignores_blank_names() {
        // Names that no real tool uses, so parallel tests are unaffected.
        set_disabled_tools(vec![
            "__policy_test_tool__".to_string(),
            " ".to_string(),
            "__policy_test_tool__".to_string(),
        ]);
        assert!(is_tool_disabled("__policy_test_tool__"));
        assert!(!is_tool_disabled(" "));
        assert!(find_async_tool("__policy_test_tool__").is_none());
        set_disabled_tools(Vec::new());
        assert!(!is_tool_disabled("__policy_test_tool__"));
    }
}
