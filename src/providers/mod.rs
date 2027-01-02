mod anthropic;
pub mod codex_auth;
pub mod xai_auth;

use anyhow::{Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::cache::{ResponseCache, compute_cache_key};
use crate::config::ProviderKind;

/// Global counter for total tokens spent across all providers (session-wide).
static TOTAL_TOKENS_SPENT: AtomicU64 = AtomicU64::new(0);
static TOTAL_PROMPT_TOKENS: AtomicU64 = AtomicU64::new(0);
static TOTAL_COMPLETION_TOKENS: AtomicU64 = AtomicU64::new(0);
static TOTAL_REASONING_TOKENS: AtomicU64 = AtomicU64::new(0);
static TOTAL_CACHED_TOKENS: AtomicU64 = AtomicU64::new(0);
static TOTAL_ESTIMATED_COST_USD: AtomicU64 = AtomicU64::new(0);

/// Per-request cost tracking info.
#[derive(Debug, Clone)]
pub struct CostInfo {
    #[allow(dead_code)]
    pub prompt_tokens: u32,
    #[allow(dead_code)]
    pub completion_tokens: u32,
    pub total_tokens: u32,
    /// Reasoning tokens reported by the provider, when present.
    pub reasoning_tokens: u32,
    /// Cached prompt tokens reported by the provider, when present.
    pub cached_tokens: u32,
    /// Estimated cost in USD (input + output).
    pub estimated_cost_usd: f64,
}

/// Increment global token/cost counters.
pub fn track_usage(cost: &CostInfo) {
    TOTAL_TOKENS_SPENT.fetch_add(cost.total_tokens as u64, Ordering::Relaxed);
    TOTAL_PROMPT_TOKENS.fetch_add(cost.prompt_tokens as u64, Ordering::Relaxed);
    TOTAL_COMPLETION_TOKENS.fetch_add(cost.completion_tokens as u64, Ordering::Relaxed);
    TOTAL_REASONING_TOKENS.fetch_add(cost.reasoning_tokens as u64, Ordering::Relaxed);
    TOTAL_CACHED_TOKENS.fetch_add(cost.cached_tokens as u64, Ordering::Relaxed);
    let cents = (cost.estimated_cost_usd * 1_000_000.0) as u64;
    TOTAL_ESTIMATED_COST_USD.fetch_add(cents, Ordering::Relaxed);
}

/// Split token totals for the current process, used by headless NDJSON.
#[derive(Debug, Clone, Copy)]
pub struct SessionTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
}

impl SessionTokenUsage {
    /// What was added after `earlier` was read.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(earlier.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(earlier.output_tokens),
            reasoning_tokens: self
                .reasoning_tokens
                .saturating_sub(earlier.reasoning_tokens),
            cache_read_tokens: self
                .cache_read_tokens
                .saturating_sub(earlier.cache_read_tokens),
            cost_usd: (self.cost_usd - earlier.cost_usd).max(0.0),
        }
    }
}

/// Input/output tokens and estimated cost accumulated by [`track_usage`].
pub fn session_token_usage() -> SessionTokenUsage {
    SessionTokenUsage {
        input_tokens: TOTAL_PROMPT_TOKENS.load(Ordering::Relaxed),
        output_tokens: TOTAL_COMPLETION_TOKENS.load(Ordering::Relaxed),
        reasoning_tokens: TOTAL_REASONING_TOKENS.load(Ordering::Relaxed),
        cache_read_tokens: TOTAL_CACHED_TOKENS.load(Ordering::Relaxed),
        cost_usd: TOTAL_ESTIMATED_COST_USD.load(Ordering::Relaxed) as f64 / 1_000_000.0,
    }
}

/// Get session-wide totals.
pub fn get_session_usage() -> (u64, f64) {
    let tokens = TOTAL_TOKENS_SPENT.load(Ordering::Relaxed);
    let cost_cents = TOTAL_ESTIMATED_COST_USD.load(Ordering::Relaxed);
    (tokens, cost_cents as f64 / 1_000_000.0)
}

/// Reset session-wide counters.
#[allow(dead_code)]
pub fn reset_session_usage() {
    TOTAL_TOKENS_SPENT.store(0, Ordering::Relaxed);
    TOTAL_PROMPT_TOKENS.store(0, Ordering::Relaxed);
    TOTAL_COMPLETION_TOKENS.store(0, Ordering::Relaxed);
    TOTAL_REASONING_TOKENS.store(0, Ordering::Relaxed);
    TOTAL_CACHED_TOKENS.store(0, Ordering::Relaxed);
    TOTAL_ESTIMATED_COST_USD.store(0, Ordering::Relaxed);
}

/// Estimate cost in USD based on model name and token counts.
fn estimate_cost(model: &str, prompt_tokens: u32, completion_tokens: u32) -> f64 {
    let (input_per_1k, output_per_1k): (f64, f64) = match model {
        m if m.contains("gpt-4o") => (0.0025, 0.01),
        m if m.contains("gpt-4") => (0.03, 0.06),
        m if m.contains("gpt-3.5") || m.contains("gpt-35") => (0.0005, 0.0015),
        m if m.contains("claude-3-opus") => (0.015, 0.075),
        m if m.contains("claude-3-sonnet") => (0.003, 0.015),
        m if m.contains("claude-3-haiku") => (0.00025, 0.00125),
        m if m.contains("claude-sonnet-5") => (0.002, 0.01),
        m if m.contains("claude-opus-5") => (0.004, 0.02),
        m if m.contains("claude") => (0.003, 0.015),
        m if m.contains("gemini-1.5-pro") => (0.00125, 0.005),
        m if m.contains("gemini") => (0.00035, 0.0014),
        m if m.contains("deepseek") => (0.00014, 0.00028),
        m if m.contains("llama") || m.contains("qwen") => (0.0, 0.0),
        _ => (0.001, 0.003),
    };
    let prompt_cost = prompt_tokens as f64 / 1000.0 * input_per_1k;
    let completion_cost = completion_tokens as f64 / 1000.0 * output_per_1k;
    prompt_cost + completion_cost
}

struct StreamUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
    reasoning_tokens: u32,
    cached_tokens: u32,
}

fn json_u32(value: &serde_json::Value, key: &str) -> u32 {
    value.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as u32
}

fn nested_u32(value: &serde_json::Value, parent: &str, key: &str) -> u32 {
    value
        .get(parent)
        .and_then(|d| d.get(key))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32
}

fn usage_object_tokens(usage: &serde_json::Value) -> StreamUsage {
    StreamUsage {
        prompt_tokens: json_u32(usage, "prompt_tokens").max(json_u32(usage, "input_tokens")),
        completion_tokens: json_u32(usage, "completion_tokens")
            .max(json_u32(usage, "output_tokens")),
        total_tokens: json_u32(usage, "total_tokens"),
        reasoning_tokens: nested_u32(usage, "completion_tokens_details", "reasoning_tokens")
            .max(nested_u32(
                usage,
                "output_tokens_details",
                "reasoning_tokens",
            ))
            .max(json_u32(usage, "reasoning_tokens")),
        cached_tokens: nested_u32(usage, "prompt_tokens_details", "cached_tokens")
            .max(nested_u32(usage, "input_tokens_details", "cached_tokens"))
            .max(json_u32(usage, "cache_read_input_tokens"))
            .max(json_u32(usage, "cached_tokens")),
    }
}

fn usage_is_empty(usage: &StreamUsage) -> bool {
    usage.prompt_tokens == 0
        && usage.completion_tokens == 0
        && usage.total_tokens == 0
        && usage.reasoning_tokens == 0
        && usage.cached_tokens == 0
}

fn object_usage(value: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
    value.filter(|v| v.is_object())
}

fn stream_usage_from_event(kind: &ProviderKind, event: &serde_json::Value) -> Option<StreamUsage> {
    let ty = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let usage = match kind {
        ProviderKind::OpenAiCompatible | ProviderKind::XaiOauth => {
            object_usage(event.get("usage"))?
        }
        ProviderKind::Anthropic => {
            if ty == "message_start" {
                let usage = object_usage(event.get("message").and_then(|m| m.get("usage")))?;
                let mut parsed = usage_object_tokens(usage);
                parsed.completion_tokens = 0;
                parsed.reasoning_tokens = 0;
                parsed.total_tokens = parsed.prompt_tokens;
                return if usage_is_empty(&parsed) {
                    None
                } else {
                    Some(parsed)
                };
            } else if ty == "message_delta" {
                let usage = object_usage(event.get("usage"))?;
                let mut parsed = usage_object_tokens(usage);
                parsed.prompt_tokens = 0;
                parsed.cached_tokens = 0;
                parsed.total_tokens = parsed.completion_tokens;
                return if usage_is_empty(&parsed) {
                    None
                } else {
                    Some(parsed)
                };
            } else {
                object_usage(event.get("usage"))?
            }
        }
        ProviderKind::OpenAiCodex => {
            if ty != "response.completed" {
                return None;
            }
            object_usage(
                event
                    .get("response")
                    .and_then(|r| r.get("usage"))
                    .or_else(|| event.get("usage")),
            )?
        }
        ProviderKind::Gemini => return None,
    };
    let parsed = usage_object_tokens(usage);
    if usage_is_empty(&parsed) {
        None
    } else {
        Some(parsed)
    }
}

fn record_stream_usage(model: &str, kind: &ProviderKind, event: &serde_json::Value) {
    let Some(usage) = stream_usage_from_event(kind, event) else {
        return;
    };
    let total = if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.prompt_tokens.saturating_add(usage.completion_tokens)
    };
    track_usage(&CostInfo {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: total,
        reasoning_tokens: usage.reasoning_tokens,
        cached_tokens: usage.cached_tokens,
        estimated_cost_usd: estimate_cost(model, usage.prompt_tokens, usage.completion_tokens),
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamStall {
    pub timeout: Duration,
}

/// A chunk from a streaming response, tagged as reasoning or content.
#[derive(Debug, Clone)]
pub enum StreamChunk {
    /// Reasoning/thinking content (shown in real-time before response).
    Reasoning(String),
    /// Actual response content.
    Content(String),
    /// Tool call from the model (OpenAI function calling format).
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    /// Streaming is complete with a finish reason.
    Finish(String),
    Stalled(StreamStall),
}

/// Text from an OpenAI-style `content` value: a plain string, or an array of
/// content parts (`{"type": "text" | "output_text", "text": "..."}`).
fn openai_text(value: Option<&serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(parts) => {
            let text: String = parts
                .iter()
                .filter_map(|p| match p {
                    serde_json::Value::String(s) => Some(s.as_str()),
                    _ => p.get("text").and_then(|t| t.as_str()),
                })
                .collect();
            if text.is_empty() { None } else { Some(text) }
        }
        _ => None,
    }
}

/// Error message carried in an OpenAI-compatible payload that arrived with a
/// 2xx status, e.g. `{"error": {"message": ...}}` or xAI's
/// `{"code": ..., "error": "..."}`.
fn openai_stream_error(event: &serde_json::Value) -> Option<String> {
    let err = event.get("error").filter(|e| !e.is_null());
    let message = match err {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(e) => e
            .get("message")
            .and_then(|m| m.as_str())
            .map(|m| m.to_string())
            .unwrap_or_else(|| e.to_string()),
        None if event.get("type").and_then(|t| t.as_str()) == Some("error") => event
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown stream error")
            .to_string(),
        None => return None,
    };
    let code = event
        .get("code")
        .or_else(|| err.and_then(|e| e.get("code")))
        .and_then(|c| match c {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    Some(match code {
        Some(code) if !message.contains(&code) => format!("{code}: {message}"),
        _ => message,
    })
}

const MAX_UNPARSED_BODY: usize = 8 * 1024;

fn push_unparsed(buf: &mut String, line: &str) {
    if buf.len() < MAX_UNPARSED_BODY {
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
    }
}

/// Chunks to send when a 2xx OpenAI-compatible response produced no content,
/// reasoning or tool call. `unparsed` is body text that was not an SSE
/// `data:` chunk. A plain JSON completion (the server ignored `stream`) is
/// replayed; an error body, or anything else, becomes a visible
/// `[API error: ...]` so the turn never ends as a silent empty reply.
fn recover_unstreamed_body(unparsed: &str) -> Vec<StreamChunk> {
    let body = unparsed.trim();
    if body.is_empty() {
        crate::debug_log("provider stream ended with no content, reasoning or tool calls");
        return Vec::new();
    }
    crate::debug_log(&format!(
        "provider stream had no SSE output; body: {}",
        crate::utils::truncate_str(body, 500)
    ));
    let mut out = Vec::new();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(err) = openai_stream_error(&json) {
            out.push(StreamChunk::Content(format!("[API error: {}]", err)));
            out.push(StreamChunk::Finish("error".to_string()));
            return out;
        }
        if let Some(message) = json
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
        {
            if let Some(r) = message
                .get("reasoning_content")
                .and_then(|r| r.as_str())
                .filter(|r| !r.is_empty())
            {
                out.push(StreamChunk::Reasoning(r.to_string()));
            }
            if let Some(c) = openai_text(message.get("content")).filter(|c| !c.is_empty()) {
                out.push(StreamChunk::Content(c));
            }
            for tc in message
                .get("tool_calls")
                .and_then(|t| t.as_array())
                .into_iter()
                .flatten()
            {
                let f = tc.get("function");
                let field = |v: Option<&serde_json::Value>| {
                    v.and_then(|x| x.as_str()).unwrap_or_default().to_string()
                };
                out.push(StreamChunk::ToolCall {
                    id: field(tc.get("id")),
                    name: field(f.and_then(|f| f.get("name"))),
                    arguments: field(f.and_then(|f| f.get("arguments"))),
                });
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    out.push(StreamChunk::Content(format!(
        "[API error: unexpected response from provider: {}]",
        crate::utils::truncate_str(body, 300)
    )));
    out.push(StreamChunk::Finish("error".to_string()));
    out
}

/// An `xai_oauth` provider uses a plain API key when one is configured
/// (`api_key = "${XAI_API_KEY}"` that resolved, or a literal key) and falls
/// back to the SuperGrok OAuth token from `openshield auth xai` otherwise.
fn xai_static_key(api_key: &str) -> Option<&str> {
    let key = api_key.trim();
    if key.is_empty() || unresolved_env_placeholder(key).is_some() {
        None
    } else {
        Some(key)
    }
}

/// Which providers do have a key, and how to use one of them.
fn keyed_models_hint(config: &crate::config::Config) -> String {
    let keyed = config.models_with_keys();
    let Some((_, model)) = keyed.first() else {
        return String::new();
    };
    let names: Vec<&str> = keyed.iter().map(|(name, _)| *name).collect();
    let file = crate::paths::config_dir()
        .map(|dir| dir.join("config.toml").display().to_string())
        .unwrap_or_else(|| "config.toml".to_string());
    format!(
        "\nThere is a key for: {}. To use it, set `default_model = \"{model}\"` in {file}, \
         or pass `--model {model}` to `openshield chat`, `agent` or `headless`.",
        names.join(", ")
    )
}

/// If `value` is an unresolved `${VAR}` placeholder, return the variable name.
pub fn unresolved_env_placeholder(value: &str) -> Option<&str> {
    let v = value.trim();
    if v.len() > 3 && v.starts_with("${") && v.ends_with('}') {
        let name = &v[2..v.len() - 1];
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(name);
        }
    }
    None
}

/// Returns true when an API error body indicates the prompt exceeded the
/// model's context window (OpenAI, Anthropic, llama.cpp, Ollama, vLLM, ...).
pub fn is_context_overflow_error(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "exceed_context_size",
        "exceeds the available context size",
        "maximum context length",
        "context window",
        "prompt is too long",
        "too many tokens",
        "exceeds the context",
        "context size exceeded",
        "input is too long",
    ]
    .iter()
    .any(|needle| b.contains(needle))
}

/// Format an HTTP error from a provider into a user-facing message, adding
/// an actionable hint for context-overflow errors.
pub fn format_api_error(status: reqwest::StatusCode, body: &str) -> String {
    if is_context_overflow_error(body) {
        format!(
            "Context window exceeded (API error {}): the prompt is larger than the model's \
             context size. OpenShield's system prompt alone is ~5k tokens. Raise the server's \
             context length (e.g. Ollama `PARAMETER num_ctx 16384`, llama.cpp `-c 16384`) or \
             use a model with a larger context. Server said: {}",
            status,
            body.trim()
        )
    } else {
        format!("API error {}: {}", status, body.trim())
    }
}

/// Seconds from a `Retry-After` header, when the server sent a plain number.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs: u64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

/// Total time allowed for a non-streamed request, and the longest a stream
/// may go without a single byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Finish reason sent when the connection failed before the provider said the
/// reply was complete. Whatever arrived is partial.
pub const FINISH_INTERRUPTED: &str = "interrupted";

/// Accumulated tool call state for streaming fragments.
#[derive(Debug, Clone, Default)]
pub struct AccumulatedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Tool calls being assembled from streamed fragments, kept in the order the
/// model issued them.
#[derive(Debug, Default)]
struct PendingToolCalls {
    /// Slot -> call. Slots are handed out in arrival order.
    calls: std::collections::BTreeMap<u32, AccumulatedToolCall>,
    /// Provider `index` -> the slot its fragments currently go to.
    slots: HashMap<u64, u32>,
    next_slot: u32,
}

impl PendingToolCalls {
    /// Add one `tool_calls[]` delta. Returns true when it carried any text.
    fn push_fragment(&mut self, tc: &serde_json::Value) -> bool {
        let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("");
        let function = tc.get("function");
        let name = function
            .and_then(|f| f.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("");
        let args = function
            .and_then(|f| f.get("arguments"))
            .and_then(|a| a.as_str())
            .unwrap_or("");
        // Providers that omit `index` send one call at a time.
        let index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
        if id.is_empty() && name.is_empty() && args.is_empty() {
            return false;
        }

        let mut slot = self.slots.get(&index).copied();
        // A different id on an index that already holds a call is a new call:
        // some OpenAI-compatible servers send every parallel call as index 0.
        if let Some(current) = slot
            && !id.is_empty()
            && self
                .calls
                .get(&current)
                .is_some_and(|call| !call.id.is_empty() && call.id != id)
        {
            slot = None;
        }
        // Without an id, a name on a call whose arguments are already whole
        // starts the next one, unless a server only repeats the name.
        if let Some(current) = slot
            && id.is_empty()
            && !name.is_empty()
            && self.calls.get(&current).is_some_and(|call| {
                !call.name.is_empty()
                    && (call.name != name || !args.is_empty())
                    && serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .is_ok_and(|v| v.is_object())
            })
        {
            slot = None;
        }
        let slot = slot.unwrap_or_else(|| {
            let slot = self.next_slot;
            self.next_slot += 1;
            self.slots.insert(index, slot);
            slot
        });
        let call = self.calls.entry(slot).or_default();
        // Id and name arrive whole; a server that repeats them on every delta
        // must not get them concatenated.
        if call.id.is_empty() {
            call.id.push_str(id);
        }
        if call.name != name {
            call.name.push_str(name);
        }
        call.arguments.push_str(args);
        true
    }

    /// Hand over the finished calls in order and reset.
    fn drain_chunks(&mut self) -> Vec<StreamChunk> {
        self.slots.clear();
        self.next_slot = 0;
        std::mem::take(&mut self.calls)
            .into_values()
            .map(|call| StreamChunk::ToolCall {
                id: if call.id.is_empty() {
                    format!("call_{}", uuid::Uuid::new_v4().simple())
                } else {
                    call.id
                },
                name: call.name,
                arguments: call.arguments,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// Optional image attachments as base64 data URLs.
    /// When present, the message is sent as multimodal content.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub images: Option<Vec<String>>,
    /// Required for role="tool" messages — matches the id from the assistant's tool_calls.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_call_id: Option<String>,
    /// Required for role="assistant" messages that initiate tool calls.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_calls: Option<Vec<ToolCallRequest>>,
    /// Reasoning/thinking content (Kimi thinking, DeepSeek V4).
    /// Must be echoed back in history for models that require reasoning_content.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reasoning_content: Option<String>,
}

/// A tool call initiated by the assistant (OpenAI function calling format).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub r#type: String,
    pub function: ToolCallFunction,
}

/// Function details within a tool call request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

impl Message {
    #[allow(dead_code)]
    /// Create a simple text message.
    pub fn text(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    /// Create a message with text and an image attachment.
    pub fn with_image(
        role: impl Into<String>,
        content: impl Into<String>,
        image_data_url: impl Into<String>,
    ) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            images: Some(vec![image_data_url.into()]),
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    /// Convert this message to the OpenAI multimodal format.
    /// Returns a JSON value representing the content array.
    pub fn to_openai_content(&self) -> serde_json::Value {
        if let Some(ref images) = self.images {
            let mut parts = vec![json!({"type": "text", "text": self.content})];
            for img in images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": img}
                }));
            }
            json!(parts)
        } else {
            json!(self.content)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Optional tools for function calling (OpenAI-compatible format).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    /// Reasoning depth for models that take it (xAI grok-4.5+:
    /// `low` / `medium` / `high` / `xhigh`). Sent as `reasoning_effort` on
    /// OpenAI-compatible chat completions; `None` leaves the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// OpenAI-compatible tool definition for function calling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub r#type: String,
    pub function: ToolFunction,
}

/// Function definition within a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl ChatRequest {
    pub fn new(model: String, messages: Vec<Message>, stream: bool) -> Self {
        Self {
            model,
            messages,
            stream,
            max_tokens: None,
            temperature: None,
            tools: None,
            reasoning_effort: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub message: Message,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone)]
pub struct StreamMetrics {
    pub first_token_latency_ms: u64,
    pub total_latency_ms: u64,
    pub tokens_generated: u32,
    pub cached: bool,
}

#[derive(Debug, Clone)]
pub struct Provider {
    #[allow(dead_code)]
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub kind: ProviderKind,
    pub headers: HashMap<String, String>,
    client: reqwest::Client,
    cache: Option<ResponseCache>,
}

impl Provider {
    pub fn new(
        name: String,
        base_url: String,
        api_key: String,
        kind: ProviderKind,
        headers: HashMap<String, String>,
    ) -> Self {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(std::time::Duration::from_secs(120))
            .tcp_keepalive(std::time::Duration::from_secs(30))
            // No total timeout on the client: it would cut every stream
            // that runs longer, however lively. Idle connections still end
            // after 300s without a byte, and non-streamed requests set their
            // own total timeout.
            .read_timeout(REQUEST_TIMEOUT)
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            name,
            base_url,
            api_key,
            kind,
            headers,
            client,
            cache: ResponseCache::new().ok(),
        }
    }

    #[allow(dead_code)]
    pub fn new_without_cache(
        name: String,
        base_url: String,
        api_key: String,
        kind: ProviderKind,
        headers: HashMap<String, String>,
    ) -> Self {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(10)
            .pool_idle_timeout(std::time::Duration::from_secs(120))
            .tcp_keepalive(std::time::Duration::from_secs(30))
            // No total timeout on the client: it would cut every stream
            // that runs longer, however lively. Idle connections still end
            // after 300s without a byte, and non-streamed requests set their
            // own total timeout.
            .read_timeout(REQUEST_TIMEOUT)
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            name,
            base_url,
            api_key,
            kind,
            headers,
            client,
            cache: None,
        }
    }

    /// Fail fast when the API key is still an unresolved `${VAR}` placeholder,
    /// instead of sending the literal placeholder to the provider.
    pub fn ensure_api_key_resolved(&self) -> Result<()> {
        if matches!(
            self.kind,
            ProviderKind::OpenAiCompatible | ProviderKind::Gemini | ProviderKind::Anthropic
        ) && let Some(var) = unresolved_env_placeholder(&self.api_key)
        {
            // Not switched to by itself: that would send the prompt to a
            // company the user did not choose for it.
            let others = crate::config::Config::load_or_default()
                .map(|config| keyed_models_hint(&config))
                .unwrap_or_default();
            anyhow::bail!(
                "API key for provider '{}' is not set: environment variable {} is undefined. \
                 Export {} (or set `env_file`), or for local servers such as Ollama set \
                 `api_key` to any non-empty dummy value.{}",
                self.name,
                var,
                var,
                others
            );
        }
        Ok(())
    }

    /// Build the request builder with appropriate auth and headers for this provider kind.
    fn build_request_builder(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let mut builder = self.client.request(method, &url);

        match self.kind {
            ProviderKind::OpenAiCompatible | ProviderKind::Gemini => {
                builder = builder.header("Authorization", format!("Bearer {}", self.api_key));
            }
            ProviderKind::Anthropic => {
                builder = builder.header("x-api-key", &self.api_key);
                builder = builder.header("anthropic-version", "2023-06-01");
            }
            ProviderKind::OpenAiCodex | ProviderKind::XaiOauth => {
                // Auth headers require an async OAuth token refresh —
                // applied by the async call sites via apply_codex_auth()
                // or apply_xai_auth().
            }
        }

        // Add custom headers from config
        for (key, val) in &self.headers {
            builder = builder.header(key, val);
        }

        builder
    }

    /// Endpoint path for chat requests, per provider kind.
    fn chat_path(&self) -> &'static str {
        match self.kind {
            ProviderKind::OpenAiCodex => "/responses",
            // The Messages API. (`/chat/completions` on Anthropic's host is
            // its OpenAI-compatibility endpoint, which takes another body.)
            ProviderKind::Anthropic => "/messages",
            _ => "/chat/completions",
        }
    }

    /// Apply Codex OAuth headers (Bearer token, account id, Responses API
    /// beta headers, session id) after ensuring the token is fresh.
    /// `force_refresh` re-fetches a new token after a 401.
    async fn apply_codex_auth(
        &self,
        builder: reqwest::RequestBuilder,
        force_refresh: bool,
    ) -> Result<reqwest::RequestBuilder> {
        let creds = codex_auth::ensure_fresh(force_refresh).await?;
        Ok(builder
            .header("Authorization", format!("Bearer {}", creds.access_token))
            .header("chatgpt-account-id", &creds.account_id)
            .header("OpenAI-Beta", "responses=experimental")
            .header("originator", "codex_cli_rs")
            .header("Accept", "text/event-stream")
            .header("session_id", codex_auth::session_id()))
    }

    /// Apply a fresh SuperGrok bearer. `force_refresh` re-fetches after a 401.
    async fn apply_xai_auth(
        &self,
        builder: reqwest::RequestBuilder,
        force_refresh: bool,
    ) -> Result<reqwest::RequestBuilder> {
        if let Some(key) = xai_static_key(&self.api_key) {
            return Ok(builder.header("Authorization", format!("Bearer {key}")));
        }
        let token = xai_auth::ensure_fresh(force_refresh).await?;
        Ok(builder.header("Authorization", format!("Bearer {token}")))
    }

    /// Convert messages to the provider's native format.
    fn build_chat_body(&self, request: &ChatRequest) -> serde_json::Value {
        match self.kind {
            ProviderKind::OpenAiCompatible | ProviderKind::XaiOauth => {
                // Merge ALL system-role messages into a single leading system
                // message. Strict chat templates (stock Qwen3 / llama.cpp
                // minijinja, incl. the custom synthclaw templates) hard-fail
                // with "System message must be at the beginning" when any
                // second system message exists — and several OpenShield paths
                // inject memory/skills/compaction/truncation context as extra
                // system messages (harness double-prepend, Discord router,
                // gateway /v1/chat, follow-up truncation notices). Merging
                // preserves all content and is accepted by every
                // OpenAI-compatible backend.
                let system_count = request
                    .messages
                    .iter()
                    .filter(|m| m.role == "system")
                    .count();
                let normalized: Vec<Message> = if system_count > 1 {
                    let merged_system = request
                        .messages
                        .iter()
                        .filter(|m| m.role == "system")
                        .map(|m| m.content.trim())
                        .filter(|c| !c.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let mut v: Vec<Message> = Vec::with_capacity(request.messages.len());
                    v.push(Message {
                        role: "system".to_string(),
                        content: merged_system,
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                    v.extend(
                        request
                            .messages
                            .iter()
                            .filter(|m| m.role != "system")
                            .cloned(),
                    );
                    v
                } else {
                    request.messages.clone()
                };
                let messages: Vec<_> = normalized
                    .iter()
                    .filter(|m| {
                        // Filter out empty assistant messages that have no tool_calls.
                        // Tool messages must always be sent (API requires content field).
                        // Assistant messages with tool_calls are kept (content becomes null).
                        !(m.role == "assistant"
                            && m.content.trim().is_empty()
                            && m.tool_calls.is_none())
                    })
                    .map(|m| {
                        // For assistant messages with tool_calls, only force content to null
                        // if the content is actually empty. If the model output text before the
                        // tool call, preserve it so the API receives the full context.
                        let content = if m.role == "assistant"
                            && m.tool_calls.is_some()
                            && m.content.trim().is_empty()
                        {
                            serde_json::Value::Null
                        } else {
                            m.to_openai_content()
                        };
                        let mut msg = json!({
                            "role": m.role,
                            "content": content,
                        });
                        if let Some(ref tool_call_id) = m.tool_call_id {
                            msg["tool_call_id"] = json!(tool_call_id);
                        }
                        if let Some(ref tool_calls) = m.tool_calls {
                            msg["tool_calls"] = json!(tool_calls);
                        }
                        if let Some(ref reasoning) = m.reasoning_content {
                            msg["reasoning_content"] = json!(reasoning);
                        }
                        msg
                    })
                    .collect();

                let mut body = json!({
                    "model": request.model,
                    "messages": messages,
                    "stream": request.stream,
                });
                if let Some(max_tokens) = request.max_tokens {
                    body["max_tokens"] = json!(max_tokens);
                }
                if let Some(temp) = request.temperature {
                    body["temperature"] = json!(temp);
                }
                if let Some(ref tools) = request.tools {
                    body["tools"] = json!(tools);
                    body["tool_choice"] = json!("auto");
                }
                if let Some(ref effort) = request.reasoning_effort {
                    body["reasoning_effort"] = json!(effort);
                }
                if request.stream {
                    body["stream_options"] = json!({"include_usage": true});
                }
                body
            }
            ProviderKind::Anthropic => {
                let system: Vec<&str> = request
                    .messages
                    .iter()
                    .filter(|m| m.role == "system" && !m.content.trim().is_empty())
                    .map(|m| m.content.as_str())
                    .collect();

                let mut body = json!({
                    "model": request.model,
                    "messages": anthropic::messages(&request.messages),
                    "stream": request.stream,
                    "max_tokens": request.max_tokens.unwrap_or_else(|| {
                        anthropic::default_max_tokens(&request.model, request.stream)
                    }),
                });

                if !system.is_empty() {
                    body["system"] = json!(system.join("\n\n"));
                }
                if let Some(tools) = request.tools.as_ref().filter(|t| !t.is_empty()) {
                    // Fields newer than the base API go to Anthropic's own
                    // endpoint only; a proxy may not know them.
                    let eager = request.stream && anthropic::is_first_party(&self.base_url);
                    body["tools"] = json!(anthropic::tools(tools, eager));
                }

                body
            }
            ProviderKind::Gemini => {
                let contents: Vec<_> = request.messages.iter()
                    .filter(|m| {
                        !((m.role == "assistant" || m.role == "tool")
                            && m.content.trim().is_empty()
                            && m.tool_calls.is_none())
                    })
                    .map(|m| {
                        let role = if m.role == "assistant" { "model" } else { &m.role };
                        let mut parts = vec![json!({"text": m.content})];
                        if let Some(ref images) = m.images {
                            for img in images {
                                parts.push(json!({
                                    "inline_data": {
                                        "mime_type": "image/png",
                                        "data": img.strip_prefix("data:image/png;base64,").unwrap_or(img)
                                    }
                                }));
                            }
                        }
                        json!({
                            "role": role,
                            "parts": parts,
                        })
                    })
                    .collect();

                json!({
                    "contents": contents,
                })
            }
            ProviderKind::OpenAiCodex => {
                // OpenAI Responses API (chatgpt.com/backend-api/codex/responses).
                // System-role content goes into the top-level "instructions"
                // field (merged like the OpenAiCompatible arm — the harness
                // can emit multiple system messages); conversation turns go
                // into "input" as Responses API items.
                let instructions = request
                    .messages
                    .iter()
                    .filter(|m| m.role == "system")
                    .map(|m| m.content.trim())
                    .filter(|c| !c.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");

                let mut input: Vec<serde_json::Value> = Vec::new();
                for m in request.messages.iter().filter(|m| m.role != "system") {
                    match m.role.as_str() {
                        "user" => {
                            let mut parts = vec![json!({"type": "input_text", "text": m.content})];
                            if let Some(ref images) = m.images {
                                for img in images {
                                    parts.push(json!({
                                        "type": "input_image",
                                        "image_url": img
                                    }));
                                }
                            }
                            input.push(json!({
                                "type": "message",
                                "role": "user",
                                "content": parts,
                            }));
                        }
                        "assistant" => {
                            if !m.content.trim().is_empty() {
                                input.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": m.content}],
                                }));
                            }
                            if let Some(ref tool_calls) = m.tool_calls {
                                for tc in tool_calls {
                                    input.push(json!({
                                        "type": "function_call",
                                        "call_id": tc.id,
                                        "name": tc.function.name,
                                        "arguments": tc.function.arguments,
                                    }));
                                }
                            }
                        }
                        "tool" => {
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": m.tool_call_id.clone().unwrap_or_default(),
                                "output": m.content,
                            }));
                        }
                        _ => {}
                    }
                }

                let mut body = json!({
                    "model": request.model,
                    "instructions": instructions,
                    "input": input,
                    "tool_choice": "auto",
                    "parallel_tool_calls": false,
                    "reasoning": {"effort": "medium", "summary": "auto"},
                    "store": false,
                    "stream": request.stream,
                    "include": [],
                });
                if let Some(ref tools) = request.tools {
                    // Convert OpenAI chat-completions tool defs to Responses
                    // API function tools.
                    let responses_tools: Vec<serde_json::Value> = tools
                        .iter()
                        .map(|t| {
                            json!({
                                "type": "function",
                                "name": t.function.name,
                                "description": t.function.description,
                                "strict": false,
                                "parameters": t.function.parameters,
                            })
                        })
                        .collect();
                    body["tools"] = json!(responses_tools);
                }
                body
            }
        }
    }

    /// Parse a response from the provider's native format into our ChatResponse.
    /// Also extracts Kimi thinking content from `<think>...</think>` tags.
    fn parse_chat_response(&self, body: &str) -> Result<ChatResponse> {
        match self.kind {
            ProviderKind::OpenAiCompatible | ProviderKind::XaiOauth => {
                // First try standard OpenAI format
                if let Ok(response) = serde_json::from_str::<ChatResponse>(body) {
                    return Ok(response);
                }
                // Fallback: try to parse Kimi-style response with reasoning_content
                let raw: serde_json::Value = serde_json::from_str(body).with_context(|| {
                    format!("Failed to parse OpenAI-compatible response: {}", body)
                })?;

                let mut content = raw["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();

                // Extract tool_calls if present
                let tool_calls = raw["choices"][0]["message"]["tool_calls"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|tc| {
                                let id = tc["id"].as_str()?.to_string();
                                let tool_type =
                                    tc["type"].as_str().unwrap_or("function").to_string();
                                let function_name = tc["function"]["name"].as_str()?.to_string();
                                let function_args =
                                    tc["function"]["arguments"].as_str()?.to_string();
                                Some(ToolCallRequest {
                                    id,
                                    r#type: tool_type,
                                    function: ToolCallFunction {
                                        name: function_name,
                                        arguments: function_args,
                                    },
                                })
                            })
                            .collect::<Vec<_>>()
                    });

                if let Some(reasoning) = raw["choices"][0]["message"]["reasoning_content"].as_str()
                    && !reasoning.is_empty()
                {
                    content = format!("<think>\n{}\n</think>\n\n{}", reasoning, content);
                }

                let usage = raw.get("usage").map(|u| Usage {
                    prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0) as u32,
                    completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0) as u32,
                    total_tokens: u["total_tokens"].as_u64().unwrap_or(0) as u32,
                });

                Ok(ChatResponse {
                    choices: vec![Choice {
                        message: Message {
                            role: "assistant".to_string(),
                            content,
                            images: None,
                            tool_call_id: None,
                            tool_calls,
                            reasoning_content: None,
                        },
                        finish_reason: raw["choices"][0]["finish_reason"]
                            .as_str()
                            .map(|s| s.to_string()),
                    }],
                    usage,
                })
            }
            ProviderKind::Anthropic => {
                let raw: serde_json::Value = serde_json::from_str(body)
                    .with_context(|| format!("Failed to parse Anthropic response: {}", body))?;
                if raw["type"] == "error" {
                    anyhow::bail!(
                        "Anthropic API error: {}",
                        raw["error"]["message"].as_str().unwrap_or(body)
                    );
                }
                let reply = anthropic::parse_reply(&raw);

                let usage = raw.get("usage").map(|u| Usage {
                    prompt_tokens: u["input_tokens"].as_u64().unwrap_or(0) as u32,
                    completion_tokens: u["output_tokens"].as_u64().unwrap_or(0) as u32,
                    total_tokens: u["input_tokens"].as_u64().unwrap_or(0) as u32
                        + u["output_tokens"].as_u64().unwrap_or(0) as u32,
                });

                Ok(ChatResponse {
                    choices: vec![Choice {
                        message: Message {
                            role: "assistant".to_string(),
                            content: reply.content,
                            images: None,
                            tool_call_id: None,
                            tool_calls: reply.tool_calls,
                            reasoning_content: reply.reasoning,
                        },
                        finish_reason: reply.finish_reason,
                    }],
                    usage,
                })
            }
            ProviderKind::Gemini => {
                let raw: serde_json::Value = serde_json::from_str(body)
                    .with_context(|| format!("Failed to parse Gemini response: {}", body))?;

                let content = raw["candidates"][0]["content"]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();

                let usage = raw.get("usageMetadata").map(|u| Usage {
                    prompt_tokens: u["promptTokenCount"].as_u64().unwrap_or(0) as u32,
                    completion_tokens: u["candidatesTokenCount"].as_u64().unwrap_or(0) as u32,
                    total_tokens: u["totalTokenCount"].as_u64().unwrap_or(0) as u32,
                });

                Ok(ChatResponse {
                    choices: vec![Choice {
                        message: Message {
                            role: "assistant".to_string(),
                            content,
                            images: None,
                            tool_call_id: None,
                            tool_calls: None,
                            reasoning_content: None,
                        },
                        finish_reason: Some("stop".to_string()),
                    }],
                    usage,
                })
            }
            ProviderKind::OpenAiCodex => {
                // Responses API non-streaming response: output array holds
                // message items (output_text) and function_call items.
                let raw: serde_json::Value = serde_json::from_str(body)
                    .with_context(|| format!("Failed to parse Codex response: {}", body))?;

                let mut content = String::new();
                let mut tool_calls: Vec<ToolCallRequest> = Vec::new();
                if let Some(items) = raw.get("output").and_then(|o| o.as_array()) {
                    for item in items {
                        match item.get("type").and_then(|t| t.as_str()) {
                            Some("message") => {
                                if let Some(parts) = item.get("content").and_then(|c| c.as_array())
                                {
                                    for part in parts {
                                        if part.get("type").and_then(|t| t.as_str())
                                            == Some("output_text")
                                            && let Some(text) =
                                                part.get("text").and_then(|t| t.as_str())
                                        {
                                            content.push_str(text);
                                        }
                                    }
                                }
                            }
                            Some("function_call") => {
                                let id = item
                                    .get("call_id")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let arguments = item
                                    .get("arguments")
                                    .and_then(|a| a.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                tool_calls.push(ToolCallRequest {
                                    id,
                                    r#type: "function".to_string(),
                                    function: ToolCallFunction { name, arguments },
                                });
                            }
                            _ => {}
                        }
                    }
                }

                let usage = raw.get("usage").map(|u| {
                    let prompt = u["input_tokens"].as_u64().unwrap_or(0) as u32;
                    let completion = u["output_tokens"].as_u64().unwrap_or(0) as u32;
                    Usage {
                        prompt_tokens: prompt,
                        completion_tokens: completion,
                        total_tokens: u["total_tokens"]
                            .as_u64()
                            .map(|t| t as u32)
                            .unwrap_or(prompt + completion),
                    }
                });

                let finish_reason = if tool_calls.is_empty() {
                    Some("stop".to_string())
                } else {
                    Some("tool_calls".to_string())
                };

                Ok(ChatResponse {
                    choices: vec![Choice {
                        message: Message {
                            role: "assistant".to_string(),
                            content,
                            images: None,
                            tool_call_id: None,
                            tool_calls: if tool_calls.is_empty() {
                                None
                            } else {
                                Some(tool_calls)
                            },
                            reasoning_content: None,
                        },
                        finish_reason,
                    }],
                    usage,
                })
            }
        }
    }

    /// Cache key for a request: everything that shapes the reply (endpoint,
    /// model, messages, sampling settings, tools) plus the stored format, so
    /// a streamed entry is never read back as a whole response or the other
    /// way round.
    fn request_cache_key(&self, request: &ChatRequest, format: &str) -> String {
        let body = self.build_chat_body(request);
        compute_cache_key(
            &format!("{format}|{}|{}", self.base_url, request.model),
            &body.to_string(),
        )
    }

    pub async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let cache_key = self.request_cache_key(&request, "chat");
        let cacheable = request.tools.is_none();

        // Replies to tool-using requests are never reused: the same words in
        // a later turn must reach the model, not replay an old tool call. An
        // entry that no longer parses is a miss.
        if cacheable
            && let Some(ref cache) = self.cache
            && let Some(cached) = cache.get(&cache_key)
            && let Ok(chat_response) = self.parse_chat_response(&cached.response)
        {
            return Ok(chat_response);
        }

        let response = self.send_with_retry(&request, 3).await?;
        let body_text = response
            .text()
            .await
            .with_context(|| "Failed to read response body")?;

        let chat_response = self.parse_chat_response(&body_text)?;

        // Track cost
        if let Some(ref usage) = chat_response.usage {
            let cost = CostInfo {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                reasoning_tokens: 0,
                cached_tokens: 0,
                estimated_cost_usd: estimate_cost(
                    &request.model,
                    usage.prompt_tokens,
                    usage.completion_tokens,
                ),
            };
            track_usage(&cost);
        }

        let has_text = chat_response
            .choices
            .first()
            .is_some_and(|choice| !choice.message.content.trim().is_empty());
        if cacheable
            && has_text
            && let Some(ref cache) = self.cache
        {
            let ttl_secs = if request.stream { 3600 } else { 86400 };
            let _ = cache.set(&cache_key, &body_text, ttl_secs);
        }

        Ok(chat_response)
    }

    /// Retry a request with exponential backoff on rate limits (429) and transient errors (5xx).
    async fn send_with_retry(
        &self,
        request: &ChatRequest,
        max_retries: u32,
    ) -> Result<reqwest::Response> {
        self.ensure_api_key_resolved()?;
        let body = self.build_chat_body(request);
        let mut last_error = String::new();
        // For Codex: after a 401, force one token refresh and retry.
        let mut oauth_force_refresh = false;

        for attempt in 0..=max_retries {
            if attempt > 0 {
                let delay_ms = 500u64 * (2u64.pow(attempt - 1)).min(30000);
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }

            let mut builder = self
                .build_request_builder(reqwest::Method::POST, self.chat_path())
                .header("Content-Type", "application/json")
                .timeout(REQUEST_TIMEOUT)
                .json(&body);
            if self.kind == ProviderKind::OpenAiCodex {
                builder = self.apply_codex_auth(builder, oauth_force_refresh).await?;
            } else if self.kind == ProviderKind::XaiOauth {
                builder = self.apply_xai_auth(builder, oauth_force_refresh).await?;
            }

            let response = match builder.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_error = e.to_string();
                    if e.is_timeout() || e.is_connect() {
                        continue;
                    }
                    return Err(e)
                        .with_context(|| format!("Request failed after {} retries", attempt));
                }
            };

            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }

            let body_text = response.text().await.unwrap_or_default();
            last_error = format_api_error(status, &body_text);

            // Codex: on 401, force a token refresh once and retry.
            if status.as_u16() == 401
                && matches!(
                    self.kind,
                    ProviderKind::OpenAiCodex | ProviderKind::XaiOauth
                )
                && !oauth_force_refresh
            {
                oauth_force_refresh = true;
                continue;
            }

            // Retry on rate limit or server errors
            if status.as_u16() == 429 || status.is_server_error() {
                continue;
            }

            // Client errors (4xx except 429) are not retryable
            anyhow::bail!("{}", last_error);
        }

        anyhow::bail!(
            "Request failed after {} retries: {}",
            max_retries,
            last_error
        )
    }

    pub async fn chat_stream(&self, request: ChatRequest) -> Result<(Vec<String>, StreamMetrics)> {
        let start_time = Instant::now();
        let cache_key = self.request_cache_key(&request, "stream");
        let has_tools = request.tools.is_some();

        if !has_tools
            && let Some(ref cache) = self.cache
            && let Some(cached) = cache.get(&cache_key)
            && let Ok(chunks) = serde_json::from_str::<Vec<String>>(&cached.response)
        {
            let token_count = chunks.len() as u32;
            return Ok((
                chunks,
                StreamMetrics {
                    first_token_latency_ms: 0,
                    total_latency_ms: 0,
                    tokens_generated: token_count,
                    cached: true,
                },
            ));
        }

        // One reader for both forms: it splits bytes before decoding, reports
        // errors sent inside a 2xx stream, and measures inactivity rather
        // than the length of the reply.
        let (mut rx, _) = self
            .chat_stream_realtime_with_stall_timeout(request, Some(Duration::from_secs(120)))
            .await?;
        let mut chunks: Vec<String> = Vec::new();
        let mut first_token_time: Option<Instant> = None;
        while let Some(chunk) = rx.recv().await {
            match chunk {
                StreamChunk::Reasoning(r) => chunks.push(format!("<think>{r}</think>")),
                StreamChunk::Content(c) => {
                    first_token_time.get_or_insert_with(Instant::now);
                    chunks.push(c);
                }
                StreamChunk::ToolCall { .. } => {}
                StreamChunk::Stalled(stall) => {
                    chunks.push(format!(
                        "[⏱ Stream timed out after {}s of inactivity]",
                        stall.timeout.as_secs()
                    ));
                    break;
                }
                StreamChunk::Finish(reason)
                    if reason == FINISH_INTERRUPTED || reason == "error" =>
                {
                    let detail = chunks.pop().unwrap_or_default();
                    anyhow::bail!("{}", detail.trim().trim_matches(['[', ']']));
                }
                StreamChunk::Finish(_) => {}
            }
        }

        let total_latency = start_time.elapsed();
        let first_token_latency = first_token_time
            .map(|t| t.duration_since(start_time))
            .unwrap_or_default();
        let token_count = chunks.len() as u32;

        // Only a real, complete answer is worth replaying: not a tool
        // request, an empty reply, or the stall notice.
        let complete = !chunks.is_empty() && !chunks.iter().any(|c| c.starts_with("[⏱"));
        if !has_tools
            && complete
            && let Some(ref cache) = self.cache
        {
            let ttl_secs = 3600;
            if let Ok(body) = serde_json::to_string(&chunks) {
                let _ = cache.set(&cache_key, &body, ttl_secs);
            }
        }

        Ok((
            chunks,
            StreamMetrics {
                first_token_latency_ms: first_token_latency.as_millis() as u64,
                total_latency_ms: total_latency.as_millis() as u64,
                tokens_generated: token_count,
                cached: false,
            },
        ))
    }

    /// Real-time streaming: returns a receiver that yields `StreamChunk` values as they arrive.
    /// The caller (TUI task) can `recv().await` on the receiver to get chunks in real-time.
    pub async fn chat_stream_realtime(
        &self,
        request: ChatRequest,
    ) -> Result<(
        tokio::sync::mpsc::UnboundedReceiver<StreamChunk>,
        StreamMetrics,
    )> {
        let (mut input, metrics) = self
            .chat_stream_realtime_with_stall_timeout(request, Some(Duration::from_secs(120)))
            .await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(chunk) = input.recv().await {
                let stalled = matches!(chunk, StreamChunk::Stalled(_));
                let chunk = match chunk {
                    StreamChunk::Stalled(stall) => StreamChunk::Content(format!(
                        "[⏱ Stream timed out after {}s of inactivity]",
                        stall.timeout.as_secs()
                    )),
                    other => other,
                };
                if tx.send(chunk).is_err() {
                    break;
                }
                if stalled {
                    let _ = tx.send(StreamChunk::Finish("stop".to_string()));
                    break;
                }
            }
        });
        Ok((rx, metrics))
    }

    /// Open a realtime stream and treat it as stalled only after
    /// `stall_timeout` of INACTIVITY: the timer restarts whenever a non-empty
    /// content, reasoning or tool-call chunk arrives. Keep-alive frames and empty
    /// deltas do not restart it, so a slow but live reasoning stream is never cut
    /// while a silent connection still is. `None` disables the watchdog.
    pub async fn chat_stream_realtime_with_stall_timeout(
        &self,
        request: ChatRequest,
        stall_timeout: Option<Duration>,
    ) -> Result<(
        tokio::sync::mpsc::UnboundedReceiver<StreamChunk>,
        StreamMetrics,
    )> {
        let (mut raw_rx, metrics, producer, progress) =
            self.chat_stream_realtime_unwatched(request).await?;
        let Some(timeout) = stall_timeout else {
            return Ok((raw_rx, metrics));
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamChunk>();
        tokio::spawn(async move {
            let mut last_progress = tokio::time::Instant::now();
            // Tool-call arguments are assembled inside the producer and only
            // surface as a chunk once complete, so it counts their fragments
            // here: a long file being written through one call is progress.
            let mut seen_fragments = progress.load(Ordering::Relaxed);
            loop {
                let remaining = timeout.saturating_sub(tokio::time::Instant::now() - last_progress);
                let next = match tokio::time::timeout(remaining, raw_rx.recv()).await {
                    Ok(next) => next,
                    Err(_) => {
                        let fragments = progress.load(Ordering::Relaxed);
                        if fragments != seen_fragments {
                            seen_fragments = fragments;
                            last_progress = tokio::time::Instant::now();
                            continue;
                        }
                        if let Some(handle) = &producer {
                            handle.abort();
                        }
                        let _ = tx.send(StreamChunk::Stalled(StreamStall { timeout }));
                        return;
                    }
                };
                let Some(chunk) = next else { return };
                let progress = match &chunk {
                    StreamChunk::Content(text) | StreamChunk::Reasoning(text) => !text.is_empty(),
                    StreamChunk::ToolCall { .. } => true,
                    _ => false,
                };
                if progress {
                    last_progress = tokio::time::Instant::now();
                }
                if tx.send(chunk).is_err() {
                    if let Some(handle) = &producer {
                        handle.abort();
                    }
                    return;
                }
            }
        });
        Ok((rx, metrics))
    }

    async fn chat_stream_realtime_unwatched(
        &self,
        request: ChatRequest,
    ) -> Result<(
        tokio::sync::mpsc::UnboundedReceiver<StreamChunk>,
        StreamMetrics,
        Option<tokio::task::JoinHandle<()>>,
        std::sync::Arc<AtomicU64>,
    )> {
        let _start_time = Instant::now();
        let cache_key = self.request_cache_key(&request, "stream");

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamChunk>();
        let progress = std::sync::Arc::new(AtomicU64::new(0));
        let producer_progress = progress.clone();

        // Check cache first — if cached, replay all chunks then return metrics
        // Skip caching for requests with tools to avoid replaying tool-call streams as plain content
        let has_tools = request.tools.is_some();
        if !has_tools
            && let Some(ref cache) = self.cache
            && let Some(cached) = cache.get(&cache_key)
            && let Ok(chunks) = serde_json::from_str::<Vec<String>>(&cached.response)
        {
            for chunk in chunks {
                let _ = tx.send(StreamChunk::Content(chunk));
            }
            return Ok((
                rx,
                StreamMetrics {
                    first_token_latency_ms: 0,
                    total_latency_ms: 0,
                    tokens_generated: 0,
                    cached: true,
                },
                None,
                progress,
            ));
        }

        let body = self.build_chat_body(&request);
        let client = self.client.clone();
        let base_url = self.base_url.clone();
        let api_key = self.api_key.clone();
        let kind = self.kind.clone();
        let headers = self.headers.clone();

        self.ensure_api_key_resolved()?;
        // Send the request and check the HTTP status before spawning the stream
        // reader, so auth/HTTP failures surface as errors instead of being
        // injected into the stream as assistant content.
        let path = match kind {
            ProviderKind::OpenAiCodex => "/responses",
            ProviderKind::Anthropic => "/messages",
            _ => "/chat/completions",
        };
        let mut request_builder = client
            .request(
                reqwest::Method::POST,
                format!("{}{}", base_url.trim_end_matches('/'), path),
            )
            .header("Content-Type", "application/json")
            .json(&body);

        match kind {
            ProviderKind::OpenAiCompatible | ProviderKind::Gemini => {
                request_builder =
                    request_builder.header("Authorization", format!("Bearer {}", api_key));
            }
            ProviderKind::Anthropic => {
                request_builder = request_builder.header("x-api-key", &api_key);
                request_builder = request_builder.header("anthropic-version", "2023-06-01");
            }
            ProviderKind::OpenAiCodex => match codex_auth::ensure_fresh(false).await {
                Ok(creds) => {
                    request_builder = request_builder
                        .header("Authorization", format!("Bearer {}", creds.access_token))
                        .header("chatgpt-account-id", &creds.account_id)
                        .header("OpenAI-Beta", "responses=experimental")
                        .header("originator", "codex_cli_rs")
                        .header("Accept", "text/event-stream")
                        .header("session_id", codex_auth::session_id());
                }
                Err(e) => anyhow::bail!("codex auth error: {}", e),
            },
            ProviderKind::XaiOauth => match match xai_static_key(&api_key) {
                Some(key) => Ok(key.to_string()),
                None => xai_auth::ensure_fresh(false).await,
            } {
                Ok(token) => {
                    request_builder =
                        request_builder.header("Authorization", format!("Bearer {token}"));
                }
                Err(e) => anyhow::bail!("xai auth error: {}", e),
            },
        }
        for (key, val) in &headers {
            request_builder = request_builder.header(key, val);
        }

        // Nothing has been shown or run yet, so a rate limit, a server error
        // or a refused connection is safe to try again.
        const OPEN_ATTEMPTS: u32 = 3;
        let mut attempt = 1;
        let thinking_recovery = if kind == ProviderKind::Anthropic {
            request_builder.try_clone()
        } else {
            None
        };
        let mut response = loop {
            let last = attempt >= OPEN_ATTEMPTS;
            let Some(builder) = request_builder.try_clone() else {
                break request_builder
                    .send()
                    .await
                    .with_context(|| format!("Request to provider '{}' failed", self.name))?;
            };
            match builder.send().await {
                Ok(response) => {
                    let status = response.status();
                    let transient = status.as_u16() == 429 || status.is_server_error();
                    if !transient || last {
                        break response;
                    }
                    let wait = retry_after(response.headers())
                        .unwrap_or_else(|| Duration::from_secs(1 << attempt));
                    tracing::warn!("provider returned {status}; retrying in {wait:?}");
                    tokio::time::sleep(wait.min(Duration::from_secs(30))).await;
                }
                Err(e) if !last && (e.is_connect() || e.is_timeout()) => {
                    tracing::warn!("provider request failed ({e}); retrying");
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Request to provider '{}' failed", self.name));
                }
            }
            attempt += 1;
        };

        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            // Replayed thinking blocks the API no longer accepts (the history
            // before them changed): send the turn once more without any.
            let recovery = thinking_recovery
                .filter(|_| anthropic::is_thinking_replay_error(status.as_u16(), &body_text));
            let Some(builder) = recovery else {
                anyhow::bail!("{}", format_api_error(status, &body_text));
            };
            tracing::warn!("thinking blocks were rejected; retrying without them");
            anthropic::forget_turns();
            response = builder
                .json(&self.build_chat_body(&request))
                .send()
                .await
                .with_context(|| format!("Request to provider '{}' failed", self.name))?;
            let status = response.status();
            if !status.is_success() {
                let body_text = response.text().await.unwrap_or_default();
                anyhow::bail!("{}", format_api_error(status, &body_text));
            }
        }

        let model = request.model.clone();
        // Spawn the streaming work in a background task so the caller can start receiving immediately
        let producer = tokio::spawn(async move {
            let progress = producer_progress;
            let mut stream = response.bytes_stream();
            let mut first_token_time: Option<Instant> = None;
            // Raw bytes, split on '\n' before decoding: a multi-byte UTF-8
            // character split across two network chunks must not be mangled
            // into U+FFFD by decoding each chunk on its own.
            let mut buffer: Vec<u8> = Vec::new();
            let mut stream_done = false;
            // Did this response produce anything the caller can use? A 2xx
            // body with no content, reasoning or tool call is reported
            // instead of silently becoming an "empty response".
            let mut emitted_output = false;
            let mut content_seen = false;
            let mut stream_errored = false;
            // Body text that was not an SSE `data:` chunk we understood
            // (a plain JSON error or a non-streamed completion).
            let mut unparsed = String::new();
            // Accumulate tool call fragments across SSE chunks, keyed by index
            let mut pending_tool_calls = PendingToolCalls::default();
            let mut anthropic_stream = anthropic::StreamState::default();
            // Set when the transport fails mid-response.
            let mut interrupted: Option<String> = None;

            loop {
                let next = stream.next().await;
                match next {
                    Some(Ok(c)) => buffer.extend_from_slice(&c),
                    Some(Err(e)) => {
                        // A body error is final: reqwest keeps returning the
                        // same error on every later poll, so polling again
                        // only spins. Report the cut instead of passing a
                        // half-received reply off as complete.
                        tracing::warn!("provider stream interrupted: {}", e);
                        interrupted = Some(e.to_string());
                        break;
                    }
                    None => {
                        // Stream ended normally. Terminate a final line that
                        // arrived without a trailing newline so it is still
                        // processed below instead of being dropped.
                        stream_done = true;
                        buffer.push(b'\n');
                    }
                }

                // Process complete lines from buffer
                while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes).trim().to_string();

                    if line.is_empty()
                        || line.starts_with(':')
                        || line.starts_with("event:")
                        || line.starts_with("id:")
                        || line.starts_with("retry:")
                    {
                        continue;
                    }
                    let Some(data) = line.strip_prefix("data:") else {
                        // Not SSE at all: keep it so an error body or a
                        // non-streamed completion can be reported at the end.
                        push_unparsed(&mut unparsed, &line);
                        continue;
                    };
                    {
                        let data = data.trim_start();
                        if data == "[DONE]" {
                            stream_done = true;
                            continue;
                        }
                        let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                            push_unparsed(&mut unparsed, data);
                            continue;
                        };
                        record_stream_usage(&model, &kind, &event);
                        {
                            match kind {
                                ProviderKind::OpenAiCompatible | ProviderKind::XaiOauth => {
                                    // An error delivered inside a 2xx stream
                                    // (`data: {"error": ...}`) used to be
                                    // skipped, so the turn looked like the
                                    // model had returned nothing.
                                    if let Some(err) = openai_stream_error(&event) {
                                        crate::debug_log(&format!(
                                            "provider stream error event: {}",
                                            crate::utils::truncate_str(data, 500)
                                        ));
                                        let _ = tx.send(StreamChunk::Content(format!(
                                            "[API error: {}]",
                                            err
                                        )));
                                        let _ = tx.send(StreamChunk::Finish("error".to_string()));
                                        stream_errored = true;
                                        continue;
                                    }
                                    let choice = event.get("choices").and_then(|c| c.get(0));
                                    let delta = choice.and_then(|c| c.get("delta"));
                                    // Text may arrive as a string or as an
                                    // array of content parts, and some
                                    // servers send whole `message` chunks
                                    // instead of deltas. That fallback only
                                    // applies while no delta text has arrived,
                                    // so a final chunk repeating the full
                                    // message cannot duplicate the reply.
                                    let content = openai_text(delta.and_then(|d| d.get("content")))
                                        .or_else(|| {
                                            if content_seen {
                                                return None;
                                            }
                                            openai_text(
                                                choice
                                                    .and_then(|c| c.get("message"))
                                                    .and_then(|m| m.get("content")),
                                            )
                                            .or_else(
                                                || openai_text(choice.and_then(|c| c.get("text"))),
                                            )
                                        });
                                    let content = content.as_deref();
                                    let reasoning = delta
                                        .and_then(|d| {
                                            d.get("reasoning_content")
                                                .or_else(|| d.get("reasoning"))
                                        })
                                        .and_then(|c| c.as_str());
                                    let tool_calls = delta
                                        .and_then(|d| d.get("tool_calls"))
                                        .and_then(|t| t.as_array());
                                    let finish_reason = event
                                        .get("choices")
                                        .and_then(|c| c.get(0))
                                        .and_then(|c| c.get("finish_reason"))
                                        .and_then(|f| f.as_str());

                                    // Accumulate tool call fragments from streaming deltas.
                                    // OpenAI sends tool_calls across multiple SSE events with
                                    // an `index` field; each chunk may contain partial id, name,
                                    // or arguments that must be concatenated.
                                    if let Some(tcs) = tool_calls {
                                        for tc in tcs {
                                            if pending_tool_calls.push_fragment(tc) {
                                                progress.fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                    }

                                    // Emit content and reasoning FIRST, then Finish.
                                    // Consumers may break on Finish; if Finish is sent before
                                    // the final content/reasoning chunks, those chunks are lost.
                                    if let Some(r) = reasoning
                                        && !r.is_empty()
                                    {
                                        emitted_output = true;
                                        let _ = tx.send(StreamChunk::Reasoning(r.to_string()));
                                    }
                                    if let Some(c) = content
                                        && !c.is_empty()
                                    {
                                        if first_token_time.is_none() {
                                            first_token_time = Some(Instant::now());
                                        }
                                        emitted_output = true;
                                        content_seen = true;
                                        let _ = tx.send(StreamChunk::Content(c.to_string()));
                                    }

                                    // Emit finish reason LAST so all delta content is already sent
                                    if let Some(fr) = finish_reason
                                        && !fr.is_empty()
                                    {
                                        if fr == "tool_calls" {
                                            // Flush all accumulated tool calls
                                            for chunk in pending_tool_calls.drain_chunks() {
                                                emitted_output = true;
                                                let _ = tx.send(chunk);
                                            }
                                            let _ = tx.send(StreamChunk::Finish(fr.to_string()));
                                        } else if fr == "stop"
                                            || fr == "end_turn"
                                            || fr == "length"
                                            || fr == "content_filter"
                                        {
                                            // Flush any remaining tool calls before sending stop
                                            for chunk in pending_tool_calls.drain_chunks() {
                                                emitted_output = true;
                                                let _ = tx.send(chunk);
                                            }
                                            let _ = tx.send(StreamChunk::Finish(fr.to_string()));
                                        }
                                    }
                                }
                                ProviderKind::Anthropic => {
                                    // Any event is the model at work: long
                                    // thinking or a large tool input must not
                                    // look like a stalled stream.
                                    progress.fetch_add(1, Ordering::Relaxed);
                                    for chunk in anthropic_stream.on_event(&event) {
                                        if first_token_time.is_none() {
                                            first_token_time = Some(Instant::now());
                                        }
                                        if matches!(&chunk, StreamChunk::Finish(r) if r == "error")
                                        {
                                            stream_errored = true;
                                        }
                                        emitted_output = true;
                                        let _ = tx.send(chunk);
                                    }
                                }
                                ProviderKind::Gemini => {
                                    let text = event
                                        .get("candidates")
                                        .and_then(|c| c.get(0))
                                        .and_then(|c| c.get("content"))
                                        .and_then(|c| c.get("parts"))
                                        .and_then(|p| p.get(0))
                                        .and_then(|p| p.get("text"))
                                        .and_then(|t| t.as_str());
                                    if let Some(t) = text
                                        && !t.is_empty()
                                    {
                                        if first_token_time.is_none() {
                                            first_token_time = Some(Instant::now());
                                        }
                                        let _ = tx.send(StreamChunk::Content(t.to_string()));
                                    }
                                }
                                ProviderKind::OpenAiCodex => {
                                    // Responses API SSE: event kind is in the
                                    // JSON "type" field of each data payload.
                                    let event_type =
                                        event.get("type").and_then(|t| t.as_str()).unwrap_or("");
                                    if event_type.ends_with("arguments.delta") {
                                        progress.fetch_add(1, Ordering::Relaxed);
                                    }
                                    match event_type {
                                        "response.output_text.delta" => {
                                            if let Some(d) =
                                                event.get("delta").and_then(|d| d.as_str())
                                                && !d.is_empty()
                                            {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(Instant::now());
                                                }
                                                let _ =
                                                    tx.send(StreamChunk::Content(d.to_string()));
                                            }
                                        }
                                        "response.reasoning_summary_text.delta" => {
                                            if let Some(d) =
                                                event.get("delta").and_then(|d| d.as_str())
                                                && !d.is_empty()
                                            {
                                                let _ =
                                                    tx.send(StreamChunk::Reasoning(d.to_string()));
                                            }
                                        }
                                        "response.output_item.done" => {
                                            // Completed items may be function calls.
                                            let item = event.get("item");
                                            if item
                                                .and_then(|i| i.get("type"))
                                                .and_then(|t| t.as_str())
                                                == Some("function_call")
                                            {
                                                let id = item
                                                    .and_then(|i| i.get("call_id"))
                                                    .and_then(|c| c.as_str())
                                                    .unwrap_or_default()
                                                    .to_string();
                                                let name = item
                                                    .and_then(|i| i.get("name"))
                                                    .and_then(|n| n.as_str())
                                                    .unwrap_or_default()
                                                    .to_string();
                                                let arguments = item
                                                    .and_then(|i| i.get("arguments"))
                                                    .and_then(|a| a.as_str())
                                                    .unwrap_or_default()
                                                    .to_string();
                                                let _ = tx.send(StreamChunk::ToolCall {
                                                    id,
                                                    name,
                                                    arguments,
                                                });
                                            }
                                        }
                                        "response.completed" => {
                                            let _ =
                                                tx.send(StreamChunk::Finish("stop".to_string()));
                                        }
                                        "response.failed" | "error" => {
                                            let msg = event
                                                .get("response")
                                                .and_then(|r| r.get("error"))
                                                .and_then(|e| e.get("message"))
                                                .and_then(|m| m.as_str())
                                                .or_else(|| {
                                                    event
                                                        .get("error")
                                                        .and_then(|e| e.get("message"))
                                                        .and_then(|m| m.as_str())
                                                })
                                                .or_else(|| {
                                                    event.get("message").and_then(|m| m.as_str())
                                                })
                                                .unwrap_or("unknown codex stream error");
                                            let _ = tx.send(StreamChunk::Content(format!(
                                                "[API error: {}]",
                                                msg
                                            )));
                                            let _ =
                                                tx.send(StreamChunk::Finish("error".to_string()));
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
                if stream_done {
                    break;
                }
            }
            // Stream ended normally — send Finish so the TUI knows we're done
            // Flush any remaining tool calls that weren't sent due to missing finish_reason
            if kind == ProviderKind::Anthropic
                && interrupted.is_none()
                && !anthropic_stream.is_finished()
            {
                // Every whole reply names its stop reason.
                interrupted = Some("the reply ended before it was complete".to_string());
            }
            if let Some(cause) = interrupted {
                // Calls still being assembled are incomplete: never run them.
                let _ = tx.send(StreamChunk::Content(format!(
                    "\n[Stream interrupted: {cause}]"
                )));
                let _ = tx.send(StreamChunk::Finish(FINISH_INTERRUPTED.to_string()));
                return;
            }
            for chunk in pending_tool_calls.drain_chunks() {
                emitted_output = true;
                let _ = tx.send(chunk);
            }
            if matches!(
                kind,
                ProviderKind::OpenAiCompatible | ProviderKind::XaiOauth
            ) && !emitted_output
                && !stream_errored
            {
                // Nothing usable came back in a 2xx response. Recover what
                // we can from a body that was not SSE, and otherwise say so
                // instead of handing the caller a silent empty turn.
                for chunk in recover_unstreamed_body(&unparsed) {
                    let _ = tx.send(chunk);
                }
            }
            let _ = tx.send(StreamChunk::Finish("stop".to_string()));
        });

        // Return the receiver immediately so the caller can start reading chunks
        // Metrics will be computed when the stream finishes — for now return placeholder
        Ok((
            rx,
            StreamMetrics {
                first_token_latency_ms: 0,
                total_latency_ms: 0,
                tokens_generated: 0,
                cached: false,
            },
            Some(producer),
            progress,
        ))
    }

    #[allow(dead_code)]
    pub async fn list_models(&self) -> Result<Vec<String>> {
        // The Codex backend has no /models listing endpoint; models come
        // from config.
        if self.kind == ProviderKind::OpenAiCodex {
            return Ok(Vec::new());
        }
        let path = match self.kind {
            ProviderKind::Gemini => "/models",
            _ => "/models",
        };

        let mut models_req = self.build_request_builder(reqwest::Method::GET, path);
        if self.kind == ProviderKind::XaiOauth {
            models_req = self.apply_xai_auth(models_req, false).await?;
        }
        let response = models_req
            .send()
            .await
            .with_context(|| format!("Failed to list models from {}", self.base_url))?;

        let body: serde_json::Value = response
            .json()
            .await
            .with_context(|| "Failed to parse models response")?;

        let models = match self.kind {
            ProviderKind::OpenAiCodex => Vec::new(),
            ProviderKind::OpenAiCompatible | ProviderKind::Anthropic | ProviderKind::XaiOauth => {
                body.get("data")
                    .and_then(|d| d.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| {
                                m.get("id")
                                    .and_then(|id| id.as_str())
                                    .map(|s| s.to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            }
            ProviderKind::Gemini => body
                .get("models")
                .and_then(|d| d.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            m.get("name")
                                .and_then(|id| id.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };

        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tool_call_fragments_assemble_into_whole_calls() {
        use super::{PendingToolCalls, StreamChunk};
        use serde_json::json;
        let mut pending = PendingToolCalls::default();
        // Two calls streamed in pieces; one provider repeats id and name on
        // every fragment (they must be set, not appended).
        pending.push_fragment(
            &json!({"index": 0, "id": "a", "function": {"name": "fs", "arguments": "{\"pa"}}),
        );
        pending.push_fragment(
            &json!({"index": 1, "id": "b", "function": {"name": "git", "arguments": ""}}),
        );
        pending.push_fragment(
            &json!({"index": 0, "id": "a", "function": {"name": "fs", "arguments": "th\":1}"}}),
        );
        pending.push_fragment(&json!({"index": 1, "function": {"arguments": "{}"}}));
        // A provider that reuses index 0 for a different call id.
        pending.push_fragment(
            &json!({"index": 0, "id": "c", "function": {"name": "search", "arguments": "{}"}}),
        );
        // No index and no id at all.
        let mut bare = PendingToolCalls::default();
        bare.push_fragment(&json!({"function": {"name": "terminal", "arguments": "{}"}}));

        let calls: Vec<(String, String, String)> = pending
            .drain_chunks()
            .into_iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some((id, name, arguments)),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [
                (
                    "a".to_string(),
                    "fs".to_string(),
                    "{\"path\":1}".to_string()
                ),
                ("b".to_string(), "git".to_string(), "{}".to_string()),
                ("c".to_string(), "search".to_string(), "{}".to_string()),
            ]
        );
        match &bare.drain_chunks()[..] {
            [StreamChunk::ToolCall { id, name, .. }] => {
                assert!(
                    id.starts_with("call_"),
                    "an id is made up when none came: {id}"
                );
                assert_eq!(name, "terminal");
            }
            other => panic!("expected one call, got {other:?}"),
        }
        assert!(pending.drain_chunks().is_empty(), "drained calls are gone");
    }

    /// Some servers send whole calls with no id, one after the other.
    #[test]
    fn whole_calls_without_ids_stay_separate() {
        use super::{PendingToolCalls, StreamChunk};
        use serde_json::json;
        let calls = |fragments: &[serde_json::Value]| -> Vec<(String, String)> {
            let mut pending = PendingToolCalls::default();
            for fragment in fragments {
                pending.push_fragment(fragment);
            }
            pending
                .drain_chunks()
                .into_iter()
                .filter_map(|chunk| match chunk {
                    StreamChunk::ToolCall {
                        name, arguments, ..
                    } => Some((name, arguments)),
                    _ => None,
                })
                .collect()
        };
        let two = [
            ("fs".to_string(), "{\"a\":1}".to_string()),
            ("terminal".to_string(), "{\"b\":2}".to_string()),
        ];
        for extra in [json!({}), json!({"id": "", "index": 0})] {
            let fragment = |name: &str, arguments: &str| {
                let mut out = extra.clone();
                out["function"] = json!({"name": name, "arguments": arguments});
                out
            };
            assert_eq!(
                calls(&[
                    fragment("fs", "{\"a\":1}"),
                    fragment("terminal", "{\"b\":2}")
                ]),
                two
            );
            // A name repeated on every piece does not make another call.
            assert_eq!(
                calls(&[
                    fragment("fs", "{\"a\""),
                    fragment("fs", ":1}"),
                    fragment("fs", "")
                ]),
                two[..1]
            );
        }
    }

    fn spawn_mock_server(status_line: &'static str, body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status_line,
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{}/v1", addr)
    }

    fn test_request() -> ChatRequest {
        ChatRequest::new(
            "qwen-local".to_string(),
            vec![Message {
                role: "user".to_string(),
                content: format!("hi {}", uuid::Uuid::new_v4()),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            true,
        )
    }

    /// Serve one canned response per connection, written in separate
    /// `parts` with a pause between them so they arrive as separate reads.
    /// No Content-Length: the body ends when the connection closes.
    fn spawn_raw_server(content_type: &'static str, parts: Vec<Vec<u8>>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\n\r\n",
                    content_type
                );
                let _ = stream.write_all(head.as_bytes());
                for part in &parts {
                    let _ = stream.write_all(part);
                    let _ = stream.flush();
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }
        });
        format!("http://{}/v1", addr)
    }

    fn sse(lines: &[&str]) -> Vec<Vec<u8>> {
        lines
            .iter()
            .map(|l| format!("data: {}\n\n", l).into_bytes())
            .collect()
    }

    /// Run a realtime stream against `base` with the given provider kind
    /// and return (content, reasoning, tool calls, finish reasons).
    /// `XaiOauth` shares the `OpenAiCompatible` stream parser (it differs
    /// only in auth, which needs a logged-in token file), so the tests use
    /// `OpenAiCompatible` to exercise the exact code path grok-4.7 hits.
    async fn collect_realtime(
        base: String,
        kind: ProviderKind,
    ) -> (String, String, Vec<(String, String, String)>, Vec<String>) {
        let p = Provider::new_without_cache(
            "xai".to_string(),
            base,
            "test-key".to_string(),
            kind,
            HashMap::new(),
        );
        let mut req = test_request();
        req.model = "grok-4.7".to_string();
        let (mut rx, _) = p.chat_stream_realtime(req).await.expect("stream starts");
        let (mut content, mut reasoning) = (String::new(), String::new());
        let (mut tools, mut finishes) = (Vec::new(), Vec::new());
        while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("stream finished")
        {
            match chunk {
                StreamChunk::Content(c) => content.push_str(&c),
                StreamChunk::Reasoning(r) => reasoning.push_str(&r),
                StreamChunk::ToolCall {
                    id,
                    name,
                    arguments,
                } => tools.push((id, name, arguments)),
                StreamChunk::Finish(f) => finishes.push(f),
                StreamChunk::Stalled(_) => {}
            }
        }
        (content, reasoning, tools, finishes)
    }

    fn spawn_gapped_server(parts: Vec<Vec<u8>>, gap_ms: u64) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 65536];
                let _ = stream.read(&mut buf);
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                for part in &parts {
                    let _ = stream.write_all(part);
                    let _ = stream.flush();
                    std::thread::sleep(std::time::Duration::from_millis(gap_ms));
                }
            }
        });
        format!("http://{}/v1", addr)
    }

    async fn drain_stall_stream(base: String, timeout: std::time::Duration) -> (String, bool) {
        let provider = Provider::new_without_cache(
            "test".to_string(),
            base,
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let (mut rx, _) = provider
            .chat_stream_realtime_with_stall_timeout(test_request(), Some(timeout))
            .await
            .expect("stream starts");
        let mut content = String::new();
        let mut stalled = false;
        while let Some(chunk) = rx.recv().await {
            match chunk {
                StreamChunk::Content(text) => content.push_str(&text),
                StreamChunk::Stalled(_) => {
                    stalled = true;
                    break;
                }
                _ => {}
            }
        }
        (content, stalled)
    }

    #[tokio::test]
    async fn live_stream_longer_than_the_stall_timeout_is_not_cut() {
        // Total duration (about 700 ms) exceeds the 400 ms timeout, but a chunk
        // arrives every 200 ms, so the inactivity timer keeps restarting.
        let base = spawn_gapped_server(
            sse(&[
                r#"{"choices":[{"index":0,"delta":{"content":"a"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"b"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"c"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"d"},"finish_reason":"stop"}]}"#,
            ]),
            200,
        );
        let (content, stalled) =
            drain_stall_stream(base, std::time::Duration::from_millis(400)).await;
        assert!(!stalled, "a steadily progressing stream must not be cut");
        assert_eq!(content, "abcd");
    }

    #[tokio::test]
    async fn keepalives_without_content_do_not_reset_the_stall_timer() {
        let mut parts = sse(&[r#"{"choices":[{"index":0,"delta":{"content":"x"}}]}"#]);
        for _ in 0..14 {
            parts.push(b": keep-alive\n\n".to_vec());
        }
        let base = spawn_gapped_server(parts, 100);
        let (content, stalled) =
            drain_stall_stream(base, std::time::Duration::from_millis(400)).await;
        assert!(stalled, "a silent stream must be reported as stalled");
        assert_eq!(content, "x");
    }

    #[tokio::test]
    async fn typed_stall_is_not_content_or_a_successful_finish() {
        let base = spawn_gapped_server(vec![b": keep-alive\n\n".to_vec(); 20], 100);
        let provider = Provider::new_without_cache(
            "test".to_string(),
            base,
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let (mut rx, _) = provider
            .chat_stream_realtime_with_stall_timeout(
                test_request(),
                Some(std::time::Duration::from_millis(300)),
            )
            .await
            .expect("stream starts");
        assert!(matches!(
            rx.recv().await,
            Some(StreamChunk::Stalled(StreamStall { .. }))
        ));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn realtime_grok_stream_keeps_reasoning_and_content() {
        let base = spawn_raw_server(
            "text/event-stream",
            sse(&[
                r#"{"id":"1","object":"chat.completion.chunk","model":"grok-4.7","choices":[{"index":0,"delta":{"reasoning_content":"Greeting.","role":"assistant"}}]}"#,
                r#"{"id":"1","object":"chat.completion.chunk","model":"grok-4.7","choices":[{"index":0,"delta":{"content":"Hey!","role":"assistant"}}]}"#,
                r#"{"id":"1","object":"chat.completion.chunk","model":"grok-4.7","choices":[{"index":0,"delta":{"content":" What are we building?"},"finish_reason":"end_turn"}]}"#,
                "[DONE]",
            ]),
        );
        let (content, reasoning, tools, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Hey! What are we building?");
        assert_eq!(reasoning, "Greeting.");
        assert!(tools.is_empty());
        assert_eq!(finishes.first().map(String::as_str), Some("end_turn"));
    }

    #[tokio::test]
    async fn realtime_error_event_in_2xx_stream_is_surfaced_not_empty() {
        // xAI-shaped error delivered as an SSE event on a 200 response.
        let base = spawn_raw_server(
            "text/event-stream",
            sse(&[
                r#"{"code":"Some resource has been exhausted","error":"Too many requests for grok-4.7, try again later"}"#,
            ]),
        );
        let (content, _, tools, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert!(content.starts_with("[API error:"), "{content}");
        assert!(content.contains("Too many requests"), "{content}");
        assert!(tools.is_empty());
        assert!(finishes.contains(&"error".to_string()));

        // OpenAI-shaped error object mid-stream, after some output.
        let base = spawn_raw_server(
            "text/event-stream",
            sse(&[
                r#"{"choices":[{"index":0,"delta":{"content":"Partial"}}]}"#,
                r#"{"error":{"message":"upstream overloaded","type":"server_error"}}"#,
            ]),
        );
        let (content, _, _, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert!(
            content.starts_with("Partial[API error: upstream overloaded"),
            "{content}"
        );
        assert!(finishes.contains(&"error".to_string()));
    }

    #[tokio::test]
    async fn realtime_plain_json_error_body_with_2xx_is_surfaced() {
        let base = spawn_raw_server(
            "application/json",
            vec![br#"{"code":"permission-denied","error":"Your team has used all available credits"}"#.to_vec()],
        );
        let (content, _, _, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert!(content.contains("permission-denied"), "{content}");
        assert!(content.contains("used all available credits"), "{content}");
        assert!(finishes.contains(&"error".to_string()));
    }

    #[tokio::test]
    async fn realtime_non_streamed_completion_body_is_recovered() {
        // A server that ignores `stream: true` and answers with one JSON body.
        let base = spawn_raw_server(
            "application/json",
            vec![br#"{"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hey there.","tool_calls":[{"id":"call_1","type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]},"finish_reason":"tool_calls"}]}"#.to_vec()],
        );
        let (content, _, tools, _) = collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Hey there.");
        assert_eq!(
            tools,
            vec![(
                "call_1".to_string(),
                "list_dir".to_string(),
                r#"{"path":"."}"#.to_string()
            )]
        );
    }

    #[tokio::test]
    async fn realtime_content_parts_array_and_unterminated_last_line() {
        let mut parts = sse(&[
            r#"{"choices":[{"index":0,"delta":{"content":[{"type":"text","text":"Hello"}]}}]}"#,
        ]);
        // Last event with no trailing newline before the connection closes.
        parts.push(br#"data: {"choices":[{"index":0,"delta":{"content":", world"},"finish_reason":"stop"}]}"#.to_vec());
        let base = spawn_raw_server("text/event-stream", parts);
        let (content, _, _, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Hello, world");
        assert_eq!(finishes.first().map(String::as_str), Some("stop"));
    }

    #[tokio::test]
    async fn realtime_utf8_split_across_network_chunks_is_intact() {
        let event = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Shields up 🛡 — ready\"}}]}\n\n";
        let bytes = event.as_bytes();
        let shield = event.find('🛡').unwrap();
        // Split in the middle of the 4-byte shield emoji.
        let parts = vec![bytes[..shield + 2].to_vec(), bytes[shield + 2..].to_vec()];
        let base = spawn_raw_server("text/event-stream", parts);
        let (content, _, _, _) = collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Shields up 🛡 — ready");
    }

    #[tokio::test]
    async fn realtime_tool_calls_still_stream_normally() {
        let base = spawn_raw_server(
            "text/event-stream",
            sse(&[
                r#"{"choices":[{"index":0,"delta":{"content":"Let me look around.","tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"glob","arguments":"{\"pattern\":"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"**/*.md\"}"}}]},"finish_reason":"tool_calls"}]}"#,
                "[DONE]",
            ]),
        );
        let (content, _, tools, finishes) =
            collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Let me look around.");
        assert_eq!(
            tools,
            vec![(
                "call_a".to_string(),
                "glob".to_string(),
                r#"{"pattern":"**/*.md"}"#.to_string()
            )]
        );
        assert_eq!(finishes.first().map(String::as_str), Some("tool_calls"));
    }

    #[test]
    fn stream_error_and_text_helpers() {
        let v: serde_json::Value =
            serde_json::from_str(r#"{"code":"permission-denied","error":"no credits"}"#).unwrap();
        assert_eq!(
            openai_stream_error(&v).as_deref(),
            Some("permission-denied: no credits")
        );
        let v: serde_json::Value =
            serde_json::from_str(r#"{"error":{"message":"bad","code":429}}"#).unwrap();
        assert_eq!(openai_stream_error(&v).as_deref(), Some("429: bad"));
        let v: serde_json::Value = serde_json::from_str(r#"{"error":null,"choices":[]}"#).unwrap();
        assert_eq!(openai_stream_error(&v), None);
        let parts: serde_json::Value = serde_json::from_str(
            r#"[{"type":"text","text":"a"},{"type":"output_text","text":"b"},{"type":"image_url"}]"#,
        )
        .unwrap();
        assert_eq!(openai_text(Some(&parts)).as_deref(), Some("ab"));
        assert_eq!(openai_text(Some(&serde_json::Value::Null)), None);
        // A body that is neither an error nor a completion is still reported.
        let out = recover_unstreamed_body("<html>502 Bad Gateway</html>");
        assert!(matches!(&out[0], StreamChunk::Content(c) if c.contains("502 Bad Gateway")));
        assert!(recover_unstreamed_body("   ").is_empty());
    }

    #[test]
    fn detects_unresolved_env_placeholders() {
        assert_eq!(
            unresolved_env_placeholder("${OPENAI_API_KEY}"),
            Some("OPENAI_API_KEY")
        );
        assert_eq!(unresolved_env_placeholder("ollama"), None);
        assert_eq!(unresolved_env_placeholder("${}"), None);
        assert_eq!(unresolved_env_placeholder("sk-${abc}"), None);
    }

    /// `chat_stream` collects the reply for callers that want it whole; it has
    /// to notice the same trouble as the live form.
    #[tokio::test]
    async fn a_collected_reply_reports_errors_and_keeps_split_characters() {
        let provider = |parts: Vec<Vec<u8>>| {
            Provider::new_without_cache(
                "test".to_string(),
                spawn_raw_server("text/event-stream", parts),
                "k".to_string(),
                ProviderKind::OpenAiCompatible,
                HashMap::new(),
            )
        };
        let event = "data: {\"choices\":[{\"delta\":{\"content\":\"café\"}}]}\n\n";
        let cut = event.find('é').unwrap() + 1;
        let split = provider(vec![
            event.as_bytes()[..cut].to_vec(),
            event.as_bytes()[cut..].to_vec(),
            b"data: [DONE]\n\n".to_vec(),
        ]);
        let (chunks, _) = split.chat_stream(test_request()).await.unwrap();
        assert_eq!(chunks.concat(), "café");

        let failed = provider(vec![
            b"data: {\"error\":{\"message\":\"overloaded\"}}\n\n".to_vec(),
        ]);
        let error = failed.chat_stream(test_request()).await.err().unwrap();
        assert!(error.to_string().contains("overloaded"), "{error}");
    }

    #[test]
    fn a_missing_key_names_the_providers_that_have_one() {
        let mut config = crate::config::Config::default();
        for provider in config.providers.values_mut() {
            if !provider.base_url.contains("127.0.0.1") {
                provider.api_key = "${NOT_SET_API_KEY}".to_string();
            }
        }
        assert_eq!(keyed_models_hint(&config), "");
        config.providers.get_mut("xai").unwrap().api_key = "a key".to_string();
        let hint = keyed_models_hint(&config);
        assert!(hint.contains("a key for: xai."), "{hint}");
        assert!(hint.contains("default_model = \"grok-4.7\""), "{hint}");
        assert!(hint.contains("--model grok-4.7"), "{hint}");
    }

    #[tokio::test]
    async fn unresolved_api_key_fails_before_sending() {
        let p = Provider::new_without_cache(
            "openai".to_string(),
            "http://127.0.0.1:9/v1".to_string(),
            "${OPENSHIELD_TEST_UNSET_KEY}".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let err = p.chat_stream(test_request()).await.err().unwrap();
        let msg = err.to_string();
        assert!(msg.contains("OPENSHIELD_TEST_UNSET_KEY"), "{msg}");
        assert!(msg.contains("openai"), "{msg}");
        let err = p.chat_stream_realtime(test_request()).await.err().unwrap();
        assert!(err.to_string().contains("OPENSHIELD_TEST_UNSET_KEY"));
    }

    #[test]
    fn context_overflow_errors_get_a_hint() {
        let body = r#"{"error":{"code":400,"message":"the request exceeds the available context size","type":"exceed_context_size_error"}}"#;
        assert!(is_context_overflow_error(body));
        assert!(is_context_overflow_error(
            r#"{"error":{"code":"context_length_exceeded"}}"#
        ));
        assert!(!is_context_overflow_error(r#"{"error":"invalid_api_key"}"#));
        let msg = format_api_error(reqwest::StatusCode::BAD_REQUEST, body);
        assert!(msg.contains("Context window exceeded"));
        assert!(msg.contains("num_ctx"));
    }

    #[tokio::test]
    async fn realtime_stream_returns_err_on_http_error() {
        let base = spawn_mock_server(
            "400 Bad Request",
            r#"{"error":{"message":"the request exceeds the available context size","type":"exceed_context_size_error"}}"#,
        );
        let p = Provider::new_without_cache(
            "ollama".to_string(),
            base,
            "ollama".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let err = p.chat_stream_realtime(test_request()).await.err().unwrap();
        assert!(err.to_string().contains("Context window exceeded"), "{err}");
        let err = p.chat_stream(test_request()).await.err().unwrap();
        assert!(err.to_string().contains("Context window exceeded"), "{err}");
    }

    use super::*;

    #[test]
    fn test_message_creation() {
        let msg = Message {
            role: "user".to_string(),
            content: "Hello".to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        assert_eq!(msg.role, "user");
        assert_eq!(msg.content, "Hello");
    }

    #[test]
    fn test_build_chat_body_merges_multiple_system_messages() {
        // Strict chat templates (stock Qwen3 / llama.cpp minijinja) reject any
        // system message that is not messages[0] with a 500 Jinja error.
        // build_chat_body must merge all system messages into one leading
        // system message for OpenAI-compatible providers.
        let provider = Provider::new(
            "test".to_string(),
            "http://127.0.0.1:1/v1".to_string(),
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            std::collections::HashMap::new(),
        );
        let msg = |role: &str, content: &str| Message {
            role: role.to_string(),
            content: content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let request = ChatRequest::new(
            "m".to_string(),
            vec![
                msg("system", "PROMPT-A"),
                msg("user", "hello"),
                msg("assistant", "hi there"),
                msg("system", "PROMPT-B"),
                msg("user", "again"),
                msg("system", "PROMPT-C"),
            ],
            false,
        );
        let body = provider.build_chat_body(&request);
        let messages = body["messages"].as_array().unwrap();
        // Exactly one system message, at index 0, with all contents merged.
        let system_msgs: Vec<_> = messages
            .iter()
            .filter(|m| m["role"].as_str() == Some("system"))
            .collect();
        assert_eq!(
            system_msgs.len(),
            1,
            "must merge to a single system message"
        );
        assert_eq!(messages[0]["role"].as_str(), Some("system"));
        let merged = messages[0]["content"].as_str().unwrap();
        assert!(merged.contains("PROMPT-A"));
        assert!(merged.contains("PROMPT-B"));
        assert!(merged.contains("PROMPT-C"));
        // Non-system order preserved.
        let roles: Vec<_> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "user"]);
    }

    #[test]
    fn test_build_chat_body_single_system_untouched() {
        let provider = Provider::new(
            "test".to_string(),
            "http://127.0.0.1:1/v1".to_string(),
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            std::collections::HashMap::new(),
        );
        let msg = |role: &str, content: &str| Message {
            role: role.to_string(),
            content: content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        };
        let request = ChatRequest::new(
            "m".to_string(),
            vec![msg("system", "ONLY"), msg("user", "hi")],
            false,
        );
        let body = provider.build_chat_body(&request);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"].as_str(), Some("ONLY"));
    }

    #[test]
    fn test_chat_request_serialization() {
        let request = ChatRequest::new(
            "gpt-4".to_string(),
            vec![
                Message {
                    role: "system".to_string(),
                    content: "You are a helpful assistant".to_string(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
                Message {
                    role: "user".to_string(),
                    content: "Hello".to_string(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
            ],
            false,
        );

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("gpt-4"));
        assert!(json.contains("system"));
        assert!(json.contains("user"));
    }

    #[test]
    fn test_chat_response_deserialization() {
        let json = r#"{
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "Hello!"
                    },
                    "finish_reason": "stop"
                }
            ],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }
        }"#;

        let response: ChatResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.choices.len(), 1);
        assert_eq!(response.choices[0].message.content, "Hello!");
        assert_eq!(response.usage.as_ref().unwrap().total_tokens, 15);
    }

    #[test]
    fn test_choice_creation() {
        let choice = Choice {
            message: Message {
                role: "assistant".to_string(),
                content: "Test".to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            },
            finish_reason: Some("stop".to_string()),
        };
        assert_eq!(choice.finish_reason, Some("stop".to_string()));
    }

    #[test]
    fn test_usage_creation() {
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
        };
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.total_tokens, 150);
    }

    #[test]
    fn test_provider_new() {
        let provider = Provider::new(
            "test".to_string(),
            "https://api.test.com".to_string(),
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        assert_eq!(provider.name, "test");
        assert_eq!(provider.base_url, "https://api.test.com");
        assert_eq!(provider.api_key, "test-key");
    }

    #[test]
    fn test_provider_build_openai_body() {
        let provider = Provider::new(
            "openai".to_string(),
            "https://api.openai.com/v1".to_string(),
            "key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let request = ChatRequest::new(
            "gpt-4".to_string(),
            vec![Message {
                role: "user".to_string(),
                content: "hi".to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            false,
        );
        let body = provider.build_chat_body(&request);
        assert_eq!(body["model"], "gpt-4");
        assert!(!body["messages"].as_array().unwrap().is_empty());
        assert!(body.get("stream_options").is_none());
    }

    #[test]
    fn open_ai_compatible_stream_body_includes_stream_options() {
        let provider = Provider::new(
            "openai".to_string(),
            "https://api.openai.com/v1".to_string(),
            "key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let request = ChatRequest::new(
            "gpt-4o".to_string(),
            vec![Message {
                role: "user".to_string(),
                content: "hi".to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            true,
        );
        let body = provider.build_chat_body(&request);
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);

        let xai = Provider::new(
            "xai".to_string(),
            "https://api.x.ai/v1".to_string(),
            "key".to_string(),
            ProviderKind::XaiOauth,
            HashMap::new(),
        );
        assert_eq!(
            xai.build_chat_body(&request)["stream_options"]["include_usage"],
            true
        );

        let anthropic = Provider::new(
            "anthropic".to_string(),
            "https://api.anthropic.com/v1".to_string(),
            "key".to_string(),
            ProviderKind::Anthropic,
            HashMap::new(),
        );
        assert!(
            anthropic
                .build_chat_body(&request)
                .get("stream_options")
                .is_none()
        );
        let codex = Provider::new(
            "codex".to_string(),
            "https://chatgpt.com/backend-api/codex".to_string(),
            "key".to_string(),
            ProviderKind::OpenAiCodex,
            HashMap::new(),
        );
        assert!(
            codex
                .build_chat_body(&request)
                .get("stream_options")
                .is_none()
        );
    }

    #[test]
    fn stream_usage_reads_openai_anthropic_and_responses() {
        let openai = serde_json::json!({
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 4,
                "total_tokens": 13,
                "completion_tokens_details": {"reasoning_tokens": 2},
                "prompt_tokens_details": {"cached_tokens": 5}
            }
        });
        let parsed = stream_usage_from_event(&ProviderKind::OpenAiCompatible, &openai).unwrap();
        assert_eq!(parsed.prompt_tokens, 9);
        assert_eq!(parsed.completion_tokens, 4);
        assert_eq!(parsed.reasoning_tokens, 2);
        assert_eq!(parsed.cached_tokens, 5);
        assert!(
            stream_usage_from_event(
                &ProviderKind::OpenAiCompatible,
                &serde_json::json!({"usage": null})
            )
            .is_none()
        );

        let start = serde_json::json!({
            "type": "message_start",
            "message": {"usage": {"input_tokens": 8, "output_tokens": 1, "cache_read_input_tokens": 3}}
        });
        let parsed = stream_usage_from_event(&ProviderKind::Anthropic, &start).unwrap();
        assert_eq!(parsed.prompt_tokens, 8);
        assert_eq!(parsed.completion_tokens, 0);
        assert_eq!(parsed.cached_tokens, 3);

        let delta = serde_json::json!({
            "type": "message_delta",
            "usage": {"output_tokens": 6}
        });
        let parsed = stream_usage_from_event(&ProviderKind::Anthropic, &delta).unwrap();
        assert_eq!(parsed.prompt_tokens, 0);
        assert_eq!(parsed.completion_tokens, 6);

        let done = serde_json::json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 7,
                    "output_tokens": 2,
                    "total_tokens": 9,
                    "output_tokens_details": {"reasoning_tokens": 1},
                    "input_tokens_details": {"cached_tokens": 4}
                }
            }
        });
        let parsed = stream_usage_from_event(&ProviderKind::OpenAiCodex, &done).unwrap();
        assert_eq!(parsed.prompt_tokens, 7);
        assert_eq!(parsed.completion_tokens, 2);
        assert_eq!(parsed.reasoning_tokens, 1);
        assert_eq!(parsed.cached_tokens, 4);
        assert!(
            stream_usage_from_event(
                &ProviderKind::Gemini,
                &serde_json::json!({"usageMetadata": {"totalTokenCount": 3}})
            )
            .is_none()
        );
    }

    #[test]
    fn test_provider_build_anthropic_body() {
        let provider = Provider::new(
            "anthropic".to_string(),
            "https://api.anthropic.com/v1".to_string(),
            "key".to_string(),
            ProviderKind::Anthropic,
            HashMap::new(),
        );
        let request = ChatRequest::new(
            "claude-sonnet-4".to_string(),
            vec![
                Message {
                    role: "system".to_string(),
                    content: "Be helpful".to_string(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
                Message {
                    role: "user".to_string(),
                    content: "hi".to_string(),
                    images: None,
                    tool_call_id: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
            ],
            false,
        );
        let body = provider.build_chat_body(&request);
        assert_eq!(body["model"], "claude-sonnet-4");
        assert_eq!(body["system"], "Be helpful");
        // System message should be filtered from messages array
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
    }

    #[test]
    fn test_provider_parse_anthropic_response() {
        let provider = Provider::new(
            "anthropic".to_string(),
            "https://api.anthropic.com/v1".to_string(),
            "key".to_string(),
            ProviderKind::Anthropic,
            HashMap::new(),
        );
        let json = r#"{
            "content": [{"type": "text", "text": "Hello!"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        let response = provider.parse_chat_response(json).unwrap();
        assert_eq!(response.choices[0].message.content, "Hello!");
        assert_eq!(response.usage.as_ref().unwrap().total_tokens, 15);
    }

    #[test]
    fn reasoning_effort_is_sent_only_when_set() {
        let p = Provider::new_without_cache(
            "xai".to_string(),
            "http://127.0.0.1:9/v1".to_string(),
            "k".to_string(),
            ProviderKind::XaiOauth,
            HashMap::new(),
        );
        let mut req = test_request();
        req.model = "grok-4.7".to_string();
        assert!(p.build_chat_body(&req).get("reasoning_effort").is_none());
        for level in ["low", "medium", "high", "xhigh"] {
            req.reasoning_effort = Some(level.to_string());
            assert_eq!(p.build_chat_body(&req)["reasoning_effort"], level);
        }
    }

    #[test]
    fn xai_static_key_ignores_placeholders_and_blanks() {
        assert_eq!(xai_static_key("${XAI_API_KEY}"), None);
        assert_eq!(xai_static_key("   "), None);
        assert_eq!(xai_static_key(""), None);
        assert_eq!(xai_static_key(" xai-abc "), Some("xai-abc"));
    }

    /// Accept one HTTP request, hand back its raw text, reply with `sse_body`.
    fn spawn_capturing_server(
        sse_body: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Some(mut stream) = listener.incoming().flatten().next() {
                let mut raw = Vec::new();
                let mut buf = [0u8; 65536];
                // Read headers, then Content-Length bytes of body.
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some(idx) = text.find("\r\n\r\n") {
                        let len = text[..idx]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if raw.len() >= idx + 4 + len {
                            break;
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&raw).to_string());
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(sse_body.as_bytes());
            }
        });
        (format!("http://{}/v1", addr), rx)
    }

    #[tokio::test]
    async fn xai_provider_with_api_key_sends_bearer_and_reasoning_effort() {
        let (base, rx) = spawn_capturing_server(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        // A resolved api_key on an `xai_oauth` provider must be used as the
        // bearer directly; no OAuth token file is needed.
        let p = Provider::new_without_cache(
            "xai".to_string(),
            base,
            "xai-test-key".to_string(),
            ProviderKind::XaiOauth,
            HashMap::new(),
        );
        let mut req = test_request();
        req.model = "grok-4.7".to_string();
        req.reasoning_effort = Some("xhigh".to_string());
        let (mut stream, _) = p.chat_stream_realtime(req).await.expect("stream starts");
        let mut content = String::new();
        while let Some(chunk) =
            tokio::time::timeout(std::time::Duration::from_secs(10), stream.recv())
                .await
                .expect("stream finished")
        {
            if let StreamChunk::Content(c) = chunk {
                content.push_str(&c);
            }
        }
        assert_eq!(content, "ok");
        let raw = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(
            raw.to_ascii_lowercase()
                .contains("authorization: bearer xai-test-key"),
            "{raw}"
        );
        let body: serde_json::Value =
            serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "grok-4.7");
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[tokio::test]
    async fn sse_usage_chunk_updates_session_counters() {
        reset_session_usage();
        let fixture = sse(&[
            r#"{"id":"1","choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
            r#"{"id":"1","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15,"completion_tokens_details":{"reasoning_tokens":2},"prompt_tokens_details":{"cached_tokens":3}}}"#,
            "[DONE]",
        ]);
        let base = spawn_raw_server("text/event-stream", fixture.clone());
        let (content, _, _, _) = collect_realtime(base, ProviderKind::OpenAiCompatible).await;
        assert_eq!(content, "Hi");
        let usage = session_token_usage();
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.reasoning_tokens, 2);
        assert_eq!(usage.cache_read_tokens, 3);
        assert!(usage.cost_usd > 0.0);
        let (total, _) = get_session_usage();
        assert_eq!(total, 15);

        reset_session_usage();
        let base = spawn_raw_server("text/event-stream", fixture);
        let p = Provider::new_without_cache(
            "openai".to_string(),
            base,
            "test-key".to_string(),
            ProviderKind::OpenAiCompatible,
            HashMap::new(),
        );
        let mut req = test_request();
        req.model = "gpt-4o".to_string();
        let (chunks, _) = p.chat_stream(req).await.expect("chat_stream");
        assert_eq!(chunks.join(""), "Hi");
        let usage = session_token_usage();
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.reasoning_tokens, 2);
        assert_eq!(usage.cache_read_tokens, 3);
    }
}
