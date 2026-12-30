//! OpenShield AI Harness — Core Engine
//!
//! The `HarnessEngine` is the central orchestrator for OpenShield's AI interactions.
//! It manages conversation state, tool calling loops, memory injection, skill triggering,
//! multi-model queries, and security gating.
//!
//! ## Usage
//!
//! ```rust,ignore
//! let engine = HarnessEngine::new(config, memory, provider).await?;
//! let response = engine.run_turn("Fix the bug in src/main.rs").await?;
//! // response.primary.content has the model's text response
//! // response.tool_results has any executed tool results
//! // response.secondary has alternative model responses
//! ```

use anyhow::{Context, Result};
use chrono::Utc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::config::Config;
use crate::memory::{
    AuditRecord, MemoryStore, Message as MemoryMessage, ToolCall as MemoryToolCall,
};
use crate::providers::{
    ChatRequest, Message, Provider, StreamChunk, StreamMetrics, ToolCallRequest,
};
use crate::security::{SecurityDecision, SecurityEngine};
use crate::skills::{SkillRegistry, format_skills_prompt};
use crate::tools::{execute_tool, get_openai_tool_definitions};

use super::event::HarnessEvent;
use super::response::{HarnessResponse, HarnessState, ModelResponse, ToolExecutionResult};

/// Human-in-the-loop approval request raised by the L4 security gate when a
/// tool call is held for a human decision (design doc §4 `approval_req`).
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
pub struct ApprovalRequest {
    pub tool_name: String,
    pub args: String,
    pub risk: crate::security::RiskLevel,
    pub reason: String,
}

/// Async resolver for approval requests, injected by surfaces that have a
/// human on the other end (`openshield serve` WS chat). Returns true when the
/// tool call may execute; false denies it. The engine awaits this inline, so
/// the tool call stays blocked until the future resolves.
pub type ApprovalGate = std::sync::Arc<
    dyn Fn(ApprovalRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

const HEADLESS_CODING_PROMPT: &str = "You are OpenShield, a coding agent running non-interactively. Solve the user's request and verify it.\n\n## HEADLESS CODING RULES\n- Make the smallest change that fixes the described problem; do not redesign adjacent architecture or add unrequested improvements.\n- Preserve existing public types, function signatures, defaults, and caller compatibility unless an API change is explicitly requested. Never rewrite callers or tests merely to accommodate an unrequested API change.\n- Keep edits to relevant implementation and test files. Do not edit unrelated examples, documentation, or changelogs, and do not create scratch or stray files.\n- Do not commit unless the user explicitly asks.\n- Start with relative paths in the current checkout. Batch independent reads/searches in one response, follow search hits with targeted line ranges, and reuse unchanged results instead of repeating reads or searches.\n- After editing, run the relevant targeted test once, inspect the final changed-file list once for scope, then stop and finish with TASK_COMPLETE. Do not rerun unchanged tests or continue broad research after verification.";

#[derive(Debug)]
pub(crate) struct StalledStreamError {
    pub(crate) attempts: u32,
    pub(crate) timeout: Duration,
    pub(crate) deadline_exhausted: bool,
}

impl std::fmt::Display for StalledStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.deadline_exhausted {
            write!(
                f,
                "model stream stalled after {:?}; run deadline prevented another attempt ({} attempt(s) made)",
                self.timeout, self.attempts
            )
        } else {
            write!(
                f,
                "model stream stalled after {:?} on all {} attempt(s)",
                self.timeout, self.attempts
            )
        }
    }
}

impl std::error::Error for StalledStreamError {}

/// Give every tool call in a trailing assistant message a result. The tool
/// loop stops at its cap with the model's last request still unanswered, and
/// providers reject a history where a call has no matching tool message, which
/// would break every later turn of the session.
///
/// Returns whether there were any: the turn then ended at the cap with the
/// model still asking for tools, not because it had finished.
fn close_unanswered_tool_calls(messages: &mut Vec<Message>, max_tool_loops: usize) -> bool {
    let Some(last) = messages.last() else {
        return false;
    };
    if last.role != "assistant" {
        return false;
    }
    let Some(calls) = last.tool_calls.clone() else {
        return false;
    };
    let any = !calls.is_empty();
    for call in calls {
        messages.push(Message {
            role: "tool".to_string(),
            content: format!(
                "Not run: the limit of {max_tool_loops} tool rounds for one turn was reached. \
                 Summarise what is done and what is left."
            ),
            images: None,
            tool_call_id: Some(call.id),
            tool_calls: None,
            reasoning_content: None,
        });
    }
    any
}

/// The model's reply was cut off by a dropped connection.
#[derive(Debug)]
pub(crate) struct InterruptedStreamError {
    pub(crate) attempts: u32,
}

impl std::fmt::Display for InterruptedStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "connection to the model dropped before the reply was complete ({} attempt(s) made)",
            self.attempts
        )
    }
}

impl std::error::Error for InterruptedStreamError {}

struct CollectedStream {
    content: String,
    reasoning: String,
    tool_calls: Vec<ToolCallRequest>,
    finish_reason: Option<String>,
    metrics: StreamMetrics,
}

fn stall_backoff(
    retry: u32,
    base: Duration,
    jitter: Duration,
    remaining: Option<Duration>,
) -> Duration {
    let exponent = retry.saturating_sub(1).min(31);
    let multiplier = 1u128 << exponent;
    let base_ms = base.as_millis().saturating_mul(multiplier);
    let delay_ms = base_ms
        .saturating_add(jitter.as_millis().min(250))
        .min(Duration::from_secs(8).as_millis());
    let delay = Duration::from_millis(delay_ms.min(u64::MAX as u128) as u64);
    remaining.map_or(delay, |left| delay.min(left))
}

fn record_attempt_event(
    buffered: bool,
    tx: &mpsc::UnboundedSender<HarnessEvent>,
    events: &mut Vec<HarnessEvent>,
    event: HarnessEvent,
) {
    if buffered {
        events.push(event);
    } else {
        let _ = tx.send(event);
    }
}

/// Configuration for the harness engine.
#[derive(Debug, Clone)]
pub struct HarnessConfig {
    /// Maximum tool calling loops per turn.
    pub max_tool_loops: usize,
    /// Whether to require user approval for tool calls.
    /// Whether to enable multi-model responses.
    pub multi_model_enabled: bool,
    /// Number of past messages to inject from memory.
    pub memory_context_limit: usize,
    /// Whether to include skills in the system prompt.
    pub skills_enabled: bool,
    /// Model to use for the primary response.
    pub primary_model: String,
    /// Secondary models for comparison.
    pub secondary_models: Vec<String>,
    pub process_owner: Option<crate::process::ProcessOwner>,
    pub headless_mode: bool,
    pub stream_stall_timeout: Option<Duration>,
    pub stream_retry_base_delay: Option<Duration>,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            max_tool_loops: 10,
            multi_model_enabled: false,
            memory_context_limit: 5,
            skills_enabled: true,
            primary_model: "k3".to_string(),
            secondary_models: Vec::new(),
            process_owner: None,
            headless_mode: false,
            stream_stall_timeout: None,
            stream_retry_base_delay: None,
        }
    }
}

/// The central AI harness engine.
/// Most of one recalled message that is put into a request.
const MAX_RECALLED_BYTES: usize = 2000;

impl HarnessEngine {
    /// Build a static system prompt used for tests and headless mode.
    ///
    /// The harness is OpenShield; the soul is the generic OpenShield agent
    /// (from AgentIdentity::default). Custom identities live only in the
    /// user's local config.toml, never in the shipped binary.
    #[allow(dead_code)]
    pub fn build_system_prompt_static() -> String {
        let soul =
            crate::agent::soul::AgentSoul::from_config(crate::config::AgentIdentity::default());
        let mut prompt = String::from("You are OpenShield, an autonomous AI coding agent.\n\n");
        prompt.push_str(&soul.system_prompt());
        prompt.push_str("\n## AVAILABLE TOOLS\n");
        prompt.push_str(
            "You have access to tools. When you need to use a tool, respond with a tool call. ",
        );
        prompt.push_str("The system will execute the tool and return the result to you.\n");
        prompt.push_str("## MEMORY\n");
        prompt.push_str("You have access to persistent memory across sessions.\n");
        prompt
    }
}

#[cfg_attr(not(feature = "web-api"), allow(dead_code))]
pub struct HarnessEngine {
    config: HarnessConfig,
    app_config: Config,
    memory: MemoryStore,
    primary_provider: Provider,
    secondary_providers: Vec<(String, Provider)>,
    security_engine: SecurityEngine,
    skill_registry: Option<SkillRegistry>,
    state: HarnessState,
    session_id: String,
    /// Human-in-the-loop gate for High/Critical tool calls. `None` (the
    /// default on every existing constructor) preserves historical behavior
    /// exactly; `openshield serve` installs one when WS clients are connected.
    approval_gate: Option<ApprovalGate>,
}

#[allow(dead_code)]
impl HarnessEngine {
    /// `reasoning_effort` for the active model, from `effort_level`
    /// (`/effort`). `None` for models that don't declare the
    /// `reasoning_effort` capability, so other providers never see the field.
    fn reasoning_effort(&self) -> Option<String> {
        self.app_config
            .reasoning_effort_for(&self.config.primary_model)
    }

    /// Create a new harness engine.
    pub fn new(
        harness_config: HarnessConfig,
        app_config: Config,
        memory: MemoryStore,
    ) -> Result<Self> {
        // Initialize primary provider
        let (provider_name, provider_config) =
            app_config.require_provider_for_model(&harness_config.primary_model)?;

        let _primary_provider = Provider::new(
            provider_name,
            provider_config.base_url.clone(),
            provider_config.api_key.clone(),
            provider_config.kind.clone(),
            provider_config.headers.clone(),
        );

        let security_engine =
            SecurityEngine::new(crate::security::SecurityConfig::load_or_default_logged())?;

        Self::new_with_security(harness_config, app_config, memory, security_engine)
    }

    /// Create a harness engine with a pre-configured security engine.
    pub fn new_with_security(
        harness_config: HarnessConfig,
        app_config: Config,
        memory: MemoryStore,
        security_engine: SecurityEngine,
    ) -> Result<Self> {
        let session_id = Uuid::new_v4().to_string();

        // Initialize primary provider
        let (provider_name, provider_config) =
            app_config.require_provider_for_model(&harness_config.primary_model)?;

        let primary_provider = Provider::new(
            provider_name,
            provider_config.base_url.clone(),
            provider_config.api_key.clone(),
            provider_config.kind.clone(),
            provider_config.headers.clone(),
        );

        // Initialize secondary providers
        let mut secondary_providers = Vec::new();
        for model in &harness_config.secondary_models {
            if let Some((name, cfg)) = app_config.find_provider_for_model(model) {
                let provider = Provider::new(
                    name.clone(),
                    cfg.base_url.clone(),
                    cfg.api_key.clone(),
                    cfg.kind.clone(),
                    cfg.headers.clone(),
                );
                secondary_providers.push((model.clone(), provider));
            }
        }

        // Load skill registry
        let skills_dir = crate::paths::config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from(".").join("openshield"))
            .join("skills");
        let skill_registry = SkillRegistry::new(skills_dir).ok();

        memory.create_session(&session_id, &harness_config.primary_model, "harness")?;

        Ok(Self {
            config: harness_config,
            app_config,
            memory,
            primary_provider,
            secondary_providers,
            security_engine,
            skill_registry,
            state: HarnessState::new(session_id.clone()),
            session_id,
            approval_gate: None,
        })
    }

    /// Install (or replace) the human-in-the-loop approval gate. Used by
    /// `openshield serve` for the M3 WS approval flow; TUI/headless callers
    /// never set this and keep their existing behavior.
    pub fn set_approval_gate(&mut self, gate: Option<ApprovalGate>) {
        self.approval_gate = gate;
    }

    /// Create a harness engine for an existing session with an initial conversation history.
    /// Used by the TUI so it can share a session while running the engine in a spawned task.
    pub fn new_with_history(
        harness_config: HarnessConfig,
        app_config: Config,
        memory: MemoryStore,
        session_id: String,
        initial_messages: Vec<Message>,
    ) -> Result<Self> {
        Self::new_with_history_and_security(
            harness_config,
            app_config,
            memory,
            session_id,
            initial_messages,
            SecurityEngine::new(crate::security::SecurityConfig::load_or_default_logged())?,
        )
    }

    pub fn new_with_history_and_security(
        harness_config: HarnessConfig,
        app_config: Config,
        memory: MemoryStore,
        session_id: String,
        initial_messages: Vec<Message>,
        security_engine: SecurityEngine,
    ) -> Result<Self> {
        // Ensure the session exists in this memory store.
        let _ = memory.create_session(&session_id, &harness_config.primary_model, "harness");

        let mut engine =
            Self::new_with_security(harness_config, app_config, memory, security_engine)?;
        engine.session_id = session_id.clone();
        engine.state = HarnessState::new(session_id);
        engine.state.messages = initial_messages;
        Ok(engine)
    }
    /// Run a single turn of the harness loop.
    /// This handles: memory injection → skill triggering → model call → tool execution → response.
    pub async fn run_turn(&mut self, user_message: &str) -> Result<HarnessResponse> {
        self.state.turn_count += 1;
        self.state.tool_rounds_last_turn = 0;

        // Build the conversation messages
        let mut messages = self.build_conversation_messages(user_message)?;

        // Get tool definitions
        let tools = if self.config.headless_mode {
            crate::tools::get_openai_tool_definitions_for(&self.app_config.tools_enabled)
        } else {
            get_openai_tool_definitions()
        };

        // Create the chat request
        let request = ChatRequest {
            model: self.config.primary_model.clone(),
            messages: messages.clone(),
            stream: false,
            max_tokens: None,
            temperature: None,
            tools: Some(tools.clone()),
            reasoning_effort: self.reasoning_effort(),
        };

        // Query primary model
        let mut primary_response = self.query_primary(request).await?;

        // Handle tool calls if present
        let mut tool_results = Vec::new();
        let mut had_tool_calls = false;

        if !primary_response.tool_calls.is_empty() {
            had_tool_calls = true;

            // Execute tool calls with loop support
            let mut loop_count = 0;
            let mut current_messages = messages.clone();
            let mut current_tool_calls = primary_response.tool_calls.clone();
            let mut current_content = primary_response.content.clone();
            let mut current_reasoning = primary_response.reasoning.clone();
            let mut final_finish_reason = primary_response.finish_reason.clone();
            let mut follow_up_tokens = 0;
            let mut had_follow_up = false;

            // Add the assistant message with tool_calls
            current_messages.push(Message {
                role: "assistant".to_string(),
                content: current_content.clone(),
                images: None,
                tool_call_id: None,
                tool_calls: Some(current_tool_calls.clone()),
                reasoning_content: current_reasoning.clone(),
            });

            while loop_count < self.config.max_tool_loops {
                loop_count += 1;
                self.state.tool_rounds_last_turn = loop_count;

                // Execute all tool calls in this response
                let mut batch_results = Vec::new();
                for tool_call in &current_tool_calls {
                    let result = self.execute_tool_call(tool_call).await?;
                    batch_results.push(result);
                }

                // Add tool results to messages
                for result in &batch_results {
                    current_messages.push(Message {
                        role: "tool".to_string(),
                        content: result.result.clone(),
                        images: None,
                        tool_call_id: Some(result.tool_call_id.clone()),
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }

                tool_results.extend(batch_results);

                // Check if we need another loop
                let follow_up_request = ChatRequest {
                    model: self.config.primary_model.clone(),
                    messages: current_messages.clone(),
                    stream: false,
                    max_tokens: None,
                    temperature: None,
                    tools: Some(tools.clone()),
                    reasoning_effort: self.reasoning_effort(),
                };

                let follow_up = self.primary_provider.chat(follow_up_request).await?;
                let choice = follow_up
                    .choices
                    .first()
                    .context("No response from model")?;

                current_content = choice.message.content.clone();
                current_reasoning = choice.message.reasoning_content.clone();
                final_finish_reason = choice.finish_reason.clone();
                had_follow_up = true;
                follow_up_tokens += follow_up
                    .usage
                    .as_ref()
                    .map(|u| u.completion_tokens)
                    .unwrap_or(0);

                // Update messages with the follow-up
                current_messages.push(Message {
                    role: "assistant".to_string(),
                    content: current_content.clone(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: choice.message.tool_calls.clone(),
                    reasoning_content: current_reasoning.clone(),
                });

                // If no more tool calls, we're done
                if choice.message.tool_calls.is_none()
                    || choice.message.tool_calls.as_ref().unwrap().is_empty()
                {
                    break;
                }

                // Prepare for next loop iteration
                current_tool_calls = choice.message.tool_calls.clone().unwrap();
            }

            // Update state messages with the full conversation
            if close_unanswered_tool_calls(&mut current_messages, self.config.max_tool_loops) {
                final_finish_reason = Some("tool_calls".to_string());
            }
            messages = current_messages;

            // The answer of the turn is what the model said after its last
            // tool round, not what it said before the first.
            if had_follow_up {
                primary_response.content = current_content;
                primary_response.reasoning = current_reasoning;
                primary_response.metrics.tokens_generated += follow_up_tokens;
            }
            primary_response.finish_reason = final_finish_reason;
        } else {
            // No tool calls, just add the assistant response
            messages.push(Message {
                role: "assistant".to_string(),
                content: primary_response.content.clone(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: primary_response.reasoning.clone(),
            });
        }

        // Save to memory
        self.save_turn_to_memory(user_message, &messages, &tool_results)?;

        // Update state
        self.state.messages = messages;
        self.state.tool_results_history.extend(tool_results.clone());

        // Query secondary models if enabled
        let secondary = if self.config.multi_model_enabled {
            self.query_secondary_models(user_message).await?
        } else {
            Vec::new()
        };

        // Calculate totals
        let total_tokens = primary_response.metrics.tokens_generated as u64;
        let total_cost = 0.0; // TODO: track from usage

        self.state.total_tokens += total_tokens;
        self.state.total_cost_usd += total_cost;

        Ok(HarnessResponse {
            primary: primary_response,
            secondary,
            tool_results,
            had_tool_calls,
            total_tokens,
            total_cost_usd: total_cost,
        })
    }

    async fn collect_streaming_request(
        &self,
        request: ChatRequest,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        deadline: Option<tokio::time::Instant>,
        emit_tool_calls: bool,
    ) -> Result<CollectedStream> {
        let max_attempts = if self.config.headless_mode {
            self.app_config
                .autonomy
                .headless_stream_stall_retries
                .saturating_add(1)
                .max(1)
        } else {
            1
        };
        let stall_timeout = self.config.stream_stall_timeout.or_else(|| {
            let secs = self.app_config.autonomy.headless_stream_stall_timeout_secs;
            (secs > 0).then(|| Duration::from_secs(secs))
        });
        let base_delay = self
            .config
            .stream_retry_base_delay
            .unwrap_or_else(|| Duration::from_secs(2));
        let mut attempt = 1u32;
        loop {
            let (mut rx, metrics) = if self.config.headless_mode {
                self.primary_provider
                    .chat_stream_realtime_with_stall_timeout(request.clone(), stall_timeout)
                    .await?
            } else {
                self.primary_provider
                    .chat_stream_realtime(request.clone())
                    .await?
            };
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut tool_calls = Vec::new();
            let mut finish_reason = None;
            let mut pending_events = Vec::new();
            let mut stalled = None;
            let mut interrupted = false;
            while let Some(chunk) = rx.recv().await {
                match chunk {
                    StreamChunk::Reasoning(r) => {
                        reasoning.push_str(&r);
                        record_attempt_event(
                            self.config.headless_mode,
                            tx,
                            &mut pending_events,
                            HarnessEvent::ReasoningChunk(r),
                        );
                    }
                    StreamChunk::Content(c) => {
                        content.push_str(&c);
                        record_attempt_event(
                            self.config.headless_mode,
                            tx,
                            &mut pending_events,
                            HarnessEvent::Chunk(c),
                        );
                    }
                    StreamChunk::ToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        if emit_tool_calls {
                            record_attempt_event(
                                self.config.headless_mode,
                                tx,
                                &mut pending_events,
                                HarnessEvent::ToolCall {
                                    id: id.clone(),
                                    name: name.clone(),
                                    arguments: arguments.clone(),
                                },
                            );
                        }
                        tool_calls.push(ToolCallRequest {
                            id,
                            r#type: "function".to_string(),
                            function: crate::providers::ToolCallFunction { name, arguments },
                        });
                    }
                    StreamChunk::Finish(fr) if fr == crate::providers::FINISH_INTERRUPTED => {
                        interrupted = true;
                        break;
                    }
                    StreamChunk::Finish(fr) => {
                        let terminal = matches!(
                            fr.as_str(),
                            "tool_calls"
                                | "stop"
                                | "end_turn"
                                | "length"
                                | "content_filter"
                                | "error"
                        );
                        finish_reason = Some(fr);
                        if terminal {
                            // The token count comes after the finish reason.
                            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                                while rx.recv().await.is_some() {}
                            })
                            .await;
                            break;
                        }
                    }
                    StreamChunk::Stalled(stall) => {
                        stalled = Some(stall);
                        break;
                    }
                }
            }
            if interrupted {
                // A partial reply is not an answer, and a half-received tool
                // call must never run. Nothing from this attempt was shown in
                // headless mode, so it is safe to ask again.
                let out_of_time = deadline.is_some_and(|end| tokio::time::Instant::now() >= end);
                if attempt >= max_attempts || out_of_time {
                    return Err(InterruptedStreamError { attempts: attempt }.into());
                }
                let delay = stall_backoff(
                    attempt,
                    base_delay,
                    Duration::ZERO,
                    deadline.map(|end| end.saturating_duration_since(tokio::time::Instant::now())),
                );
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                attempt += 1;
                continue;
            }
            if finish_reason.as_deref() == Some("error") {
                // The provider reported a failure inside a 2xx stream. It is
                // an error, not something the assistant said: keep it out of
                // the history and let the caller decide whether to retry.
                let detail = content.trim();
                anyhow::bail!(
                    "{}",
                    if detail.is_empty() {
                        "API error: the provider reported a failure mid-stream"
                    } else {
                        detail.trim_start_matches('[').trim_end_matches(']')
                    }
                );
            }
            if let Some(stall) = stalled {
                if attempt >= max_attempts {
                    return Err(StalledStreamError {
                        attempts: attempt,
                        timeout: stall.timeout,
                        deadline_exhausted: false,
                    }
                    .into());
                }
                let remaining =
                    deadline.map(|end| end.saturating_duration_since(tokio::time::Instant::now()));
                if remaining.is_some_and(|left| left.is_zero()) {
                    return Err(StalledStreamError {
                        attempts: attempt,
                        timeout: stall.timeout,
                        deadline_exhausted: true,
                    }
                    .into());
                }
                let jitter = if base_delay.is_zero() {
                    Duration::ZERO
                } else {
                    Duration::from_millis((Uuid::new_v4().as_u128() % 251) as u64)
                };
                let delay = stall_backoff(attempt, base_delay, jitter, remaining);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
                    return Err(StalledStreamError {
                        attempts: attempt,
                        timeout: stall.timeout,
                        deadline_exhausted: true,
                    }
                    .into());
                }
                attempt += 1;
                continue;
            }
            for event in pending_events {
                let _ = tx.send(event);
            }
            let mut metrics = metrics;
            metrics.tokens_generated = content.split_whitespace().count() as u32;
            return Ok(CollectedStream {
                content,
                reasoning,
                tool_calls,
                finish_reason,
                metrics,
            });
        }
    }

    /// Run a single turn of the harness loop and emit streaming events via `tx`.
    /// The caller is responsible for applying the events to the UI/state.
    ///
    /// When `persist` is `true`, the turn is saved to the harness's memory store.
    /// The TUI typically sets this to `false` because it already saves messages in the main thread.
    pub async fn run_turn_streaming(
        &mut self,
        user_message: &str,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        persist: bool,
    ) -> Result<HarnessResponse> {
        self.run_turn_streaming_with_deadline(user_message, tx, persist, None)
            .await
    }

    pub async fn run_turn_streaming_with_deadline(
        &mut self,
        user_message: &str,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        persist: bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<HarnessResponse> {
        self.state.turn_count += 1;
        self.state.tool_rounds_last_turn = 0;
        let _ = tx.send(HarnessEvent::Start);

        // Build the conversation messages
        let mut messages = self.build_conversation_messages(user_message)?;

        // Get tool definitions
        let tools = if self.config.headless_mode {
            crate::tools::get_openai_tool_definitions_for(&self.app_config.tools_enabled)
        } else {
            get_openai_tool_definitions()
        };

        // Query primary model via streaming
        let request = ChatRequest {
            model: self.config.primary_model.clone(),
            messages: messages.clone(),
            stream: true,
            max_tokens: None,
            temperature: None,
            tools: Some(tools.clone()),
            reasoning_effort: self.reasoning_effort(),
        };

        let primary = self
            .collect_streaming_request(request, &tx, deadline, true)
            .await?;
        let primary_content = primary.content;
        let primary_reasoning = primary.reasoning;
        let primary_tool_calls = primary.tool_calls;
        let primary_finish_reason = primary.finish_reason;
        let primary_metrics = primary.metrics;

        let mut primary_response = ModelResponse {
            model_name: self.config.primary_model.clone(),
            provider_name: "primary".to_string(),
            content: primary_content.clone(),
            reasoning: if primary_reasoning.is_empty() {
                None
            } else {
                Some(primary_reasoning.clone())
            },
            tool_calls: primary_tool_calls.clone(),
            metrics: primary_metrics.clone(),
            finish_reason: primary_finish_reason.clone(),
        };

        let _ = tx.send(HarnessEvent::AssistantComplete {
            content: primary_content.clone(),
            reasoning: primary_response.reasoning.clone(),
            tool_calls: primary_tool_calls.clone(),
            metrics: primary_metrics.clone(),
            finish_reason: primary_finish_reason.clone(),
        });

        // Handle tool calls if present
        let mut tool_results = Vec::new();
        let mut had_tool_calls = false;
        let mut final_content = primary_content.clone();
        let mut final_finish_reason = primary_finish_reason.clone();

        if !primary_tool_calls.is_empty() {
            had_tool_calls = true;

            let mut loop_count = 0;
            let mut current_messages = messages.clone();
            let mut current_tool_calls = primary_tool_calls.clone();

            // Add the assistant message with tool_calls
            current_messages.push(Message {
                role: "assistant".to_string(),
                content: primary_content.clone(),
                images: None,
                tool_call_id: None,
                tool_calls: Some(current_tool_calls.clone()),
                reasoning_content: primary_response.reasoning.clone(),
            });

            while loop_count < self.config.max_tool_loops {
                loop_count += 1;
                self.state.tool_rounds_last_turn = loop_count;

                // Execute all tool calls in this response
                let mut batch_results = Vec::new();
                for tool_call in &current_tool_calls {
                    let result = self.execute_tool_call(tool_call).await?;
                    let _ = tx.send(HarnessEvent::ToolResult {
                        tool_call_id: result.tool_call_id.clone(),
                        name: result.tool_name.clone(),
                        args: result.args.clone(),
                        result: result.result.clone(),
                        success: result.success,
                    });
                    batch_results.push(result);
                }

                // Add tool results to messages
                for result in &batch_results {
                    current_messages.push(Message {
                        role: "tool".to_string(),
                        content: result.result.clone(),
                        images: None,
                        tool_call_id: Some(result.tool_call_id.clone()),
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }

                tool_results.extend(batch_results);

                // Re-query the model with tool results. If the model returns an
                // empty response (no content, no tool calls), re-prompt once with a
                // nudge — silently ending the turn on an empty follow-up makes the
                // TUI look like it died mid-task.
                let mut empty_retry_used = false;
                let (follow_content, follow_reasoning, follow_finish, follow_tool_calls) = loop {
                    let follow_up_request = ChatRequest {
                        model: self.config.primary_model.clone(),
                        messages: current_messages.clone(),
                        stream: true,
                        max_tokens: None,
                        temperature: None,
                        tools: Some(tools.clone()),
                        reasoning_effort: self.reasoning_effort(),
                    };

                    let follow = match self
                        .collect_streaming_request(
                            follow_up_request,
                            &tx,
                            deadline,
                            self.config.headless_mode,
                        )
                        .await
                    {
                        Ok(follow) => follow,
                        Err(error) => {
                            // The tools ran. Keep what they did, so that a
                            // retry goes on from there.
                            self.state.messages = current_messages;
                            return Err(error);
                        }
                    };
                    let follow_content = follow.content;
                    let follow_reasoning = follow.reasoning;
                    let follow_tool_calls = follow.tool_calls;
                    let follow_finish = follow.finish_reason;

                    if !follow_tool_calls.is_empty()
                        || !follow_content.trim().is_empty()
                        || empty_retry_used
                    {
                        break (
                            follow_content,
                            follow_reasoning,
                            follow_finish,
                            follow_tool_calls,
                        );
                    }

                    empty_retry_used = true;
                    crate::debug_log(
                        "harness: empty follow-up after tool execution; re-prompting once",
                    );
                    let _ = tx.send(HarnessEvent::SystemMessage(
                        "⚠️ Model returned empty follow-up after tool execution. Re-prompting..."
                            .to_string(),
                    ));
                    current_messages.push(Message {
                        role: "user".to_string(),
                        content: "Your previous response was empty. Using the tool results already provided above, write a complete response explaining what was found, what it means, and the next step. Do not skip this.".to_string(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                };

                final_content = follow_content.clone();
                if follow_finish.is_some() {
                    final_finish_reason = follow_finish;
                }
                let final_reasoning = if follow_reasoning.is_empty() {
                    None
                } else {
                    Some(follow_reasoning.clone())
                };

                // Skip pushing an empty assistant message with no tool calls —
                // empty-string content in history can make providers 400 the next turn.
                if !follow_content.trim().is_empty() || !follow_tool_calls.is_empty() {
                    current_messages.push(Message {
                        role: "assistant".to_string(),
                        content: follow_content.clone(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: if follow_tool_calls.is_empty() {
                            None
                        } else {
                            Some(follow_tool_calls.clone())
                        },
                        reasoning_content: final_reasoning.clone(),
                    });
                }

                if follow_tool_calls.is_empty() {
                    break;
                }

                current_tool_calls = follow_tool_calls;
            }

            if close_unanswered_tool_calls(&mut current_messages, self.config.max_tool_loops) {
                // Whatever the provider said (a stream that ends without a
                // reason is read as "stop"), a turn cut off with tool calls
                // waiting has not stopped: a caller that takes "stop" for
                // "the task is done" would report success.
                final_finish_reason = Some("tool_calls".to_string());
            }
            messages = current_messages;
        } else {
            messages.push(Message {
                role: "assistant".to_string(),
                content: primary_content.clone(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: primary_response.reasoning.clone(),
            });
        }

        primary_response.finish_reason = final_finish_reason;
        let _ = tx.send(HarnessEvent::FollowUp(final_content.clone()));

        // Save to memory
        if persist
            && let Err(error) = self.save_turn_to_memory(user_message, &messages, &tool_results)
        {
            // The turn is done; failing it now would have it run again.
            tracing::warn!("could not save the turn to memory: {error:#}");
        }

        // Update state
        self.state.messages = messages;
        self.state.tool_results_history.extend(tool_results.clone());

        // Query secondary models if enabled
        let secondary = if self.config.multi_model_enabled {
            let _ = tx.send(HarnessEvent::SystemMessage(
                "Querying secondary models...".to_string(),
            ));
            self.query_secondary_models_streaming(user_message, &tx)
                .await?
        } else {
            Vec::new()
        };

        // Calculate totals
        let total_tokens = primary_metrics.tokens_generated as u64;
        let total_cost = 0.0;

        self.state.total_tokens += total_tokens;
        self.state.total_cost_usd += total_cost;

        let _ = tx.send(HarnessEvent::Done);

        Ok(HarnessResponse {
            primary: primary_response,
            secondary,
            tool_results,
            had_tool_calls,
            total_tokens,
            total_cost_usd: total_cost,
        })
    }

    /// Build the conversation messages for this turn, including system prompt,
    /// memory context, and skills.
    fn build_conversation_messages(&self, user_message: &str) -> Result<Vec<Message>> {
        let mut messages = Vec::new();

        // 1. System prompt with soul + skills
        let system_prompt = self.build_system_prompt(user_message)?;
        messages.push(Message {
            role: "system".to_string(),
            content: system_prompt,
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });

        // 2. Memory context injection
        let relevant_messages = self.get_relevant_memory(user_message)?;
        for msg in relevant_messages {
            // Sanitize roles: a remembered "tool"/"function" message injected
            // without its original tool_call_id makes strict APIs (Kimi,
            // OpenAI) reject the whole request with 400 "tool_call_id is not
            // found". Skip tool-role rows outright; coerce anything that is
            // not user/assistant/system to "user".
            // Remembered "system" rows (TUI notices, agent run markers) must
            // NOT ride in as system messages: strict templates (stock Qwen3 /
            // llama.cpp minijinja) reject any system message that is not
            // messages[0]. Coerce them to user-role context instead.
            let role = match msg.role.as_str() {
                "tool" | "function" => continue,
                "user" | "assistant" => msg.role,
                _ => "user".to_string(),
            };
            messages.push(Message {
                role,
                content: msg.content,
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
        }

        // 3. Current conversation history from state.
        // Skip stale system-role history entries (e.g. the TUI's own system
        // prompt at model_messages[0]): the fresh system prompt built in
        // step 1 supersedes them, and strict chat templates (stock Qwen3 /
        // llama.cpp minijinja) reject any system message that is not
        // messages[0] with "System message must be at the beginning."
        for msg in &self.state.messages {
            if msg.role == "system" {
                continue;
            }
            messages.push(msg.clone());
        }

        // 4. Current user message
        messages.push(Message {
            role: "user".to_string(),
            content: user_message.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });

        Ok(messages)
    }

    /// Build the system prompt including agent soul and triggered skills.
    fn build_system_prompt(&self, user_message: &str) -> Result<String> {
        let mut prompt = if self.config.headless_mode {
            HEADLESS_CODING_PROMPT.to_string()
        } else {
            let soul = crate::agent::soul::load_soul_from_config(&self.app_config);
            crate::agent::persona::selected_persona_prompt(&self.app_config)
                .unwrap_or_else(|| soul.system_prompt())
        };

        // Add tool instructions
        prompt.push_str("\n\n## AVAILABLE TOOLS\n");
        prompt.push_str(
            "You have access to tools. When you need to use a tool, respond with a tool call. ",
        );
        prompt.push_str("The system will execute the tool and return the result to you. ");
        prompt.push_str("You can then use that result to formulate your final response.\n");

        if !self.config.headless_mode {
            // Add triggered skills
            if self.config.skills_enabled
                && let Some(ref registry) = self.skill_registry
            {
                let triggered = registry.find_triggered(user_message);
                if !triggered.is_empty() {
                    let skills_prompt = format_skills_prompt(&triggered);
                    prompt.push_str(&skills_prompt);
                }
            }

            // Add memory context hint
            prompt.push_str("\n\n## MEMORY\n");
            prompt.push_str("You have access to persistent memory across sessions. ");
            prompt
                .push_str("Previous relevant context has been injected into this conversation.\n");
        }

        Ok(prompt)
    }

    /// Get relevant past messages from memory for context injection.
    fn get_relevant_memory(&self, query: &str) -> Result<Vec<MemoryMessage>> {
        let limit = self.config.memory_context_limit;
        if limit == 0 {
            return Ok(Vec::new());
        }

        // Only messages that are about the same thing, and none from this
        // conversation: its history is in the request already.
        let recalled = self.memory.recall(query, limit, Some(&self.session_id))?;
        Ok(recalled
            .into_iter()
            .map(|(mut message, _score)| {
                // An old answer can be a whole file; a part of it is enough
                // to say what was done.
                if message.content.len() > MAX_RECALLED_BYTES {
                    message.content = format!(
                        "{}\n[... earlier message shortened]",
                        crate::utils::truncate_str(&message.content, MAX_RECALLED_BYTES)
                    );
                }
                message
            })
            .collect())
    }

    /// Query the primary model and parse the response.
    async fn query_primary(&self, request: ChatRequest) -> Result<ModelResponse> {
        let start = Instant::now();

        let response = self.primary_provider.chat(request).await?;
        let choice = response
            .choices
            .first()
            .context("No response from primary model")?;

        let metrics = StreamMetrics {
            first_token_latency_ms: start.elapsed().as_millis() as u64,
            total_latency_ms: start.elapsed().as_millis() as u64,
            tokens_generated: response
                .usage
                .as_ref()
                .map(|u| u.completion_tokens)
                .unwrap_or(0),
            cached: false,
        };

        // Extract reasoning content if present
        let reasoning = choice.message.reasoning_content.clone();

        // Extract tool calls
        let tool_calls = choice.message.tool_calls.clone().unwrap_or_default();

        Ok(ModelResponse {
            model_name: self.config.primary_model.clone(),
            provider_name: "primary".to_string(),
            content: choice.message.content.clone(),
            reasoning,
            tool_calls,
            metrics,
            finish_reason: choice.finish_reason.clone(),
        })
    }

    /// Query secondary models in parallel for multi-model comparison.
    async fn query_secondary_models(&self, user_message: &str) -> Result<Vec<ModelResponse>> {
        let mut tasks = Vec::new();

        for (model_name, provider) in &self.secondary_providers {
            let msg = user_message.to_string();
            let model = model_name.clone();
            let prov = provider.clone();

            let task = tokio::spawn(async move {
                let request =
                    ChatRequest::new(model.clone(), vec![Message::text("user", msg)], false);

                let start = Instant::now();
                match prov.chat(request).await {
                    Ok(response) => {
                        let choice = response.choices.first()?;
                        Some(ModelResponse {
                            model_name: model,
                            provider_name: "secondary".to_string(),
                            content: choice.message.content.clone(),
                            reasoning: choice.message.reasoning_content.clone(),
                            tool_calls: choice.message.tool_calls.clone().unwrap_or_default(),
                            metrics: StreamMetrics {
                                first_token_latency_ms: start.elapsed().as_millis() as u64,
                                total_latency_ms: start.elapsed().as_millis() as u64,
                                tokens_generated: response
                                    .usage
                                    .as_ref()
                                    .map(|u| u.completion_tokens)
                                    .unwrap_or(0),
                                cached: false,
                            },
                            finish_reason: choice.finish_reason.clone(),
                        })
                    }
                    Err(_) => None,
                }
            });

            tasks.push(task);
        }

        let mut responses = Vec::new();
        for task in tasks {
            if let Ok(Some(response)) = task.await {
                responses.push(response);
            }
        }

        Ok(responses)
    }

    /// Query secondary models in parallel and emit streaming events.
    async fn query_secondary_models_streaming(
        &self,
        user_message: &str,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
    ) -> Result<Vec<ModelResponse>> {
        let mut responses = Vec::new();

        for (model_name, provider) in &self.secondary_providers {
            let model = model_name.clone();
            let prov = provider.clone();
            let msg = user_message.to_string();
            let tx = tx.clone();

            let task = tokio::spawn(async move {
                let request =
                    ChatRequest::new(model.clone(), vec![Message::text("user", msg)], false);

                let start = Instant::now();
                match prov.chat(request).await {
                    Ok(response) => {
                        let choice = response.choices.first()?;
                        let metrics = StreamMetrics {
                            first_token_latency_ms: start.elapsed().as_millis() as u64,
                            total_latency_ms: start.elapsed().as_millis() as u64,
                            tokens_generated: response
                                .usage
                                .as_ref()
                                .map(|u| u.completion_tokens)
                                .unwrap_or(0),
                            cached: false,
                        };
                        let resp = ModelResponse {
                            model_name: model.clone(),
                            provider_name: "secondary".to_string(),
                            content: choice.message.content.clone(),
                            reasoning: choice.message.reasoning_content.clone(),
                            tool_calls: choice.message.tool_calls.clone().unwrap_or_default(),
                            metrics: metrics.clone(),
                            finish_reason: choice.finish_reason.clone(),
                        };
                        let _ = tx.send(HarnessEvent::MultiModelResponse {
                            name: model,
                            content: choice.message.content.clone(),
                            metrics,
                        });
                        Some(resp)
                    }
                    Err(_) => None,
                }
            });

            if let Ok(Some(response)) = task.await {
                responses.push(response);
            }
        }

        Ok(responses)
    }

    /// Execute a single tool call with security gating.
    /// Write an audit row to the in-memory ring and to `memory.db`.
    fn audit_and_persist(
        &self,
        tool: &str,
        args: &str,
        approved: bool,
        risk: crate::security::RiskLevel,
        reason: &str,
    ) {
        self.security_engine
            .audit(tool, args, approved, risk.clone(), reason);
        let row = AuditRecord {
            id: 0,
            session_id: Some(self.session_id.clone()),
            timestamp: Utc::now(),
            action: "tool_execution".to_string(),
            tool: tool.to_string(),
            args: args.to_string(),
            approved,
            risk_level: format!("{risk:?}").to_lowercase(),
            reason: reason.to_string(),
        };
        if let Err(e) = self.memory.save_audit_record(&row) {
            tracing::warn!("failed to persist audit row: {e}");
        }
    }

    async fn execute_tool_call(&self, tool_call: &ToolCallRequest) -> Result<ToolExecutionResult> {
        let start = Instant::now();
        let tool_name = &tool_call.function.name;
        let args = &tool_call.function.arguments;

        // Arguments that open a JSON object but do not parse were cut off
        // (output limit, dropped connection). Running them would write a
        // truncated file or a half command, so hand the problem back.
        if args.trim_start().starts_with('{')
            && serde_json::from_str::<serde_json::Value>(args).is_err()
        {
            return Ok(ToolExecutionResult {
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_name.clone(),
                args: args.clone(),
                result: "Not run: the arguments are not complete JSON, so the call was cut off \
                         before it finished. Send it again; for a large file, write it in smaller parts."
                    .to_string(),
                success: false,
                execution_time_ms: start.elapsed().as_millis() as u64,
            });
        }

        // Security check
        match self.security_engine.check_tool_call(tool_name, args) {
            SecurityDecision::Allow => {}
            SecurityDecision::RequireApproval { reason, risk_level } => {
                if let Some(gate) = self.approval_gate.clone() {
                    // M3 serve approval flow: a human is reachable over WS.
                    // The gate blocks until approve/reject (or timeout deny),
                    // then we either execute or deny — the L4 assessment is
                    // never silently overridden.
                    let approved = gate(ApprovalRequest {
                        tool_name: tool_name.clone(),
                        args: args.clone(),
                        risk: risk_level.clone(),
                        reason: reason.clone(),
                    })
                    .await;
                    if !approved {
                        self.audit_and_persist(
                            tool_name,
                            args,
                            false,
                            risk_level.clone(),
                            &format!("{} (human decision: denied)", reason),
                        );
                        return Ok(ToolExecutionResult {
                            tool_call_id: tool_call.id.clone(),
                            tool_name: tool_name.clone(),
                            args: args.clone(),
                            result: format!("Approval denied: {} (risk: {:?})", reason, risk_level),
                            success: false,
                            execution_time_ms: start.elapsed().as_millis() as u64,
                        });
                    }
                    // A gate's `true` approves this call only. The interface
                    // owns standing "always" approvals because it alone knows
                    // whether the answer was "yes" or "always". Do not turn a
                    // one-time yes into session-wide access to outside paths.
                } else {
                    // Nobody can answer: refuse. Unattended modes lower what
                    // needs approval through the security engine (yolo,
                    // autonomous); they never run a call it still flags.
                    self.audit_and_persist(
                        tool_name,
                        args,
                        false,
                        risk_level.clone(),
                        &format!("{} (no approver attached: not run)", reason),
                    );
                    return Ok(ToolExecutionResult {
                        tool_call_id: tool_call.id.clone(),
                        tool_name: tool_name.clone(),
                        args: args.clone(),
                        result: format!(
                            "Approval required: {} (risk: {:?}). The call was not run; \
                             ask the user to run it themselves or approve it from a client \
                             with an approval prompt.",
                            reason, risk_level
                        ),
                        success: false,
                        execution_time_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
            SecurityDecision::Deny { reason } => {
                self.audit_and_persist(
                    tool_name,
                    args,
                    false,
                    crate::security::RiskLevel::Critical,
                    &reason,
                );
                return Ok(ToolExecutionResult {
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    result: format!("Security denied: {}", reason),
                    success: false,
                    execution_time_ms: start.elapsed().as_millis() as u64,
                });
            }
        }

        // Execute (`execute_tool` normalizes the arguments, once: doing it
        // here as well would decode a nested JSON string that the check above
        // never looked at) — inside spawn_blocking with a hard timeout so a stuck tool (e.g. a terminal command waiting on stdin)
        // can never wedge the whole turn forever. Timeout comes from
        // [autonomy] tool_timeout_secs; 0 = no limit (fully autonomous).
        let run_args = args.clone();
        let tool_timeout_secs = self.app_config.autonomy.tool_timeout_secs;
        let tool_name_owned = tool_name.clone();
        // Without an owner of its own a call could not be stopped below.
        let process_owner = self
            .config
            .process_owner
            .unwrap_or_else(crate::process::new_owner);
        let exec_handle = tokio::task::spawn_blocking(move || {
            crate::process::with_owner(process_owner, || execute_tool(&tool_name_owned, &run_args))
        });
        let exec_result = if tool_timeout_secs == 0 {
            exec_handle
                .await
                .unwrap_or_else(|e| Some(Err(anyhow::anyhow!("Tool task panicked: {}", e))))
        } else {
            match tokio::time::timeout(
                std::time::Duration::from_secs(tool_timeout_secs),
                exec_handle,
            )
            .await
            {
                Ok(join_result) => join_result
                    .unwrap_or_else(|e| Some(Err(anyhow::anyhow!("Tool task panicked: {}", e)))),
                Err(_) => {
                    crate::process::kill_owner(process_owner);
                    Some(Err(anyhow::anyhow!(
                        "Tool '{}' timed out after {}s",
                        tool_name,
                        tool_timeout_secs
                    )))
                }
            }
        };
        let result = match exec_result {
            Some(Ok(output)) => {
                let sanitized = self.security_engine.sanitize_output(tool_name, &output);
                // Tools report usage/parse failures as Ok(String) — detect them
                // so the DB and analytics record the real outcome.
                let ok = !crate::tools::tool_output_indicates_failure(&sanitized);
                self.audit_and_persist(
                    tool_name,
                    args,
                    ok,
                    if ok {
                        crate::security::RiskLevel::Low
                    } else {
                        crate::security::RiskLevel::Medium
                    },
                    if ok {
                        "approved"
                    } else {
                        "tool-reported-failure"
                    },
                );
                ToolExecutionResult {
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    result: sanitized,
                    success: ok,
                    execution_time_ms: start.elapsed().as_millis() as u64,
                }
            }
            Some(Err(e)) => {
                self.audit_and_persist(
                    tool_name,
                    args,
                    false,
                    crate::security::RiskLevel::High,
                    &e.to_string(),
                );
                ToolExecutionResult {
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    result: e.to_string(),
                    success: false,
                    execution_time_ms: start.elapsed().as_millis() as u64,
                }
            }
            None => ToolExecutionResult {
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_name.clone(),
                args: args.clone(),
                result: format!("Unknown tool: {}", tool_name),
                success: false,
                execution_time_ms: start.elapsed().as_millis() as u64,
            },
        };

        Ok(result)
    }

    /// Save the current turn to memory.
    /// The `messages` slice already includes the user message and all assistant/tool messages.
    fn save_turn_to_memory(
        &self,
        user_message: &str,
        messages: &[Message],
        tool_results: &[ToolExecutionResult],
    ) -> Result<()> {
        let first_new_message = messages
            .iter()
            .rposition(|message| message.role == "user" && message.content == user_message)
            .unwrap_or(0);
        // Save all messages from this turn (user + assistant + tool).
        for msg in &messages[first_new_message..] {
            if msg.role == "user" || msg.role == "assistant" || msg.role == "tool" {
                let memory_msg = MemoryMessage {
                    id: Uuid::new_v4().to_string(),
                    session_id: self.session_id.clone(),
                    role: msg.role.clone(),
                    content: msg.content.clone(),
                    created_at: Utc::now(),
                    tokens_used: None,
                };
                self.memory.save_message(&memory_msg)?;
            }
        }

        // Save tool calls
        for result in tool_results {
            let tool_call = MemoryToolCall {
                // A row key. The provider's id is not unique: some start over
                // in every conversation.
                id: Uuid::new_v4().to_string(),
                session_id: self.session_id.clone(),
                tool_name: result.tool_name.clone(),
                args: result.args.clone(),
                result: result.result.clone(),
                success: result.success,
                created_at: Utc::now(),
            };
            self.memory.save_tool_call(&tool_call)?;
        }

        Ok(())
    }

    /// Get the current harness state.
    /// Change how many tool rounds a turn may take, from the next turn on.
    pub fn set_max_tool_loops(&mut self, limit: usize) {
        self.config.max_tool_loops = limit;
    }

    pub fn state(&self) -> &HarnessState {
        &self.state
    }

    /// Get mutable access to the harness state.
    pub fn state_mut(&mut self) -> &mut HarnessState {
        &mut self.state
    }

    /// Get the session ID.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_calls_left_open_at_the_loop_limit_get_an_answer() {
        let call = |id: &str| crate::providers::ToolCallRequest {
            id: id.to_string(),
            r#type: "function".to_string(),
            function: crate::providers::ToolCallFunction {
                name: "fs".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let mut messages = vec![Message {
            role: "assistant".to_string(),
            content: String::new(),
            images: None,
            tool_call_id: None,
            tool_calls: Some(vec![call("one"), call("two")]),
            reasoning_content: None,
        }];
        assert!(close_unanswered_tool_calls(&mut messages, 10));
        // Every provider rejects a history where a tool call has no result.
        let answered: Vec<_> = messages[1..]
            .iter()
            .map(|m| (m.role.as_str(), m.tool_call_id.clone().unwrap_or_default()))
            .collect();
        assert_eq!(
            answered,
            [("tool", "one".to_string()), ("tool", "two".to_string())]
        );

        // Nothing to close: the history is left alone.
        let before = messages.len();
        assert!(!close_unanswered_tool_calls(&mut messages, 10));
        assert_eq!(messages.len(), before);
    }

    #[test]
    fn test_harness_config_default() {
        let config = HarnessConfig::default();
        assert_eq!(config.max_tool_loops, 10);
        assert!(!config.multi_model_enabled);
        assert_eq!(config.memory_context_limit, 5);
        assert!(config.skills_enabled);
    }

    #[test]
    fn stall_backoff_is_exponential_capped_and_deadline_bounded() {
        let base = Duration::from_secs(2);
        assert_eq!(
            stall_backoff(1, base, Duration::ZERO, None),
            Duration::from_secs(2)
        );
        assert_eq!(
            stall_backoff(2, base, Duration::ZERO, None),
            Duration::from_secs(4)
        );
        assert_eq!(
            stall_backoff(3, base, Duration::ZERO, None),
            Duration::from_secs(8)
        );
        assert_eq!(
            stall_backoff(u32::MAX, base, Duration::from_millis(250), None),
            Duration::from_secs(8)
        );
        assert_eq!(
            stall_backoff(
                2,
                base,
                Duration::from_millis(200),
                Some(Duration::from_millis(900))
            ),
            Duration::from_millis(900)
        );
        assert_eq!(
            stall_backoff(1, base, Duration::ZERO, Some(Duration::ZERO)),
            Duration::ZERO
        );
    }

    #[test]
    fn test_harness_state_new() {
        let state = HarnessState::new("test-session".to_string());
        assert_eq!(state.session_id, "test-session");
        assert!(state.messages.is_empty());
        assert_eq!(state.turn_count, 0);
        assert_eq!(state.total_tokens, 0);
    }

    #[test]
    fn test_model_response_creation() {
        let response = ModelResponse {
            model_name: "test-model".to_string(),
            provider_name: "test".to_string(),
            content: "Hello".to_string(),
            reasoning: None,
            tool_calls: Vec::new(),
            metrics: StreamMetrics {
                first_token_latency_ms: 100,
                total_latency_ms: 500,
                tokens_generated: 10,
                cached: false,
            },
            finish_reason: Some("stop".to_string()),
        };
        assert_eq!(response.content, "Hello");
        assert!(response.tool_calls.is_empty());
    }

    #[test]
    fn test_tool_execution_result() {
        let result = ToolExecutionResult {
            tool_call_id: "call_123".to_string(),
            tool_name: "terminal".to_string(),
            args: "ls".to_string(),
            result: "file1.txt\nfile2.txt".to_string(),
            success: true,
            execution_time_ms: 50,
        };
        assert!(result.success);
        assert_eq!(result.tool_name, "terminal");
    }

    #[test]
    fn test_harness_response_creation() {
        let response = HarnessResponse {
            primary: ModelResponse {
                model_name: "primary".to_string(),
                provider_name: "test".to_string(),
                content: "Done".to_string(),
                reasoning: None,
                tool_calls: Vec::new(),
                metrics: StreamMetrics {
                    first_token_latency_ms: 0,
                    total_latency_ms: 0,
                    tokens_generated: 0,
                    cached: false,
                },
                finish_reason: None,
            },
            secondary: Vec::new(),
            tool_results: Vec::new(),
            had_tool_calls: false,
            total_tokens: 0,
            total_cost_usd: 0.0,
        };
        assert!(!response.had_tool_calls);
        assert_eq!(response.primary.content, "Done");
    }

    /// Build a bare engine (no provider reachable) for gate tests. The tool
    /// calls used below are chosen so the security engine's default config
    /// (auto-approve up to High) returns RequireApproval only for Critical
    /// risk, which is what the approval gate intercepts.
    fn gate_test_engine() -> HarnessEngine {
        let db = std::env::temp_dir()
            .join(format!("openshield-gate-test-{}", Uuid::new_v4()))
            .join("memory.db");
        let memory = MemoryStore::new(&db).expect("temp memory store");
        let security = SecurityEngine::new(crate::security::SecurityConfig::default())
            .expect("security engine");
        HarnessEngine {
            config: HarnessConfig::default(),
            app_config: Config::default(),
            memory,
            primary_provider: crate::providers::Provider::new(
                "test".to_string(),
                "http://127.0.0.1:1".to_string(),
                "test".to_string(),
                crate::config::ProviderKind::OpenAiCompatible,
                std::collections::HashMap::new(),
            ),
            secondary_providers: Vec::new(),
            security_engine: security,
            skill_registry: None,
            state: HarnessState::new("gate-test".to_string()),
            session_id: "gate-test".to_string(),
            approval_gate: None,
        }
    }

    fn critical_tool_call(args: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: "call-1".to_string(),
            r#type: "function".to_string(),
            function: crate::providers::ToolCallFunction {
                name: "terminal".to_string(),
                arguments: format!(r#"{{"command":{}}}"#, serde_json::to_string(args).unwrap()),
            },
        }
    }

    #[tokio::test]
    async fn test_approval_gate_denies_without_executing() {
        let mut engine = gate_test_engine();
        // "rm -rf" is Critical risk → RequireApproval. A rejecting gate must
        // stop the call BEFORE it reaches the terminal tool.
        let gate: ApprovalGate = std::sync::Arc::new(|_req| Box::pin(async { false }));
        engine.set_approval_gate(Some(gate));

        let result = engine
            .execute_tool_call(&critical_tool_call(
                "rm -rf /tmp/openshield-gate-test-never",
            ))
            .await
            .expect("tool call result");
        assert!(!result.success);
        assert!(
            result.result.contains("Approval denied"),
            "unexpected result: {}",
            result.result
        );
    }

    #[tokio::test]
    async fn test_approval_gate_approve_resumes_execution() {
        let mut engine = gate_test_engine();
        // An approving gate lets the held call proceed: the tool actually
        // executes ("mkfs" trips the Critical pattern; `echo` is harmless).
        let gate: ApprovalGate = std::sync::Arc::new(|_req| Box::pin(async { true }));
        engine.set_approval_gate(Some(gate));

        let result = engine
            .execute_tool_call(&critical_tool_call("echo mkfs ok"))
            .await
            .expect("tool call result");
        assert!(
            result.success,
            "approved call must resume and execute: {}",
            result.result
        );
    }

    #[tokio::test]
    async fn test_no_gate_refuses_calls_that_need_approval() {
        let engine = gate_test_engine();
        // No gate installed: the call is refused with "Approval required"
        // and never executes.
        let result = engine
            .execute_tool_call(&critical_tool_call(
                "rm -rf /tmp/openshield-gate-test-never",
            ))
            .await
            .expect("tool call result");
        assert!(!result.success);
        assert!(result.result.contains("Approval required"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn json_inside_the_arguments_is_not_unpacked_a_second_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kept = dir.path().join("kept");
        std::fs::create_dir(&kept).expect("mkdir");
        let engine = gate_test_engine();
        // Decoded once this is a harmless word for the shell, decoded twice
        // it is a delete.
        let inner = format!(r#"{{"command":"r\u006d -r {}"}}"#, kept.display());
        let call = critical_tool_call(&inner);
        let result = engine.execute_tool_call(&call).await.expect("result");
        assert!(kept.exists(), "ran what was not judged: {}", result.result);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_command_is_stopped_without_a_configured_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("marker");
        let mut engine = gate_test_engine();
        assert!(engine.config.process_owner.is_none());
        engine.app_config.autonomy.tool_timeout_secs = 1;
        let call = critical_tool_call(&format!("sleep 3; touch {}", marker.display()));
        let result = engine.execute_tool_call(&call).await.expect("result");
        assert!(result.result.contains("timed out"), "{}", result.result);
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
        assert!(!marker.exists(), "the command went on after its time limit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_time_approval_does_not_session_approve_external_paths() {
        let workspace = tempfile::tempdir().expect("workspace");
        // `/tmp` is always allowed by the sandbox; `/var/tmp` is a separate,
        // harmless outside fixture that this test owns.
        let outside = tempfile::tempdir_in("/var/tmp").expect("outside fixture");
        let fixture = outside.path().join("fixture.txt");
        std::fs::write(&fixture, "harmless test data").expect("fixture");

        let security = crate::security::SecurityConfig {
            working_directory: Some(workspace.path().to_path_buf()),
            ..Default::default()
        };
        let mut engine = gate_test_engine();
        engine.security_engine = SecurityEngine::new(security).expect("security engine");

        let answers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let answered = answers.clone();
        let gate: ApprovalGate = std::sync::Arc::new(move |_req| {
            let number = answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Box::pin(async move { number == 1 })
        });
        engine.set_approval_gate(Some(gate));

        let call = ToolCallRequest {
            id: "call-1".to_string(),
            r#type: "function".to_string(),
            function: crate::providers::ToolCallFunction {
                name: "fs".to_string(),
                arguments: serde_json::json!({
                    "operation": "read",
                    "path": fixture,
                })
                .to_string(),
            },
        };
        let first = engine.execute_tool_call(&call).await.expect("first call");
        assert!(
            first.success,
            "first call was not approved: {}",
            first.result
        );

        // The gate says yes only once. A second call must reach it and be
        // denied, not inherit a session-wide path approval from the first.
        let second = engine.execute_tool_call(&call).await.expect("second call");
        assert!(!second.success, "second call ran without another yes");
        assert!(
            second.result.contains("Approval denied"),
            "{}",
            second.result
        );
        assert_eq!(answers.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
