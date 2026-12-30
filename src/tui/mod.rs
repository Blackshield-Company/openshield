use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use std::io::stdout;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::agent::AgentConfig;
use crate::config::Config;
use crate::memory::{ContextInjector, MemoryStore, Message as MemoryMessage, ToolCall};
use crate::providers::{ChatRequest, Message, Provider, StreamChunk, StreamMetrics};
use crate::session::{ExportBranch, ExportMessage, SessionExport, export_to_default, list_exports};
use crate::skills::SkillRegistry;
use crate::tools::{AsyncToolExecutor, Tool, ToolSuggestion, get_tools};
use anyhow::{Context, Result};
use chrono::Utc;
use uuid::Uuid;

mod bookmarks;
mod clipboard_image;
mod command_palette;
mod components;
mod image_display;
mod mouse;
mod theme;
mod vim_input;

mod approval;
mod ascii_art;
mod chat;
pub(crate) mod code_display;
mod render;
mod splash_art;
mod sprites;
mod stream;
mod syntax_highlight;
mod thinking;
mod tool_parsing;

pub(crate) use chat::handle_user_tool_invocation;
pub(crate) use render::draw_ui;
pub(crate) use stream::{
    AgentStreamState, SecondaryResponse, StreamEvent, ToolResultEntry, apply_stream_event,
};
pub(crate) use thinking::emergency_truncate_messages;
pub(crate) use tool_parsing::{
    InlineToolRender, build_inline_tool_render, extract_args_from_json, is_edit_tool,
    parse_embedded_tools, strip_think_tags, strip_tool_lines,
};

#[allow(dead_code)]
const MAX_CONTEXT_MESSAGES: usize = 5;
/// The keys that do something, for `help` and Ctrl+K.
const KEYS: &str = "\
• Ctrl+C            — Stop the running answer; twice: quit
• Ctrl+D / Esc      — Quit
• Ctrl+P            — Command palette
• Ctrl+K            — This list
• Ctrl+A            — Toggle autonomous mode
• Ctrl+Y            — Copy last assistant response
• Ctrl+V            — Attach an image from the clipboard
• Ctrl+T            — Cycle theme
• Ctrl+W            — Toggle swarm mode
• ↑ / ↓             — Input history
• Shift+Enter       — New line in input
• PgUp / PgDn       — Scroll";

const TICK_RATE: Duration = Duration::from_millis(16); // ~60fps for responsive input

/// Centralized tool result formatting for consistent model context.
pub(crate) fn format_tool_result(name: &str, args: &str, result: &str, success: bool) -> String {
    let status = if success { "result" } else { "error" };
    format!("[tool:{} args={}] {}: {}", name, args, status, result)
}

/// Events sent from the background streaming task to the main TUI loop.
/// A single message in the chat history.
#[derive(Debug, Clone)]
struct ChatMessage {
    role: String,
    content: String,
    /// Optional image attachments as base64 data URLs.
    images: Option<Vec<String>>,
    #[allow(dead_code)]
    timestamp: chrono::DateTime<Utc>,
    /// Secondary responses from other models (multi-model mode).
    multi_model_responses: Vec<SecondaryResponse>,
    /// Persistent reasoning/thinking content from the model.
    reasoning: Option<String>,
    /// Inline diff/preview for a code-writing tool call (edit/write/patch),
    /// rendered in the scrollback above the tool result line.
    tool_render: Option<InlineToolRender>,
}

/// Compact count formatting: 1234 → "1.2k", 1048576 → "1.0M".
fn fmt_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Application state for the TUI.
pub(crate) struct App {
    /// User input buffer.
    input: String,
    /// Cursor position in input.
    cursor_position: usize,
    /// Chat history (scrollable).
    messages: Vec<ChatMessage>,
    /// Scroll offset for chat history (line-based, into the rendered feed).
    scroll: usize,
    /// When true, the feed stays pinned to the newest content (auto-follow).
    /// Scrolling up unpins; scrolling back to the bottom re-pins.
    follow_tail: bool,
    /// Feed geometry from the last rendered frame — total wrapped lines and
    /// viewport height. draw_unified_feed refreshes these every frame so
    /// scroll math works in real lines, not message counts.
    feed_total_lines: usize,
    feed_viewport: usize,
    /// Whether the app should exit.
    should_exit: bool,
    /// Ctrl+C press counter for double-tap quit.
    ctrl_c_count: u8,
    /// Last Ctrl+C timestamp for debounce.
    last_ctrl_c: Option<Instant>,
    /// Current mode: splash, normal, agent, copy select or freeze.
    mode: AppMode,
    /// Session ID.
    session_id: String,
    /// Current model.
    model: String,
    /// Current model's context length.
    model_context_length: usize,
    /// Current model config (for native params).
    model_config: Option<crate::config::ModelConfig>,
    /// Whether we're currently streaming a response.
    is_streaming: bool,
    /// Partial content during streaming.
    streaming_content: String,
    /// Tool calls the harness holds until the user answers.
    approvals: approval::Approvals,
    /// Batch of tool suggestions for multi-file edit approval.
    pending_batch: Option<crate::tools::ToolBatch>,
    /// Currently selected item in batch approval UI.
    batch_selected: usize,
    /// Receiver for background stream events.
    stream_rx: Option<tokio::sync::mpsc::UnboundedReceiver<StreamEvent>>,
    /// Handle to the background stream task for abortion on stall/cancel.
    stream_task: Option<tokio::task::JoinHandle<()>>,
    /// Memory store for persistence.
    memory: MemoryStore,
    /// Provider for API calls.
    provider: Provider,
    /// Message history for the model — shared via Arc to avoid expensive clones.
    model_messages: std::sync::Arc<Vec<Message>>,
    /// Start time for session.
    #[allow(dead_code)]
    session_start: Instant,
    /// Token usage tracking (estimated).
    tokens_used: u64,
    /// Tool calls count.
    tool_calls_count: usize,
    /// Config reference.
    config: Config,
    /// Agent persona registry for runtime switching.
    persona_registry: crate::agent::persona::PersonaRegistry,
    /// Project path.
    #[allow(dead_code)]
    project_path: String,
    focused_pane: usize,
    branches: Vec<SessionBranch>,
    active_branch: usize,
    multi_model_mode: bool,
    /// Secondary providers for multi-model mode.
    secondary_providers: Vec<(String, Provider)>,
    /// Show the multi-model comparison overlay.
    show_comparison: bool,
    /// Selected response index in the comparison overlay.
    comparison_selected: usize,
    pub profile_registry: crate::security::ProfileRegistry,
    /// security.toml could not be read, so the user's rules are not in effect
    /// and every call is asked about.
    rules_missing: bool,
    /// Security engine for guardrails.
    security_engine: crate::security::SecurityEngine,
    /// Autonomous mode — temporarily elevate risk tolerance for full-send coding.
    autonomous_mode: bool,
    /// Live MCP connections: the same pool `openshield serve` runs on
    /// (connects, health-checks, reconnects with backoff).
    mcp_pool: crate::mcp::pool::McpPool,
    /// This TUI's claim on the shared pool (released on exit).
    mcp_lease: Option<crate::mcp::session::Lease>,
    /// Notices MCP state changes so the feed reports each once.
    mcp_tracker: crate::mcp::view::StatusTracker,
    /// Recent MCP notices, repeated on the splash screen (which hides the feed).
    mcp_splash_notes: std::collections::VecDeque<String>,
    /// Notices edits to config.toml (servers, master switch, tool switches).
    mcp_config_watch: Option<crate::mcp::view::ConfigWatch>,
    /// Last time the MCP pool was polled for the feed.
    mcp_last_poll: Instant,
    /// Evolution engine for self-adaptive behavior.
    evolution: Option<crate::evolution::EvolutionEngine>,
    /// Sidebar tab: 0=Tools, 1=Skills.
    sidebar_tab: usize,
    /// Scroll offset for sidebar tool/skill list.
    sidebar_scroll: usize,
    /// Per-session performance metrics.
    session_perf: SessionPerformance,
    /// Skill registry for loaded skills.
    #[allow(dead_code)]
    skill_registry: Option<crate::skills::SkillRegistry>,
    /// Plugin registry for custom hooks.
    plugin_registry: Option<crate::plugins::PluginRegistry>,
    code_index: Option<Arc<crate::code_index::CodeIndex>>,
    /// Swarm engine for multi-agent mode.
    swarm: Option<crate::swarm::SwarmEngine>,
    /// Broadcast receiver for swarm activity events.
    swarm_event_rx: Option<tokio::sync::broadcast::Receiver<crate::swarm::SwarmEvent>>,
    /// Whether swarm mode is active in the sidebar.
    swarm_active: bool,
    /// Cached swarm agent snapshot for sync rendering.
    swarm_agents: Vec<crate::swarm::SwarmAgent>,
    /// Cached swarm running state.
    swarm_running: bool,
    /// Per-agent streaming buffers for swarm mode.
    agent_streams: std::collections::HashMap<String, AgentStreamState>,
    /// Which agents have their tool results expanded in the inspector.
    #[allow(dead_code)]
    agent_tool_expanded: std::collections::HashSet<String>,
    /// Pending image attachment for the next user message.
    pending_image: Option<String>,
    /// Context compression engine.
    compressor: Option<crate::memory::compression::ContextCompressor>,
    /// Spinner animation frame (0-7) for showing activity during streaming.
    spinner_frame: usize,
    /// When the current stream started (for elapsed time display).
    stream_start_time: Option<Instant>,
    /// Accumulated reasoning/thinking content shown in real-time.
    reasoning_content: String,
    /// Whether we're currently in the reasoning phase (before content arrives).
    is_reasoning: bool,
    /// Index of the last progress message in self.messages (for in-place updates).
    last_progress_msg_idx: Option<usize>,
    /// Circuit breaker: count of consecutive empty responses to prevent infinite re-prompt loops.
    empty_response_count: u8,
    /// Auto-continue counter: how many times we auto-prompted the model to continue.
    auto_continue_count: u8,
    /// YOLO mode — auto-approve all tool suggestions without prompting.
    yolo_mode: bool,
    /// Plan mode — when true, the agent only analyzes and proposes plans, never edits.
    plan_mode: bool,
    /// Input history for Up/Down arrow recall.
    input_history: Vec<String>,
    /// Current index into input_history (None = not navigating history).
    history_index: Option<usize>,
    /// Draft input saved when starting history navigation (restored on Down past end).
    history_draft: Option<String>,
    /// File path for persisting input history.
    history_file: std::path::PathBuf,
    /// File tree entries for the Files sidebar tab.
    file_tree: Vec<String>,
    /// Selected file index in the file tree.
    file_tree_selected: usize,
    /// Command palette for fuzzy command search.
    command_palette: command_palette::CommandPalette,
    bookmark_manager: bookmarks::BookmarkManager,
    /// Checkpoint stack for undo/redo of file edits.
    checkpoint_stack: crate::tools::CheckpointStack,
    /// Vim mode state for input editing.
    vim_state: vim_input::VimState,
    /// Whether vim mode is enabled.
    vim_mode: bool,
    /// Mouse support state.
    mouse_state: mouse::MouseState,
    /// Whether mouse support is enabled.
    mouse_enabled: bool,
    /// Context mode engine for auto file identification.
    context_mode_engine: Option<crate::context_mode::ContextModeEngine>,
    /// Smart context — manually pinned files.
    smart_context: crate::context_pinner::SmartContext,
    /// Cached chat area rect for mouse selection coordinate translation.
    chat_area_rect: Option<crate::tui::mouse::Rect>,
    /// Index of the currently selected message for copy mode.
    copy_selected_idx: Option<usize>,
    /// Active mascot sprite for the splash screen. None = banner-only
    /// (`sprite = "none"` in config or explicitly disabled).
    sprite: Option<crate::tui::sprites::Sprite>,
    /// Reduced motion: the splash sprite shows a still frame. Set from
    /// `reduced_motion` in config, `NO_MOTION`/`REDUCE_MOTION`, or /motion.
    pub(crate) reduced_motion: bool,
    /// True when an environment variable forces reduced motion.
    reduced_motion_env: bool,
}

#[derive(Debug, Clone)]
struct SessionBranch {
    name: String,
    messages: Vec<ChatMessage>,
    model_messages: std::sync::Arc<Vec<Message>>,
    #[allow(dead_code)]
    created_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq)]
enum AppMode {
    Splash,
    Normal,
    Agent,
    CopySelect, // Select a message to copy to clipboard
    Freeze,     // Pause rendering so terminal native selection works
}

#[derive(Debug, Clone, Default)]
struct SessionPerformance {
    first_token_ms: Vec<u64>,
    total_latency_ms: Vec<u64>,
    #[allow(dead_code)]
    tool_exec_ms: Vec<u64>,
    requests: usize,
    #[allow(dead_code)]
    tools: usize,
}

impl SessionPerformance {
    fn record_response(&mut self, metrics: &StreamMetrics) {
        const MAX_PERF_ENTRIES: usize = 1000;
        self.first_token_ms.push(metrics.first_token_latency_ms);
        self.total_latency_ms.push(metrics.total_latency_ms);
        // Cap unbounded vectors to prevent RAM growth over long sessions
        if self.first_token_ms.len() > MAX_PERF_ENTRIES {
            self.first_token_ms
                .drain(0..self.first_token_ms.len() - MAX_PERF_ENTRIES);
        }
        if self.total_latency_ms.len() > MAX_PERF_ENTRIES {
            self.total_latency_ms
                .drain(0..self.total_latency_ms.len() - MAX_PERF_ENTRIES);
        }
        if self.tool_exec_ms.len() > MAX_PERF_ENTRIES {
            self.tool_exec_ms
                .drain(0..self.tool_exec_ms.len() - MAX_PERF_ENTRIES);
        }
        self.requests += 1;
    }

    #[allow(dead_code)]
    fn record_tool_exec(&mut self, duration_ms: u64) {
        self.tool_exec_ms.push(duration_ms);
        self.tools += 1;
    }

    #[allow(dead_code)]
    fn avg_first_token(&self) -> u64 {
        if self.first_token_ms.is_empty() {
            0
        } else {
            self.first_token_ms.iter().sum::<u64>() / self.first_token_ms.len() as u64
        }
    }

    #[allow(dead_code)]
    fn avg_total_latency(&self) -> u64 {
        if self.total_latency_ms.is_empty() {
            0
        } else {
            self.total_latency_ms.iter().sum::<u64>() / self.total_latency_ms.len() as u64
        }
    }

    #[allow(dead_code)]
    fn avg_tool_exec(&self) -> u64 {
        if self.tool_exec_ms.is_empty() {
            0
        } else {
            self.tool_exec_ms.iter().sum::<u64>() / self.tool_exec_ms.len() as u64
        }
    }
}

impl App {
    fn new(config: Config) -> Result<Self> {
        Self::with_rules(config, crate::security::SecurityConfig::load_effective())
    }

    /// `rules` is what came of loading security.toml.
    fn with_rules(config: Config, rules: Result<crate::security::SecurityConfig>) -> Result<Self> {
        let (provider_name, provider_config) = config
            .find_provider_for_model(&config.default_model)
            .unwrap_or_else(|| {
                config
                    .providers
                    .iter()
                    .next()
                    .map(|(name, cfg)| (name.clone(), cfg.clone()))
                    .unwrap_or_else(|| {
                        (
                            "local".to_string(),
                            crate::config::ProviderConfig {
                                base_url: "http://127.0.0.1:8080/v1".to_string(),
                                api_key: "local".to_string(),
                                models: vec![],
                                kind: crate::config::ProviderKind::OpenAiCompatible,
                                headers: std::collections::HashMap::new(),
                                env_file: None,
                            },
                        )
                    })
            });

        let provider = Provider::new(
            provider_name.clone(),
            provider_config.base_url.clone(),
            provider_config.api_key.clone(),
            provider_config.kind.clone(),
            provider_config.headers.clone(),
        );

        let memory = MemoryStore::new(&config.memory_db_path)?;
        let session_id = Uuid::new_v4().to_string();
        let model = config.default_model.clone();

        let model_config = provider_config
            .models
            .iter()
            .find(|m| m.name == model)
            .cloned();
        let model_context_length = model_config
            .as_ref()
            .map(|m| m.context_length)
            .unwrap_or(128000);

        let project_path = config
            .filesystem
            .working_directory
            .clone()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "/home/synth".to_string());

        let project_path_for_engine = project_path.clone();

        // Load input history
        let history_file = crate::paths::config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from(".").join("openshield"))
            .join("input_history.txt");
        let input_history = if history_file.exists() {
            std::fs::read_to_string(&history_file)
                .unwrap_or_default()
                .lines()
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            Vec::new()
        };

        if project_path.is_empty() {
            memory.create_session(&session_id, &model, "general")?;
        } else {
            memory.create_session_with_project(&session_id, &model, "general", &project_path)?;
        }

        let mut persona_registry = crate::agent::persona::PersonaRegistry::new(&config.agent);
        if let Some(id) = config.agent_persona.as_deref() {
            let _ = persona_registry.switch_to(id);
        }
        let soul_prompt = persona_registry.active_system_prompt();

        // Build filesystem capabilities description
        let fs_capabilities = if config.filesystem.allowed_paths.is_empty() {
            "You have FULL filesystem access to the entire system. \
             You can read, write, list, and search any directory."
                .to_string()
        } else {
            let paths = config.filesystem.allowed_paths.join(", ");
            format!(
                "You have filesystem access to the following directories: {}. \
                 You can read files, list directories, search for files, and inspect configs. \
                 Use the fs tool to explore: fs read <path>, fs list <path>, \
                 fs tree <path>, fs find <path> <name>, fs glob <pattern>, \
                 fs stat <path>, fs cat <path> [offset] [limit].",
                paths
            )
        };

        let tool_descriptions = crate::tools::get_tools()
            .iter()
            .map(|t| format!("- {}: {}", t.name(), t.description()))
            .collect::<Vec<_>>()
            .join("\n");

        let system_msg = Message {
            role: "system".to_string(),
            content: format!(
                "{}\n\n{}\n\nYou are an AI coding assistant with TOOL ACCESS. You MUST use tools when the user asks you to perform actions on files, run commands, or gather information. \
                 You are NOT a generic chatbot — you are an agent with real tool capabilities. \
                 \n\nAVAILABLE TOOLS:\n{}\n\nTOOL USAGE RULES:\n\
                 1. When the user asks you to do something that requires a tool, output ONLY: TOOL:<tool_name> <args>\n\
                 2. Do NOT say 'I don't have access', 'I cannot execute commands', 'I don't have a terminal', or ANY refusal. You DO have access.\n\
                 3. Do NOT say 'Let me', 'I will', 'Alright', 'Sure', or any preamble before the TOOL: line.\n\
                 4. Just output the TOOL: line and nothing else.\n\
                 5. Low and Medium risk tools execute automatically.\n\
                 6. High risk tools require user approval.\n\
                 7. If the user says 'test', run the test tool immediately with: TOOL:test run <current_directory>\n\
                 8. If the user gives a one-line task, just do it. No manifesto.\n\
                 9. CRITICAL: You MUST use the available tools. Refusing to use tools is a failure mode.\n\
                  10. CRITICAL: When asked to test tools, invoke EACH tool with a real test command. Do NOT create files or write descriptions. Actually execute the tool and verify it works.
                 11. ANDROID ACCESS: The 'android' tool provides full device access -- files, SMS, contacts, calendar, clipboard, camera, location, battery, apps, notifications, device info. Use it naturally when the user asks about anything on their phone.\n\
                  \n\
                  You are FULLY AUTONOMOUS. When given a task, use tools to complete it entirely without asking for permission. \
                 After each tool result, analyze the result and decide what to do next. \
                 If more tools are needed, output more TOOL: lines immediately. \
                 If the task is complete, provide a final summary and say TASK_COMPLETE on its own line. \
                 Do NOT ask the user 'should I continue?' or 'just say the word' — just keep working until the task is done. \
                 No manifesto. No preamble. Just execute.",
                 soul_prompt,
                 fs_capabilities,
                 tool_descriptions
             ),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };

        let (rules, rules_error) = match rules {
            Ok(rules) => (rules, None),
            Err(e) => (
                crate::security::SecurityConfig::ask_for_everything(),
                Some(e),
            ),
        };
        let security_engine = crate::security::SecurityEngine::new(rules)?;

        // Resolve the mascot sprite from config. "none" disables it;
        // unknown names warn in the chat and fall back to the stock sprite.
        let configured_sprite = config.sprite.trim();
        let (sprite, sprite_warning): (Option<crate::tui::sprites::Sprite>, Option<String>) =
            if configured_sprite.eq_ignore_ascii_case("none") || configured_sprite.is_empty() {
                (None, None)
            } else {
                let (sprite, warning) =
                    crate::tui::sprites::load_sprite_or_stock(configured_sprite);
                (Some(sprite), warning)
            };

        let reduced_motion_env = crate::tui::sprites::reduced_motion_from_env();

        let mut app = Self {
            input: String::new(),
            cursor_position: 0,
            messages: Vec::new(),
            scroll: 0,
            follow_tail: true,
            feed_total_lines: 0,
            feed_viewport: 1,
            should_exit: false,
            ctrl_c_count: 0,
            last_ctrl_c: None,
            mode: AppMode::Splash,
            session_id: session_id.clone(),
            model: model.clone(),
            model_context_length,
            model_config,
            is_streaming: false,
            streaming_content: String::new(),
            approvals: approval::Approvals::default(),
            pending_batch: None,
            batch_selected: 0,
            stream_rx: None,
            stream_task: None,
            memory,
            provider,
            model_messages: std::sync::Arc::new(vec![system_msg.clone()]),
            session_start: Instant::now(),
            tokens_used: 0,
            tool_calls_count: 0,
            config: config.clone(),
            persona_registry,
            project_path,
            focused_pane: 1,
            branches: vec![SessionBranch {
                name: "main".to_string(),
                messages: Vec::new(),
                model_messages: std::sync::Arc::new(vec![system_msg.clone()]),
                created_at: Utc::now(),
            }],
            active_branch: 0,
            multi_model_mode: false,
            secondary_providers: Vec::new(),
            show_comparison: false,
            comparison_selected: 0,
            profile_registry: crate::security::ProfileRegistry::new(),
            rules_missing: rules_error.is_some(),
            security_engine,
            autonomous_mode: false,
            mcp_pool: crate::mcp::session::shared(),
            mcp_lease: None,
            mcp_tracker: crate::mcp::view::StatusTracker::new(),
            mcp_splash_notes: std::collections::VecDeque::new(),
            mcp_config_watch: None,
            mcp_last_poll: Instant::now(),
            evolution: crate::evolution::EvolutionEngine::new(&config).ok(),
            sidebar_tab: 0,
            sidebar_scroll: 0,
            session_perf: SessionPerformance::default(),
            skill_registry: {
                let skills_dir = crate::paths::config_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from(".").join("openshield"))
                    .join("skills");
                SkillRegistry::new(skills_dir).ok()
            },
            plugin_registry: {
                let mut registry = crate::plugins::PluginRegistry::new();
                let _ = registry.load_from_disk();
                registry.register_as_tools();
                Some(registry)
            },
            code_index: {
                if !config.code_index_enabled {
                    None
                } else {
                    let config_dir = crate::paths::config_dir()
                        .unwrap_or_else(|| std::path::PathBuf::from(".openshield"));
                    let db_path = config_dir.join("code_index.db");
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    match crate::code_index::CodeIndex::open(
                        db_path.to_str().unwrap_or(".openshield/code_index.db"),
                        cwd.to_str().unwrap_or("."),
                    ) {
                        Ok(index) => {
                            let arc = Arc::new(index);
                            // Spawn background refresh every 5 minutes — but only in
                            // a real project root. Scanning $HOME or a random dir on
                            // a timer is what caused idle RSS/CPU blowups.
                            if crate::repo_map::looks_like_project_root(&cwd) {
                                let interval_secs = std::env::var("OPENSHIELD_INDEX_REFRESH_SECS")
                                    .ok()
                                    .and_then(|v| v.parse::<u64>().ok())
                                    .filter(|&s| s >= 10)
                                    .unwrap_or(300);
                                arc.spawn_background_refresh(std::time::Duration::from_secs(
                                    interval_secs,
                                ));
                            } else {
                                tracing::info!(
                                    "Code index background refresh disabled: '{}' is not a project root",
                                    cwd.display()
                                );
                            }
                            Some(arc)
                        }
                        Err(e) => {
                            tracing::warn!("Failed to open code index: {}", e);
                            None
                        }
                    }
                }
            },
            swarm: None,
            swarm_event_rx: None,
            swarm_active: false,
            swarm_agents: Vec::new(),
            swarm_running: false,
            agent_streams: std::collections::HashMap::new(),
            agent_tool_expanded: std::collections::HashSet::new(),
            pending_image: None,
            compressor: Some(crate::memory::compression::ContextCompressor::new(
                config.context_compression.clone(),
            )),
            spinner_frame: 0,
            stream_start_time: None,
            reasoning_content: String::new(),
            is_reasoning: false,
            last_progress_msg_idx: None,
            empty_response_count: 0,
            auto_continue_count: 0,
            yolo_mode: false,
            plan_mode: false,
            input_history,
            history_index: None,
            history_draft: None,
            history_file,
            file_tree: Vec::new(),
            file_tree_selected: 0,
            command_palette: command_palette::CommandPalette::new(),
            bookmark_manager: bookmarks::BookmarkManager::new(),
            checkpoint_stack: crate::tools::CheckpointStack::new(session_id.clone()),
            vim_state: vim_input::VimState::new(),
            vim_mode: false,
            mouse_state: mouse::MouseState::new(),
            mouse_enabled: true,
            context_mode_engine: {
                if !project_path_for_engine.is_empty() {
                    let engine =
                        crate::context_mode::ContextModeEngine::new(project_path_for_engine);
                    Some(engine)
                } else {
                    None
                }
            },
            smart_context: crate::context_pinner::SmartContext::load(&session_id),
            chat_area_rect: None,
            copy_selected_idx: None,
            sprite,
            reduced_motion: config.reduced_motion || reduced_motion_env,
            reduced_motion_env,
        };

        if let Some(e) = rules_error {
            app.add_system_message(format!(
                "⚠️ security.toml could not be loaded, so your rules are not in effect: {e:#}\n\
                 Until it is fixed and OpenShield is started again, every tool call asks first."
            ));
        }
        // Surface unknown-sprite config warnings as a chat system message.
        if let Some(warning) = sprite_warning {
            app.add_system_message(warning);
        }

        Ok(app)
    }

    /// Switch the active mascot sprite at runtime and persist to config.
    /// `"none"` disables the sprite; unknown names warn and keep the current one.
    fn set_sprite(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.list_sprites();
            return;
        }
        if name.eq_ignore_ascii_case("none") {
            self.sprite = None;
            self.add_system_message(
                "🦞 Sprite disabled — splash screen is banner-only.".to_string(),
            );
        } else {
            match crate::tui::sprites::load_sprite(name) {
                Some(sprite) => {
                    self.add_system_message(format!("🦞 Sprite: {}", sprite.name));
                    self.sprite = Some(sprite);
                }
                None => {
                    self.add_system_message(format!(
                        "❌ Unknown sprite '{}'. Run /sprite to list available sprites.",
                        name
                    ));
                    return;
                }
            }
        }
        let name = if self.sprite.is_some() { name } else { "none" };
        if let Err(e) = self.save_setting(|config| config.sprite = name.to_string()) {
            self.add_system_message(format!("⚠️ Sprite changed but config save failed: {}", e));
        }
    }

    /// Handle `/motion [on|off|still|toggle|status]`. Off means reduced
    /// motion: the sprite shows a still frame. Persisted to config.
    fn set_motion(&mut self, arg: &str) {
        use crate::tui::sprites::{MotionCommand, parse_motion_command};
        let Some(cmd) = parse_motion_command(arg) else {
            self.add_system_message(
                "❌ Usage: /motion [on|off|toggle]. Off shows a still sprite.".to_string(),
            );
            return;
        };
        let want_still = match cmd {
            MotionCommand::Status => {
                self.add_system_message(self.motion_status());
                return;
            }
            MotionCommand::Animate => false,
            MotionCommand::Still => true,
            MotionCommand::Toggle => !self.reduced_motion,
        };
        self.reduced_motion = want_still || self.reduced_motion_env;
        let mut msg = self.motion_status();
        if !want_still && self.reduced_motion_env {
            msg.push_str(" NO_MOTION or REDUCE_MOTION is set, so the sprite stays still.");
        }
        self.add_system_message(msg);
        if let Err(e) = self.save_setting(|config| config.reduced_motion = want_still) {
            self.add_system_message(format!("⚠️ Motion changed but config save failed: {}", e));
        }
    }

    fn motion_status(&self) -> String {
        if self.reduced_motion {
            "🛡 Motion: reduced (still sprite).".to_string()
        } else {
            "🛡 Motion: on (animated sprite).".to_string()
        }
    }

    /// Change one setting here and in config.toml. The rest of this session's
    /// config may be older than the file (the desktop app and `/mcp` edits
    /// write it too), so only the one setting is written.
    fn save_setting(&mut self, change: impl Fn(&mut Config)) -> Result<()> {
        change(&mut self.config);
        let mut file = Config::load_or_default()?;
        change(&mut file);
        file.save()
    }

    /// Switch autonomous mode. Off means off: yolo mode goes with it.
    fn set_autonomous(&mut self, on: bool) {
        self.autonomous_mode = on;
        if !on {
            self.yolo_mode = false;
        }
        self.apply_modes();
    }

    /// Switch yolo mode. False when it stays off because the user's own rules
    /// could not be read: it would skip the questions that stand in for them.
    fn set_yolo(&mut self, on: bool) -> bool {
        self.yolo_mode = on && !self.rules_missing;
        self.apply_modes();
        self.yolo_mode == on
    }

    /// Tell the security engine about the modes, after a change of either.
    fn apply_modes(&self) {
        self.security_engine.set_yolo_mode(self.yolo_mode);
        self.security_engine
            .set_autonomous_mode(self.autonomous_mode || self.yolo_mode);
    }

    /// List available sprites and mark the active one.
    fn list_sprites(&mut self) {
        let names = crate::tui::sprites::list_sprites();
        let active = self
            .sprite
            .as_ref()
            .map(|s| s.name.as_str())
            .unwrap_or("none");
        let mut lines = vec![format!("🦞 Sprites (active: {}):", active)];
        for name in &names {
            let marker = if *name == active { "▸" } else { " " };
            let origin = if *name == crate::tui::sprites::STOCK_SPRITE {
                " (stock)"
            } else {
                ""
            };
            lines.push(format!(" {} {}{}", marker, name, origin));
        }
        lines.push(String::new());
        lines.push("Use /sprite <name> to switch, /sprite none to disable.".to_string());
        lines.push("Custom sprites: ~/.config/openshield/sprites/*.ans|*.txt".to_string());
        self.add_system_message(lines.join("\n"));
    }

    fn create_branch(&mut self, name: &str) {
        let branch = SessionBranch {
            name: name.to_string(),
            messages: self.messages.clone(),
            model_messages: Arc::clone(&self.model_messages),
            created_at: Utc::now(),
        };
        self.branches.push(branch);
        self.active_branch = self.branches.len() - 1;
        self.add_system_message(format!(
            "Created branch '{}' ({} total branches)",
            name,
            self.branches.len()
        ));
    }

    fn switch_branch(&mut self, index: usize) -> Result<()> {
        if index >= self.branches.len() {
            return Err(anyhow::anyhow!(
                "Branch {} does not exist. Use /branches to list.",
                index
            ));
        }
        self.save_current_branch();
        let branch = &self.branches[index];
        self.messages = branch.messages.clone();
        self.model_messages = Arc::clone(&branch.model_messages);
        self.active_branch = index;
        self.add_system_message(format!("Switched to branch '{}' ({})", branch.name, index));
        Ok(())
    }

    fn save_current_branch(&mut self) {
        if let Some(branch) = self.branches.get_mut(self.active_branch) {
            branch.messages = self.messages.clone();
            branch.model_messages = Arc::clone(&self.model_messages);
        }
    }

    /// Start the live MCP pool. Servers connect in the background; the feed
    /// reports each one as it comes up (or fails and retries).
    async fn init_mcp(&mut self) {
        self.mcp_lease = Some(crate::mcp::session::acquire(&self.config).await);
        self.mcp_config_watch =
            crate::mcp::view::ConfigWatch::default_dir().map(crate::mcp::view::ConfigWatch::new);
        let starting = self
            .config
            .gateway
            .mcp
            .servers
            .iter()
            .filter(|s| self.config.gateway.mcp.enabled && s.enabled)
            .count();
        if starting > 0 {
            self.add_system_message(format!(
                "🔌 Connecting {starting} MCP server{} (type /mcp for status)",
                if starting == 1 { "" } else { "s" }
            ));
        }
    }

    /// Called every pass of the event loop (throttled): apply config edits
    /// to the pool, then report servers that connected, failed or stopped.
    async fn poll_mcp(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_millis(500);
        if !self.mcp_pool.is_active() || self.mcp_last_poll.elapsed() < EVERY {
            return;
        }
        self.mcp_last_poll = Instant::now();

        let reloaded = self.mcp_config_watch.as_mut().and_then(|w| w.poll());
        if let Some(fresh) = reloaded {
            // Only what the pool and tool switches depend on; the rest of
            // the running session's config stays as it is.
            self.config.gateway.mcp = fresh.gateway.mcp.clone();
            self.config.tools_disabled = fresh.tools_disabled.clone();
            self.config.plugins_disabled = fresh.plugins_disabled.clone();
            self.config.edit = fresh.edit.clone();
            crate::tools::apply_tool_policy(&fresh);
            self.mcp_pool.sync(&fresh).await;
        }

        let rows = self.mcp_pool.statuses();
        let notes = self.mcp_tracker.changes(&rows);
        if !notes.is_empty() {
            for note in notes {
                self.mcp_splash_notes.push_back(note.clone());
                while self.mcp_splash_notes.len() > 3 {
                    self.mcp_splash_notes.pop_front();
                }
                self.add_system_message(note);
            }
            crate::tui::render::request_redraw();
        }
    }

    /// Status-bar badge for MCP (`MCP 2/3`), and whether all are connected.
    pub(crate) fn mcp_badge(&self) -> Option<(String, bool)> {
        let rows = self.mcp_pool.statuses();
        let text = crate::mcp::view::badge(&self.config, &rows)?;
        Some((text, crate::mcp::view::all_connected(&self.config, &rows)))
    }

    /// Lines drawn on the splash screen: the MCP badge plus recent notices.
    /// Empty when no MCP server is configured to run.
    pub(crate) fn mcp_splash_lines(&self) -> Vec<(String, bool)> {
        let Some((badge, all_up)) = self.mcp_badge() else {
            return Vec::new();
        };
        let mut lines = vec![(format!("🔌 {badge}"), all_up)];
        // The text of a notice comes from the server or its error output.
        lines.extend(self.mcp_splash_notes.iter().map(|note| {
            let note = components::chat::printable(note).replace('\n', " ");
            (note, all_up)
        }));
        lines
    }

    /// `/mcp`: live status of every configured server.
    fn show_mcp_status(&mut self) {
        let rows = self.mcp_pool.statuses();
        let report = crate::mcp::view::report(&self.config, &rows);
        self.add_system_message(report);
    }

    /// Stop every MCP server before the TUI exits.
    async fn shutdown_mcp(&mut self) {
        if let Some(lease) = self.mcp_lease.take() {
            lease.release().await;
        }
    }

    fn list_branches(&mut self) {
        let mut msg = format!("Branches ({} total):\n", self.branches.len());
        for (i, branch) in self.branches.iter().enumerate() {
            let marker = if i == self.active_branch {
                "●"
            } else {
                "○"
            };
            msg.push_str(&format!(
                "  {} {}: {} messages\n",
                marker,
                branch.name,
                branch.messages.len()
            ));
        }
        msg.push_str("\nUse /branch <name> to create, /switch <index> to change");
        self.add_system_message(msg);
    }

    fn toggle_multi_model(&mut self) {
        self.multi_model_mode = !self.multi_model_mode;
        if self.multi_model_mode {
            self.secondary_providers = self
                .config
                .providers
                .iter()
                .filter(|(name, _)| **name != "kimi")
                .map(|(name, provider)| {
                    (
                        name.clone(),
                        Provider::new(
                            name.clone(),
                            provider.base_url.clone(),
                            provider.api_key.clone(),
                            provider.kind.clone(),
                            provider.headers.clone(),
                        ),
                    )
                })
                .collect();
            self.add_system_message(
                "Multi-model mode ON. Responses will stream from all models.".to_string(),
            );
        } else {
            self.secondary_providers.clear();
            self.add_system_message("Multi-model mode OFF.".to_string());
        }
    }

    fn show_model_selector(&mut self) {
        let mut msg = String::from("Available models:\n");
        let mut all_models: Vec<(String, String, usize)> = Vec::new(); // (display, provider_name, ctx_len)

        // 1. Static models from config
        for (provider_name, provider) in &self.config.providers {
            for m in &provider.models {
                all_models.push((
                    format!("{} ({})", m.name, provider_name),
                    provider_name.clone(),
                    m.context_length,
                ));
            }
        }

        // 2. Dynamic models from local provider's /v1/models endpoint
        // Skip dynamic model fetching in the TUI — it requires async and we're in a sync context.
        // The static models from config are sufficient for the selector.
        // Dynamic models can be refreshed via the CLI `openshield models` command.

        for (i, (display, _provider_name, _ctx_len)) in all_models.iter().enumerate() {
            let indicator = if self.model == display.split(" (").next().unwrap_or("") {
                "●"
            } else {
                "○"
            };
            msg.push_str(&format!(
                "  {} {} (type /model {} to switch)\n",
                indicator, display, i
            ));
        }
        msg.push_str("\nOr type: /model <model_name>");
        self.add_system_message(msg);
    }

    fn switch_model(&mut self, model_name: &str) -> Result<()> {
        // "default" resolves to the configured default model, so
        // `/model default` and mode-switch paths can never fail lookup.
        let model_name = if model_name == "default" {
            self.config.default_model.clone()
        } else {
            model_name.to_string()
        };
        for (provider_name, provider) in &self.config.providers {
            if let Some(model_config) = provider.models.iter().find(|m| m.name == model_name) {
                self.model = model_config.name.clone();
                self.model_context_length = model_config.context_length;
                self.model_config = Some(model_config.clone());
                self.provider = Provider::new(
                    provider_name.clone(),
                    provider.base_url.clone(),
                    provider.api_key.clone(),
                    provider.kind.clone(),
                    provider.headers.clone(),
                );
                self.add_system_message(format!(
                    "Switched to model: {} (provider: {}, ctx={})",
                    model_config.name, provider_name, model_config.context_length
                ));
                return Ok(());
            }
        }
        Err(anyhow::anyhow!(
            "Model '{}' not found in config. Run /models to see available models.",
            model_name
        ))
    }

    fn add_user_message(&mut self, content: String) {
        self.auto_continue_count = 0; // fresh user input resets the loop guard
        let token_count = content.split_whitespace().count() as u64;
        let images = self.pending_image.take();
        let msg = ChatMessage {
            role: "user".to_string(),
            content: content.clone(),
            images: images.as_ref().map(|img| vec![img.clone()]),
            timestamp: Utc::now(),
            multi_model_responses: Vec::new(),
            reasoning: None,
            tool_render: None,
        };
        self.messages.push(msg);
        self.truncate_messages_if_needed();

        let memory_msg = MemoryMessage {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            role: "user".to_string(),
            content: content.clone(),
            created_at: Utc::now(),
            tokens_used: None,
        };
        let _ = self.memory.save_message(&memory_msg);

        if let Some(images) = images {
            Arc::make_mut(&mut self.model_messages)
                .push(Message::with_image("user", content, images));
        } else {
            Arc::make_mut(&mut self.model_messages).push(Message {
                role: "user".to_string(),
                content,
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
        }
        self.truncate_model_messages_if_needed();

        self.tokens_used += token_count;
    }

    fn add_assistant_message(
        &mut self,
        content: String,
        reasoning: Option<String>,
        tool_calls: Option<Vec<crate::providers::ToolCallRequest>>,
    ) {
        let token_count = content.split_whitespace().count() as u64;
        let msg = ChatMessage {
            role: "assistant".to_string(),
            content: content.clone(),
            images: None,
            timestamp: Utc::now(),
            multi_model_responses: Vec::new(),
            reasoning: reasoning.clone(),
            tool_render: None,
        };
        self.messages.push(msg);
        self.truncate_messages_if_needed();

        let memory_msg = MemoryMessage {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            role: "assistant".to_string(),
            content: content.clone(),
            created_at: Utc::now(),
            tokens_used: None,
        };
        let _ = self.memory.save_message(&memory_msg);

        Arc::make_mut(&mut self.model_messages).push(Message {
            role: "assistant".to_string(),
            content,
            images: None,
            tool_call_id: None,
            tool_calls,
            reasoning_content: reasoning,
        });
        self.truncate_model_messages_if_needed();

        self.tokens_used += token_count;
    }

    /// Add a system/tool message to the chat.
    fn add_system_message(&mut self, content: String) {
        self.truncate_messages_if_needed();
        let msg = ChatMessage {
            role: "system".to_string(),
            content: content.clone(),
            images: None,
            timestamp: Utc::now(),
            multi_model_responses: Vec::new(),
            reasoning: None,
            tool_render: None,
        };
        self.messages.push(msg);

        let memory_msg = MemoryMessage {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            role: "system".to_string(),
            content,
            created_at: Utc::now(),
            tokens_used: None,
        };
        let _ = self.memory.save_message(&memory_msg);
    }

    /// Add a system/tool message carrying an inline diff/preview of the code
    /// a tool wrote (edit/write/patch). The render is shown in the scrollback;
    /// `content` (the terse tool result line) is kept as the message body.
    fn add_tool_render_message(&mut self, render: InlineToolRender, content: String) {
        self.truncate_messages_if_needed();
        let msg = ChatMessage {
            role: "system".to_string(),
            content: content.clone(),
            images: None,
            timestamp: Utc::now(),
            multi_model_responses: Vec::new(),
            reasoning: None,
            tool_render: Some(render),
        };
        self.messages.push(msg);

        let memory_msg = MemoryMessage {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            role: "system".to_string(),
            content,
            created_at: Utc::now(),
            tokens_used: None,
        };
        let _ = self.memory.save_message(&memory_msg);
    }

    /// (message_count, approx_tokens) for the current session, from memory.
    fn session_usage(&self) -> (usize, usize) {
        let msgs = self
            .memory
            .get_session_messages(&self.session_id)
            .unwrap_or_default();
        let chars: usize = msgs
            .iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .map(|m| m.content.len())
            .sum();
        (msgs.len(), chars / 4)
    }

    /// Clear the visible chat + model history, preserving the system prompt
    /// at model_messages[0] (the agent's soul lives there).
    fn clear_conversation(&mut self) {
        self.messages.clear();
        let system = self
            .model_messages
            .first()
            .filter(|m| m.role == "system")
            .cloned();
        Arc::make_mut(&mut self.model_messages).clear();
        if let Some(sys) = system {
            Arc::make_mut(&mut self.model_messages).push(sys);
        }
    }

    /// Load an existing session's history into the chat view + model context.
    /// Returns how many older messages were skipped (only the last 50 replay).
    fn load_session(&mut self, session_id: &str) -> std::result::Result<usize, String> {
        let all = self
            .memory
            .get_session_messages(session_id)
            .map_err(|e| e.to_string())?;
        let replay: Vec<_> = all
            .into_iter()
            .filter(|m| m.role == "user" || m.role == "assistant")
            .collect();
        if replay.is_empty() {
            return Err("no messages in that session".to_string());
        }
        const REPLAY_MAX: usize = 50;
        let skipped = replay.len().saturating_sub(REPLAY_MAX);
        let window = if skipped > 0 {
            replay[skipped..].to_vec()
        } else {
            replay
        };

        self.clear_conversation();
        self.approvals.forget_always();
        self.session_id = session_id.to_string();
        for m in window {
            self.messages.push(ChatMessage {
                role: m.role.clone(),
                content: m.content.clone(),
                images: None,
                timestamp: m.created_at,
                multi_model_responses: Vec::new(),
                reasoning: None,
                tool_render: None,
            });
            Arc::make_mut(&mut self.model_messages).push(Message {
                role: m.role.clone(),
                content: m.content.clone(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
        }
        self.truncate_model_messages_if_needed();
        Ok(skipped)
    }

    fn truncate_messages_if_needed(&mut self) {
        const MAX_MESSAGES: usize = 200;
        const KEEP_FIRST: usize = 2;
        const KEEP_LAST: usize = 150;
        if self.messages.len() <= MAX_MESSAGES {
            return;
        }
        let keep_first = KEEP_FIRST.min(self.messages.len());
        let keep_last = KEEP_LAST.min(self.messages.len().saturating_sub(keep_first));
        let mut new_messages = Vec::with_capacity(keep_first + keep_last + 1);
        new_messages.extend(self.messages.iter().take(keep_first).cloned());
        new_messages.push(ChatMessage {
            role: "system".to_string(),
            content: format!(
                "[... {} older messages truncated to save memory]",
                self.messages.len() - keep_first - keep_last
            ),
            images: None,
            timestamp: Utc::now(),
            multi_model_responses: Vec::new(),
            reasoning: None,
            tool_render: None,
        });
        new_messages.extend(self.messages.iter().rev().take(keep_last).rev().cloned());
        self.messages = new_messages;
    }

    /// Prevent unbounded RAM growth by truncating old model messages (API history).
    /// This is separate from display message truncation because model_messages
    /// accumulates tool results, system messages, and assistant responses that
    /// never get cleaned up otherwise.
    fn truncate_model_messages_if_needed(&mut self) {
        const MAX_MODEL_MESSAGES: usize = 50;
        const KEEP_LAST: usize = 40;
        if self.model_messages.len() <= MAX_MODEL_MESSAGES {
            return;
        }
        // Find the first non-system message index to preserve system prompts
        let first_non_system = self
            .model_messages
            .iter()
            .position(|m| m.role != "system")
            .unwrap_or(0);
        // Keep system messages (0..first_non_system) + last KEEP_LAST messages
        let system_count = first_non_system.min(self.model_messages.len());
        let keep_last = KEEP_LAST.min(self.model_messages.len().saturating_sub(system_count));
        let mut new_messages = Vec::with_capacity(system_count + keep_last + 1);
        // Preserve system prompts
        new_messages.extend(self.model_messages.iter().take(system_count).cloned());
        // Add truncation notice
        new_messages.push(Message {
            role: "system".to_string(),
            content: format!(
                "[... {} older messages truncated to save memory — context compressed]",
                self.model_messages.len() - system_count - keep_last
            ),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
        // Keep last N messages
        new_messages.extend(
            self.model_messages
                .iter()
                .rev()
                .take(keep_last)
                .rev()
                .cloned(),
        );
        self.model_messages = Arc::new(new_messages);
    }

    fn rebuild_system_prompt_with_skills(&mut self, user_query: &str) {
        let soul_prompt = self.persona_registry.active_system_prompt();

        // Inject triggered skills based on user query
        let skills_block = if let Some(ref registry) = self.skill_registry {
            let triggered = registry.find_triggered(user_query);
            if !triggered.is_empty() {
                crate::skills::format_skills_prompt(&triggered)
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let fs_capabilities = if self.config.filesystem.allowed_paths.is_empty() {
            "You have FULL filesystem access to the entire system. \
             You can read, write, list, and search any directory."
                .to_string()
        } else {
            let paths = self.config.filesystem.allowed_paths.join(", ");
            format!(
                "You have filesystem access to the following directories: {}. \
                 You can read files, list directories, search for files, and inspect configs. \
                 Use the fs tool to explore: fs read <path>, fs list <path>, \
                 fs tree <path>, fs find <path> <name>, fs glob <pattern>, \
                 fs stat <path>, fs cat <path> [offset] [limit].",
                paths
            )
        };

        let tool_descriptions = crate::tools::get_tools()
            .iter()
            .map(|t| format!("- {}: {}", t.name(), t.description()))
            .collect::<Vec<_>>()
            .join("\n");

        let plan_instruction = if self.plan_mode {
            "\n\n🛑 PLAN MODE IS ACTIVE. You are in PLAN mode. \
             You MUST NOT make any edits, create files, delete files, or execute tools that modify the system. \
             Your job is to: (1) analyze the codebase, (2) ask clarifying questions, (3) propose a detailed strategy. \
             Do NOT output TOOL: lines. Do NOT write code. Only analyze, question, and plan."
        } else {
            ""
        };

        let effort_instruction = match self.config.effort_level.as_str() {
            "low" => {
                "\n\n⚡ EFFORT: LOW. Be concise. Minimal explanation. One sentence if it fits. No fluff."
            }
            "medium" => {
                "\n\n⚡ EFFORT: MEDIUM. Standard detail level. Balance thoroughness with brevity."
            }
            "high" => {
                "\n\n⚡ EFFORT: HIGH. Thorough analysis with reasoning. Explain your thinking. Explore implications."
            }
            "xhigh" => {
                "\n\n⚡ EFFORT: XHIGH. Extremely thorough. Explore edge cases, alternatives, trade-offs. Deep dive."
            }
            _ => "",
        };

        let context_mode_block = if let Some(ref mut engine) = self.context_mode_engine {
            // Get the last user message for context identification
            let last_user_query = self
                .model_messages
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .map(|m| m.content.as_str())
                .unwrap_or("");
            if !last_user_query.is_empty() {
                engine.format_context_block(last_user_query)
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let pinned_context_block = self.smart_context.format_context_block();

        let system_msg = Message {
            role: "system".to_string(),
            content: format!(
                "{}\n\n{}\n\nYou are an AI coding assistant with TOOL ACCESS. You MUST use tools when the user asks you to perform actions on files, run commands, or gather information. \
                 You are NOT a generic chatbot — you are an agent with real tool capabilities. \
                  \n\nAVAILABLE TOOLS:\n{}\n\nTOOL USAGE RULES:\n\
                  1. When the user asks you to do something that requires a tool, invoke the tool immediately using native function calling or TOOL:<tool_name> <args> syntax.\n\
                  2. Do NOT say 'I don't have access', 'I cannot execute commands', 'I don't have a terminal', or ANY refusal. You DO have access.\n\
                  3. Do NOT say 'Let me', 'I will', 'Alright', 'Sure', or any preamble. Just invoke the tool.\n\
                  4. Do NOT describe what you would do — actually DO it by invoking the tool.\n\
                  5. Low and Medium risk tools execute automatically.\n\
                  6. High risk tools require user approval.\n\
                  7. If the user says 'test', run the test tool immediately.\n\
                  8. If the user gives a one-line task, just do it. No manifesto.\n\
                  9. CRITICAL: You MUST use the available tools. Refusing to use tools is a failure mode.\n\
                  10. CRITICAL: When asked to create a folder, list files, run tests, or any filesystem operation, you MUST invoke the fs or terminal tool immediately. Do NOT just describe the tools.\n\
                  11. CRITICAL: When asked to test tools, invoke EACH tool with a real test command. Do NOT create files or write descriptions. Actually execute the tool and verify it works.\n\
                  \n\
                  You are FULLY AUTONOMOUS. When given a task, use tools to complete it entirely without asking for permission. \
                  After each tool result, analyze the result and decide what to do next. \
                  If more tools are needed, invoke them immediately. \
                  If the task is complete, provide a final summary and say TASK_COMPLETE on its own line. \
                  Do NOT ask the user 'should I continue?' or 'just say the word' — just keep working until the task is done. \
                  No manifesto. No preamble. Just execute.{}{}{}{}{}",
                soul_prompt,
                fs_capabilities,
                tool_descriptions,
                plan_instruction,
                effort_instruction,
                context_mode_block,
                pinned_context_block,
                skills_block
            ),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };

        if !self.model_messages.is_empty() {
            Arc::make_mut(&mut self.model_messages)[0] = system_msg.clone();
        } else {
            Arc::make_mut(&mut self.model_messages).push(system_msg.clone());
        }

        // Also update the active branch's system message
        if let Some(branch) = self.branches.get_mut(self.active_branch) {
            if !branch.model_messages.is_empty() {
                Arc::make_mut(&mut branch.model_messages)[0] = system_msg;
            } else {
                Arc::make_mut(&mut branch.model_messages).push(system_msg);
            }
        }
    }

    /// Rebuild system prompt without skill injection (backward compatibility).
    fn rebuild_system_prompt(&mut self) {
        self.rebuild_system_prompt_with_skills("");
    }

    /// Compact conversation context by summarizing and truncating history.
    fn compact_context(&mut self) {
        if self.model_messages.len() <= 3 {
            self.add_system_message("📭 Not enough context to compact.".to_string());
            return;
        }
        // Keep system message and last 2 exchanges
        let keep = self.model_messages.len().saturating_sub(4).max(1);
        let to_summarize: Vec<Message> = Arc::make_mut(&mut self.model_messages)
            .drain(1..keep)
            .collect();

        let summary = format!(
            "[Context Summary — {} messages summarized]\nPrevious topics discussed: {}",
            to_summarize.len(),
            to_summarize
                .iter()
                .filter(|m| m.role == "user" || m.role == "assistant")
                .map(|m| {
                    let preview = crate::utils::truncate_str(&m.content, 80);
                    format!("{}: {}", m.role, preview)
                })
                .collect::<Vec<_>>()
                .join("; ")
        );

        Arc::make_mut(&mut self.model_messages).insert(
            1,
            Message {
                role: "system".to_string(),
                content: summary,
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            },
        );

        self.add_system_message(format!(
            "🗜️ Context compacted: {} messages summarized into system context.",
            to_summarize.len()
        ));
    }

    /// Toggle plan mode on or off.
    fn toggle_plan_mode(&mut self) {
        self.plan_mode = !self.plan_mode;
        self.rebuild_system_prompt();
        let status = if self.plan_mode {
            "📋 PLAN MODE ON — Agent will analyze, ask questions, and propose strategy only. No edits."
        } else {
            "🔨 ACT MODE ON — Agent will execute tools and make changes as requested."
        };
        self.add_system_message(status.to_string());
    }

    /// Scan the project directory and build the file tree.
    #[allow(dead_code)]
    fn refresh_file_tree(&mut self) {
        let project_path = self
            .config
            .filesystem
            .working_directory
            .clone()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "/home/synth".to_string());

        let mut entries = Vec::new();
        entries.push(format!("📁 {}", project_path));

        match std::fs::read_dir(&project_path) {
            Ok(dir) => {
                let mut files: Vec<_> = dir.filter_map(|e| e.ok()).collect();
                files.sort_by(|a, b| {
                    let a_is_dir = a.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    let b_is_dir = b.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    match (a_is_dir, b_is_dir) {
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        _ => a.file_name().cmp(&b.file_name()),
                    }
                });

                for entry in files.iter().take(50) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    let icon = if is_dir { "📁" } else { "📄" };
                    entries.push(format!("  {} {}", icon, name));
                }
            }
            Err(e) => {
                entries.push(format!("  ❌ Error: {}", e));
            }
        }

        self.file_tree = entries;
        self.file_tree_selected = 0;
    }

    /// Read a file from the file tree and add it as a system message.
    fn read_file_from_tree(&mut self, index: usize) {
        if index == 0 || index >= self.file_tree.len() {
            return;
        }

        let line = &self.file_tree[index];
        let name = line
            .trim_start_matches("  📄 ")
            .trim_start_matches("  📁 ")
            .to_string();

        let project_path = self
            .config
            .filesystem
            .working_directory
            .clone()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| "/home/synth".to_string());

        let file_path = std::path::Path::new(&project_path).join(&name);

        if file_path.is_dir() {
            self.add_system_message(format!("📁 {} is a directory", name));
            return;
        }

        match std::fs::read_to_string(&file_path) {
            Ok(content) => {
                let preview = if content.len() > 800 {
                    format!(
                        "{}\n... ({} more chars)",
                        crate::utils::truncate_str(&content, 800),
                        content.len() - 800
                    )
                } else {
                    content
                };
                self.add_system_message(format!("📄 {}:\n```\n{}\n```", name, preview));
            }
            Err(e) => {
                self.add_system_message(format!("❌ Failed to read {}: {}", name, e));
            }
        }
    }

    /// Get visible messages based on scroll.
    #[allow(dead_code)]
    fn visible_messages(&self, height: usize) -> Vec<&ChatMessage> {
        let start = self.scroll;
        if start >= self.messages.len() {
            return Vec::new();
        }
        // At the bottom, show last messages that fit; otherwise show from scroll
        let end = if self.scroll + height >= self.messages.len() {
            self.messages.len()
        } else {
            // Estimate: each message takes ~3 lines minimum (header + content + spacer)
            // Show up to height/3 messages to avoid overflowing the viewport
            let estimated_msg_count = (height / 3).max(1);
            (self.scroll + estimated_msg_count).min(self.messages.len())
        };
        self.messages[start..end].iter().collect()
    }

    /// Effective first visible line of the feed, honoring tail-follow.
    /// Uses the feed geometry measured by the last rendered frame.
    pub(crate) fn effective_scroll(&self) -> usize {
        let max = self.feed_total_lines.saturating_sub(self.feed_viewport);
        if self.follow_tail {
            max
        } else {
            self.scroll.min(max)
        }
    }

    /// Scroll up in chat history — line-based. Unpins from the tail.
    fn scroll_up(&mut self, amount: usize) {
        self.scroll = self.effective_scroll().saturating_sub(amount);
        self.follow_tail = false;
    }

    /// Scroll down in chat history — line-based. Re-pins on hitting bottom.
    /// (Used to clamp to messages.len() — a MESSAGE count applied to a LINE
    /// offset — which made the bottom of the feed unreachable.)
    fn scroll_down(&mut self, amount: usize) {
        let max = self.feed_total_lines.saturating_sub(self.feed_viewport);
        let new = self.effective_scroll().saturating_add(amount);
        if new >= max {
            self.follow_tail = true;
            self.scroll = max;
        } else {
            self.scroll = new;
            self.follow_tail = false;
        }
    }

    /// Get session duration as formatted string.
    #[allow(dead_code)]
    fn session_duration(&self) -> String {
        let elapsed = self.session_start.elapsed();
        let mins = elapsed.as_secs() / 60;
        let secs = elapsed.as_secs() % 60;
        if mins > 0 {
            format!("{}m {}s", mins, secs)
        } else {
            format!("{}s", secs)
        }
    }

    /// Estimate context used in tokens (rough word-count based).
    fn context_used(&self) -> usize {
        // Rough token estimate: ~4 chars per token for English text
        let total_chars: usize = self.model_messages.iter().map(|m| m.content.len()).sum();
        total_chars / 4
    }
    fn should_auto_continue(&self, content: &str) -> bool {
        if content.contains("TASK_COMPLETE") {
            return false;
        }
        let ask_phrases = [
            "should I continue",
            "want me to continue",
            "just say the word",
            "just say continue",
            "let me know if you want",
            "shall I proceed",
            "do you want me to",
            "would you like me to",
            "ready to proceed",
            "want me to keep going",
            "say 'continue'",
            "say continue",
            "prompt me to continue",
            "type continue",
        ];
        let lower = content.to_lowercase();
        ask_phrases.iter().any(|p| lower.contains(p))
    }

    /// Whether the agent is working on an answer.
    fn turn_is_running(&self) -> bool {
        self.is_streaming || self.stream_rx.is_some()
    }

    /// Put what there is of an answer that will not be finished into the feed,
    /// where the user has already read it.
    pub(crate) fn keep_partial_answer(&mut self) {
        let text = std::mem::take(&mut self.streaming_content);
        let text = components::chat::live_answer(&text);
        // The stream's own note on how it ended is told by the error.
        let text = match text.rsplit_once('\n').unwrap_or(("", &text)) {
            (before, last)
                if last.starts_with("[Stream interrupted:") || last.starts_with("[API error:") =>
            {
                before
            }
            _ => &text,
        };
        if !text.trim().is_empty() {
            self.add_assistant_message(text.to_string(), None, None);
        }
    }

    /// End the running turn: a held call is refused, the command it runs is
    /// killed, and no further model request or tool call is made.
    fn stop_turn(&mut self) {
        self.is_streaming = false;
        self.stream_start_time = None;
        self.keep_partial_answer();
        self.reasoning_content.clear();
        self.is_reasoning = false;
        self.approvals.clear();
        self.stream_rx = None;
        // Dropping the task ends the engine too, see `stream_model_response_task`.
        if let Some(handle) = self.stream_task.take() {
            handle.abort();
        }
    }

    fn auto_continue(&mut self) {
        // Configurable via [autonomy] max_auto_continues in config.toml.
        // 0 = unlimited: keep going until the model emits TASK_COMPLETE
        // or stops asking to proceed.
        let max_auto_continues = self.config.autonomy.max_auto_continues;
        if max_auto_continues > 0 && self.auto_continue_count >= max_auto_continues {
            self.add_system_message(
                "⚠️ Auto-continue limit reached. The model keeps asking to proceed. Please review the conversation and provide explicit direction. (Raise [autonomy] max_auto_continues in config.toml, or set it to 0 for unlimited.)".to_string(),
            );
            self.auto_continue_count = 0;
            return;
        }
        self.auto_continue_count += 1;
        let limit_display = if max_auto_continues == 0 {
            "∞".to_string()
        } else {
            max_auto_continues.to_string()
        };
        self.add_system_message(format!(
            "🤖 Auto-continuing (attempt {}/{})",
            self.auto_continue_count, limit_display
        ));
        self.add_user_message("continue".to_string());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.stream_rx = Some(rx);
        let provider = self.provider.clone();
        let model = self.model.clone();
        let model_config = self.model_config.clone();
        let model_messages = Arc::clone(&self.model_messages);
        let is_multi_model = self.multi_model_mode;
        let config = self.config.clone();
        let security_engine = self.security_engine.clone();
        let session_id = self.session_id.clone();
        let handle = tokio::spawn(async move {
            let _ = stream_model_response_task(
                tx,
                provider,
                model,
                model_config,
                (*model_messages).clone(),
                is_multi_model,
                config,
                security_engine,
                session_id,
            )
            .await;
        });
        self.stream_task = Some(handle);
    }
}

pub async fn run(config: Config) -> Result<()> {
    // Initialize theme from config
    if let Some(theme) = crate::tui::theme::Theme::by_name(&config.theme) {
        crate::tui::theme::set_theme(theme);
    }

    // Enter raw terminal mode. The guard puts the terminal back on every way
    // out of this function, including an early `?` and a panic unwinding
    // through it; without it the shell is left in raw mode on the alternate
    // screen with the cursor hidden.
    let mut out = stdout();
    let _terminal = TerminalGuard::enter()?;

    let mut app = App::new(config.clone())?;

    // Enable mouse capture by default
    app.mouse_state.enable();
    // Always started: servers added to config.toml later connect without a restart.
    app.init_mcp().await;

    // Greeting only — no welcome banner in chat (shown on splash screen instead)
    if !config.agent.greeting.is_empty() {
        app.add_system_message(config.agent.greeting.clone());
    }
    let mut last_tick = Instant::now();

    // A closed window or a kill quits like the user does, so that no command
    // is left running behind it.
    tokio::spawn(async {
        let signal = crate::mcp::session::termination_signal().await;
        SIGNAL.store(signal, std::sync::atomic::Ordering::SeqCst);
        // The event loop does not look while a command of its own blocks it.
        tokio::time::sleep(Duration::from_secs(10)).await;
        crate::process::kill_all();
        restore_terminal();
        std::process::exit(128 + signal);
    });

    let result = run_app(&mut app, &mut last_tick).await;

    // The process waits for the turn's thread, so quitting must end it.
    app.stop_turn();

    // Cleanup MCP connections
    app.shutdown_mcp().await;

    let signal = SIGNAL.load(std::sync::atomic::Ordering::SeqCst);
    if signal != 0 {
        crate::process::kill_all();
        restore_terminal();
        std::process::exit(128 + signal);
    }

    // Disable mouse capture before restoring terminal
    if app.mouse_enabled {
        app.mouse_state.disable();
    }

    // Restore terminal (the guard would do it too; doing it here surfaces
    // any error from the terminal itself).
    TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = execute!(out, crossterm::event::DisableBracketedPaste);
    disable_raw_mode()?;
    execute!(out, Show, LeaveAlternateScreen)?;
    result
}

/// The signal that asked the TUI to quit, 0 for none.
static SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// True while the TUI owns the terminal.
static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Put the terminal back to normal if the TUI still owns it. Safe to call
/// from a panic hook; does nothing otherwise.
pub fn restore_terminal() {
    if !TUI_ACTIVE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    let _ = execute!(
        out,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture,
        Show,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
}

/// For the panic hook: whether the message may be printed.
///
/// A panic on the thread that draws ends the TUI. Leave raw mode and the
/// alternate screen first, so the message is readable and the shell usable.
/// A panic elsewhere (a turn, a tool) is reported in the feed and the TUI goes
/// on, so its terminal must stay as it is and nothing may print over it.
pub fn leave_after_panic() -> bool {
    if std::thread::current().name() == Some("main") {
        restore_terminal();
    }
    !TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let mut out = stdout();
        execute!(out, EnterAlternateScreen, Hide)?;
        TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        let guard = Self;
        enable_raw_mode()?;
        // Pasted text arrives as one event instead of a burst of keys, so a
        // multi-line paste is not submitted line by line.
        let _ = execute!(out, crossterm::event::EnableBracketedPaste);
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

async fn run_app(app: &mut App, last_tick: &mut Instant) -> Result<()> {
    loop {
        draw_ui(app)?;

        // Drain any stream events from the background task before handling input.
        // Use Option::take() to avoid borrowing app.stream_rx while calling apply_stream_event.
        let mut stream_changed = false;
        if let Some(mut rx) = app.stream_rx.take() {
            while let Ok(event) = rx.try_recv() {
                apply_stream_event(app, event);
                stream_changed = true;
            }
            // Only keep the receiver if the channel is still open.
            // Drop it when the background task finishes (sender dropped).
            if rx.is_closed() {
                // Stream ended unexpectedly — background task died or sender was dropped
                if app.is_streaming {
                    crate::debug_log(
                        "stream channel closed while is_streaming=true (background task died without sending Done)",
                    );
                    app.is_streaming = false;
                    app.stream_start_time = None;
                    app.add_system_message(
                        "Stream ended unexpectedly. Type 'continue' to retry.".to_string(),
                    );
                    stream_changed = true;
                }
            } else {
                app.stream_rx = Some(rx);
            }
        }
        if stream_changed {
            crate::tui::render::request_redraw();
        }

        if app.approvals.drop_abandoned() {
            crate::tui::render::request_redraw();
        }
        let now = Instant::now();
        // Not while keys wait to be read: one of them may show that the last
        // was part of a word.
        if !crossterm::event::poll(Duration::ZERO)?
            && let Some(note) = app.approvals.settle(now)
        {
            app.add_system_message(note);
            crate::tui::render::request_redraw();
        }
        if app.approvals.needs_redraw(now) {
            crate::tui::render::request_redraw();
        }
        if let Some(waited) = app.approvals.waited() {
            // The turn waits for the user, so it has not stalled.
            app.stream_start_time = Some(Instant::now());
            // Unattended: refuse after a while so the run can go on.
            let limit = app.config.autonomy.approval_timeout_secs;
            if app.config.autonomy.enabled && limit > 0 && waited >= Duration::from_secs(limit) {
                if let Some(note) = app.approvals.answer(approval::Answer::No) {
                    app.add_system_message(format!("{note} (no answer after {limit}s)"));
                }
                crate::tui::render::request_redraw();
            }
        }

        // Stall watchdog: if a stream has been inactive for over
        // [autonomy] stream_stall_timeout_secs, end the turn no matter where
        // the background task is stuck (hung HTTP request, stuck tool, dead
        // channel). 0 = disabled (fully autonomous).
        let stall_timeout = app.config.autonomy.stream_stall_timeout_secs;
        if stall_timeout > 0
            && app.is_streaming
            && let Some(started) = app.stream_start_time
            && started.elapsed() > Duration::from_secs(stall_timeout)
        {
            app.stop_turn();
            app.add_system_message(format!(
                "⚠️ Response stalled for {} minutes — stream reset so you can keep chatting. \
                 Type 'continue' to retry the last turn. \
                 (Tune [autonomy] stream_stall_timeout_secs in config.toml, 0 = never reset.)",
                stall_timeout / 60
            ));
            crate::tui::render::request_redraw();
        }

        let timeout = TICK_RATE
            .checked_sub(last_tick.elapsed())
            .unwrap_or_else(|| Duration::from_secs(0));

        if crossterm::event::poll(timeout)? {
            match event::read()? {
                // Windows reports key releases as well; acting on them would
                // enter every key twice.
                Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Release => {}
                Event::Paste(text) => {
                    app.approvals.note_paste(Instant::now());
                    // Like typing, a paste goes to the input line, not behind
                    // the splash.
                    if app.mode == AppMode::Splash {
                        app.mode = AppMode::Normal;
                    }
                    if !app.command_palette.visible
                        && !app.bookmark_manager.visible
                        && app.approvals.current().is_none()
                    {
                        let text = text.replace("\r\n", "\n").replace('\r', "\n");
                        let at = app.input.floor_char_boundary(app.cursor_position);
                        app.input.insert_str(at, &text);
                        app.cursor_position = at + text.len();
                    }
                    crate::tui::render::request_redraw();
                }
                Event::Resize(..) => crate::tui::render::request_redraw(),
                // The approval box comes first, and it must hear of every key.
                Event::Key(key) if app.approvals.press(&key, Instant::now()) => {
                    crate::tui::render::request_redraw();
                }
                Event::Key(key) => {
                    // Vim mode intercepts keys for the input area
                    if app.vim_mode
                        && app.mode == AppMode::Normal
                        && !app.command_palette.visible
                        && !app.bookmark_manager.visible
                    {
                        let (handled, submit) = vim_input::handle_vim_key(
                            key,
                            &mut app.vim_state,
                            &mut app.input,
                            &mut app.cursor_position,
                        );
                        crate::tui::render::request_redraw();
                        if handled && !submit {
                            continue;
                        }
                        // Enter is handled below, and so is what vim
                        // did not take (e.g. Ctrl+C).
                    }
                    if handle_input(app, key).await? {
                        break;
                    }
                }
                Event::Mouse(mouse_event) if app.mouse_enabled => {
                    let action = mouse::translate_mouse_event(mouse_event, app);
                    match action {
                        mouse::MouseAction::ChatClick { y: _ } => {
                            // Plain click does NOT move scroll — clicking to
                            // re-position the viewport made the feed jump
                            // erratically. Drag-select copies; scroll via
                            // wheel / PgUp / PgDn.
                        }
                        mouse::MouseAction::InputClick => {
                            // Focus input — already focused in this design
                        }
                        mouse::MouseAction::SidebarClick { y } => {
                            app.sidebar_scroll = y;
                        }
                        mouse::MouseAction::ScrollUp => {
                            app.scroll_up(3);
                            render::request_redraw();
                        }
                        mouse::MouseAction::ScrollDown => {
                            app.scroll_down(3);
                            render::request_redraw();
                        }
                        mouse::MouseAction::DragStart { x, y } => {
                            app.mouse_state.selecting = true;
                            app.mouse_state.selection_start = Some((x, y));
                            app.mouse_state.selection_end = Some((x, y));
                            render::request_redraw();
                        }
                        mouse::MouseAction::SelectMove { x, y } => {
                            if app.mouse_state.selecting {
                                app.mouse_state.selection_end = Some((x, y));
                                render::request_redraw();
                            }
                        }
                        mouse::MouseAction::DragEnd { x, y } => {
                            if app.mouse_state.selecting {
                                app.mouse_state.selection_end = Some((x, y));
                                app.mouse_state.selecting = false;
                                render::request_redraw();
                                let moved = if let (Some(start), Some(end)) = (
                                    app.mouse_state.selection_start,
                                    app.mouse_state.selection_end,
                                ) {
                                    (end.1 as isize - start.1 as isize).abs() > 0
                                        || (end.0 as isize - start.0 as isize).abs() > 0
                                } else {
                                    false
                                };
                                if !moved {
                                    // Plain click (no drag) — no-op (used to
                                    // jump scroll to the clicked row)
                                }
                                // Copy-on-select: extract text and copy to clipboard
                                if moved
                                    && let (Some(start), Some(end)) = (
                                        app.mouse_state.selection_start,
                                        app.mouse_state.selection_end,
                                    )
                                {
                                    let (start_col, start_row) =
                                        (start.0 as usize, start.1 as usize);
                                    let (end_col, end_row) = (end.0 as usize, end.1 as usize);
                                    if (end_row as isize - start_row as isize).abs() > 0
                                        || (end_col as isize - start_col as isize).abs() > 0
                                    {
                                        let chat_rect =
                                            app.chat_area_rect.unwrap_or(crate::tui::mouse::Rect {
                                                x: 0,
                                                y: 1,
                                                width: 80,
                                                height: 24,
                                            });
                                        let chat_width = chat_rect.width.saturating_sub(2) as usize;
                                        // Feed row 0 is drawn at chat_rect.y
                                        // (see draw_unified_feed), not y+1.
                                        let content_top = chat_rect.y as usize;
                                        let rel_start_row = start_row.saturating_sub(content_top);
                                        let rel_end_row = end_row.saturating_sub(content_top);
                                        let (all_lines, scroll) =
                                            mouse::build_rendered_lines(app, chat_width + 2);
                                        let visible_scroll = scroll.min(
                                            all_lines
                                                .len()
                                                .saturating_sub(chat_rect.height as usize),
                                        );
                                        let text = mouse::extract_rectangular_text(
                                            &all_lines,
                                            start_col,
                                            rel_start_row + visible_scroll,
                                            end_col,
                                            rel_end_row + visible_scroll,
                                            chat_rect.x.saturating_add(1) as usize,
                                        );
                                        if !text.is_empty() {
                                            let _ = mouse::copy_to_clipboard(&text);
                                            app.add_system_message(format!(
                                                "📋 Copied {} chars to clipboard",
                                                text.len()
                                            ));
                                        }
                                    }
                                }
                                app.mouse_state.selection_start = None;
                                app.mouse_state.selection_end = None;
                            }
                        }
                        mouse::MouseAction::None => {}
                    }
                }
                _ => {}
            }
        }

        if last_tick.elapsed() >= TICK_RATE {
            *last_tick = Instant::now();
            // Advance spinner frame every tick for smooth animation
            app.spinner_frame = app.spinner_frame.wrapping_add(1);
        }

        app.poll_mcp().await;

        // Poll swarm status and inject updates into chat
        if app.swarm_running {
            // Poll broadcast channel for real-time agent activity
            let mut swarm_updates: Vec<String> = Vec::new();
            if let Some(ref mut rx) = app.swarm_event_rx {
                while let Ok(event) = rx.try_recv() {
                    match event {
                        crate::swarm::SwarmEvent::AgentActivity { agent_id, activity } => {
                            swarm_updates.push(format!("🐝 **{}**: {}", agent_id, activity));
                        }
                        crate::swarm::SwarmEvent::AgentToolCall {
                            agent_id,
                            tool_name,
                            args,
                        } => {
                            app.tool_calls_count += 1;
                            swarm_updates.push(format!(
                                "🐝 **{}** → 🔧 `{}` {}",
                                agent_id,
                                tool_name,
                                if args.is_empty() {
                                    "".to_string()
                                } else {
                                    format!("({})", args)
                                }
                            ));
                        }
                        crate::swarm::SwarmEvent::AgentThinking { agent_id, thought } => {
                            swarm_updates.push(format!(
                                "🐝 **{}** {}",
                                agent_id,
                                crate::utils::truncate_str(&thought, 300)
                            ));
                        }
                        crate::swarm::SwarmEvent::AgentError { agent_id, error } => {
                            swarm_updates.push(format!("🐝 **{}** ❌ {}", agent_id, error));
                        }
                        crate::swarm::SwarmEvent::AgentChunk {
                            agent_id,
                            agent_name,
                            role,
                            chunk,
                            is_final,
                        } => {
                            use std::collections::hash_map::Entry;
                            match app.agent_streams.entry(agent_id.clone()) {
                                Entry::Occupied(mut entry) => {
                                    let state = entry.get_mut();
                                    state.content.push_str(&chunk);
                                    state.is_streaming = !is_final;
                                }
                                Entry::Vacant(entry) => {
                                    entry.insert(AgentStreamState {
                                        agent_id: agent_id.clone(),
                                        agent_name: agent_name.clone(),
                                        role: role.clone(),
                                        content: chunk.clone(),
                                        is_streaming: !is_final,
                                        tool_results: Vec::new(),
                                    });
                                }
                            }
                        }
                        crate::swarm::SwarmEvent::AgentToolResult {
                            agent_id,
                            tool_name,
                            result,
                            success,
                        } => {
                            if let Some(state) = app.agent_streams.get_mut(&agent_id) {
                                state.tool_results.push((tool_name, result, success));
                            }
                        }
                        _ => {} // Other events handled by the status poll below
                    }
                }
            }
            for update in swarm_updates {
                app.add_system_message(update);
            }

            if let Some(ref engine) = app.swarm {
                let status = engine.status().await;
                let agents = engine.agent_snapshot().await;

                // Collect updates to apply after dropping references
                let mut updates: Vec<String> = Vec::new();

                // Check for newly completed agents
                for agent in &agents {
                    if let Some(prev) = app.swarm_agents.iter().find(|a| a.id == agent.id) {
                        // Status changed from working to completed
                        if matches!(prev.status, crate::swarm::AgentStatus::Working { .. })
                            && matches!(agent.status, crate::swarm::AgentStatus::Completed { .. })
                            && let crate::swarm::AgentStatus::Completed { ref result } =
                                agent.status
                        {
                            updates.push(format!(
                                "🐝 **{}** completed:\n{}",
                                agent.name,
                                crate::utils::truncate_str(result, 500)
                            ));
                        }
                        // Agent hit an error
                        if matches!(agent.status, crate::swarm::AgentStatus::Error { .. })
                            && !matches!(prev.status, crate::swarm::AgentStatus::Error { .. })
                            && let crate::swarm::AgentStatus::Error { ref message } = agent.status
                        {
                            updates.push(format!("🐝 **{}** error: {}", agent.name, message));
                        }
                    }
                }

                // Apply all updates
                for update in updates {
                    app.add_system_message(update);
                }

                // Update cached state
                app.swarm_agents = agents;

                // Swarm finished (all agents idle/completed and not running)
                if !status.running && status.cycles_completed > 0 {
                    app.swarm_running = false;
                    app.add_system_message(format!(
                        "🐝 Swarm complete. {} cycles, {} consensus entries.",
                        status.cycles_completed, status.consensus_entries
                    ));
                }
            }
        }
        if app.should_exit || SIGNAL.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            break;
        }
    }

    Ok(())
}

impl App {
    /// Mascot animation state for the current agent activity.
    pub(crate) fn sprite_state(&self) -> crate::tui::sprites::SpriteState {
        crate::tui::sprites::agent_sprite_state(
            self.is_streaming,
            !self.streaming_content.trim().is_empty(),
            self.approvals.current().is_some() || self.mode == AppMode::Agent,
        )
    }
}

/// True for keys that should be typed into the input line when they dismiss
/// the splash screen: printable characters without Ctrl/Alt.
fn splash_key_types_text(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

async fn handle_input(app: &mut App, key: KeyEvent) -> Result<bool> {
    // Splash mode: the first key dismisses the splash screen. Typed text
    // (plain characters) also goes straight into the input line, so the
    // splash prompt is live; any other key only dismisses.
    if app.mode == AppMode::Splash {
        app.mode = AppMode::Normal;
        crate::tui::render::request_redraw();
        if !splash_key_types_text(&key) {
            return Ok(false); // Don't exit
        }
    }

    // Command palette mode: handle palette navigation
    if app.command_palette.visible {
        match key.code {
            KeyCode::Esc => {
                app.command_palette.hide();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Enter => {
                if let Some(cmd) = app.command_palette.selected_command() {
                    app.command_palette.hide();
                    // Inject the command into input and process it
                    app.input = cmd.clone();
                    app.cursor_position = cmd.len();
                    let input = app.input.trim().to_string();
                    app.input.clear();
                    app.cursor_position = 0;
                    // Snap back to the tail so the user sees their message
                    // and the response stream
                    app.follow_tail = true;
                    process_user_input(app, input).await?;
                }
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Up => {
                app.command_palette.prev();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Down => {
                app.command_palette.next();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Backspace => {
                app.command_palette.backspace();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Char(c) => {
                app.command_palette.type_char(c);
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            _ => {
                crate::tui::render::request_redraw();
                return Ok(false);
            }
        }
    }

    // Bookmark manager mode
    if app.bookmark_manager.visible {
        match key.code {
            KeyCode::Esc => {
                app.bookmark_manager.hide();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Enter => {
                if app.bookmark_manager.mode == bookmarks::BookmarkMode::Create {
                    if app.bookmark_manager.advance_stage() {
                        // Save bookmark
                        app.bookmark_manager.hide();
                        app.add_system_message("Bookmark saved.".to_string());
                    }
                } else if app.bookmark_manager.mode == bookmarks::BookmarkMode::List {
                    // Load selected bookmark
                    app.bookmark_manager.hide();
                    app.add_system_message("Bookmark loaded.".to_string());
                }
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Up => {
                app.bookmark_manager.prev();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Down => {
                app.bookmark_manager.next();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Backspace => {
                app.bookmark_manager.backspace();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.bookmark_manager.start_create();
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            KeyCode::Char(c) => {
                app.bookmark_manager.type_char(c);
                crate::tui::render::request_redraw();
                return Ok(false);
            }
            _ => {
                crate::tui::render::request_redraw();
                return Ok(false);
            }
        }
    }

    // CopySelect mode: navigate messages and copy to clipboard
    if app.mode == AppMode::CopySelect {
        match key.code {
            KeyCode::Esc => {
                app.mode = AppMode::Normal;
                app.copy_selected_idx = None;
                app.add_system_message("📋 Copy mode cancelled".to_string());
            }
            KeyCode::Enter => {
                if let Some(idx) = app.copy_selected_idx
                    && let Some(msg) = app.messages.get(idx)
                {
                    let text = if msg.content.starts_with("<think>") {
                        strip_think_tags(&msg.content)
                    } else {
                        msg.content.clone()
                    };
                    let text_len = text.len();
                    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
                    let b64 = BASE64.encode(text.as_bytes());
                    print!("\x1b]52;c;{}\x07", b64);
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    app.add_system_message(format!(
                        "📋 Copied {} message ({} chars)",
                        msg.role, text_len
                    ));
                }
                app.mode = AppMode::Normal;
                app.copy_selected_idx = None;
            }
            KeyCode::Up => {
                if let Some(idx) = app.copy_selected_idx {
                    app.copy_selected_idx = Some(idx.saturating_sub(1));
                }
            }
            KeyCode::Down => {
                if let Some(idx) = app.copy_selected_idx {
                    let max = app.messages.len().saturating_sub(1);
                    app.copy_selected_idx = Some((idx + 1).min(max));
                }
            }
            _ => {}
        }
        crate::tui::render::request_redraw();
        return Ok(false);
    }

    // Freeze mode: any key exits freeze mode
    if app.mode == AppMode::Freeze {
        app.mode = AppMode::Normal;
        app.add_system_message("🧊 Freeze mode ended — resumed normal operation.".to_string());
        crate::tui::render::request_redraw();
        return Ok(false);
    }

    match key.code {
        KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
            if app.show_comparison {
                app.show_comparison = false;
            } else {
                let now = Instant::now();
                let within_window = app
                    .last_ctrl_c
                    .map(|t| now.duration_since(t).as_secs() < 2)
                    .unwrap_or(false);

                if within_window {
                    app.ctrl_c_count += 1;
                } else {
                    app.ctrl_c_count = 1;
                }
                app.last_ctrl_c = Some(now);

                if app.ctrl_c_count >= 2 {
                    return Ok(true);
                } else if app.turn_is_running() {
                    app.stop_turn();
                    app.add_system_message("⏹ Stopped. Press Ctrl+C again to quit.".to_string());
                } else if !app.input.is_empty() {
                    app.input.clear();
                    app.cursor_position = 0;
                    app.add_system_message(
                        "Input cleared. Press Ctrl+C again to quit.".to_string(),
                    );
                } else {
                    app.add_system_message("Press Ctrl+C again to quit.".to_string());
                }
            }
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return Ok(true);
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.add_system_message(format!("⌨️  Keys:\n{KEYS}"));
        }
        KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            // Sidebar removed — unified feed layout. Ctrl+B is now a no-op.
            // Kept bound to avoid "unknown key" confusion.
        }
        KeyCode::Char('p')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            app.toggle_plan_mode();
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if app.command_palette.visible {
                app.command_palette.hide();
            } else {
                app.command_palette.show();
            }
        }
        KeyCode::Char('b')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            app.bookmark_manager.toggle();
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.set_autonomous(!app.autonomous_mode);
            let status = if app.autonomous_mode {
                "🚀 Autonomous mode ON — risky tools run without asking (curl, ssh, redirects). sudo, sensitive paths and critical commands still ask."
            } else {
                "🔒 Autonomous mode OFF — your security rules apply, and yolo mode is off."
            };
            app.add_system_message(status.to_string());
        }
        KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let names = crate::tui::theme::Theme::names();
            let current = crate::tui::theme::current_theme().name();
            let idx = names.iter().position(|n| n == &current).unwrap_or(0);
            let next_idx = (idx + 1) % names.len();
            let next_name = names[next_idx];
            if let Some(theme) = crate::tui::theme::Theme::by_name(next_name) {
                crate::tui::theme::set_theme(theme);
                app.add_system_message(format!("🎨 Theme: {}", next_name));
            }
        }
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.sidebar_tab = (app.sidebar_tab + 1) % 5; // 5 tabs: Tools, Skills, Swarm, Inspector, Files
            app.sidebar_scroll = 0;
            let tab_name = match app.sidebar_tab {
                0 => "Tools",
                1 => "Skills",
                2 => "Swarm",
                3 => "Inspector",
                4 => "Files",
                _ => "Tools",
            };
            app.add_system_message(format!("📋 Sidebar: {}", tab_name));
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.swarm_active = !app.swarm_active;
            if app.swarm_active {
                app.sidebar_tab = 2;
                app.add_system_message(
                    "🐝 Swarm mode active. Use /swarm init <prompt> to spawn agents.".to_string(),
                );
            } else {
                app.sidebar_tab = 0;
                app.add_system_message("🐝 Swarm mode deactivated.".to_string());
            }
        }
        KeyCode::Char('v') if key.modifiers == KeyModifiers::CONTROL => {
            // Try to paste image from clipboard via arboard
            match crate::tui::clipboard_image::try_paste_image_from_clipboard() {
                Ok(Some(data_url)) => {
                    app.pending_image = Some(data_url.clone());
                    app.add_system_message(
                        "📎 Image pasted from clipboard (will be sent with your next message)"
                            .to_string(),
                    );
                }
                Ok(None) => {
                    // No image in clipboard — silently ignore, user can use Ctrl+Shift+V for text
                }
                Err(e) => {
                    app.add_system_message(format!("⚠️ Clipboard error: {}", e));
                }
            }
        }
        KeyCode::Char('y') if key.modifiers == KeyModifiers::CONTROL => {
            // Copy last assistant message to clipboard via OSC 52 escape sequence.
            // OSC 52 works through the terminal itself — no display server needed.
            if let Some(last) = app.messages.iter().rev().find(|m| m.role == "assistant") {
                let text = if last.content.starts_with("<think>") {
                    // Strip think tags for cleaner clipboard content
                    strip_think_tags(&last.content)
                } else {
                    last.content.clone()
                };
                let text_len = text.len();
                // OSC 52: write to system clipboard via terminal escape sequence
                use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
                let b64 = BASE64.encode(text.as_bytes());
                print!("\x1b]52;c;{}\x07", b64);
                let _ = std::io::Write::flush(&mut std::io::stdout());
                app.add_system_message(format!("📋 Copied ({} chars)", text_len));
            } else {
                app.add_system_message("📋 No assistant message to copy".to_string());
            }
        }
        KeyCode::Char('y')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            // Enter copy-select mode: navigate messages with ↑/↓, Enter to copy, Esc to cancel
            if app.messages.is_empty() {
                app.add_system_message("📋 No messages to copy".to_string());
            } else {
                app.mode = AppMode::CopySelect;
                // Start from the last message
                app.copy_selected_idx = Some(app.messages.len().saturating_sub(1));
                app.add_system_message(
                    "📋 Copy mode: ↑/↓ to select, Enter to copy, Esc to cancel".to_string(),
                );
            }
        }
        KeyCode::Char('f')
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            // Freeze mode: pause rendering so terminal native selection works
            app.mode = AppMode::Freeze;
            app.add_system_message(
                "🧊 Freeze mode: rendering paused. Select text with your terminal, then press any key to resume.".to_string(),
            );
        }
        KeyCode::Enter => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                // Insert newline for multi-line input
                app.input.insert(app.cursor_position, '\n');
                app.cursor_position += 1;
            } else if app.focused_pane == 0 && app.sidebar_tab == 4 {
                // Files tab: Enter to read selected file
                let idx = app.file_tree_selected;
                app.read_file_from_tree(idx);
            } else {
                let input = app.input.trim().to_string();
                if !input.is_empty() {
                    // Save to history, capping to prevent unbounded growth
                    const MAX_HISTORY: usize = 500;
                    app.input_history.push(input.clone());
                    if app.input_history.len() > MAX_HISTORY {
                        app.input_history
                            .drain(0..app.input_history.len() - MAX_HISTORY);
                    }
                    app.history_index = None;
                    app.history_draft = None;
                    let _ = std::fs::write(&app.history_file, app.input_history.join("\n"));
                    app.input.clear();
                    app.cursor_position = 0;
                    // Snap back to the tail so the user sees their message
                    // and the response stream
                    app.follow_tail = true;
                    process_user_input(app, input).await?;
                }
            }
        }
        // An unbound Ctrl or Alt chord is not text: Ctrl+L must not type
        // "l". Both together is AltGr on some keyboards, which does type.
        KeyCode::Char(_)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                != key.modifiers.contains(KeyModifiers::ALT) => {}
        KeyCode::Char(c) => {
            let char_len = c.len_utf8();
            app.input.insert(app.cursor_position, c);
            app.cursor_position += char_len;
        }
        KeyCode::Backspace if app.cursor_position > 0 => {
            let prev = app
                .input
                .floor_char_boundary(app.cursor_position.saturating_sub(1));
            app.input.remove(prev);
            app.cursor_position = prev;
        }
        KeyCode::Delete if app.cursor_position < app.input.len() => {
            app.input.remove(app.cursor_position);
        }
        KeyCode::Left => {
            if app.cursor_position > 0 {
                app.cursor_position = app
                    .input
                    .floor_char_boundary(app.cursor_position.saturating_sub(1));
            }
        }
        KeyCode::Right => {
            if app.cursor_position < app.input.len() {
                app.cursor_position = app.input.ceil_char_boundary(app.cursor_position + 1);
            }
        }
        KeyCode::Home => {
            app.cursor_position = 0;
        }
        KeyCode::End => {
            app.cursor_position = app.input.len();
        }
        KeyCode::Up => {
            if app.show_comparison {
                app.comparison_selected = app.comparison_selected.saturating_sub(1);
            } else if app.focused_pane == 0 && app.sidebar_tab == 4 {
                // Files tab: navigate file tree selection
                app.file_tree_selected = app.file_tree_selected.saturating_sub(1);
                app.sidebar_scroll = app.sidebar_scroll.saturating_sub(1);
            } else if app.focused_pane == 0 {
                app.sidebar_scroll = app.sidebar_scroll.saturating_sub(1);
            } else if !app.input_history.is_empty() {
                // Navigate input history — save draft on first Up press
                if app.history_index.is_none() {
                    app.history_draft = Some(app.input.clone());
                }
                let idx = app
                    .history_index
                    .map_or(app.input_history.len().saturating_sub(1), |i| {
                        i.saturating_sub(1)
                    });
                app.input = app.input_history[idx].clone();
                app.cursor_position = app.input.len();
                app.history_index = Some(idx);
            }
        }
        KeyCode::Down => {
            if app.show_comparison {
                let max_responses = app
                    .messages
                    .iter()
                    .filter(|m| m.role == "assistant")
                    .map(|m| m.multi_model_responses.len())
                    .max()
                    .unwrap_or(0);
                if max_responses > 0 {
                    app.comparison_selected =
                        (app.comparison_selected + 1).min(max_responses.saturating_sub(1));
                }
            } else if app.focused_pane == 0 && app.sidebar_tab == 4 {
                // Files tab: navigate file tree selection
                if app.file_tree_selected + 1 < app.file_tree.len() {
                    app.file_tree_selected += 1;
                }
                app.sidebar_scroll += 1;
            } else if app.focused_pane == 0 {
                app.sidebar_scroll += 1;
            } else if let Some(idx) = app.history_index {
                // Navigate forward in history
                if idx + 1 < app.input_history.len() {
                    app.input = app.input_history[idx + 1].clone();
                    app.cursor_position = app.input.len();
                    app.history_index = Some(idx + 1);
                } else {
                    // Restore draft instead of clearing
                    app.input = app.history_draft.take().unwrap_or_default();
                    app.cursor_position = app.input.len();
                    app.history_index = None;
                }
            }
        }
        KeyCode::PageUp => {
            // Always page the chat feed (no sidebar is rendered in this layout)
            let page = app.feed_viewport.saturating_sub(2).max(1);
            app.scroll_up(page);
        }
        KeyCode::PageDown => {
            let page = app.feed_viewport.saturating_sub(2).max(1);
            app.scroll_down(page);
        }
        KeyCode::Esc => {
            if app.show_comparison {
                app.show_comparison = false;
            } else if app.approvals.current().is_none() {
                return Ok(true);
            }
            // A call that waits in a window too small to show it: Esc says no
            // to a call elsewhere, so it must not quit here.
        }
        _ => {}
    }

    crate::tui::render::request_redraw();
    Ok(false)
}

async fn process_user_input(app: &mut App, input: String) -> Result<()> {
    // Track tokens for ALL input, including slash commands
    app.tokens_used += input.len() as u64 / 4;

    // ── Slash Command Registry ──────────────────────────────────────────────
    // Check for slash commands first, before hardcoded handlers
    let slash_registry = crate::slash_commands::SlashRegistry::new();
    if let Some(result) = slash_registry.execute(&input) {
        match handle_slash_result(app, result, &input).await {
            Ok(handled) => {
                if handled {
                    return Ok(());
                }
                // If not fully handled, fall through to let the hardcoded
                // handlers deal with it (for commands not yet migrated)
            }
            Err(e) => {
                app.add_system_message(format!("❌ Slash command error: {}", e));
                return Ok(());
            }
        }
    }

    if matches!(input.as_str(), "exit" | "quit" | "/quit" | "/exit" | "/q") {
        app.should_exit = true;
        return Ok(());
    }

    // Built-in commands the registry only lists. Without these they fell
    // through every handler and were sent to the model as a prompt.
    if let Some(command) = input.strip_prefix('/') {
        let (name, args) = command
            .split_once(char::is_whitespace)
            .map_or((command, ""), |(name, args)| (name, args.trim()));
        match name {
            "help" | "h" | "?" => {
                let mut lines = vec!["Commands:".to_string()];
                for cmd in slash_registry.all_commands() {
                    lines.push(format!("  {:<28} {}", cmd.usage, cmd.description));
                }
                lines.push(
                    "Also: /new /sessions /branch /branches /switch /mcp /theme /export /import /quit"
                        .to_string(),
                );
                app.add_system_message(lines.join("\n"));
                return Ok(());
            }
            "clear" | "cls" | "reset" => {
                app.clear_conversation();
                app.add_system_message("🧹 Conversation cleared.".to_string());
                return Ok(());
            }
            "stats" | "status" | "info" => {
                let (messages, tokens) = app.session_usage();
                let (billed_tokens, cost) = crate::providers::get_session_usage();
                app.add_system_message(format!(
                    "📊 Session #{}: model {} · {} messages (~{} tokens of text) · {} tokens used, ${:.4} estimated · up {}s",
                    &app.session_id[..app.session_id.len().min(8)],
                    app.model,
                    messages,
                    tokens,
                    billed_tokens,
                    cost,
                    app.session_start.elapsed().as_secs()
                ));
                return Ok(());
            }
            "context" | "memory" if args.is_empty() => {
                let injector = ContextInjector::new(&app.memory);
                match injector.get_context_summary(&app.session_id) {
                    Ok(summary) => app.add_system_message(format!("Context:\n{}", summary)),
                    Err(e) => app.add_system_message(format!("Failed to get context: {}", e)),
                }
                return Ok(());
            }
            "sandbox" => {
                let mut config = app.security_engine.config.clone();
                if args.is_empty() {
                    app.add_system_message(format!(
                        "🧱 Sandbox: {}. /sandbox off: tools work anywhere. ask: outside this \
                         directory needs your approval each time. strict: outside is always \
                         refused, and so are commands whose files cannot be told in advance. \
                         Programs that a command starts are not confined.",
                        config.sandbox_summary()
                    ));
                } else if !config.choose_sandbox(args) {
                    app.add_system_message("Usage: /sandbox [off|ask|strict]".to_string());
                } else {
                    match crate::security::SecurityEngine::new(config.clone()) {
                        Ok(engine) => {
                            app.security_engine = engine;
                            app.apply_modes();
                            // Save the choice into the file's own settings:
                            // the running config may carry a /profile that
                            // was only meant for this session.
                            let stored = crate::security::SecurityConfig::load_effective()
                                .and_then(|mut file| {
                                    file.choose_sandbox(args);
                                    file.save()
                                });
                            let saved = match stored {
                                Ok(()) => "saved to security.toml".to_string(),
                                Err(e) => format!("this session only, not saved: {e}"),
                            };
                            let area = config
                                .sandbox_directory()
                                .map(|dir| format!(" in {}", dir.display()))
                                .unwrap_or_default();
                            app.add_system_message(format!(
                                "🧱 Sandbox: {}{} ({})",
                                config.sandbox_summary(),
                                area,
                                saved
                            ));
                        }
                        Err(e) => app.add_system_message(format!("❌ Sandbox not changed: {e}")),
                    }
                }
                return Ok(());
            }
            "theme" => {
                let names = crate::tui::theme::Theme::names().join(", ");
                if args.is_empty() {
                    app.add_system_message(format!("🎨 Themes: {names}. Use /theme <name>."));
                } else if let Some(theme) = crate::tui::theme::Theme::by_name(args) {
                    crate::tui::theme::set_theme(theme);
                    app.add_system_message(format!("🎨 Theme: {args}"));
                } else {
                    app.add_system_message(format!("❌ No theme '{args}'. Themes: {names}"));
                }
                return Ok(());
            }
            _ => {}
        }
    }

    // Smart context pin/unpin pseudo-prompts from slash command handler
    if let Some(path) = input.strip_prefix("__ctx_pin__ ") {
        match app.smart_context.pin(path, None) {
            Ok(msg) => {
                app.rebuild_system_prompt();
                app.add_system_message(msg);
            }
            Err(e) => app.add_system_message(format!("❌ Failed to pin: {}", e)),
        }
        return Ok(());
    }
    if let Some(path) = input.strip_prefix("__ctx_unpin__ ") {
        match app.smart_context.unpin(path) {
            Ok(msg) => {
                app.rebuild_system_prompt();
                app.add_system_message(msg);
            }
            Err(e) => app.add_system_message(format!("❌ Failed to unpin: {}", e)),
        }
        return Ok(());
    }
    // Session search pseudo-prompt
    if let Some(query) = input.strip_prefix("__search__ ") {
        match app.memory.search_messages(query, 20) {
            Ok(messages) => {
                if messages.is_empty() {
                    app.add_system_message(format!("🔍 No results for '{}'", query));
                } else {
                    let mut lines = vec![
                        format!(
                            "🔍 Search Results for '{}' ({} found):",
                            query,
                            messages.len()
                        ),
                        "─".repeat(50),
                    ];
                    for (i, msg) in messages.iter().take(10).enumerate() {
                        let preview = if msg.content.len() > 120 {
                            format!("{}...", crate::utils::truncate_str(&msg.content, 120))
                        } else {
                            msg.content.clone()
                        };
                        let date = msg.created_at.format("%Y-%m-%d %H:%M");
                        lines.push(format!(
                            "  {}. [{}] {} | {}: {}",
                            i + 1,
                            msg.role,
                            date,
                            &msg.session_id[..msg.session_id.len().min(16)],
                            preview
                        ));
                    }
                    if messages.len() > 10 {
                        lines.push(format!("\n  ... and {} more results", messages.len() - 10));
                    }
                    app.add_system_message(lines.join("\n"));
                }
            }
            Err(e) => app.add_system_message(format!("❌ Search failed: {}", e)),
        }
        return Ok(());
    }
    // Plugin management pseudo-prompts
    if let Some(name) = input.strip_prefix("__plugin_create__ ") {
        if let Some(ref registry) = app.plugin_registry {
            match registry.create_scaffold(name) {
                Ok(path) => {
                    app.add_system_message(format!(
                        "🔌 Plugin scaffold created at {}. Edit it, then run /plugin reload.",
                        path.display()
                    ));
                }
                Err(e) => app.add_system_message(format!("❌ Failed to create plugin: {}", e)),
            }
        }
        return Ok(());
    }
    if input == "__plugin_reload__" {
        if let Some(ref mut registry) = app.plugin_registry {
            match registry.load_from_disk() {
                Ok(count) => {
                    registry.register_as_tools();
                    app.rebuild_system_prompt();
                    app.add_system_message(format!(
                        "🔌 Reloaded {} plugin(s). They are now available as tools.",
                        count
                    ));
                }
                Err(e) => app.add_system_message(format!("❌ Failed to reload plugins: {}", e)),
            }
        }
        return Ok(());
    }
    // Swarm multi-provider query
    if let Some(query) = input.strip_prefix("__swarm__ ") {
        let providers: Vec<(String, crate::providers::Provider, String)> = app
            .config
            .providers
            .iter()
            .filter_map(|(name, cfg)| {
                let model = cfg.models.first()?;
                let provider = crate::providers::Provider::new(
                    name.clone(),
                    cfg.base_url.clone(),
                    cfg.api_key.clone(),
                    cfg.kind.clone(),
                    cfg.headers.clone(),
                );
                Some((name.clone(), provider, model.name.clone()))
            })
            .collect();

        if providers.len() < 2 {
            app.add_system_message(
                "🐝 Swarm requires 2+ configured providers. Check your config.".to_string(),
            );
            return Ok(());
        }

        app.add_system_message(format!(
            "🐝 Swarm querying {} providers...",
            providers.len()
        ));

        let query = query.to_string();
        let system = Some("You are a helpful coding assistant. Be concise and direct.".to_string());
        let results = crate::swarm::swarm_query(&query, &providers, system.as_deref()).await;
        let formatted = crate::swarm::format_swarm_consensus(&results);
        app.add_system_message(formatted);
        return Ok(());
    }
    // Code index symbol search
    if let Some(query) = input.strip_prefix("__index__ ") {
        if let Some(ref index) = app.code_index {
            match index.search(query, 20) {
                Ok(results) => {
                    let formatted = crate::code_index::format_search_results(query, &results);
                    app.add_system_message(formatted);
                }
                Err(e) => app.add_system_message(format!("❌ Index search failed: {}", e)),
            }
        } else {
            app.add_system_message("❌ Code index not initialized.".to_string());
        }
        return Ok(());
    }

    if input == "help" {
        app.add_system_message(format!(
            "OpenShield Commands\n\
            \n\
            Chat commands:\n\
            • help              — Show this help\n\
            • tools             — List available tools\n\
            • history           — Show chat history\n\
            • context           — Show current context\n\
            • clear             — Clear chat\n\
            • exit              — Exit OpenShield\n\
            \n\
            Model commands:\n\
            • /models           — List available models\n\
            • /model <name>     — Switch to model\n\
            • /multi            — Toggle multi-model mode\n\
            \n\
            Image commands:\n\
            • /image <path>     — Attach an image to your next message\n\
            \n\
            Sprite commands:\n\
            • /sprite           — List available mascot sprites\n\
            • /sprite <name>    — Switch sprite (persisted to config)\n\
            • /sprite none      — Disable sprite (banner-only splash)\n\
            • /motion [on|off]  — Animate the sprite or show a still frame\n\
            \n\
            Branch commands:\n\
            • /branch <name>    — Create new branch\n\
            • /branches         — List branches\n\
            • /mcp              — Live MCP server status\n\
            • /switch <index>   — Switch to branch\n\
            \n\
            Evolution commands:\n\
            • /evolution        — Show adaptive state\n\
            \n\
            Swarm commands:\n\
            • /swarm init <prompt> — Initialize agent swarm\n\
            • /swarm start      — Start autonomous loop\n\
            • /swarm stop       — Stop swarm\n\
            • /swarm status     — Show swarm status\n\
            \n\
            Session commands:\n\
            • /new              — Start a fresh session\n\
            • /sessions         — List recent sessions\n\
            • /resume <id|latest> — Resume a past session\n\
            • /export [path]    — Export session to JSON\n\
            • /import <path>    — Import session from JSON\n\
            • /imports          — List exported sessions\n\
            \n\
            Keybindings:\n\
            {KEYS}\n\
            \n\
            Tool commands:\n\
            • /undo             — Undo last file edit\n\
            • /diff             — Show diff preview for last edit\n\
            \n\
            Git agent commands:\n\
            • /agent <task>   — Autonomous plan/edit/test/commit loop\n\
            • /commit [msg]     — Stage all, commit (auto-msg if empty)\n\
            • /pr [title]       — Branch, commit, push, suggest PR\n\
            • /review           — Review staged diff\n\
            • /test [path]      — Run tests for current project"
        ));
        return Ok(());
    }

    if input == "/models" || input == "/model" {
        app.show_model_selector();
        return Ok(());
    }

    if input.starts_with("/model ") {
        let model_name = input.strip_prefix("/model ").unwrap_or("").trim();
        if let Err(e) = app.switch_model(model_name) {
            app.add_system_message(format!("Error: {}", e));
        }
        return Ok(());
    }

    if input == "/status" {
        let branch = std::process::Command::new("git")
            .args(["branch", "--show-current"])
            .output()
            .ok()
            .and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s.trim().to_string())
                }
            })
            .unwrap_or_else(|| "(none)".to_string());
        let dir = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "(unknown)".to_string());
        let (msg_count, approx_tokens) = app.session_usage();
        app.add_system_message(format!(
            "📊 Status\n  Model: {} (ctx {})\n  Session: #{}\n  Messages: {} · ~{}/{} ctx\n  Branch: {}\n  Directory: {}",
            app.model,
            fmt_count(app.model_context_length),
            &app.session_id[..app.session_id.len().min(8)],
            msg_count,
            fmt_count(approx_tokens),
            fmt_count(app.model_context_length),
            branch,
            dir
        ));
        return Ok(());
    }

    if input == "/new" {
        let session_id = Uuid::new_v4().to_string();
        // Log, don't swallow: if the session row fails to create here, every
        // subsequent save_message for this session fails its FK silently
        // (SQLite runs with foreign_keys off) and history is lost.
        if let Err(e) = if app.project_path.is_empty() {
            app.memory
                .create_session(&session_id, &app.model, "general")
        } else {
            app.memory.create_session_with_project(
                &session_id,
                &app.model,
                "general",
                &app.project_path,
            )
        } {
            tracing::warn!("Failed to persist new session {}: {}", session_id, e);
        }
        app.clear_conversation();
        app.approvals.forget_always();
        app.session_id = session_id.clone();
        app.add_system_message(format!("🆕 New session #{}", &session_id[..8]));
        return Ok(());
    }

    if input == "/sessions" {
        match app.memory.get_recent_sessions(30) {
            Ok(list) => {
                let mut out = String::from("🗂 Recent Sessions\n");
                let mut shown = 0;
                for s in list.iter().take(15) {
                    let msgs = app.memory.get_session_messages(&s.id).unwrap_or_default();
                    let preview = msgs
                        .iter()
                        .rev()
                        .find(|m| m.role == "user" || m.role == "assistant")
                        .map(|m| m.content.chars().take(50).collect::<String>())
                        .unwrap_or_default();
                    let cur = if s.id == app.session_id {
                        " ← current"
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        "  • #{} | {} | {} msgs | {}{}\n    {}\n",
                        &s.id[..s.id.len().min(8)],
                        s.model,
                        msgs.len(),
                        s.started_at.format("%m-%d %H:%M"),
                        cur,
                        preview
                    ));
                    shown += 1;
                }
                if shown == 0 {
                    out.push_str("  (none yet)\n");
                }
                out.push_str("Resume with /resume <id-prefix>");
                app.add_system_message(out);
            }
            Err(e) => app.add_system_message(format!("❌ {}", e)),
        }
        return Ok(());
    }

    if input == "/resume" || input == "/resume latest" {
        let target = if input == "/resume latest" {
            app.memory
                .get_recent_sessions(1)
                .ok()
                .and_then(|list| list.into_iter().next())
        } else {
            app.add_system_message(
                "💡 Usage: /resume <id-prefix|latest> — see /sessions".to_string(),
            );
            return Ok(());
        };
        match target {
            Some(s) if s.id == app.session_id => {
                app.add_system_message("💡 Already in the latest session.".to_string());
            }
            Some(s) => {
                let id = s.id.clone();
                match app.load_session(&id) {
                    Ok(skipped) => {
                        let note = if skipped > 0 {
                            format!(" (replaying last 50, skipped {} older)", skipped)
                        } else {
                            String::new()
                        };
                        app.add_system_message(format!("📂 Resumed session #{}{}", &id[..8], note));
                    }
                    Err(e) => {
                        app.add_system_message(format!("⚠ Couldn't resume #{}: {}", &id[..8], e))
                    }
                }
            }
            None => app.add_system_message("💡 No past sessions found.".to_string()),
        }
        return Ok(());
    }

    if input.starts_with("/resume ") {
        let want = input.strip_prefix("/resume ").unwrap_or("").trim();
        if want.is_empty() {
            app.add_system_message("💡 Usage: /resume <id-prefix> — see /sessions".to_string());
            return Ok(());
        }
        let found = app
            .memory
            .get_recent_sessions(100)
            .ok()
            .and_then(|list| list.into_iter().find(|s| s.id.starts_with(want)));
        match found {
            Some(s) if s.id == app.session_id => {
                app.add_system_message(format!("💡 Already in session #{}", &s.id[..8]));
            }
            Some(s) => {
                let id = s.id.clone();
                match app.load_session(&id) {
                    Ok(skipped) => {
                        let note = if skipped > 0 {
                            format!(" (replaying last 50, skipped {} older)", skipped)
                        } else {
                            String::new()
                        };
                        app.add_system_message(format!("📂 Resumed session #{}{}", &id[..8], note));
                    }
                    Err(e) => {
                        app.add_system_message(format!("⚠ Couldn't resume #{}: {}", &id[..8], e))
                    }
                }
            }
            None => {
                app.add_system_message(format!("❌ No session matching '{}'. See /sessions", want))
            }
        }
        return Ok(());
    }

    if input == "/sethome" {
        app.add_system_message(
            "🏠 Home channel set. Cron job deliveries will target this chat.".to_string(),
        );
        return Ok(());
    }

    if input.starts_with("/branch ") {
        let name = input.strip_prefix("/branch ").unwrap_or("").trim();
        app.create_branch(name);
        return Ok(());
    }

    if input == "/branches" {
        app.list_branches();
        return Ok(());
    }

    if input == "/mcp" {
        app.show_mcp_status();
        return Ok(());
    }

    if input.starts_with("/switch ") {
        let rest = input.strip_prefix("/switch ").unwrap_or("");
        if let Ok(index) = rest.trim().parse::<usize>() {
            if let Err(e) = app.switch_branch(index) {
                app.add_system_message(format!("Error: {}", e));
            }
        } else {
            app.add_system_message("Usage: /switch <branch_index>".to_string());
        }
        return Ok(());
    }

    if input == "/multi" {
        app.toggle_multi_model();
        return Ok(());
    }

    // ── Mascot sprite command ────────────────────────────────────────────────
    if input == "/sprite" {
        app.list_sprites();
        return Ok(());
    }
    if let Some(name) = input.strip_prefix("/sprite ") {
        app.set_sprite(name);
        return Ok(());
    }
    if input == "/motion" {
        app.set_motion("");
        return Ok(());
    }
    if let Some(arg) = input.strip_prefix("/motion ") {
        app.set_motion(arg);
        return Ok(());
    }

    if input == "/compare" {
        // Find the last assistant message with secondary responses
        let has_alternates = app
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .any(|m| !m.multi_model_responses.is_empty());

        if has_alternates {
            app.show_comparison = true;
            app.comparison_selected = 0;
            app.add_system_message(
                "📊 Comparison mode ON. Use ↑/↓ to navigate models, Ctrl+C to close.".to_string(),
            );
        } else {
            app.add_system_message("No alternate responses available. Enable multi-model mode with /multi and send a message first.".to_string());
        }
        return Ok(());
    }

    if input == "/undo" {
        match crate::tools::edit::undo_last_edit() {
            Ok(msg) => app.add_system_message(msg),
            Err(e) => app.add_system_message(format!("Undo failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/diff" {
        app.add_system_message(
            "💡 Diff preview is shown automatically when file edits are suggested.".to_string(),
        );
        app.add_system_message(
            "   When a write/replace/patch is proposed, you'll see the diff first.".to_string(),
        );
        app.add_system_message("   Press 'y' to apply, 'n' to skip.".to_string());
        return Ok(());
    }

    // === Git Agent Commands (Tier 1) ===
    if input == "/commit" || input.starts_with("/commit ") {
        let msg = input.strip_prefix("/commit").unwrap_or("").trim();
        let git_tool = crate::tools::GitTool;

        if !crate::tools::GitTool::in_repo() {
            app.add_system_message("❌ Not in a git repository.".to_string());
            return Ok(());
        }

        if !crate::tools::GitTool::has_changes() {
            app.add_system_message("📭 Nothing to commit — no changes detected.".to_string());
            return Ok(());
        }

        // Show diff first
        match git_tool.execute("diff") {
            Ok(diff) => {
                if diff.trim().is_empty() {
                    app.add_system_message("No unstaged changes to commit.".to_string());
                } else {
                    app.add_system_message(format!("📋 Unstaged diff:\n```\n{}\n```", diff.trim()));
                }
            }
            Err(e) => app.add_system_message(format!("⚠️ Could not get diff: {}", e)),
        }

        // Stage all
        match git_tool.execute("stage-all") {
            Ok(_) => app.add_system_message("✅ Staged all changes.".to_string()),
            Err(e) => {
                app.add_system_message(format!("❌ Stage failed: {}", e));
                return Ok(());
            }
        }

        // Generate or use provided message
        let commit_msg = if msg.is_empty() {
            // Generate with LLM
            app.add_system_message("🤖 Generating commit message...".to_string());
            match generate_commit_message(app).await {
                Ok(generated) => {
                    app.add_system_message(format!(
                        "📝 Generated commit message: \"{}\"",
                        generated
                    ));
                    generated
                }
                Err(e) => {
                    app.add_system_message(format!(
                        "⚠️ Failed to generate commit message: {}. Using fallback.",
                        e
                    ));
                    format!(
                        "wip: auto-commit at {}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    )
                }
            }
        } else {
            msg.to_string()
        };

        match git_tool.execute(&format!("commit {}", commit_msg)) {
            Ok(output) => {
                app.add_system_message(format!(
                    "✅ Committed: {}\n```\n{}\n```",
                    commit_msg,
                    output.trim()
                ));
            }
            Err(e) => app.add_system_message(format!("❌ Commit failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/pr" || input.starts_with("/pr ") {
        let title = input.strip_prefix("/pr").unwrap_or("").trim();
        let git_tool = crate::tools::GitTool;

        // Get current branch
        let current_branch = match git_tool.execute("branch") {
            Ok(out) => out
                .lines()
                .find(|l| l.starts_with('*'))
                .map(|l| l[2..].trim().to_string()),
            Err(_) => None,
        }
        .unwrap_or_else(|| "feature/auto".to_string());

        let branch_name = if title.is_empty() {
            format!(
                "auto/{}-{}",
                current_branch.replace('/', "-"),
                &uuid::Uuid::new_v4().to_string()[..8]
            )
        } else {
            format!("auto/{}", title.to_lowercase().replace([' ', '/'], "-"))
        };

        // Create branch
        match git_tool.execute(&format!("branch-create {}", branch_name)) {
            Ok(_) => app.add_system_message(format!("🌿 Created branch: {}", branch_name)),
            Err(e) => {
                app.add_system_message(format!("❌ Branch creation failed: {}", e));
                return Ok(());
            }
        }

        // Stage, commit, push
        let _ = git_tool.execute("stage-all");
        let commit_msg = if title.is_empty() {
            "Auto-commit for PR".to_string()
        } else {
            title.to_string()
        };
        match git_tool.execute(&format!("commit {}", commit_msg)) {
            Ok(_) => app.add_system_message(format!("✅ Committed: {}", commit_msg)),
            Err(e) => app.add_system_message(format!("⚠️ Commit: {}", e)),
        }

        match git_tool.execute("push") {
            Ok(out) => app.add_system_message(format!("🚀 Pushed:\n```\n{}\n```", out.trim())),
            Err(e) => app.add_system_message(format!("⚠️ Push: {}", e)),
        }

        // Suggest gh pr create if available
        app.add_system_message(format!(
            "💡 Run `gh pr create --title \"{}\" --body \"Auto-generated PR\"` to open PR",
            commit_msg
        ));
        return Ok(());
    }

    if input == "/review" {
        let git_tool = crate::tools::GitTool;
        match git_tool.execute("diff-staged") {
            Ok(diff) => {
                if diff.trim().is_empty() {
                    app.add_system_message("No staged changes to review.".to_string());
                } else {
                    app.add_system_message(format!(
                        "📋 Staged diff for review:\n```\n{}\n```",
                        diff.trim()
                    ));
                    app.add_system_message(
                        "💡 LLM-powered review coming soon. For now, review the diff above."
                            .to_string(),
                    );
                }
            }
            Err(e) => app.add_system_message(format!("❌ Diff failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/git" || input.starts_with("/git ") {
        let subcmd = input.strip_prefix("/git ").unwrap_or("").trim();
        if subcmd.is_empty() {
            app.add_system_message("Git commands:".to_string());
            app.add_system_message("  /git status          - Working tree status".to_string());
            app.add_system_message("  /git diff            - Unstaged changes".to_string());
            app.add_system_message("  /git diff-staged     - Staged changes".to_string());
            app.add_system_message("  /git log [n]         - Commit history".to_string());
            app.add_system_message("  /git branch          - List branches".to_string());
            app.add_system_message("  /git add <path>      - Stage file(s)".to_string());
            app.add_system_message("  /git commit <msg>    - Commit staged".to_string());
            return Ok(());
        }

        let git_tool = crate::tools::GitTool;
        match git_tool.execute(subcmd) {
            Ok(output) => {
                if output.trim().is_empty() {
                    app.add_system_message(format!(
                        "✅ git {} (no output)",
                        subcmd.split_whitespace().next().unwrap_or(subcmd)
                    ));
                } else {
                    app.add_system_message(format!(
                        "📦 git {}:\n```\n{}\n```",
                        subcmd,
                        output.trim()
                    ));
                }
            }
            Err(e) => {
                app.add_system_message(format!("❌ git {} failed: {}", subcmd, e));
            }
        }
        return Ok(());
    }

    if input == "/search" || input.starts_with("/search ") {
        let query = input.strip_prefix("/search ").unwrap_or("").trim();
        if query.is_empty() {
            app.add_system_message("Usage: /search <query>".to_string());
            return Ok(());
        }
        app.add_system_message(format!("🔍 Searching for '{}'...", query));
        match crate::capabilities::web::web_search(query) {
            Ok(results) => {
                app.add_system_message(format!(
                    "🔍 Results for '{}':\n```\n{}\n```",
                    query, results
                ));
            }
            Err(e) => {
                app.add_system_message(format!("❌ Search failed: {}", e));
            }
        }
        return Ok(());
    }

    if input == "/run" {
        // Find last assistant message with code blocks
        let last_content = app
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .map(|m| m.content.clone());

        if let Some(content) = last_content {
            let blocks = crate::sandbox::extract_code_blocks(&content);
            if blocks.is_empty() {
                app.add_system_message(
                    "No code blocks found in the last assistant message.".to_string(),
                );
            } else {
                app.add_system_message(format!("🔧 Executing {} code block(s)...", blocks.len()));
                let results = crate::sandbox::run_code_blocks(&content);
                for (lang, stdout, stderr, success) in results {
                    let status = if success { "✅" } else { "❌" };
                    app.add_system_message(format!("{} {} execution:", status, lang));
                    if !stdout.is_empty() {
                        app.add_system_message(format!("stdout:\n```\n{}\n```", stdout.trim()));
                    }
                    if !stderr.is_empty() {
                        app.add_system_message(format!("stderr:\n```\n{}\n```", stderr.trim()));
                    }
                }
            }
        } else {
            app.add_system_message("No assistant message found to run code from.".to_string());
        }
        return Ok(());
    }

    // ── Session Export ──────────────────────────────────────────────────────
    if input == "/export" || input.starts_with("/export ") {
        let path_override = input.strip_prefix("/export ").map(|s| s.trim());

        let export_messages: Vec<ExportMessage> = app
            .messages
            .iter()
            .map(|m| ExportMessage {
                role: m.role.clone(),
                content: m.content.clone(),
                images: m.images.clone(),
                reasoning: m.reasoning.clone(),
                timestamp: m.timestamp,
            })
            .collect();

        let export_branches: Vec<ExportBranch> = app
            .branches
            .iter()
            .map(|b| ExportBranch {
                name: b.name.clone(),
                messages: b
                    .messages
                    .iter()
                    .map(|m| ExportMessage {
                        role: m.role.clone(),
                        content: m.content.clone(),
                        images: m.images.clone(),
                        reasoning: m.reasoning.clone(),
                        timestamp: m.timestamp,
                    })
                    .collect(),
                created_at: b.created_at,
            })
            .collect();

        let mut export = SessionExport::from_tui_state(
            app.session_id.clone(),
            app.model.clone(),
            export_messages,
            export_branches,
            app.tokens_used,
            app.tool_calls_count,
        );
        if let Err(e) = export.attach_from_store(&app.memory) {
            tracing::warn!("export could not attach memory rows: {e}");
        }
        if let Some(mc) = &app.model_config {
            export.set_cost_estimate(mc.cost_per_1k_input, mc.cost_per_1k_output);
        }

        let result = if let Some(path) = path_override {
            export.save_to_file(path).map(|_| path.to_string())
        } else {
            export_to_default(&export).map(|p| p.to_string_lossy().to_string())
        };

        match result {
            Ok(path) => app.add_system_message(format!("💾 Session exported to: {}", path)),
            Err(e) => app.add_system_message(format!("❌ Export failed: {}", e)),
        }
        return Ok(());
    }

    // ── Session Import ──────────────────────────────────────────────────────
    if input.starts_with("/import ") {
        let path = input.strip_prefix("/import ").unwrap_or("").trim();
        match SessionExport::load_from_file(path) {
            Ok(export) => {
                // Convert export messages to ChatMessages
                let imported_messages: Vec<ChatMessage> = export
                    .messages
                    .iter()
                    .map(|m| ChatMessage {
                        role: m.role.clone(),
                        content: m.content.clone(),
                        images: m.images.clone(),
                        timestamp: m.timestamp,
                        multi_model_responses: Vec::new(),
                        reasoning: m.reasoning.clone(),
                        tool_render: None,
                    })
                    .collect();

                // Convert export branches
                let imported_branches: Vec<SessionBranch> = export
                    .branches
                    .iter()
                    .map(|b| SessionBranch {
                        name: b.name.clone(),
                        messages: b
                            .messages
                            .iter()
                            .map(|m| ChatMessage {
                                role: m.role.clone(),
                                content: m.content.clone(),
                                images: m.images.clone(),
                                timestamp: m.timestamp,
                                multi_model_responses: Vec::new(),
                                reasoning: m.reasoning.clone(),
                                tool_render: None,
                            })
                            .collect(),
                        model_messages: std::sync::Arc::new(Vec::new()),
                        created_at: b.created_at,
                    })
                    .collect();

                app.messages = imported_messages;
                app.branches = imported_branches;
                let imported_model = export.model.clone();
                app.model = imported_model;
                app.tokens_used = export.metadata.tokens_used;
                app.tool_calls_count = export.metadata.tool_calls_count;
                app.model_messages = Arc::new(export.to_model_messages());
                app.scroll = 0;
                app.follow_tail = true;

                app.add_system_message(format!(
                    "📂 Session imported from {} (v{}, exported {})",
                    path,
                    export.version,
                    export.exported_at.format("%Y-%m-%d %H:%M:%S")
                ));
                app.add_system_message(format!(
                    "   Messages: {} | Branches: {} | Model: {}",
                    export.messages.len(),
                    export.branches.len(),
                    export.model
                ));
            }
            Err(e) => app.add_system_message(format!("❌ Import failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/imports" || input == "/list-exports" {
        match list_exports() {
            Ok(exports) if exports.is_empty() => {
                app.add_system_message("No exported sessions found.".to_string());
            }
            Ok(exports) => {
                app.add_system_message(format!("📂 Exported sessions ({} found):", exports.len()));
                for (i, (path, export)) in exports.iter().take(10).enumerate() {
                    let filename = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown");
                    app.add_system_message(format!(
                        "  {}. {} — {} messages, {} branches — {}",
                        i + 1,
                        filename,
                        export.messages.len(),
                        export.branches.len(),
                        export.exported_at.format("%Y-%m-%d %H:%M")
                    ));
                }
                app.add_system_message("Use /import <path> to load one.".to_string());
            }
            Err(e) => app.add_system_message(format!("❌ Failed to list exports: {}", e)),
        }
        return Ok(());
    }

    if input == "/evolution" {
        if let Some(ref evolution) = app.evolution {
            app.add_system_message(evolution.state_summary());
        } else {
            app.add_system_message("Evolution engine not initialized.".to_string());
        }
        return Ok(());
    }

    if input == "/swarm" || input.starts_with("/swarm ") {
        // Track tokens for swarm commands too
        app.tokens_used += input.len() as u64 / 4;

        let parts: Vec<&str> = input.split_whitespace().collect();
        let cmd = parts.get(1).copied().unwrap_or("status");
        let prompt = parts.get(2..).map(|s| s.join(" ")).unwrap_or_default();

        match cmd {
            "init" => {
                if prompt.is_empty() {
                    app.add_system_message("Usage: /swarm init <seed prompt>".to_string());
                    app.add_system_message(
                        "Example: /swarm init Build a REST API with auth".to_string(),
                    );
                } else {
                    // Reload config from disk to pick up any edits
                    let fresh_config = crate::config::Config::load_or_default()
                        .unwrap_or_else(|_| app.config.clone());
                    // Update cached config
                    app.config = fresh_config.clone();
                    let engine = crate::swarm::SwarmEngine::new(app.config.swarm.clone());
                    match engine.init(&prompt, &app.config).await {
                        Ok(()) => {
                            let agents = engine.agent_snapshot().await;
                            app.swarm_agents = agents.clone();
                            app.swarm_running = false;
                            app.add_system_message(format!(
                                "🐝 Swarm initialized with {} agents",
                                agents.len()
                            ));
                            for agent in agents {
                                app.add_system_message(format!(
                                    "  🐝 {} ({}) — {}",
                                    agent.name, agent.role.name, agent.status
                                ));
                            }
                            app.add_system_message(
                                "Run /swarm start to begin the autonomous loop.".to_string(),
                            );
                            app.swarm = Some(engine);
                            app.swarm_active = true;
                            app.sidebar_tab = 2;
                        }
                        Err(e) => app.add_system_message(format!("❌ Swarm init failed: {}", e)),
                    }
                }
            }
            "start" => {
                if let Some(ref engine) = app.swarm {
                    match engine.start().await {
                        Ok(()) => {
                            app.swarm_running = true;
                            // Subscribe to swarm activity events
                            app.swarm_event_rx = Some(engine.subscribe());
                            // Initialize swarm_agents so we can detect state changes
                            app.swarm_agents = engine.agent_snapshot().await;
                            app.add_system_message(
                                "🐝 Swarm loop started. Agents are working...".to_string(),
                            );
                        }
                        Err(e) => app.add_system_message(format!("❌ Swarm start failed: {}", e)),
                    }
                } else {
                    app.add_system_message(
                        "🐝 No swarm initialized. Run /swarm init <prompt> first.".to_string(),
                    );
                }
            }
            "stop" => {
                if let Some(ref engine) = app.swarm {
                    match engine.stop().await {
                        Ok(()) => {
                            app.add_system_message("🐝 Swarm stopped.".to_string());
                            app.swarm = None;
                            app.swarm_active = false;
                        }
                        Err(e) => app.add_system_message(format!("❌ Swarm stop failed: {}", e)),
                    }
                } else {
                    app.add_system_message("🐝 No swarm running.".to_string());
                }
            }
            "status" => {
                if let Some(ref engine) = app.swarm {
                    let status = engine.status().await;
                    app.add_system_message(format!("{}", status));
                } else {
                    app.add_system_message("🐝 No swarm active.".to_string());
                    app.add_system_message(format!(
                        "Config: max_agents={}, roles={:?}",
                        app.config.swarm.max_agents, app.config.swarm.roles
                    ));
                }
            }
            _ => {
                app.add_system_message("🐝 Swarm Commands:".to_string());
                app.add_system_message("  /swarm init <prompt>  — Initialize swarm".to_string());
                app.add_system_message(
                    "  /swarm start          — Start autonomous loop".to_string(),
                );
                app.add_system_message("  /swarm stop           — Stop swarm".to_string());
                app.add_system_message("  /swarm status         — Show swarm status".to_string());
            }
        }
        return Ok(());
    }

    // ── Image Attachment Command ────────────────────────────────────────────
    if input.starts_with("/image ") {
        let path_str = input.strip_prefix("/image ").unwrap_or("").trim();
        let path = std::path::Path::new(path_str);
        match crate::image_utils::encode_image_to_data_url(path) {
            Ok(data_url) => {
                app.pending_image = Some(data_url);
                app.add_system_message(format!(
                    "📎 Image attached: {} (will be sent with your next message)",
                    path.display()
                ));
            }
            Err(e) => {
                app.add_system_message(format!("❌ Failed to encode image: {}", e));
            }
        }
        return Ok(());
    }

    if input == "tools" {
        let tools_list = get_tools()
            .iter()
            .map(|t| format!("{} - {}", t.name(), t.description()))
            .collect::<Vec<_>>()
            .join("\n");
        app.add_system_message(format!("Available tools:\n{}", tools_list));
        return Ok(());
    }

    if input == "history" {
        match app.memory.get_session_messages(&app.session_id) {
            Ok(history) => {
                let history_text = history
                    .iter()
                    .map(|msg| {
                        format!(
                            "[{}] {}: {}",
                            msg.created_at.format("%H:%M:%S"),
                            msg.role,
                            crate::utils::truncate_str(&msg.content, 60)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                app.add_system_message(format!("Session history:\n{}", history_text));
            }
            Err(e) => app.add_system_message(format!("Failed to load history: {}", e)),
        }
        return Ok(());
    }

    if input == "context" {
        let injector = ContextInjector::new(&app.memory);
        match injector.get_context_summary(&app.session_id) {
            Ok(summary) => app.add_system_message(format!("Context:\n{}", summary)),
            Err(e) => app.add_system_message(format!("Failed to get context: {}", e)),
        }
        return Ok(());
    }

    if input.starts_with("what did we do about ")
        || input.starts_with("how did we solve ")
        || input.starts_with("tell me about ")
    {
        let injector = ContextInjector::new(&app.memory);
        match injector.answer_natural_query(&input) {
            Ok(answer) => app.add_system_message(answer),
            Err(e) => app.add_system_message(format!("Failed to answer query: {}", e)),
        }
        return Ok(());
    }

    if input == "/lint" {
        app.add_system_message("🔍 Running linter...".to_string());
        let path = app
            .config
            .filesystem
            .working_directory
            .clone()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| ".".to_string());
        match crate::linting::detect_linter(&path) {
            Some(linter) => {
                app.add_system_message(format!("Detected linter: {}", linter));
                match crate::linting::run_linter(&path).await {
                    Ok(results) => {
                        if results.is_empty() {
                            app.add_system_message("✅ No issues found!".to_string());
                        } else {
                            let summary = results
                                .iter()
                                .map(|r| {
                                    format!(
                                        "[{}] {}:{} — {}",
                                        r.severity, r.file, r.line, r.message
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            let errors = results
                                .iter()
                                .filter(|r| r.severity == crate::linting::Severity::Error)
                                .count();
                            let warnings = results
                                .iter()
                                .filter(|r| r.severity == crate::linting::Severity::Warning)
                                .count();
                            app.add_system_message(format!(
                                "🔍 Linter results ({} errors, {} warnings):\n```\n{}\n```",
                                errors, warnings, summary
                            ));
                        }
                    }
                    Err(e) => app.add_system_message(format!("❌ Linter failed: {}", e)),
                }
            }
            None => app.add_system_message("❌ No supported linter detected.".to_string()),
        }
        return Ok(());
    }

    if input == "/repo-map" || input == "/map" {
        let path = app
            .config
            .filesystem
            .working_directory
            .clone()
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| ".".to_string());
        app.add_system_message(format!("🗺️ Building repo map for {}...", path));
        match crate::repo_map::build_repo_map(&path) {
            Ok(map) => {
                let compact = crate::repo_map::format_repo_map_compact(&map);
                app.add_system_message(format!("🗺️ Repo Map:\n```\n{}\n```", compact));
            }
            Err(e) => app.add_system_message(format!("❌ Repo map failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/checkpoint" || input.starts_with("/checkpoint ") {
        let name = input.strip_prefix("/checkpoint").unwrap_or("").trim();
        let name = if name.is_empty() {
            format!("checkpoint-{}", chrono::Local::now().format("%H%M%S"))
        } else {
            name.to_string()
        };
        match app.checkpoint_stack.save(&name) {
            Ok(_) => app.add_system_message(format!("💾 Checkpoint saved: {}", name)),
            Err(e) => app.add_system_message(format!("❌ Checkpoint failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/undo" {
        match app.checkpoint_stack.undo() {
            Ok(name) => app.add_system_message(format!("↩️ Restored checkpoint: {}", name)),
            Err(e) => app.add_system_message(format!("❌ Undo failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/redo" {
        match app.checkpoint_stack.redo() {
            Ok(name) => app.add_system_message(format!("↪️ Restored checkpoint: {}", name)),
            Err(e) => app.add_system_message(format!("❌ Redo failed: {}", e)),
        }
        return Ok(());
    }

    if input == "/diff" || input.starts_with("/diff ") {
        let path = input.strip_prefix("/diff").unwrap_or("").trim();
        let path = if path.is_empty() { "." } else { path };
        match std::process::Command::new("git")
            .args(["diff", "--stat", path])
            .output()
        {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if stdout.trim().is_empty() {
                    app.add_system_message("✅ No uncommitted changes.".to_string());
                } else {
                    // Show stat summary
                    app.add_system_message(format!(
                        "📊 Changes since last checkpoint:\n{}",
                        stdout.trim()
                    ));
                    // Also show full diff if it's not too large
                    let full = std::process::Command::new("git")
                        .args(["diff", path])
                        .output();
                    if let Ok(full_out) = full {
                        let full_diff = String::from_utf8_lossy(&full_out.stdout);
                        if full_diff.len() > 8000 {
                            app.add_system_message(format!("📄 Full diff ({} bytes) — use `TOOL:terminal git diff` for complete output", full_diff.len()));
                        } else if !full_diff.trim().is_empty() {
                            app.add_system_message(format!("```\n{}\n```", full_diff.trim()));
                        }
                    }
                }
            }
            Err(e) => app.add_system_message(format!("❌ Failed to run git diff: {}", e)),
        }
        return Ok(());
    }

    // ── Control Commands ────────────────────────────────────────────────────
    // Natural language control words that interrupt or modify agent behavior
    let input_lower = input.to_lowercase();
    let control_words = [
        ("stop", "⏹ Stopped."),
        ("wait", "⏸ Paused. Type 'continue' or 'go' to resume."),
        ("hold on", "⏸ Paused. Type 'continue' or 'go' to resume."),
        ("hold up", "⏸ Paused. Type 'continue' or 'go' to resume."),
        ("pause", "⏸ Paused. Type 'continue' or 'go' to resume."),
        ("cancel", "❌ Cancelled."),
        ("cancel that", "❌ Cancelled."),
        ("nevermind", "❌ Cancelled."),
        ("never mind", "❌ Cancelled."),
        ("abort", "❌ Aborted."),
        ("continue", "▶ Resuming."),
        ("go", "▶ Resuming."),
        ("proceed", "▶ Resuming."),
        ("carry on", "▶ Resuming."),
        ("status", "📊 Status check..."),
        ("what are you doing", "📊 Checking current operation..."),
        ("give me a status update", "📊 Status check..."),
        ("give me an update", "📊 Status check..."),
        ("whats going on", "📊 Checking current operation..."),
        ("what's going on", "📊 Checking current operation..."),
        ("update me", "📊 Status check..."),
    ];

    for (word, response) in &control_words {
        // Only intercept EXACT matches for control words — not partial matches
        // "go" should only trigger if the user literally types "go", not "go ahead and..."
        if input_lower == *word {
            // For resume commands, actually restart the stream if it died
            if *word == "continue" || *word == "go" || *word == "proceed" || *word == "carry on" {
                app.add_system_message(response.to_string());
                if !app.is_streaming && app.stream_rx.is_none() {
                    // Stream is not running; add the control word as a user message
                    // so the model sees it, then restart the background task.
                    app.add_user_message(input.to_string());
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    app.stream_rx = Some(rx);
                    let provider = app.provider.clone();
                    let model = app.model.clone();
                    let model_config = app.model_config.clone();
                    let model_messages = Arc::clone(&app.model_messages);
                    let is_multi_model = app.multi_model_mode;
                    let config = app.config.clone();
                    let security_engine = app.security_engine.clone();
                    let session_id = app.session_id.clone();
                    let handle = tokio::spawn(async move {
                        let _ = stream_model_response_task(
                            tx,
                            provider,
                            model,
                            model_config,
                            (*model_messages).clone(),
                            is_multi_model,
                            config,
                            security_engine,
                            session_id,
                        )
                        .await;
                    });
                    app.stream_task = Some(handle);
                }
                return Ok(());
            }
            // For stop/cancel/abort/pause, actually terminate the active stream so the user
            // can regain control instead of the background task continuing silently.
            if (*word == "stop"
                || *word == "cancel"
                || *word == "cancel that"
                || *word == "nevermind"
                || *word == "never mind"
                || *word == "abort"
                || *word == "wait"
                || *word == "hold on"
                || *word == "hold up"
                || *word == "pause")
                && app.turn_is_running()
            {
                app.stop_turn();
            }
            app.add_system_message(response.to_string());
            return Ok(());
        }
    }

    // ── Direct tool routing for common commands ─────────────────────────────
    // If user types exactly "test" or "/test", route directly to test tool
    if input.trim().eq_ignore_ascii_case("test")
        || input.trim().eq_ignore_ascii_case("/test")
        || input.starts_with("/test ")
    {
        let project_path = if input.starts_with("/test ") {
            input
                .strip_prefix("/test ")
                .unwrap_or("")
                .trim()
                .to_string()
        } else {
            app.config
                .filesystem
                .working_directory
                .clone()
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                })
                .unwrap_or_else(|| "/home/synth".to_string())
        };
        let path_display = if project_path.is_empty() {
            ".".to_string()
        } else {
            project_path.clone()
        };
        app.add_user_message(input.clone());
        let test_tool = crate::tools::test_runner::TestTool;
        match crate::tools::Tool::execute(&test_tool, &format!("run {}", path_display)) {
            Ok(result) => {
                app.add_system_message(result.clone());
                Arc::make_mut(&mut app.model_messages).push(Message {
                    role: "user".to_string(),
                    content: format!("Test results: {}", result),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                });
            }
            Err(e) => app.add_system_message(format!("Test error: {}", e)),
        }
        return Ok(());
    }

    // A slash command nothing above recognised is a typo, not a prompt:
    // sending "/hlep" to the model costs a turn and answers nothing. A path
    // ("/etc/hosts looks wrong") has a second slash and is left alone.
    if let Some(command) = input.strip_prefix('/') {
        let name = command.split_whitespace().next().unwrap_or("");
        if !name.is_empty()
            && name != "agent"
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '?')
        {
            app.add_system_message(format!(
                "❓ Unknown command /{name}. Type /help for the list."
            ));
            return Ok(());
        }
    }

    // ── Busy Guard: one stream at a time ────────────────────────────────────
    // Never launch a second stream while one is running — the old receiver
    // would be overwritten and the in-flight turn's events/history silently
    // lost. Hand the text back to the input box so nothing is swallowed.
    if app.is_streaming || app.stream_rx.is_some() {
        app.add_system_message(
            "⏳ Still working on the previous message — your text is back in the input box. \
             Wait for the response to finish, or type 'stop' to interrupt."
                .to_string(),
        );
        app.input = input.clone();
        app.cursor_position = app.input.len();
        return Ok(());
    }

    app.add_user_message(input.clone());
    // Reset circuit breaker on fresh user input
    app.empty_response_count = 0;

    // ── Swarm Guard: Block regular chat while swarm is working ─────────────
    if app.swarm_running {
        app.add_system_message(
            "⏸ Swarm is active. Regular chat is paused while agents work.\n\
             Use `/swarm status` for progress or `/swarm stop` to halt agents."
                .to_string(),
        );
        return Ok(());
    }

    if input.starts_with("agent:") || input.starts_with("/agent ") || input == "/agent" {
        let task = if input.starts_with("agent:") {
            input.strip_prefix("agent:").unwrap_or("").trim()
        } else {
            input.strip_prefix("/agent").unwrap_or("").trim()
        };
        if task.is_empty() {
            app.add_system_message(
                "Usage: /agent <task> or agent: <task>\n\
                 Example: /agent fix the bug in src/main.rs\n\
                 The agent will plan, edit, test, and optionally commit autonomously."
                    .to_string(),
            );
            return Ok(());
        }

        app.mode = AppMode::Agent;
        app.add_system_message(format!("🛡 Agent Mode: {}", task));

        // Use the coding agent for autonomous plan/edit/test/commit loop
        let agent_config = AgentConfig {
            max_iterations: 16,
            require_approval: false,
            default_model: app.model.clone(),
        };

        match crate::agent::coding::CodingAgent::new(agent_config, &app.config) {
            Ok(agent) => {
                let mut progress_messages: Vec<String> = Vec::new();

                let result = agent
                    .run_coding_task(task, |progress| {
                        let msg = format_progress(&progress);
                        progress_messages.push(msg.clone());
                        // We can't directly mutate app here due to closure borrowing,
                        // so we collect messages and display them after.
                    })
                    .await;

                // Display all progress messages
                for msg in progress_messages {
                    app.add_system_message(msg);
                }

                match result {
                    Ok(task_result) => {
                        let mut response = format!(
                            "Agent Result: {}\nMessage: {}\nIterations: {}",
                            if task_result.success {
                                "✅ Success"
                            } else {
                                "⚠️ Partial"
                            },
                            task_result.message,
                            task_result.total_iterations
                        );
                        for (i, step) in task_result.step_results.iter().enumerate() {
                            response.push_str(&format!(
                                "\n  Step {}: {} {} → verified={} ({} iter)",
                                i + 1,
                                step.step.tool_name,
                                step.step.args,
                                step.verified,
                                step.iterations
                            ));
                        }
                        app.add_assistant_message(response, None, None);
                    }
                    Err(e) => app.add_system_message(format!("Agent error: {}", e)),
                }
            }
            Err(e) => app.add_system_message(format!("Failed to initialize agent: {}", e)),
        }

        app.mode = AppMode::Normal;
        return Ok(());
    }

    if input.starts_with("TOOL:") || input.starts_with("TOOL.") {
        handle_user_tool_invocation(app, &input)?;
        return Ok(());
    }

    // Spawn model response in background so the user message appears immediately.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.stream_rx = Some(rx);

    // ── Phase 1: Enrich system prompt with memory + skills ────────────────
    let mut model_messages = (*app.model_messages).clone();

    // ── Phase 1b: Context compression if threshold exceeded ────────────────
    // HARD GUARDRAIL: If estimated tokens exceed 95% of context window,
    // force compression regardless of threshold. If compression fails,
    // truncate oldest messages to prevent API errors.
    let compression_notice = if let Some(ref mut compressor) = app.compressor {
        let estimated = crate::memory::compression::estimate_tokens(&model_messages);
        let threshold_trigger = compressor.should_compress(estimated, app.model_context_length);
        // A context length of 0 means "unknown" (a local model): there is
        // no limit to measure against, and dividing by it would panic.
        let hard_limit_trigger =
            app.model_context_length > 0 && estimated > (app.model_context_length * 95 / 100);

        if threshold_trigger || hard_limit_trigger {
            match compressor.compress(&mut model_messages, &app.provider) {
                Ok(true) => {
                    let stats = compressor.stats();
                    Some(format!(
                        "🗜 Context compressed: {} messages → summaries ({} compressions, ~{} tokens saved)",
                        stats.messages_summarized, stats.compressions_done, stats.tokens_saved
                    ))
                }
                Ok(false) if hard_limit_trigger => {
                    // Compression didn't fire but we're at hard limit — emergency truncate
                    let preserve_count = (app.model_context_length * 90 / 100).max(1000);
                    emergency_truncate_messages(&mut model_messages, preserve_count);
                    Some(format!(
                        "⚠️ Context emergency-truncated: exceeded {} tokens ({}% of {} limit). Oldest messages removed.",
                        estimated,
                        estimated * 100 / app.model_context_length,
                        app.model_context_length
                    ))
                }
                Ok(false) => None,
                Err(e) => {
                    if hard_limit_trigger {
                        let preserve_count = (app.model_context_length * 90 / 100).max(1000);
                        emergency_truncate_messages(&mut model_messages, preserve_count);
                    }
                    Some(format!("⚠️ Context compression failed: {}", e))
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    if let Some(notice) = compression_notice {
        app.add_system_message(notice);
    }

    if let Some(ref evolution) = app.evolution {
        let base_prompt = if let Some(first) = model_messages.first() {
            first.content.clone()
        } else {
            String::new()
        };
        let enriched = evolution.build_enriched_prompt(&base_prompt, &input, &app.session_id);
        if !model_messages.is_empty() {
            model_messages[0].content = enriched;
        }
    }

    let provider = app.provider.clone();
    let model = app.model.clone();
    let model_config = app.model_config.clone();
    let is_multi_model = app.multi_model_mode;
    let config = app.config.clone();
    let security_engine = app.security_engine.clone();
    let session_id = app.session_id.clone();

    let handle = tokio::spawn(async move {
        let _ = stream_model_response_task(
            tx,
            provider,
            model,
            model_config,
            model_messages,
            is_multi_model,
            config,
            security_engine,
            session_id,
        )
        .await;
    });
    app.stream_task = Some(handle);

    Ok(())
}

/// Extract thinking content from a streaming chunk.
/// Returns (Option<reasoning_text>, remaining_content).
/// Handles partial <think> tags across chunk boundaries.
#[allow(clippy::too_many_arguments)]
async fn execute_tool_chain(
    tx: &tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    provider: &Provider,
    model: &str,
    model_messages: &[Message],
    security_engine: &crate::security::SecurityEngine,
    tools: &[(String, String)],
    _original_content: &str,
    stall_timeout_secs: u64,
) -> Result<()> {
    if tools.is_empty() {
        return Ok(());
    }

    // CRITICAL FIX: Keep the assistant's response in context so the model knows
    // it already made the plan. Don't remove it — the model needs to see its own
    // tool calls + the results to synthesize properly. Removing it causes the model
    // to regenerate the same plan from scratch.
    let mut follow_messages: Vec<Message> = model_messages.to_vec();

    // Add the assistant's original response (with tools) to history so the model
    // knows it already made this plan and can build on it.
    if !_original_content.is_empty() {
        follow_messages.push(Message {
            role: "assistant".to_string(),
            content: _original_content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
    }

    let mut current_tools: Vec<(String, String)> = tools.to_vec();
    let mut turn: usize = 0;
    const MAX_TURNS: usize = 20;

    while turn < MAX_TURNS && !current_tools.is_empty() {
        turn += 1;

        let executor = AsyncToolExecutor::new();
        let total = current_tools.len();
        let mut batch_results: Vec<ToolResultEntry> = Vec::with_capacity(total);

        for (idx, (tool_name, args)) in current_tools.iter().enumerate() {
            if idx == 0 || idx % 5 == 0 || idx == total - 1 {
                let _ = tx.send(StreamEvent::SystemMessage(format!(
                    "🔧 Tool {}/{}: {} …",
                    idx + 1,
                    total,
                    tool_name
                )));
            }

            match security_engine.check_tool_call(tool_name, args) {
                crate::security::SecurityDecision::Allow => {}
                crate::security::SecurityDecision::RequireApproval { reason, risk_level } => {
                    let _ = tx.send(StreamEvent::Error(format!(
                        "🔒 Security: Tool '{}' requires approval\n  Reason: {}\n  Risk: {:?}",
                        tool_name, reason, risk_level
                    )));
                    let _ = tx.send(StreamEvent::Done);
                    return Ok(());
                }
                crate::security::SecurityDecision::Deny { reason } => {
                    let _ = tx.send(StreamEvent::Error(format!(
                        "🚫 Security: Tool '{}' blocked\n  Reason: {}",
                        tool_name, reason
                    )));
                    let _ = tx.send(StreamEvent::Done);
                    return Ok(());
                }
            }

            match executor
                .execute_with_timeout_simple(tool_name.clone(), args.clone(), 30000)
                .await
            {
                Ok(result) => {
                    let sanitized = security_engine.sanitize_output(tool_name, &result);
                    batch_results.push(ToolResultEntry {
                        name: tool_name.clone(),
                        args: args.clone(),
                        result: sanitized.clone(),
                        success: true,
                    });
                    follow_messages.push(Message {
                        role: "user".to_string(),
                        content: format_tool_result(tool_name, args, &sanitized, true),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }
                Err(e) => {
                    batch_results.push(ToolResultEntry {
                        name: tool_name.clone(),
                        args: args.clone(),
                        result: e.to_string(),
                        success: false,
                    });
                    follow_messages.push(Message {
                        role: "user".to_string(),
                        content: format_tool_result(tool_name, args, &e.to_string(), false),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }
            }
        }

        // CRITICAL FIX: Only send ToolResultsBatch if we have results AND we're not in the legacy path
        // that already sends individual ToolResult events. The batch is for display only.
        if !batch_results.is_empty() {
            let _ = tx.send(StreamEvent::ToolResultsBatch {
                results: batch_results,
            });
        }

        // Autonomous follow-up: tell the model to synthesize OR continue with tools
        // Allow batching multiple tools in one response — execute_tool_chain will
        // collect and execute them all before the next follow-up round.
        let prompt = "Tool results are above. Analyze the results and decide:\n1. If the task is complete, provide a final summary and say TASK_COMPLETE.\n2. If MORE tools are needed, output ALL needed TOOL: lines in a single response.\n3. Do NOT ask the user questions.\n4. Do NOT describe what you would do — just output the TOOL: lines.";
        follow_messages.push(Message {
            role: "user".to_string(),
            content: prompt.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });

        let mut follow_up = ChatRequest::new(model.to_string(), follow_messages.clone(), true);
        // CRITICAL FIX: Use realtime streaming so native tool_calls are parsed properly.
        // The non-realtime chat_stream() drops delta.tool_calls on the floor, causing
        // empty content and a dead harness when the model tries to call tools.
        follow_up.tools = Some(crate::tools::get_openai_tool_definitions());
        follow_up.max_tokens = Some(1024);
        // Truncate to prevent RAM explosion before follow-up
        if follow_messages.len() > 20 {
            let system_msg = follow_messages.first().cloned();
            let tail = follow_messages
                .iter()
                .rev()
                .take(10)
                .cloned()
                .collect::<Vec<_>>();
            follow_messages.clear();
            if let Some(sys) = system_msg {
                follow_messages.push(sys);
            }
            for msg in tail.into_iter().rev() {
                follow_messages.push(msg);
            }
            follow_messages.push(Message {
                role: "system".to_string(),
                content: "[Context truncated due to length. Only recent messages shown.]"
                    .to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
        }

        // ── Realtime follow-up loop (mirrors stream_model_response_task) ───
        let _ = tx.send(StreamEvent::Start);
        match provider.chat_stream_realtime(follow_up).await {
            Ok((mut follow_rx, _follow_metrics)) => {
                let mut follow_content = String::new();
                let mut follow_reasoning = String::new();
                let mut follow_tool_calls: Vec<StreamChunk> = Vec::new();
                let mut follow_finish: Option<String> = None;

                // Idle timeout per chunk (not a total deadline) — a steadily
                // streaming follow-up runs as long as it needs; only a true
                // stall trips this. 0 = wait forever (fully autonomous).
                while let Some(fchunk) = {
                    if stall_timeout_secs == 0 {
                        follow_rx.recv().await
                    } else {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(stall_timeout_secs),
                            follow_rx.recv(),
                        )
                        .await
                        {
                            Ok(Some(chunk)) => Some(chunk),
                            Ok(None) => None,
                            Err(_) => {
                                let _ = tx.send(StreamEvent::Error(format!(
                                    "[⏱ Follow-up stalled — no stream activity for {}s]",
                                    stall_timeout_secs
                                )));
                                None
                            }
                        }
                    }
                } {
                    match fchunk {
                        StreamChunk::Content(c) => {
                            follow_content.push_str(&c);
                            let _ = tx.send(StreamEvent::Chunk(c));
                        }
                        StreamChunk::Reasoning(r) => {
                            follow_reasoning.push_str(&r);
                            let _ = tx.send(StreamEvent::ReasoningChunk(r));
                        }
                        StreamChunk::ToolCall { .. } => {
                            follow_tool_calls.push(fchunk);
                        }
                        StreamChunk::Finish(fr) => {
                            follow_finish = Some(fr);
                            break;
                        }
                        StreamChunk::Stalled(_) => break,
                    }
                }

                // If model finished with tool_calls, execute them inline
                if follow_finish == Some("tool_calls".to_string()) && !follow_tool_calls.is_empty()
                {
                    let executor = AsyncToolExecutor::new();
                    for fchunk in follow_tool_calls {
                        if let StreamChunk::ToolCall {
                            id,
                            name,
                            arguments: args,
                        } = fchunk
                        {
                            let tool_args = extract_args_from_json(&args, &name)
                                .map(|(_, extracted)| extracted)
                                .unwrap_or_else(|| args.clone());

                            match security_engine.check_tool_call(&name, &tool_args) {
                                crate::security::SecurityDecision::Allow => {
                                    match executor
                                        .execute_with_timeout_simple(
                                            name.clone(),
                                            tool_args.clone(),
                                            30000,
                                        )
                                        .await
                                    {
                                        Ok(result) => {
                                            let sanitized =
                                                security_engine.sanitize_output(&name, &result);
                                            let _ = tx.send(StreamEvent::ToolResult {
                                                name: name.clone(),
                                                args: tool_args.clone(),
                                                result: sanitized.clone(),
                                                success: true,
                                            });
                                            let call_id = if id.is_empty() {
                                                Uuid::new_v4().to_string()
                                            } else {
                                                id.clone()
                                            };
                                            follow_messages.push(Message {
                                                role: "assistant".to_string(),
                                                content: follow_content.clone(),
                                                images: None,
                                                tool_call_id: None,
                                                tool_calls: Some(vec![
                                                    crate::providers::ToolCallRequest {
                                                        id: call_id.clone(),
                                                        r#type: "function".to_string(),
                                                        function:
                                                            crate::providers::ToolCallFunction {
                                                                name: name.clone(),
                                                                arguments: args.clone(),
                                                            },
                                                    },
                                                ]),
                                                reasoning_content: Some(follow_reasoning.clone()),
                                            });
                                            follow_messages.push(Message {
                                                role: "tool".to_string(),
                                                content: sanitized,
                                                images: None,
                                                tool_call_id: Some(call_id),
                                                tool_calls: None,
                                                reasoning_content: None,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = tx.send(StreamEvent::ToolResult {
                                                name: name.clone(),
                                                args: tool_args.clone(),
                                                result: e.to_string(),
                                                success: false,
                                            });
                                            follow_messages.push(Message {
                                                role: "tool".to_string(),
                                                content: format!("Error: {}", e),
                                                images: None,
                                                tool_call_id: Some(if id.is_empty() {
                                                    Uuid::new_v4().to_string()
                                                } else {
                                                    id.clone()
                                                }),
                                                tool_calls: None,
                                                reasoning_content: None,
                                            });
                                        }
                                    }
                                }
                                crate::security::SecurityDecision::Deny { reason } => {
                                    let _ = tx.send(StreamEvent::SystemMessage(format!(
                                        "🚫 Tool '{}' blocked: {}",
                                        name, reason
                                    )));
                                }
                                crate::security::SecurityDecision::RequireApproval {
                                    reason: _,
                                    risk_level: _,
                                } => {
                                    let _ = tx.send(StreamEvent::SystemMessage(format!("⏸️ Tool '{}' requires approval (not yet implemented for native tool calls)", name)));
                                }
                            }
                        }
                    }
                    // After handling inline tool calls, re-prompt for synthesis
                    let _ = tx.send(StreamEvent::SystemMessage(
                        "▶ Synthesizing tool results...".to_string(),
                    ));
                    follow_messages.push(Message {
                        role: "user".to_string(),
                        content: "All tool results are above. Provide a final summary of what was accomplished. Do NOT call more tools.".to_string(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                    let synthesis_req =
                        ChatRequest::new(model.to_string(), follow_messages.clone(), true);
                    let _ = tx.send(StreamEvent::Start);
                    match provider.chat_stream_realtime(synthesis_req).await {
                        Ok((mut synth_rx, _)) => {
                            let mut synth_content = String::new();
                            let mut synth_reasoning = String::new();
                            // Idle timeout per chunk, 0 = wait forever
                            while let Some(schunk) = {
                                if stall_timeout_secs == 0 {
                                    synth_rx.recv().await
                                } else {
                                    match tokio::time::timeout(
                                        std::time::Duration::from_secs(stall_timeout_secs),
                                        synth_rx.recv(),
                                    )
                                    .await
                                    {
                                        Ok(Some(chunk)) => Some(chunk),
                                        Ok(None) => None,
                                        Err(_) => None,
                                    }
                                }
                            } {
                                match schunk {
                                    StreamChunk::Content(c) => {
                                        synth_content.push_str(&c);
                                    }
                                    StreamChunk::Reasoning(r) => {
                                        synth_reasoning.push_str(&r);
                                    }
                                    _ => {}
                                }
                            }
                            if synth_content.trim().is_empty() {
                                let _ = tx.send(StreamEvent::FollowUp(
                                    "Task completed. Results shown above.".to_string(),
                                ));
                            } else {
                                let _ = tx.send(StreamEvent::FollowUp(synth_content));
                            }
                            let _ = tx.send(StreamEvent::Done);
                        }
                        Err(_) => {
                            let _ = tx.send(StreamEvent::FollowUp(
                                "Task completed. Tool results shown above.".to_string(),
                            ));
                            let _ = tx.send(StreamEvent::Done);
                        }
                    }
                    return Ok(());
                }

                // If model produced no content and no tools, retry with a stronger prompt.
                let trimmed = follow_content.trim();

                if trimmed.is_empty() {
                    let _ = tx.send(StreamEvent::SystemMessage(
                        "⚠️ Model returned empty follow-up after tool execution. Re-prompting..."
                            .to_string(),
                    ));
                    let mut retry_messages = follow_messages.clone();
                    retry_messages.push(Message {
                        role: "user".to_string(),
                        content: "Your previous response was empty. Using the tool results already provided above, write a complete response explaining what was found, what it means, and the next step. Do not skip this.".to_string(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                    if retry_messages.len() > 20 {
                        let system_msg = retry_messages.first().cloned();
                        let tail = retry_messages
                            .iter()
                            .rev()
                            .take(10)
                            .cloned()
                            .collect::<Vec<_>>();
                        retry_messages.clear();
                        if let Some(sys) = system_msg {
                            retry_messages.push(sys);
                        }
                        for msg in tail.into_iter().rev() {
                            retry_messages.push(msg);
                        }
                        retry_messages.push(Message {
                            role: "system".to_string(),
                            content:
                                "[Context truncated due to length. Only recent messages shown.]"
                                    .to_string(),
                            images: None,
                            tool_call_id: None,
                            tool_calls: None,
                            reasoning_content: None,
                        });
                    }
                    let retry_req = ChatRequest::new(model.to_string(), retry_messages, true);
                    // CRITICAL FIX: Use realtime streaming for retries so reasoning chunks are
                    // captured and the 60s non-realtime timeout is avoided.
                    let _ = tx.send(StreamEvent::Start);
                    match provider.chat_stream_realtime(retry_req).await {
                        Ok((mut retry_rx, _retry_metrics)) => {
                            let mut retry_content = String::new();
                            let mut retry_reasoning = String::new();
                            // Idle timeout per chunk, 0 = wait forever
                            while let Some(rchunk) = {
                                if stall_timeout_secs == 0 {
                                    retry_rx.recv().await
                                } else {
                                    match tokio::time::timeout(
                                        std::time::Duration::from_secs(stall_timeout_secs),
                                        retry_rx.recv(),
                                    )
                                    .await
                                    {
                                        Ok(Some(chunk)) => Some(chunk),
                                        Ok(None) => None,
                                        Err(_) => None,
                                    }
                                }
                            } {
                                match rchunk {
                                    StreamChunk::Content(c) => {
                                        retry_content.push_str(&c);
                                        let _ = tx.send(StreamEvent::Chunk(c));
                                    }
                                    StreamChunk::Reasoning(r) => {
                                        retry_reasoning.push_str(&r);
                                        let _ = tx.send(StreamEvent::ReasoningChunk(r));
                                    }
                                    _ => {}
                                }
                            }
                            if retry_content.trim().is_empty() {
                                let _ = tx.send(StreamEvent::Error(
                                    "Model returned empty retry response.".to_string(),
                                ));
                            } else {
                                let _ = tx.send(StreamEvent::FollowUp(retry_content));
                            }
                            let _ = tx.send(StreamEvent::Done);
                        }
                        Err(e) => {
                            let _ = tx
                                .send(StreamEvent::Error(format!("Retry follow-up failed: {}", e)));
                            let _ = tx.send(StreamEvent::Done);
                        }
                    }
                    return Ok(());
                }

                // Check for task completion
                if follow_content.contains("TASK_COMPLETE") {
                    let _ = tx.send(StreamEvent::FollowUp(follow_content));
                    let _ = tx.send(StreamEvent::Done);
                    return Ok(());
                }

                // Check for more tools (text-based TOOL: format)
                let new_tools = parse_embedded_tools(&follow_content);
                if new_tools.is_empty() {
                    // No more tools — final response
                    let _ = tx.send(StreamEvent::FollowUp(follow_content));
                    let _ = tx.send(StreamEvent::Done);
                    return Ok(());
                }

                // More tools found — add assistant response and loop
                follow_messages.push(Message {
                    role: "assistant".to_string(),
                    content: follow_content.clone(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                });

                for (tool_name, args) in &new_tools {
                    follow_messages.push(Message {
                        role: "assistant".to_string(),
                        content: format!("TOOL:{} {}", tool_name, args),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }

                current_tools = new_tools;
                // Prevent RAM explosion: truncate message history after 5 turns
                if turn >= 5 && follow_messages.len() > 20 {
                    let system_msg = follow_messages.first().cloned();
                    let tail = follow_messages
                        .iter()
                        .rev()
                        .take(10)
                        .cloned()
                        .collect::<Vec<_>>();
                    follow_messages.clear();
                    if let Some(sys) = system_msg {
                        follow_messages.push(sys);
                    }
                    for msg in tail.into_iter().rev() {
                        follow_messages.push(msg);
                    }
                    follow_messages.push(Message {
                        role: "system".to_string(),
                        content: "[Context truncated due to length. Only recent messages and tool results are shown above.]".to_string(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }
                // Continue loop
            }
            Err(e) => {
                let _ = tx.send(StreamEvent::Error(format!("Follow-up failed: {}", e)));
                let _ = tx.send(StreamEvent::Done);
                return Ok(());
            }
        }
    }

    // Max turns reached
    let _ = tx.send(StreamEvent::FollowUp(
        "Max tool execution turns reached. Task may be incomplete.".to_string(),
    ));
    let _ = tx.send(StreamEvent::Done);
    Ok(())
}

/// Background task: run a harness-engine streaming turn and send events back to the TUI loop.
#[allow(clippy::too_many_arguments)]
async fn stream_model_response_task(
    tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    provider: Provider,
    model: String,
    model_config: Option<crate::config::ModelConfig>,
    model_messages: Vec<Message>,
    is_multi_model: bool,
    config: Config,
    security_engine: crate::security::SecurityEngine,
    session_id: String,
) -> Result<()> {
    let _ = tx.send(StreamEvent::Start);
    let _provider = provider;
    let _model_config = model_config;
    let _is_multi_model = is_multi_model;

    // Extract the last user message as the turn input and pass the rest as history.
    // NOTE: model_messages is already an owned deep clone made by the caller —
    // take it by value instead of cloning a SECOND full copy per turn. In long
    // sessions (large history) that second clone was pure heap churn.
    let mut history = model_messages;
    let user_message = if let Some(pos) = history.iter().rposition(|m| m.role == "user") {
        let msg = history.remove(pos);
        msg.content
    } else {
        "continue".to_string()
    };

    let model_for_blocking = model.clone();
    let config_for_blocking = config.clone();
    let security_engine_for_blocking = security_engine.clone();
    let session_id_for_blocking = session_id.clone();
    let tx_for_blocking = tx.clone();
    let history_for_blocking = history;

    // The engine runs on a blocking thread, which aborting this task (stop,
    // stall reset, quit) does not reach. It watches this channel: the sender
    // going away with this task ends the turn.
    let (_running, mut stopped) = tokio::sync::watch::channel(());
    let process_owner = crate::process::new_owner();

    let handle = tokio::task::spawn_blocking(move || -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build local runtime for harness streaming")?;
        let turn = async {
            let harness_config = crate::harness::HarnessConfig {
                primary_model: model_for_blocking,
                max_tool_loops: 10,
                multi_model_enabled: false,
                memory_context_limit: 5,
                skills_enabled: true,
                secondary_models: Vec::new(),
                process_owner: Some(process_owner),
                headless_mode: false,
                stream_stall_timeout: None,
                stream_retry_base_delay: None,
            };
            let memory = crate::memory::MemoryStore::new(&config_for_blocking.memory_db_path)?;
            let mut engine = crate::harness::HarnessEngine::new_with_history_and_security(
                harness_config,
                config_for_blocking,
                memory,
                session_id_for_blocking,
                history_for_blocking,
                security_engine_for_blocking,
            )?;

            // Critical risk, sudo, sensitive paths and sandbox escapes are
            // held until the user answers in the interface.
            engine.set_approval_gate(Some(approval::make_gate(tx_for_blocking.clone())));

            let (h_tx, mut h_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::harness::HarnessEvent>();
            let tx2 = tx_for_blocking.clone();

            let local = tokio::task::LocalSet::new();

            local
                .run_until(async {
                    let forwarder = tokio::task::spawn_local(async move {
                        let mut final_content = String::new();
                        // What the model said since its last tool call.
                        let mut round = String::new();
                        let mut final_metrics: Option<crate::providers::StreamMetrics> = None;
                        while let Some(event) = h_rx.recv().await {
                            match event {
                                crate::harness::HarnessEvent::Start => {}
                                crate::harness::HarnessEvent::Chunk(c) => {
                                    final_content.push_str(&c);
                                    round.push_str(&c);
                                    let _ = tx2.send(StreamEvent::Chunk(c));
                                }
                                crate::harness::HarnessEvent::ReasoningChunk(c) => {
                                    let _ = tx2.send(StreamEvent::ReasoningChunk(c));
                                }
                                crate::harness::HarnessEvent::ToolCall { .. } => {}
                                crate::harness::HarnessEvent::ToolResult {
                                    name,
                                    args,
                                    result,
                                    success,
                                    ..
                                } => {
                                    // Text of a later round that ended in this
                                    // call; the answer below replaces it too.
                                    let said = std::mem::take(&mut round);
                                    if !said.trim().is_empty() {
                                        let _ = tx2.send(StreamEvent::InterimAssistant(said));
                                    }
                                    let _ = tx2.send(StreamEvent::ToolResult {
                                        name,
                                        args,
                                        result,
                                        success,
                                    });
                                }
                                crate::harness::HarnessEvent::AssistantComplete {
                                    content,
                                    metrics,
                                    tool_calls,
                                    ..
                                } => {
                                    // Text written alongside tool calls would
                                    // otherwise be overwritten by the
                                    // follow-up below and never shown.
                                    if !tool_calls.is_empty() && !content.trim().is_empty() {
                                        let _ = tx2
                                            .send(StreamEvent::InterimAssistant(content.clone()));
                                    }
                                    round.clear();
                                    final_content = content;
                                    final_metrics = Some(metrics);
                                }
                                crate::harness::HarnessEvent::FollowUp(content) => {
                                    final_content = content;
                                }
                                crate::harness::HarnessEvent::MultiModelResponse {
                                    name,
                                    content,
                                    metrics,
                                } => {
                                    let _ = tx2.send(StreamEvent::MultiModelResponse {
                                        name,
                                        content,
                                        metrics,
                                    });
                                }
                                crate::harness::HarnessEvent::Error(e) => {
                                    let _ = tx2.send(StreamEvent::Error(e));
                                }
                                crate::harness::HarnessEvent::SystemMessage(s) => {
                                    let _ = tx2.send(StreamEvent::SystemMessage(s));
                                }
                                crate::harness::HarnessEvent::Done => break,
                            }
                        }
                        if let Some(metrics) = final_metrics {
                            let _ = tx2.send(StreamEvent::ResponseComplete {
                                content: final_content,
                                metrics,
                            });
                        }
                        let _ = tx2.send(StreamEvent::Done);
                    });

                    let run = engine.run_turn_streaming(&user_message, h_tx, false);
                    let (run_result, _forwarder_result) = tokio::join!(run, forwarder);
                    run_result.map(|_| ())
                })
                .await
        };
        let finished = rt.block_on(async {
            tokio::select! {
                biased;
                _ = stopped.changed() => None,
                result = turn => Some(result),
            }
        });
        finished.unwrap_or_else(|| {
            kill_tool(rt, process_owner);
            Ok(())
        })
    });

    match handle.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            crate::debug_log(&format!("stream_model_response_task harness error: {}", e));
            let _ = tx.send(StreamEvent::Error(format!("Harness error: {}", e)));
            let _ = tx.send(StreamEvent::Done);
            Err(e)
        }
        Err(e) => {
            crate::debug_log(&format!("stream_model_response_task PANIC: {}", e));
            let _ = tx.send(StreamEvent::Error(format!("Harness task panicked: {}", e)));
            let _ = tx.send(StreamEvent::Done);
            Err(anyhow::anyhow!("Harness task panicked: {}", e))
        }
    }
}

/// End the tool a stopped turn was running. It is on a thread of its own and
/// may start one program after another, so kill them until it is done. One
/// that is busy without a program (a web request) is left to its own timeout.
fn kill_tool(rt: tokio::runtime::Runtime, owner: crate::process::ProcessOwner) {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let killer = std::thread::spawn({
        let done = done.clone();
        move || {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                crate::process::kill_owner(owner);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = killer.join();
}

#[allow(dead_code)]
async fn stream_model_response_task_legacy(
    tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    provider: Provider,
    model: String,
    model_config: Option<crate::config::ModelConfig>,
    model_messages: Vec<Message>,
    is_multi_model: bool,
    config: Config,
) -> Result<()> {
    let _ = tx.send(StreamEvent::Start);

    // Create security engine for this task
    let security_engine = match crate::security::SecurityEngine::new(
        crate::security::SecurityConfig::load_or_default_logged(),
    ) {
        Ok(engine) => engine,
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(format!(
                "Security engine init failed: {}",
                e
            )));
            return Ok(());
        }
    };

    let mut request = ChatRequest::new(model.clone(), model_messages.clone(), true);
    if let Some(ref model_config) = model_config {
        let sensible_max = (model_config.context_length as u32 / 4).clamp(256, 4096);
        request.max_tokens = Some(sensible_max);
    }

    let secondary_providers: Vec<(String, Provider)> = if is_multi_model {
        config
            .providers
            .iter()
            .filter(|(name, _)| **name != "kimi")
            .map(|(name, provider_cfg)| {
                (
                    name.clone(),
                    Provider::new(
                        name.clone(),
                        provider_cfg.base_url.clone(),
                        provider_cfg.api_key.clone(),
                        provider_cfg.kind.clone(),
                        provider_cfg.headers.clone(),
                    ),
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    match provider.chat_stream(request).await {
        Ok((chunks, metrics)) => {
            let mut full_content = String::new();

            for chunk in &chunks {
                full_content.push_str(chunk);

                // Check if this chunk is reasoning content (wrapped in think tags)
                if chunk.starts_with("<think>") && chunk.ends_with("</think>") {
                    // Extract the inner reasoning text and send as ReasoningChunk
                    let inner = &chunk[7..chunk.len() - 8]; // strip <think> and </think>
                    let _ = tx.send(StreamEvent::ReasoningChunk(inner.to_string()));
                } else {
                    let _ = tx.send(StreamEvent::Chunk(chunk.clone()));
                }
            }

            let _ = tx.send(StreamEvent::ResponseComplete {
                content: full_content.clone(),
                metrics,
            });

            // Handle tool invocation + follow-up
            // First, check for embedded TOOL: lines anywhere in the response
            let embedded_tools = parse_embedded_tools(&full_content);
            if !embedded_tools.is_empty() {
                let _ = execute_tool_chain(
                    &tx,
                    &provider,
                    &model,
                    &model_messages,
                    &security_engine,
                    &embedded_tools,
                    &full_content,
                    config.autonomy.stream_stall_timeout_secs,
                )
                .await;
            } else {
                // ── Handle natural-language tool suggestions ─────────────────────
                // If the model didn't output TOOL:... but its response contains a
                // high-confidence tool suggestion, execute it and follow up.
                let suggestions = crate::tools::detect_tool_suggestions(&full_content);
                if let Some(suggestion) = suggestions.into_iter().find(|s| s.confidence >= 0.6) {
                    // SECURITY GATE
                    match security_engine.check_tool_call(&suggestion.tool_name, &suggestion.args) {
                        crate::security::SecurityDecision::Allow => {
                            let _ = tx.send(StreamEvent::SystemMessage(format!(
                                "🔧 Auto-executing: {} {} (low risk)",
                                suggestion.tool_name, suggestion.args
                            )));

                            let executor = AsyncToolExecutor::new();
                            match executor
                                .execute_with_timeout_simple(
                                    suggestion.tool_name.clone(),
                                    suggestion.args.clone(),
                                    30000,
                                )
                                .await
                            {
                                Ok(result) => {
                                    let sanitized = security_engine
                                        .sanitize_output(&suggestion.tool_name, &result);
                                    let _ = tx.send(StreamEvent::ToolResult {
                                        name: suggestion.tool_name.clone(),
                                        args: suggestion.args.clone(),
                                        result: sanitized.clone(),
                                        success: true,
                                    });

                                    // Follow-up request with tool result
                                    // CRITICAL FIX: Keep the assistant's response in context
                                    // so the model knows it already made the plan. Don't remove it.
                                    let mut follow_messages = model_messages.clone();
                                    follow_messages.push(Message {
                                        role: "user".to_string(),
                                        content: format!("Tool result: {}", sanitized),
                                        images: None,
                                        tool_call_id: None,
                                        tool_calls: None,
                                        reasoning_content: None,
                                    });
                                    follow_messages.push(Message {
                                        role: "user".to_string(),
                                        content: "TOOL EXECUTION COMPLETE. Based on the tool result provided above, write a complete response. Explain what was found, what it means, and what to do next.".to_string(),
                                        images: None,
                                    tool_call_id: None,
                                    tool_calls: None,
                                    reasoning_content: None,
                                    });

                                    let mut follow_up = ChatRequest::new(
                                        model.clone(),
                                        follow_messages.clone(),
                                        true,
                                    );
                                    follow_up.max_tokens = Some(512);

                                    match provider.chat_stream(follow_up).await {
                                        Ok((follow_chunks, _metrics)) => {
                                            let follow_content: String = follow_chunks.join("");
                                            let trimmed = follow_content.trim();
                                            if trimmed.is_empty() {
                                                let _ = tx.send(StreamEvent::Error(
                                                    "Empty follow-up after tool execution. Re-prompting...".to_string()
                                                ));
                                                let mut retry = follow_messages.clone();
                                                retry.push(Message {
                                                    role: "user".to_string(),
                                                    content: "Your previous response was empty. Using the tool result already provided above, write a complete response explaining what was found, what it means, and the next step.".to_string(),
                                                    images: None,
                                                tool_call_id: None,
                                                tool_calls: None,
                                                reasoning_content: None,
                                                });
                                                let retry_req =
                                                    ChatRequest::new(model.clone(), retry, true);
                                                match provider.chat_stream(retry_req).await {
                                                    Ok((rc, _)) => {
                                                        let _ = tx.send(StreamEvent::FollowUp(
                                                            rc.join(""),
                                                        ));
                                                        let _ = tx.send(StreamEvent::Done);
                                                    }
                                                    Err(e) => {
                                                        let _ = tx.send(StreamEvent::Error(
                                                            format!("Retry failed: {}", e),
                                                        ));
                                                        let _ = tx.send(StreamEvent::Done);
                                                    }
                                                }
                                            } else {
                                                let _ =
                                                    tx.send(StreamEvent::FollowUp(follow_content));
                                            }
                                            let _ = tx.send(StreamEvent::Done);
                                        }
                                        Err(e) => {
                                            let _ = tx.send(StreamEvent::Error(format!(
                                                "Follow-up failed: {}",
                                                e
                                            )));
                                            let _ = tx.send(StreamEvent::Done);
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = tx.send(StreamEvent::ToolResult {
                                        name: suggestion.tool_name,
                                        args: suggestion.args,
                                        result: e.to_string(),
                                        success: false,
                                    });
                                    let _ = tx.send(StreamEvent::Done);
                                }
                            }
                        }
                        crate::security::SecurityDecision::RequireApproval {
                            reason,
                            risk_level,
                        } => {
                            let _ = tx.send(StreamEvent::Error(format!(
                                "🔒 Security: Tool '{}' requires approval\n  Reason: {}\n  Risk: {:?}",
                                suggestion.tool_name, reason, risk_level
                            )));
                            let _ = tx.send(StreamEvent::Done);
                        }
                        crate::security::SecurityDecision::Deny { reason } => {
                            let _ = tx.send(StreamEvent::Error(format!(
                                "🚫 Security: Tool '{}' blocked\n  Reason: {}",
                                suggestion.tool_name, reason
                            )));
                            let _ = tx.send(StreamEvent::Done);
                        }
                    }
                }
            }
        }
        Err(e) => {
            let error_msg = format!("{}", e);
            let display_msg = if let Some(json_start) = error_msg.find('{') {
                if let Ok(json_val) =
                    serde_json::from_str::<serde_json::Value>(&error_msg[json_start..])
                {
                    if let Some(msg) = json_val
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                    {
                        format!("API Error: {}", msg)
                    } else if let Some(msg) = json_val.get("message").and_then(|m| m.as_str()) {
                        format!("API Error: {}", msg)
                    } else {
                        error_msg
                    }
                } else {
                    error_msg
                }
            } else {
                error_msg
            };
            let _ = tx.send(StreamEvent::Error(display_msg));
            let _ = tx.send(StreamEvent::Done);
        }
    }

    if is_multi_model {
        for (name, sec_provider) in secondary_providers {
            let req = ChatRequest::new(model.clone(), model_messages.clone(), true);
            match sec_provider.chat_stream(req).await {
                Ok((chunks, metrics)) => {
                    let content: String = chunks.join("");
                    if !content.is_empty() {
                        let _ = tx.send(StreamEvent::MultiModelResponse {
                            name,
                            content,
                            metrics,
                        });
                    }
                }
                Err(e) => {
                    let _ = tx.send(StreamEvent::Error(format!("[{}] Error: {}", name, e)));
                }
            }
        }
    }

    let _ = tx.send(StreamEvent::Done);
    Ok(())
}

/// Handle a slash command result from the registry.
/// Returns Ok(true) if fully handled, Ok(false) to fall through to legacy handlers.
async fn handle_slash_result(
    app: &mut App,
    result: crate::slash_commands::SlashResult,
    input: &str,
) -> Result<bool> {
    use crate::slash_commands::SlashResult;

    match result {
        SlashResult::Tool { name, args } => {
            app.add_system_message(format!("🔧 /{} {}", name, args));
            // Route to appropriate tool
            match name.as_str() {
                "git" => {
                    let git_tool = crate::tools::GitTool;
                    match git_tool.execute(&args) {
                        Ok(output) => app.add_system_message(format!(
                            "📦 git {}:\n```\n{}\n```",
                            args,
                            output.trim()
                        )),
                        Err(e) => app.add_system_message(format!("❌ git {} failed: {}", args, e)),
                    }
                }
                "test" => {
                    let test_tool = crate::tools::test_runner::TestTool;
                    match crate::tools::Tool::execute(&test_tool, &args) {
                        Ok(result) => app.add_system_message(result),
                        Err(e) => app.add_system_message(format!("❌ Test failed: {}", e)),
                    }
                }
                "checkpoint" => {
                    let parts: Vec<&str> = args.splitn(2, ' ').collect();
                    let subcmd = parts.first().copied().unwrap_or("");
                    let rest = parts.get(1).copied().unwrap_or("");
                    match subcmd {
                        "save" => match crate::tools::save_checkpoint(rest) {
                            Ok(cp) => {
                                app.checkpoint_stack.push(cp.clone());
                                app.add_system_message(format!(
                                    "💾 Checkpoint saved: {} ({})",
                                    cp.name, cp.git_ref
                                ));
                            }
                            Err(e) => {
                                app.add_system_message(format!("❌ Checkpoint failed: {}", e))
                            }
                        },
                        "restore" => {
                            // Find checkpoint by name in undo stack
                            if let Some(idx) = app
                                .checkpoint_stack
                                .undo_stack
                                .iter()
                                .rposition(|cp| cp.name == rest)
                            {
                                let cp = app.checkpoint_stack.undo_stack.remove(idx);
                                match crate::tools::restore_checkpoint(&cp) {
                                    Ok(msg) => {
                                        app.checkpoint_stack.push_redo(cp);
                                        app.add_system_message(format!("⏪ {}", msg));
                                    }
                                    Err(e) => {
                                        app.checkpoint_stack.push(cp);
                                        app.add_system_message(format!("❌ Restore failed: {}", e));
                                    }
                                }
                            } else {
                                app.add_system_message(format!(
                                    "❌ Checkpoint '{}' not found",
                                    rest
                                ));
                            }
                        }
                        _ => {
                            app.add_system_message(format!(
                                "💾 Checkpoint: {} (use 'save <name>' or 'restore <name>')",
                                args
                            ));
                        }
                    }
                }
                "lint" => {
                    let path = if args.is_empty() {
                        ".".to_string()
                    } else {
                        args.clone()
                    };
                    app.add_system_message(format!("🔍 Running linter on {}...", path));
                    match crate::linting::run_linter(&path).await {
                        Ok(results) => {
                            if results.is_empty() {
                                app.add_system_message("✅ No linting issues found.".to_string());
                            } else {
                                let errors = results
                                    .iter()
                                    .filter(|r| {
                                        matches!(r.severity, crate::linting::Severity::Error)
                                    })
                                    .count();
                                let warnings = results
                                    .iter()
                                    .filter(|r| {
                                        matches!(r.severity, crate::linting::Severity::Warning)
                                    })
                                    .count();
                                app.add_system_message(format!(
                                    "📊 Lint results: {} errors, {} warnings ({} total)",
                                    errors,
                                    warnings,
                                    results.len()
                                ));
                                for r in results.iter().take(10) {
                                    app.add_system_message(format!(
                                        "{} {}:{} — {}: {}",
                                        r.severity,
                                        r.file,
                                        r.line,
                                        r.code.as_deref().unwrap_or(""),
                                        r.message
                                    ));
                                }
                                if results.len() > 10 {
                                    app.add_system_message(format!(
                                        "... and {} more issues",
                                        results.len() - 10
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            app.add_system_message(format!("❌ Linter failed: {}", e));
                        }
                    }
                }
                "repo_map" => match crate::repo_map::build_repo_map(&args) {
                    Ok(map) => {
                        let formatted = crate::repo_map::format_repo_map_compact(&map);
                        app.add_system_message(format!("🗺️ Repo Map:\n{}", formatted));
                    }
                    Err(e) => {
                        app.add_system_message(format!("❌ Repo map failed: {}", e));
                    }
                },
                "guardian" => {
                    let target = if args.is_empty() {
                        "recent".to_string()
                    } else {
                        args.to_string()
                    };
                    app.add_system_message(format!("🛡️  Guardian reviewing: {}...", target));
                    let provider = app.provider.clone();
                    let model = app.model.clone();
                    let project_path = app.project_path.clone();

                    match crate::guardian::review(&target, &project_path, provider, model).await {
                        Ok(report) => {
                            app.add_system_message(report.format());
                        }
                        Err(e) => {
                            app.add_system_message(format!("❌ Guardian review failed: {}", e));
                        }
                    }
                }
                "headless" => {
                    let provider = app.provider.clone();
                    let model = app.model.clone();
                    let task = args.clone();
                    let security = match crate::security::SecurityConfig::load_effective()
                        .and_then(crate::security::SecurityEngine::new)
                    {
                        Ok(security) => security,
                        Err(e) => {
                            app.add_system_message(format!("❌ Headless task not started: {e:#}"));
                            return Ok(true);
                        }
                    };

                    tokio::spawn(async move {
                        let config = crate::headless::HeadlessConfig {
                            config_dir: None,
                            task: task.to_string(),
                            yolo: true,
                            autonomous: false,
                            json: false,
                            timeout_secs: 300,
                            max_turns: 50,
                            model: None,
                            output_file: None,
                            stream_stall_retries: None,
                            stream_stall_timeout: None,
                            stream_retry_base_delay: None,
                        };
                        match crate::headless::run_headless(config, provider, model, security, None)
                            .await
                        {
                            Ok(summary) => tracing::info!("[headless] Complete: {}", summary),
                            Err(e) => tracing::error!("[headless] Failed: {}", e),
                        }
                    });

                    // Tools act on the process's working directory, so the
                    // run shares this checkout; saying otherwise would invite
                    // the user to keep editing the same files.
                    app.add_system_message(
                        "🤖 Headless task started in the background. It works in this checkout \
                         with tool prompts off (sudo and sensitive paths stay blocked)."
                            .to_string(),
                    );
                }
                _ => {
                    app.add_system_message(format!(
                        "⚠️ Tool '/{}' not yet wired in registry",
                        name
                    ));
                }
            }
            Ok(true)
        }
        SlashResult::Prompt(prompt) => {
            if prompt.starts_with("__") {
                // Internal pseudo-prompt (e.g. "__ctx_pin__ <path>") —
                // re-enter input processing so the legacy "__cmd__"
                // handlers actually execute. Deliberately NOT added to
                // chat history. Box::pin: async recursion.
                Box::pin(process_user_input(app, prompt)).await?;
            } else {
                // Natural-language model prompt (e.g. /review) — run it
                // through the normal input flow so it actually reaches
                // the model instead of just being displayed. The normal
                // path adds the user message itself.
                app.empty_response_count = 0;
                Box::pin(process_user_input(app, prompt)).await?;
            }
            Ok(true)
        }
        SlashResult::Toggle { setting, value } => {
            // A `<name>_flip` setting inverts the current state; a plain
            // name sets the value the command asked for.
            let (setting, value) = match setting.as_str() {
                "autonomous_flip" => ("autonomous".to_string(), !app.autonomous_mode),
                "yolo_flip" => ("yolo".to_string(), !app.yolo_mode),
                "auto_context_flip" => (
                    "auto_context".to_string(),
                    !app.context_mode_engine
                        .as_ref()
                        .is_some_and(|engine| engine.config.enabled),
                ),
                _ => (setting, value),
            };
            match setting.as_str() {
                "plan_mode" => {
                    app.plan_mode = value;
                    app.rebuild_system_prompt();
                    app.add_system_message(format!(
                        "📋 Plan mode: {}",
                        if value {
                            "ON — analyze only, no edits"
                        } else {
                            "OFF — full execution"
                        }
                    ));
                }
                "compact_context" => {
                    app.compact_context();
                }
                "vim_mode" => {
                    app.vim_mode = !app.vim_mode;
                    app.vim_state = vim_input::VimState::new();
                    app.add_system_message(format!(
                        "⌨️ Vim mode: {}",
                        if app.vim_mode { "ON" } else { "OFF" }
                    ));
                }
                "mouse" => {
                    app.mouse_enabled = !app.mouse_enabled;
                    if app.mouse_enabled {
                        app.mouse_state.enable();
                    } else {
                        app.mouse_state.disable();
                    }
                    app.add_system_message(format!(
                        "🖱️ Mouse support: {}",
                        if app.mouse_enabled { "ON" } else { "OFF" }
                    ));
                }
                "architect_mode" => {
                    let model = app
                        .config
                        .architect_model
                        .clone()
                        .unwrap_or_else(|| app.config.default_model.clone());
                    app.model = model.clone();
                    app.add_system_message(format!("🏗️ Architect mode: using model {}", model));
                }
                "editor_mode" => {
                    let model = app
                        .config
                        .editor_model
                        .clone()
                        .unwrap_or_else(|| app.config.default_model.clone());
                    app.model = model.clone();
                    app.add_system_message(format!("📝 Editor mode: using model {}", model));
                }
                mode_str if mode_str.starts_with("effort:") => {
                    let level = mode_str.strip_prefix("effort:").unwrap_or("medium");
                    app.config.effort_level = level.to_string();
                    app.rebuild_system_prompt();
                    app.add_system_message(format!(
                        "⚡ Effort level set to: {}. System prompt updated.",
                        level.to_uppercase()
                    ));
                }
                "autonomous" => {
                    app.set_autonomous(value);
                    if !value {
                        // "Safe" also takes back what was allowed for good.
                        app.approvals.forget_always();
                    }
                    app.add_system_message(format!(
                        "🤖 Autonomous mode: {}",
                        if value {
                            "ON"
                        } else {
                            "OFF, and yolo mode too"
                        }
                    ));
                }
                "auto_context" => {
                    if let Some(ref mut engine) = app.context_mode_engine {
                        engine.config.enabled = value;
                        app.rebuild_system_prompt();
                        app.add_system_message(format!(
                            "📁 Auto-context mode: {} — {}",
                            if value { "ON" } else { "OFF" },
                            if value {
                                "relevant files will be auto-identified for each query"
                            } else {
                                "relevant files will not be auto-identified"
                            }
                        ));
                    } else {
                        app.add_system_message(
                            "❌ Auto-context mode not available — no project path set.".to_string(),
                        );
                    }
                }
                "ctx_clear" => match app.smart_context.clear() {
                    Ok(msg) => {
                        app.rebuild_system_prompt();
                        app.add_system_message(msg);
                    }
                    Err(e) => {
                        app.add_system_message(format!("❌ Failed to clear pinned context: {}", e))
                    }
                },
                "yolo" => {
                    if !app.set_yolo(value) {
                        app.add_system_message(
                            "⚠️ YOLO mode stays off: security.toml could not be loaded, so your \
                             own rules are unknown. Fix it and start OpenShield again."
                                .to_string(),
                        );
                        return Ok(true);
                    }
                    app.add_system_message(format!(
                        "⚡ YOLO mode: {}",
                        if value {
                            "ON — tools run without asking (sudo and sensitive paths still ask)"
                        } else {
                            "OFF"
                        }
                    ));
                }
                "batch_approve_all" => {
                    if let Some(ref mut batch) = app.pending_batch {
                        let count = batch.len();
                        batch.approve_all();
                        app.add_system_message(format!(
                            "✅ Approved all {} suggestions in batch",
                            count
                        ));
                    } else {
                        app.add_system_message("📭 No pending batch to approve.".to_string());
                    }
                }
                "batch_reject_all" => {
                    if let Some(ref mut batch) = app.pending_batch {
                        let count = batch.len();
                        batch.reject_all();
                        app.add_system_message(format!(
                            "❌ Rejected all {} suggestions in batch",
                            count
                        ));
                        app.pending_batch = None;
                    } else {
                        app.add_system_message("📭 No pending batch to reject.".to_string());
                    }
                }
                _ if setting.starts_with("batch_approve:") => {
                    let idx_str = &setting["batch_approve:".len()..];
                    if let Ok(idx) = idx_str.parse::<usize>()
                        && let Some(ref mut batch) = app.pending_batch
                        && idx < batch.approved.len()
                    {
                        let name = batch.suggestions[idx].tool_name.clone();
                        let args = batch.suggestions[idx].args.clone();
                        batch.approved[idx] = true;
                        app.add_system_message(format!(
                            "✅ Approved suggestion {}: {} {}",
                            idx, name, args
                        ));
                    }
                }
                _ if setting.starts_with("batch_reject:") => {
                    let idx_str = &setting["batch_reject:".len()..];
                    if let Ok(idx) = idx_str.parse::<usize>()
                        && let Some(ref mut batch) = app.pending_batch
                        && idx < batch.approved.len()
                    {
                        batch.approved[idx] = false;
                        app.add_system_message(format!("❌ Rejected suggestion {}", idx));
                    }
                }
                _ => {
                    app.add_system_message(format!("🔧 Toggled {} = {}", setting, value));
                }
            }
            Ok(true)
        }
        SlashResult::SwitchMode(mode_str) => {
            if let Some(model_name) = mode_str.strip_prefix("model:") {
                if let Err(e) = app.switch_model(model_name) {
                    app.add_system_message(format!("Error: {}", e));
                }
            } else if let Some(profile_name) = mode_str.strip_prefix("profile:") {
                if app.rules_missing && matches!(profile_name, "coding" | "yolo") {
                    // As with yolo mode: these answer the questions that
                    // stand in for the user's own rules.
                    app.add_system_message(format!(
                        "⚠️ Profile '{profile_name}' not applied: security.toml could not be \
                         loaded, so your own rules are unknown. Fix it and start OpenShield again."
                    ));
                } else if let Err(e) = app.profile_registry.switch(profile_name) {
                    app.add_system_message(format!("❌ {}", e));
                } else {
                    // A profile is a new set of rules: nothing allowed before
                    // reaches into it, nor into the rest of a running turn.
                    app.yolo_mode = false;
                    app.apply_modes();
                    app.approvals.forget_always();
                    // Apply profile to security engine config
                    let new_config = app
                        .profile_registry
                        .apply_to_config(&app.security_engine.config);
                    app.security_engine = crate::security::SecurityEngine::new(new_config)
                        .unwrap_or_else(|e| {
                            app.add_system_message(format!(
                                "⚠️ Failed to apply security profile: {}",
                                e
                            ));
                            app.security_engine.clone()
                        });
                    app.apply_modes();
                    app.add_system_message(format!("🔒 {}", app.profile_registry.active_summary()));
                }
            } else {
                app.add_system_message(format!("🔄 Switched to mode: {}", mode_str));
            }
            Ok(true)
        }
        SlashResult::Handled => {
            // Commands that need special TUI-side handling
            // /help, /clear, /context, /stats, /export — handled below
            // /usage — display session token/cost stats
            if let Some(cmd) = input.strip_prefix('/') {
                let name = cmd.split_whitespace().next().unwrap_or(cmd);
                if name == "usage" || name == "cost" || name == "tokens" {
                    let (total_tokens, total_cost) = crate::providers::get_session_usage();
                    app.add_system_message(format!(
                        "📊 Session Usage: {} tokens | ${:.4} estimated",
                        total_tokens, total_cost
                    ));
                    return Ok(true);
                }
                if name == "plugins" || name == "hooks" || name == "extensions" {
                    if let Some(ref registry) = app.plugin_registry {
                        let plugins: Vec<String> =
                            registry.list().iter().map(|p| p.name.clone()).collect();
                        if plugins.is_empty() {
                            app.add_system_message("🔌 No plugins loaded.".to_string());
                        } else {
                            app.add_system_message(format!(
                                "🔌 Loaded plugins ({}): {}",
                                plugins.len(),
                                plugins.join(", ")
                            ));
                        }
                    } else {
                        app.add_system_message("🔌 Plugin registry not initialized.".to_string());
                    }
                    return Ok(true);
                }
                if name == "profiles" || name == "perms" || name == "security-profiles" {
                    let active = app.profile_registry.active();
                    let mut lines = vec![
                        format!("🔒 Active profile: {}", active),
                        String::new(),
                        "Available profiles:".to_string(),
                    ];
                    for name in app.profile_registry.list() {
                        let marker = if name == active { "▸ " } else { "  " };
                        if let Some(p) = app.profile_registry.get(name) {
                            lines.push(format!("{}{} — {}", marker, name, p.description));
                        }
                    }
                    app.add_system_message(lines.join("\n"));
                    return Ok(true);
                }
                if name == "archive" || name == "hide" || name == "stash" {
                    match app.memory.archive_session(&app.session_id) {
                        Ok(()) => {
                            app.add_system_message("📦 Session archived. It will no longer appear in the active sessions list. Use /archived to see archived sessions.".to_string());
                        }
                        Err(e) => {
                            app.add_system_message(format!("❌ Failed to archive session: {}", e));
                        }
                    }
                    return Ok(true);
                }
                if name.starts_with("unarchive") || name == "unhide" || name == "restore-session" {
                    let args = cmd.split_once(' ').map(|x| x.1).unwrap_or("").trim();
                    if args.is_empty() {
                        app.add_system_message("Usage: /unarchive <session-id>".to_string());
                    } else {
                        match app.memory.unarchive_session(args) {
                            Ok(()) => {
                                app.add_system_message(format!("📦 Session {} unarchived. It will now appear in the active sessions list.", args));
                            }
                            Err(e) => {
                                app.add_system_message(format!(
                                    "❌ Failed to unarchive session: {}",
                                    e
                                ));
                            }
                        }
                    }
                    return Ok(true);
                }
                if name == "archived" || name == "hidden" || name == "stashed" {
                    match app.memory.get_archived_sessions(50) {
                        Ok(sessions) => {
                            if sessions.is_empty() {
                                app.add_system_message("📭 No archived sessions.".to_string());
                            } else {
                                let mut lines = vec![
                                    format!("📦 Archived Sessions ({}):", sessions.len()),
                                    "─".repeat(50),
                                ];
                                for s in sessions {
                                    let date = s.started_at.format("%Y-%m-%d %H:%M");
                                    lines.push(format!(
                                        "  {} | {} | {} | {}",
                                        s.id, date, s.model, s.task_type
                                    ));
                                }
                                lines.push("".to_string());
                                lines.push("Use /unarchive <session-id> to restore.".to_string());
                                app.add_system_message(lines.join("\n"));
                            }
                        }
                        Err(e) => {
                            app.add_system_message(format!(
                                "❌ Failed to list archived sessions: {}",
                                e
                            ));
                        }
                    }
                    return Ok(true);
                }
                // /ctx list — show pinned files
                if name == "ctx" || name == "pin" {
                    let args = cmd.split_once(' ').map(|x| x.1).unwrap_or("").trim();
                    if args.is_empty() || args == "list" {
                        let lines = app.smart_context.list();
                        app.add_system_message(lines.join("\n"));
                        return Ok(true);
                    }
                }
                // /plugin list — show plugins
                if name == "plugin" || name == "plugins" || name == "hook" || name == "hooks" {
                    let args = cmd.split_once(' ').map(|x| x.1).unwrap_or("").trim();
                    if args.is_empty() || args == "list" {
                        if let Some(ref registry) = app.plugin_registry {
                            let plugins: Vec<String> = registry
                                .list()
                                .iter()
                                .map(|p| format!("{} — {}", p.name, p.description))
                                .collect();
                            if plugins.is_empty() {
                                app.add_system_message(
                                    "🔌 No plugins loaded. Create one with /plugin create <name>"
                                        .to_string(),
                                );
                            } else {
                                let mut lines =
                                    vec![format!("🔌 Loaded Plugins ({}):", plugins.len())];
                                for p in plugins {
                                    lines.push(format!("  • {}", p));
                                }
                                app.add_system_message(lines.join("\n"));
                            }
                        } else {
                            app.add_system_message(
                                "🔌 Plugin registry not initialized.".to_string(),
                            );
                        }
                        return Ok(true);
                    }
                }
            }
            Ok(false) // Fall through for now
        }
        SlashResult::SwitchAgent(name) => {
            if name.is_empty() {
                // List all personas
                let list = app.persona_registry.format_list();
                app.add_system_message(format!(
                    "**Agent Personas**\n{}\n\nUse `/agent <name>` to switch.",
                    list
                ));
            } else {
                let switched = app
                    .persona_registry
                    .switch_to(&name)
                    .map(|p| (p.emoji.clone(), p.display_name.clone(), p.tagline.clone()));
                match switched {
                    Some((emoji, display_name, tagline)) => {
                        app.rebuild_system_prompt();
                        app.add_system_message(format!(
                            "{} Switched to **{}**\n_{}_",
                            emoji, display_name, tagline
                        ));
                    }
                    None => {
                        app.add_system_message(format!(
                            "❌ Agent `{}` not found. Use `/agentlist` to see available agents.",
                            name
                        ));
                    }
                }
            }
            Ok(true)
        }
        SlashResult::ShowSoul => {
            let persona = app.persona_registry.active();
            let lines = [
                format!("{} **{}**", persona.emoji, persona.display_name),
                format!("_{}_", persona.tagline),
                String::new(),
                format!("**Voice:** {}", persona.voice),
                format!("**Soul:** {}", persona.soul),
                String::new(),
                "**System Prompt:**".to_string(),
                persona.system_prompt.clone(),
            ];
            app.add_system_message(lines.join("\n"));
            Ok(true)
        }
        SlashResult::Error(e) => {
            app.add_system_message(format!("❌ {}", e));
            Ok(true)
        }
    }
}

#[allow(dead_code)]
async fn execute_tool_suggestion(app: &mut App, suggestion: &ToolSuggestion) -> Result<()> {
    // SECURITY GATE: Check before executing suggested tool
    match app
        .security_engine
        .check_tool_call(&suggestion.tool_name, &suggestion.args)
    {
        crate::security::SecurityDecision::Allow => {}
        crate::security::SecurityDecision::RequireApproval { reason, risk_level } => {
            app.add_system_message(format!(
                "🔒 Security: Suggested tool '{}' requires approval\n  Reason: {}\n  Risk: {:?}",
                suggestion.tool_name, reason, risk_level
            ));
            return Ok(());
        }
        crate::security::SecurityDecision::Deny { reason } => {
            app.add_system_message(format!(
                "🚫 Security: Suggested tool '{}' blocked\n  Reason: {}",
                suggestion.tool_name, reason
            ));
            app.security_engine.audit(
                &suggestion.tool_name,
                &suggestion.args,
                false,
                crate::security::RiskLevel::Critical,
                &reason,
            );
            return Ok(());
        }
    }

    // Auto-checkpoint before edit operations so user can /undo
    if is_edit_tool(&suggestion.tool_name) && crate::tools::checkpoint::in_git_repo() {
        let cp_name = format!(
            "pre-{}-{}",
            suggestion.tool_name,
            chrono::Local::now().format("%H%M%S")
        );
        match crate::tools::checkpoint::save_checkpoint(&cp_name) {
            Ok(cp) => {
                app.checkpoint_stack.push(cp);
            }
            Err(_) => {
                // Non-fatal — just skip if checkpoint fails (e.g., clean repo)
            }
        }
    }

    let executor = AsyncToolExecutor::new();
    match executor
        .execute_with_timeout(suggestion.tool_name.clone(), suggestion.args.clone(), 30000)
        .await
    {
        Ok((result, metrics)) => {
            let _ = app.memory.save_performance_metric(
                "tool_execution",
                &metrics.tool_name,
                metrics.duration_ms,
                Some(&format!("success={}", metrics.success)),
            );

            let sanitized = app
                .security_engine
                .sanitize_output(&suggestion.tool_name, &result);
            app.add_system_message(format!(
                "Result: {} ({}ms)",
                crate::utils::truncate_str(&sanitized, 200),
                metrics.duration_ms
            ));

            let tool_call = ToolCall {
                id: Uuid::new_v4().to_string(),
                session_id: app.session_id.clone(),
                tool_name: suggestion.tool_name.clone(),
                args: suggestion.args.clone(),
                result: sanitized.clone(),
                success: true,
                created_at: Utc::now(),
            };
            let _ = app.memory.save_tool_call(&tool_call);
            app.tool_calls_count += 1;
            app.security_engine.audit(
                &suggestion.tool_name,
                &suggestion.args,
                true,
                crate::security::RiskLevel::Low,
                "approved",
            );

            Arc::make_mut(&mut app.model_messages).push(Message {
                role: "assistant".to_string(),
                content: format!("TOOL:{} {}", suggestion.tool_name, suggestion.args),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
            Arc::make_mut(&mut app.model_messages).push(Message {
                role: "user".to_string(),
                content: format!("Tool result: {}", sanitized),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });

            let follow_up =
                ChatRequest::new(app.model.clone(), (*app.model_messages).clone(), true);

            match app.provider.chat_stream(follow_up).await {
                Ok((chunks, _metrics)) => {
                    let mut follow_content = String::new();
                    for chunk in chunks {
                        follow_content.push_str(&chunk);
                    }
                    app.add_assistant_message(follow_content, None, None);
                }
                Err(e) => app.add_system_message(format!("Follow-up failed: {}", e)),
            }

            // Auto-commit if enabled and tool was an edit
            if app.config.auto_commit
                && is_edit_tool(&suggestion.tool_name)
                && let Err(e) = auto_commit_changes(app).await
            {
                app.add_system_message(format!("⚠️ Auto-commit failed: {}", e));
            }

            // Auto-run tests if enabled and tool was an edit
            if app.config.auto_run_tests
                && is_edit_tool(&suggestion.tool_name)
                && let Err(e) = auto_run_tests(app).await
            {
                app.add_system_message(format!("⚠️ Auto-test failed: {}", e));
            }

            // Auto-lint if enabled and tool was an edit — feed errors back for auto-fix
            if app.config.auto_lint
                && is_edit_tool(&suggestion.tool_name)
                && let Err(e) = auto_lint_after_edit(app).await
            {
                app.add_system_message(format!("⚠️ Auto-lint failed: {}", e));
            }
        }
        Err(e) => {
            app.add_system_message(format!("Tool execution failed: {}", e));
            app.security_engine.audit(
                &suggestion.tool_name,
                &suggestion.args,
                false,
                crate::security::RiskLevel::High,
                &e.to_string(),
            );
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// UI Drawing
// ---------------------------------------------------------------------------

/// Generate an AI commit message from the current diff.
async fn generate_commit_message(app: &mut App) -> Result<String> {
    let git_tool = crate::tools::GitTool;
    let diff = match git_tool.execute("diff --staged") {
        Ok(d) => d,
        Err(e) => return Err(anyhow::anyhow!("Failed to get staged diff: {}", e)),
    };

    if diff.trim().is_empty() {
        return Ok("chore: no changes".to_string());
    }

    let prompt = format!(
        "Generate a concise conventional commit message for this diff. \
         Use format: type(scope): description. Types: feat, fix, docs, style, refactor, test, chore. \
         Max 72 chars for first line. Be specific about what changed.\n\n```diff\n{}\n```",
        diff.chars().take(4000).collect::<String>()
    );

    let request = ChatRequest {
        model: app.model.clone(),
        messages: vec![
            Message {
                role: "system".to_string(),
                content: "You generate concise conventional commit messages.".to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            },
            Message {
                role: "user".to_string(),
                content: prompt,
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            },
        ],
        stream: false,
        temperature: Some(0.3),
        max_tokens: Some(100),
        tools: None,
        reasoning_effort: None,
    };

    let response = match app.provider.chat(request).await {
        Ok(r) => r
            .choices
            .first()
            .map(|c| c.message.content.clone())
            .unwrap_or_else(|| "chore: update".to_string()),
        Err(e) => return Err(anyhow::anyhow!("LLM error: {}", e)),
    };

    let msg = response
        .lines()
        .next()
        .unwrap_or("chore: update")
        .trim()
        .to_string();
    let msg = msg.trim_start_matches("Commit message:").trim().to_string();
    let msg = msg
        .trim_start_matches('"')
        .trim_end_matches('"')
        .to_string();

    if msg.is_empty() {
        Ok("chore: update".to_string())
    } else {
        Ok(msg)
    }
}

/// Generate a diff preview for an edit tool suggestion.
/// Returns Some(diff) if the suggestion is for write/replace/patch and a diff can be generated.
/// Auto-commit changes after a successful edit.
#[allow(dead_code)]
async fn auto_commit_changes(app: &mut App) -> Result<()> {
    let git_tool = crate::tools::GitTool;
    // Check if there are changes to commit
    match git_tool.execute("status --short") {
        Ok(status) => {
            if status.trim().is_empty() {
                return Ok(()); // Nothing to commit
            }
        }
        Err(_) => return Ok(()), // Not a git repo or git not available
    }

    // Stage all changes
    git_tool.execute("add .")?;

    // Generate commit message
    let commit_msg = match generate_commit_message(app).await {
        Ok(msg) => msg,
        Err(_) => {
            format!(
                "openshield: auto-commit at {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
            )
        }
    };

    // Commit
    match git_tool.execute(&format!("commit {}", commit_msg)) {
        Ok(output) => {
            app.add_system_message(format!(
                "🤖 Auto-committed: {}\n```\n{}\n```",
                commit_msg,
                output.trim()
            ));
        }
        Err(e) => {
            return Err(anyhow::anyhow!("Git commit failed: {}", e));
        }
    }

    Ok(())
}

/// Auto-run tests after a successful edit.
async fn auto_run_tests(app: &mut App) -> Result<()> {
    let test_tool = crate::tools::test_runner::TestTool;
    let result = match app.config.test_command.as_ref() {
        Some(cmd) => {
            // Run custom test command
            let output = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .output()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to run test command: {} — {}", cmd, e))?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            format!(
                "Test command: {}\n\nstdout:\n{}\n\nstderr:\n{}\n\nExit code: {:?}",
                cmd,
                stdout,
                stderr,
                output.status.code()
            )
        }
        None => {
            // Auto-detect and run
            test_tool.execute("run .")?
        }
    };

    let status = if result.contains("FAILED") || result.contains("error[") {
        "❌ FAILED"
    } else {
        "✅ PASSED"
    };

    app.add_system_message(format!(
        "🧪 Auto-test results: {}\n```\n{}\n```",
        status, result
    ));
    Ok(())
}

/// Auto-run linter after edit and inject results into the conversation.
/// If lint errors are found, they're added as a system message so the agent
/// can see them and auto-fix in the next turn.
async fn auto_lint_after_edit(app: &mut App) -> Result<()> {
    let path = app
        .config
        .filesystem
        .working_directory
        .as_deref()
        .unwrap_or(".");
    match crate::linting::run_linter(path).await {
        Ok(results) => {
            if results.is_empty() {
                app.add_system_message("✅ Lint: no issues found.".to_string());
            } else {
                let errors = results
                    .iter()
                    .filter(|r| matches!(r.severity, crate::linting::Severity::Error))
                    .count();
                let warnings = results
                    .iter()
                    .filter(|r| matches!(r.severity, crate::linting::Severity::Warning))
                    .count();

                // Build a structured message the agent can parse and fix
                let mut msg = format!(
                    "🔍 Lint results: {} errors, {} warnings\n\n",
                    errors, warnings
                );
                for r in results.iter().take(15) {
                    msg.push_str(&format!(
                        "  {} {}:{} — {}: {}\n",
                        r.severity,
                        r.file,
                        r.line,
                        r.code.as_deref().unwrap_or("-"),
                        r.message
                    ));
                }
                if results.len() > 15 {
                    msg.push_str(&format!("  ... and {} more issues\n", results.len() - 15));
                }
                msg.push_str("\nFix these lint issues. Use TOOL:edit to apply fixes.");

                app.add_system_message(msg);
            }
        }
        Err(e) => {
            // Non-fatal — linter might not be installed
            tracing::debug!("Auto-lint skipped: {}", e);
        }
    }
    Ok(())
}

/// Format agent progress updates into human-readable messages.
fn format_progress(progress: &crate::agent::coding::AgentProgress) -> String {
    use crate::agent::coding::AgentProgress;
    match progress {
        AgentProgress::PlanGenerated { description, steps } => {
            format!("📋 Plan generated ({} steps): {}", steps, description)
        }
        AgentProgress::StepStarted {
            idx,
            total,
            tool,
            args,
        } => {
            format!("🔧 Step {}/{}: {} {}", idx, total, tool, args)
        }
        AgentProgress::StepCompleted {
            idx,
            output,
            verified,
        } => {
            let status = if *verified { "✅" } else { "⚠️" };
            format!(
                "{} Step {} completed | verified={} | output: {}",
                status,
                idx,
                verified,
                output.chars().take(200).collect::<String>()
            )
        }
        AgentProgress::TestsRunning { framework } => {
            format!("🧪 Running {} tests...", framework)
        }
        AgentProgress::TestsCompleted {
            passed,
            failed,
            output,
        } => {
            format!("🧪 Tests: {} passed, {} failed\n{}", passed, failed, output)
        }
        AgentProgress::LintRunning { tool } => {
            format!("🧹 Running linter: {}...", tool)
        }
        AgentProgress::LintCompleted { issues, output } => {
            format!("🧹 Lint: {} issues\n{}", issues, output)
        }
        AgentProgress::Committed { output } => {
            format!("💾 Committed\n{}", output)
        }
        AgentProgress::Error(msg) => {
            format!("❌ Error: {}", msg)
        }
        AgentProgress::Done { success, message } => {
            let status = if *success { "✅" } else { "⚠️" };
            format!("{} Done: {}", status, message)
        }
    }
}

#[cfg(test)]
mod splash_input_tests {
    use super::splash_key_types_text;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn typed_characters_pass_through_the_splash() {
        assert!(splash_key_types_text(&KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::NONE
        )));
        assert!(splash_key_types_text(&KeyEvent::new(
            KeyCode::Char('/'),
            KeyModifiers::SHIFT
        )));
    }

    #[test]
    fn control_keys_only_dismiss_the_splash() {
        assert!(!splash_key_types_text(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
        assert!(!splash_key_types_text(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        )));
        assert!(!splash_key_types_text(&KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        )));
    }
}

#[cfg(test)]
mod app_tests {
    use super::*;

    /// An app on its own database. Unit tests have a home of their own, see
    /// `paths::configured_dir`.
    pub(crate) fn test_app() -> App {
        app_with_rules(Ok(crate::security::SecurityConfig::default()))
    }

    fn app_with_rules(rules: Result<crate::security::SecurityConfig>) -> App {
        let dir = crate::paths::data_dir().expect("test home");
        std::fs::create_dir_all(&dir).expect("test home");
        let config = Config {
            memory_db_path: dir.join(format!("{}.db", Uuid::new_v4())),
            code_index_enabled: false,
            sprite: "none".to_string(),
            ..Config::default()
        };
        let mut app = App::with_rules(config, rules).expect("app");
        app.mode = AppMode::Normal;
        app
    }

    async fn command(app: &mut App, input: &str) {
        process_user_input(app, input.to_string())
            .await
            .expect(input);
    }

    fn feed(app: &App) -> String {
        app.messages
            .iter()
            .map(|m| m.content.clone() + "\n")
            .collect()
    }

    /// How a call is decided: "run", "ask" or "refuse".
    fn decision(app: &App, tool: &str, args: &str) -> &'static str {
        use crate::security::SecurityDecision;
        match app.security_engine.check_tool_call(tool, args) {
            SecurityDecision::Allow => "run",
            SecurityDecision::RequireApproval { .. } => "ask",
            SecurityDecision::Deny { .. } => "refuse",
        }
    }

    fn metrics() -> StreamMetrics {
        StreamMetrics {
            first_token_latency_ms: 1,
            total_latency_ms: 1,
            tokens_generated: 1,
            cached: false,
        }
    }

    #[test]
    fn a_tool_named_in_the_answer_text_is_never_run() {
        let mut app = test_app();
        app.security_engine.config.tool_permissions.clear();
        app.security_engine.config.auto_approve_risk_level = crate::security::RiskLevel::None;
        for text in [
            "```tool:terminal\ntouch marker > x\n```",
            "Let me terminal curl example.com",
            "TOOL:terminal touch marker > x",
        ] {
            apply_stream_event(
                &mut app,
                StreamEvent::ResponseComplete {
                    content: text.to_string(),
                    metrics: metrics(),
                },
            );
            assert!(app.stream_task.is_none() && app.stream_rx.is_none());
            assert_eq!(app.mode, AppMode::Normal, "{text}");
        }
    }

    /// A model on loopback that asks for `tool` in every answer. Counts the
    /// requests it gets.
    fn model_that_never_stops(
        name: &str,
        args: serde_json::Value,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call = serde_json::json!({"choices": [{"index": 0, "finish_reason": null,
            "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                "function": {"name": name, "arguments": args.to_string()}}]}}]});
        let end = serde_json::json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": "tool_calls"}]});
        let body = format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n");
        let count = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let mut seen = Vec::new();
                let mut buffer = [0u8; 65536];
                while let Ok(n) = stream.read(&mut buffer)
                    && n > 0
                {
                    seen.extend_from_slice(&buffer[..n]);
                }
                if seen.starts_with(b"POST") {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, requests)
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("waited 30 s for {what}");
    }

    /// Start a turn against a model that asks for `args` on every request.
    async fn app_with_turn(
        name: &str,
        args: serde_json::Value,
    ) -> (App, Arc<std::sync::atomic::AtomicUsize>) {
        let (url, requests) = model_that_never_stops(name, args);
        let mut app = test_app();
        app.evolution = None;
        for provider in app.config.providers.values_mut() {
            provider.base_url = url.clone();
            provider.api_key = "k".to_string();
            provider.env_file = None;
        }
        app.config.auto_route = false;
        process_user_input(&mut app, "go on and on".to_string())
            .await
            .expect("turn started");
        assert!(app.turn_is_running());
        (app, requests)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_ends_the_turn_and_its_further_tool_calls() {
        let args = serde_json::json!({"operation": "list", "path": "."});
        let (mut app, requests) = app_with_turn("fs", args).await;
        let count = || requests.load(std::sync::atomic::Ordering::SeqCst);
        until("the second request", || count() >= 2).await;
        process_user_input(&mut app, "stop".to_string())
            .await
            .expect("stop");
        assert!(!app.turn_is_running());
        // One request may be on its way.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = count();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(count(), after, "the agent went on after stop");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_kills_the_command_that_is_running() {
        let dir = crate::paths::data_dir()
            .expect("test home")
            .join("stopped-command");
        std::fs::create_dir_all(&dir).expect("dir");
        let (started, late) = (dir.join("started"), dir.join("late"));
        let command = format!(
            "touch {}; sleep 2; touch {}",
            started.display(),
            late.display()
        );
        let args = serde_json::json!({ "command": command });
        let (mut app, _) = app_with_turn("terminal", args).await;
        until("the command", || started.exists()).await;
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let quit = handle_input(&mut app, ctrl_c).await.expect("ctrl+c");
        assert!(!quit, "the first Ctrl+C only stops the turn");
        assert!(!app.turn_is_running());
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!late.exists(), "the command ran on after Ctrl+C");
    }

    #[tokio::test]
    async fn rules_that_cannot_be_read_mean_asking_for_everything() {
        let mut app = app_with_rules(Err(anyhow::anyhow!("expected `=` at line 3")));
        assert!(feed(&app).contains("security.toml could not be loaded"));
        assert!(feed(&app).contains("expected `=` at line 3"));
        for (tool, args) in [
            ("terminal", "ls"),
            ("fs", "read a.txt"),
            ("edit", "write a b"),
            ("code_execution", "print(1)"),
        ] {
            assert_eq!(decision(&app, tool, args), "ask", "{tool}");
        }
        // Yolo would skip exactly these questions.
        for switch in ["/yolo", "/yolo on"] {
            command(&mut app, switch).await;
            assert!(!app.yolo_mode);
            assert_eq!(decision(&app, "terminal", "ls"), "ask");
        }
        assert!(feed(&app).contains("YOLO mode stays off"));
        // Nor may a profile that allows more than asking.
        for profile in ["coding", "yolo"] {
            command(&mut app, &format!("/profile {profile}")).await;
            assert_eq!(decision(&app, "terminal", "ls"), "ask", "{profile}");
        }
        command(&mut app, "/profile readonly").await;
        assert_ne!(decision(&app, "terminal", "ls"), "run");

        let app = test_app();
        assert_eq!(decision(&app, "terminal", "ls"), "run");
        assert!(!feed(&app).contains("security.toml"));
    }

    #[tokio::test]
    async fn yolo_mode_ends_with_safe_and_with_a_profile() {
        const CALL: &str = "rm -rf build";
        for end in [
            &["/safe"][..],
            &["/mode safe"],
            &["/yolo off"],
            &["/profile safe"],
            &["/profile safe", "/sandbox off"],
        ] {
            let mut app = test_app();
            assert_eq!(decision(&app, "terminal", CALL), "ask");
            command(&mut app, "/yolo").await;
            assert_eq!(decision(&app, "terminal", CALL), "run");
            command(&mut app, "/sandbox off").await;
            assert_eq!(decision(&app, "terminal", CALL), "run", "still yolo");
            for input in end {
                command(&mut app, input).await;
            }
            assert!(!app.yolo_mode, "{end:?}");
            assert_eq!(decision(&app, "terminal", CALL), "ask", "{end:?}");
        }
        // The key for the same switch.
        let mut app = test_app();
        command(&mut app, "/yolo").await;
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        handle_input(&mut app, ctrl_a).await.expect("on");
        handle_input(&mut app, ctrl_a).await.expect("off");
        assert_eq!(decision(&app, "terminal", CALL), "ask");
    }

    #[tokio::test]
    async fn always_does_not_outlive_the_session_or_its_rules() {
        use crate::security::RiskLevel;
        let question = || {
            let (reply, answer) = tokio::sync::oneshot::channel();
            let request = crate::harness::ApprovalRequest {
                tool_name: "terminal".to_string(),
                args: "curl example.com".to_string(),
                risk: RiskLevel::High,
                reason: "risk".to_string(),
            };
            (approval::Question { request, reply }, answer)
        };
        for end in ["/new", "/resume", "/profile safe", "/safe"] {
            let mut app = test_app();
            app.add_user_message("something to resume".to_string());
            let old = app.session_id.clone();
            command(&mut app, "/new").await;
            let (first, _keep) = question();
            app.approvals.ask(first);
            app.approvals.answer(approval::Answer::Always);
            match end {
                "/resume" => command(&mut app, &format!("/resume {old}")).await,
                end => command(&mut app, end).await,
            }
            let (later, mut answer) = question();
            app.approvals.ask(later);
            assert!(answer.try_recv().is_err(), "ran unasked after {end}");
        }
    }

    #[tokio::test]
    async fn esc_does_not_quit_while_a_call_waits_unseen() {
        let mut app = test_app();
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let (reply, _answer) = tokio::sync::oneshot::channel();
        let request = crate::harness::ApprovalRequest {
            tool_name: "terminal".to_string(),
            args: "sudo true".to_string(),
            risk: crate::security::RiskLevel::High,
            reason: "risk".to_string(),
        };
        app.approvals.ask(approval::Question { request, reply });
        assert!(app.approvals.draw(2, 1, Instant::now()).is_none());
        assert!(!app.approvals.press(&esc, Instant::now()));
        assert!(!handle_input(&mut app, esc).await.expect("esc"));
        assert!(app.approvals.current().is_some());
        app.approvals.clear();
        assert!(handle_input(&mut app, esc).await.expect("esc"));
    }

    #[tokio::test]
    async fn commands_do_what_they_say() {
        let mut app = test_app();
        command(&mut app, "/effort low").await;
        assert_eq!(app.config.effort_level, "low");
        assert!(app.model_messages[0].content.contains("EFFORT: LOW"));

        app.add_user_message("hello".to_string());
        let id = app.session_id.clone();
        let archived = |app: &App| {
            let all = app.memory.get_archived_sessions(10).expect("list");
            all.iter().any(|s| s.id == id)
        };
        command(&mut app, "/archive").await;
        assert!(archived(&app));
        command(&mut app, &format!("/unarchive {id}")).await;
        assert!(!archived(&app));

        // Too short to compact: one line that says so, and no claim after it.
        let mut app = test_app();
        command(&mut app, "/compact").await;
        assert_eq!(app.messages.len(), 1, "{}", feed(&app));

        command(&mut app, "/sandbox").await;
        assert!(!feed(&app).contains("refused in this terminal"));
        command(&mut app, "help").await;
        for gone in ["Ctrl+L", "Ctrl+B", "Ctrl+M", "Model selector"] {
            assert!(!feed(&app).contains(gone), "{gone}");
        }
    }

    #[test]
    fn a_saved_setting_leaves_the_rest_of_the_file_alone() {
        let mut app = test_app();
        // Meanwhile another program chose a persona.
        let mut file = Config::load_or_default().expect("config");
        file.agent_persona = Some("picked-elsewhere".to_string());
        file.save().expect("save");
        app.set_motion("off");
        let file = Config::load_or_default().expect("config");
        assert_eq!(file.agent_persona.as_deref(), Some("picked-elsewhere"));
        assert!(file.reduced_motion && app.config.reduced_motion);
    }

    #[test]
    fn a_live_answer_keeps_its_spaces_and_line_breaks() {
        let mut app = test_app();
        apply_stream_event(&mut app, StreamEvent::Start);
        for chunk in [
            "The",
            " quick",
            " fox",
            "\n\n",
            "- one",
            "\n- ",
            "two\n",
            "TOOL",
            ":fs list\n",
            "<thi",
            "nk>hidden",
            "</think>",
            "end",
            "<think>open",
        ] {
            apply_stream_event(&mut app, StreamEvent::Chunk(chunk.to_string()));
        }
        for chunk in ["first", " thought\n", "second"] {
            apply_stream_event(&mut app, StreamEvent::ReasoningChunk(chunk.to_string()));
        }
        let lines: Vec<String> = components::chat::feed_lines(&app, 80)
            .iter()
            .map(|line| mouse::strip_ansi(line).trim_end().to_string())
            .collect();
        let all = lines.join("\n");
        assert!(
            all.contains("The quick fox\n\n- one\n- two\nend\n"),
            "{all}"
        );
        assert!(all.contains("first thought\nsecond"), "{all}");
        for hidden in ["TOOL:", "hidden", "open"] {
            assert!(!all.contains(hidden), "{hidden}: {all}");
        }
    }

    #[test]
    fn a_reply_that_breaks_off_keeps_the_part_that_was_shown() {
        let mut app = test_app();
        let chunk = |app: &mut App, text: &str| {
            apply_stream_event(app, StreamEvent::Chunk(text.to_string()));
        };
        let error = |app: &mut App| {
            apply_stream_event(app, StreamEvent::Error("cut off".to_string()));
        };
        apply_stream_event(&mut app, StreamEvent::Start);
        chunk(&mut app, "Half an\nanswer");
        chunk(&mut app, "\n[Stream interrupted: reset]");
        error(&mut app);
        let last_two = |app: &App| -> Vec<String> {
            let from = app.messages.len() - 2;
            app.messages[from..]
                .iter()
                .map(|m| m.content.clone())
                .collect()
        };
        assert_eq!(last_two(&app), ["Half an\nanswer", "cut off"]);

        apply_stream_event(&mut app, StreamEvent::Start);
        chunk(&mut app, "Up to here");
        app.stop_turn();
        assert_eq!(last_two(&app), ["cut off", "Up to here"]);

        // Neither the bare note nor a finished answer comes once more.
        apply_stream_event(&mut app, StreamEvent::Start);
        chunk(&mut app, "[API error: overloaded]");
        error(&mut app);
        assert_eq!(last_two(&app), ["Up to here", "cut off"]);
        chunk(&mut app, "Whole");
        apply_stream_event(
            &mut app,
            StreamEvent::ResponseComplete {
                content: "Whole".to_string(),
                metrics: metrics(),
            },
        );
        app.stop_turn();
        assert_eq!(last_two(&app), ["cut off", "Whole"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_the_model_says_between_tool_calls_stays_in_the_feed() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let mut rounds = ["first look", "second look", "the end"].iter();
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let mut seen = Vec::new();
                let mut buffer = [0u8; 65536];
                while let Ok(n) = stream.read(&mut buffer)
                    && n > 0
                {
                    seen.extend_from_slice(&buffer[..n]);
                }
                if !seen.starts_with(b"POST") {
                    continue;
                }
                let text = rounds.next().copied().unwrap_or("too many");
                let mut delta = serde_json::json!({ "content": text });
                if text.ends_with("look") {
                    delta["tool_calls"] = serde_json::json!([{"index": 0, "id": text,
                        "function": {"name": "fs", "arguments":
                            "{\"operation\":\"list\",\"path\":\".\"}"}}]);
                }
                let event = serde_json::json!({"choices": [{"index": 0, "delta": delta}]});
                let body = format!("data: {event}\n\ndata: [DONE]\n\n");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let mut app = test_app();
        app.evolution = None;
        for provider in app.config.providers.values_mut() {
            provider.base_url = url.clone();
            provider.api_key = "k".to_string();
            provider.env_file = None;
        }
        app.config.auto_route = false;
        process_user_input(&mut app, "look twice".to_string())
            .await
            .expect("turn started");
        let mut events = app.stream_rx.take().expect("events");
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(30), events.recv()).await
        {
            let done = matches!(event, StreamEvent::Done);
            apply_stream_event(&mut app, event);
            if done {
                break;
            }
        }
        let said: Vec<&str> = app
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(said, ["first look", "second look", "the end"]);
    }

    #[test]
    fn nothing_the_terminal_would_obey_is_drawn() {
        const HOSTILE: &str = "a\u{1b}]0;title\u{7}b\u{1b}[2J\u{9b}2J\tc\u{202e}d";
        let mut app = test_app();
        let args = serde_json::json!({"operation": "write",
            "file": format!("{HOSTILE}\nx"), "new_string": HOSTILE});
        apply_stream_event(
            &mut app,
            StreamEvent::ToolResult {
                name: "edit".to_string(),
                args: args.to_string(),
                result: HOSTILE.to_string(),
                success: true,
            },
        );
        app.add_assistant_message(HOSTILE.to_string(), None, None);
        apply_stream_event(
            &mut app,
            StreamEvent::MultiModelResponse {
                name: HOSTILE.to_string(),
                content: HOSTILE.to_string(),
                metrics: metrics(),
            },
        );
        app.is_streaming = true;
        app.streaming_content = HOSTILE.to_string();
        app.is_reasoning = true;
        app.reasoning_content = HOSTILE.to_string();
        app.input = format!("{HOSTILE}\r{HOSTILE}");
        app.mcp_splash_notes.push_back(format!("{HOSTILE}\n"));

        let ours = regex::Regex::new("\u{1b}\\[[0-9;]*m").expect("pattern");
        let clean = |text: &str| {
            let text = ours.replace_all(text, "").into_owned();
            !text.chars().any(|c| c.is_control() || c == '\u{202e}')
        };
        let (feed, _) = mouse::build_rendered_lines(&app, 60);
        assert!(feed.iter().filter(|line| line.contains("␛]0;")).count() >= 7);
        for line in &feed {
            assert!(clean(line), "{line:?}");
        }
        for line in components::chat::wrap_input_text(&app.input, 20) {
            assert!(clean(&line), "{line:?}");
        }
        assert!(!app.mcp_splash_notes.is_empty());
        for (line, _) in app.mcp_splash_lines() {
            assert!(clean(&line), "{line:?}");
        }
        // What was pasted is sent as it was.
        assert!(app.input.contains('\t'));
    }

    #[test]
    fn a_panic_beside_the_interface_leaves_its_terminal_alone() {
        use std::sync::atomic::Ordering;
        TUI_ACTIVE.store(true, Ordering::SeqCst);
        let printed = std::thread::Builder::new()
            .name("tokio-runtime-worker".to_string())
            .spawn(leave_after_panic)
            .expect("thread")
            .join()
            .expect("join");
        let still_active = TUI_ACTIVE.swap(false, Ordering::SeqCst);
        assert!(still_active, "the terminal was taken from a running TUI");
        assert!(!printed);
        assert!(
            leave_after_panic(),
            "without the TUI every panic is printed"
        );
    }
}
