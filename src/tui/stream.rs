use std::collections::HashMap;
use std::time::Instant;

use crate::memory::ToolCall;
use crate::providers::{Message, StreamMetrics};
use crate::tools::ToolSuggestion;
use chrono::Utc;
use uuid::Uuid;

use super::{App, AppMode, build_inline_tool_render};

/// Events sent from the background streaming task to the main TUI loop.
#[derive(Debug)]
pub(crate) enum StreamEvent {
    /// Streaming started — show the user that we're waiting.
    Start,
    /// A content chunk arrived (for true streaming UIs).
    Chunk(String),
    /// A reasoning/thinking chunk arrived (shown in real-time before response).
    ReasoningChunk(String),
    /// The full response is complete.
    ResponseComplete {
        content: String,
        metrics: StreamMetrics,
    },
    /// A tool was invoked and returned a result.
    ToolResult {
        name: String,
        args: String,
        result: String,
        success: bool,
    },
    /// Follow-up assistant message after tool execution.
    FollowUp(String),
    /// Text the model wrote alongside its tool calls, before the tools ran.
    /// Shown as its own assistant message so it is not lost when the
    /// follow-up replaces the turn's final content.
    InterimAssistant(String),
    /// Multi-model secondary response.
    MultiModelResponse {
        name: String,
        content: String,
        metrics: StreamMetrics,
    },
    /// Switch to tool-approval mode.
    #[allow(dead_code)]
    SetPendingSuggestion(ToolSuggestion),
    /// Multi-file edit batch pending approval.
    #[allow(dead_code)]
    SetPendingBatch(crate::tools::ToolBatch),
    /// The harness holds a tool call until the user answers.
    ApprovalNeeded(super::approval::Question),
    /// An error occurred.
    Error(String),
    /// A system/info message (e.g. auto-execution notice).
    SystemMessage(String),
    /// Streaming finished (success or error).
    Done,
    /// Batched tool results from multi-tool execution (collapsed display).
    ToolResultsBatch { results: Vec<ToolResultEntry> },
    /// Assistant message with tool_calls that must be added to model_messages history.
    /// Sent when the model uses native function calling so the tool_call_id chain is preserved.
    #[allow(dead_code)]
    AssistantToolCall {
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<crate::providers::ToolCallRequest>,
    },
}

/// A single tool result for batched display.
#[derive(Debug, Clone)]
pub(crate) struct ToolResultEntry {
    pub name: String,
    pub args: String,
    pub result: String,
    pub success: bool,
}

/// A secondary model response attached to a primary assistant message.
#[derive(Debug, Clone)]
pub(crate) struct SecondaryResponse {
    pub model_name: String,
    pub content: String,
    pub latency_ms: u64,
    pub tokens: u32,
}

/// Per-agent streaming state for swarm mode.
#[derive(Debug, Clone)]
pub(crate) struct AgentStreamState {
    #[allow(dead_code)]
    pub agent_id: String,
    #[allow(dead_code)]
    pub agent_name: String,
    #[allow(dead_code)]
    pub role: String,
    pub content: String,
    pub is_streaming: bool,
    pub tool_results: Vec<(String, String, bool)>, // (tool_name, result, success)
}

pub(crate) fn apply_stream_event(app: &mut App, event: StreamEvent) {
    use super::{
        detect_high_confidence_suggestion, generate_edit_diff, parse_embedded_tools,
        stream_model_response_task, strip_think_tags, strip_tool_lines,
    };
    match event {
        StreamEvent::Start => {
            app.is_streaming = true;
            app.streaming_content.clear();
            app.reasoning_content.clear();
            app.is_reasoning = false;
            app.stream_start_time = Some(Instant::now());
        }
        StreamEvent::Chunk(chunk) => {
            let cleaned = strip_think_tags(&chunk);
            app.streaming_content.push_str(&strip_tool_lines(&cleaned));
        }
        StreamEvent::ReasoningChunk(chunk) => {
            let cleaned = strip_tool_lines(&chunk);
            app.reasoning_content.push_str(&cleaned);
            app.is_reasoning = true;
        }
        StreamEvent::ResponseComplete { content, metrics } => {
            app.is_streaming = false;
            app.stream_start_time = None;
            app.session_perf.record_response(&metrics);
            let _ = app.memory.save_performance_metric(
                "first_token",
                &app.model,
                metrics.first_token_latency_ms,
                Some(&format!("cached={}", metrics.cached)),
            );
            let _ = app.memory.save_performance_metric(
                "total_latency",
                &app.model,
                metrics.total_latency_ms,
                Some(&format!("tokens={}", metrics.tokens_generated)),
            );

            let reasoning_to_save = Some(app.reasoning_content.clone());

            let embedded_tools = parse_embedded_tools(&content);
            if !embedded_tools.is_empty() {
                let display_content = strip_think_tags(&strip_tool_lines(&content));
                if !display_content.trim().is_empty() {
                    app.add_assistant_message(display_content, reasoning_to_save, None);
                } else {
                    if let Some(ref r) = reasoning_to_save {
                        app.add_assistant_message("".to_string(), Some(r.clone()), None);
                    }
                }
                for (tool_name, args) in &embedded_tools {
                    std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                        role: "assistant".to_string(),
                        content: format!("TOOL:{} {}", tool_name, args),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }
            } else if content.starts_with("TOOL:") || content.starts_with("TOOL.") {
                let rest = &content[5..];
                let parts: Vec<&str> = rest.splitn(2, ' ').collect();
                if !parts.is_empty() {
                    let tool_name = parts[0].trim().to_string();
                    let args = parts.get(1).unwrap_or(&"").trim().to_string();
                    app.add_assistant_message(
                        format!("🔧 Using tool: {} {}", tool_name, args),
                        reasoning_to_save.clone(),
                        None,
                    );
                    std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                        role: "assistant".to_string(),
                        content: format!("TOOL:{} {}", tool_name, args),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                }
            } else {
                let clean_content = strip_think_tags(&content);
                if clean_content.trim().is_empty() {
                    // Empty completion — re-prompt ONCE via the circuit breaker
                    // instead of dead-ending the turn. Reasoning models can burn
                    // the whole completion budget on reasoning_content and return
                    // empty content; a silent dead turn forces the user to notice
                    // and retry manually.
                    app.empty_response_count += 1;
                    if app.empty_response_count < 2 {
                        app.add_system_message(
                            "⚠️ Response was empty — re-prompting...".to_string(),
                        );
                        // Never inject an empty assistant turn — it poisons the
                        // next request. Nudge as user only.
                        std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                            role: "user".to_string(),
                            content: "Your previous response came back empty. Provide a complete reply to the conversation above.".to_string(),
                            images: None,
                            tool_call_id: None,
                            tool_calls: None,
                            reasoning_content: None,
                        });
                        app.is_streaming = true;
                        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                        app.stream_rx = Some(rx);
                        let provider = app.provider.clone();
                        let model = app.model.clone();
                        let model_config = app.model_config.clone();
                        let model_messages = (*app.model_messages).clone();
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
                    } else {
                        // Second consecutive empty — give up gracefully. Never
                        // persist an empty assistant message (in the transcript it
                        // reads as a silent mid-turn death, and in history it
                        // poisons the next request).
                        app.add_system_message(
                            "⚠️ Model returned an empty response twice. The turn ended without a reply — try re-sending."
                                .to_string(),
                        );
                        app.empty_response_count = 0;
                    }
                } else {
                    app.empty_response_count = 0;
                    app.add_assistant_message(clean_content.clone(), reasoning_to_save, None);
                }
                if app.should_auto_continue(&clean_content) {
                    app.auto_continue();
                } else if let Some(suggestion) = detect_high_confidence_suggestion(&content) {
                    match app
                        .security_engine
                        .check_tool_call(&suggestion.tool_name, &suggestion.args)
                    {
                        crate::security::SecurityDecision::RequireApproval {
                            reason: _,
                            risk_level,
                        } => {
                            let tool_name = suggestion.tool_name.clone();
                            app.pending_suggestion = Some(suggestion);
                            app.mode = AppMode::ToolApproval;
                            app.tool_approval_shown_at = Some(Instant::now());
                            app.add_system_message(format!(
                                "🔒 Tool '{}' requires approval (risk: {:?}) — press y/n",
                                tool_name, risk_level
                            ));
                        }
                        crate::security::SecurityDecision::Deny { reason } => {
                            app.add_system_message(format!(
                                "🚫 Tool '{}' blocked: {}",
                                suggestion.tool_name, reason
                            ));
                        }
                        crate::security::SecurityDecision::Allow => {}
                    }
                }
            }
        }
        StreamEvent::ToolResultsBatch { results } => {
            let mut groups: HashMap<String, (usize, usize)> = HashMap::new();
            for r in &results {
                let entry = groups.entry(r.name.clone()).or_insert((0, 0));
                if r.success {
                    entry.0 += 1;
                } else {
                    entry.1 += 1;
                }
            }
            let total = results.len();
            let mut summary = format!("📊 Tool results ({} total):\n", total);
            let mut names: Vec<&String> = groups.keys().collect();
            names.sort();
            for name in names {
                let (ok, err) = groups[name];
                if ok > 0 && err == 0 {
                    summary.push_str(&format!("  ✅ {} × {}\n", name, ok));
                } else if ok > 0 && err > 0 {
                    summary.push_str(&format!("  ⚠️ {}: {} ok, {} failed\n", name, ok, err));
                } else {
                    summary.push_str(&format!("  ❌ {}: {} failed\n", name, err));
                }
            }
            app.add_system_message(summary);

            for r in &results {
                // Show inline diffs/previews for code-writing tools in the batch.
                if let Some(render) = build_inline_tool_render(&r.name, &r.args) {
                    let display = if r.success {
                        format!("Result: {}", crate::utils::truncate_str(&r.result, 200))
                    } else {
                        format!("Tool execution failed: {}", r.result)
                    };
                    app.add_tool_render_message(render, display);
                }
                let tool_call = ToolCall {
                    id: Uuid::new_v4().to_string(),
                    session_id: app.session_id.clone(),
                    tool_name: r.name.clone(),
                    args: r.args.clone(),
                    result: r.result.clone(),
                    success: r.success,
                    created_at: Utc::now(),
                };
                let _ = app.memory.save_tool_call(&tool_call);
                if r.success {
                    app.tool_calls_count += 1;
                }
                if let Some(ref evolution) = app.evolution {
                    evolution.track_tool_outcome(&r.name, r.success, 0);
                }
                // CRITICAL FIX: Don't push to model_messages here.
                // The individual ToolResult events already push to model_messages,
                // or the tool chain handles it directly. Pushing here causes duplicates.
            }
        }
        StreamEvent::ToolResult {
            name,
            args,
            result,
            success,
        } => {
            let display = if success {
                format!("Result: {}", crate::utils::truncate_str(&result, 200))
            } else {
                format!("Tool execution failed: {}", result)
            };
            // Show the actual code written/edited inline in the scrollback.
            if let Some(render) = build_inline_tool_render(&name, &args) {
                app.add_tool_render_message(render, display);
            } else {
                app.add_system_message(display);
            }

            let tool_call = ToolCall {
                id: Uuid::new_v4().to_string(),
                session_id: app.session_id.clone(),
                tool_name: name.clone(),
                args: args.clone(),
                result: result.clone(),
                success,
                created_at: Utc::now(),
            };
            let _ = app.memory.save_tool_call(&tool_call);
            if success {
                app.tool_calls_count += 1;
            }

            if let Some(ref evolution) = app.evolution {
                evolution.track_tool_outcome(&name, success, 0);
            }

            // Cap tool results entering model_messages: uncapped results
            // (multi-MB sqlite dumps, file reads) bloat history, and every
            // subsequent turn deep-clones that history for the stream task.
            // 10K chars keeps the model's context useful while bounding churn.
            const MAX_TOOL_RESULT_CHARS: usize = 10_000;
            let capped_result = if result.chars().count() > MAX_TOOL_RESULT_CHARS {
                let truncated: String = result.chars().take(MAX_TOOL_RESULT_CHARS).collect();
                format!(
                    "{}…[truncated, {} chars total]",
                    truncated,
                    result.chars().count()
                )
            } else {
                result.clone()
            };
            std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                role: "user".to_string(),
                content: format!("Tool result: {}", capped_result),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            });
        }
        StreamEvent::InterimAssistant(content) => {
            let clean = strip_think_tags(&strip_tool_lines(&content));
            if !clean.trim().is_empty() {
                app.add_assistant_message(clean, None, None);
            }
        }
        StreamEvent::FollowUp(content) => {
            // FollowUp is the final response after autonomous tool execution.
            // The background task should have already handled all tool loops.
            // If tools somehow appear here, display them as part of the message.
            let embedded_tools = parse_embedded_tools(&content);
            if !embedded_tools.is_empty() {
                // Model output tools in what should be the final response.
                // Display with a warning — the background task may have missed these.
                let display_content = strip_think_tags(&content);
                app.add_system_message(
                    "⚠️ Model output tools in final response. These were not re-executed."
                        .to_string(),
                );
                app.add_assistant_message(display_content, None, None);
                return;
            }

            let trimmed = content.trim();
            if trimmed.is_empty() {
                app.empty_response_count += 1;
                if app.empty_response_count >= 2 {
                    app.add_system_message(
                        "⚠️ Model returned empty synthesis. Showing raw tool results:".to_string(),
                    );
                    let mut found_results = Vec::new();
                    for msg in app.model_messages.iter().rev().take(20) {
                        if msg.role == "user" && msg.content.starts_with("Tool result:") {
                            found_results.push(msg.content.clone());
                        }
                    }
                    if found_results.is_empty() {
                        app.add_system_message("No recent tool results to display.".to_string());
                    } else {
                        for result in found_results.iter().rev() {
                            app.add_system_message(result.clone());
                        }
                    }
                    app.empty_response_count = 0;
                } else {
                    app.add_system_message(
                        "⚠️ Response was empty — re-prompting for synthesis...".to_string(),
                    );
                    // Never inject an empty assistant turn into model_messages —
                    // a blank assistant message poisons the NEXT request (provider
                    // 400s or further empty completions). Nudge as user only.
                    std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                        role: "user".to_string(),
                        content: "Provide a COMPLETE synthesis of the tool results. Explain what was found, what it means, and the next step.".to_string(),
                        images: None,
                        tool_call_id: None,
                        tool_calls: None,
                        reasoning_content: None,
                    });
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    app.stream_rx = Some(rx);
                    let provider = app.provider.clone();
                    let model = app.model.clone();
                    let model_config = app.model_config.clone();
                    let model_messages = (*app.model_messages).clone();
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
                }
            } else {
                app.empty_response_count = 0;
                let clean = strip_think_tags(&content);
                app.add_assistant_message(clean.clone(), None, None);
                if app.should_auto_continue(&clean) {
                    app.auto_continue();
                }
            }
        }
        StreamEvent::MultiModelResponse {
            name,
            content,
            metrics,
        } => {
            if !content.is_empty()
                && let Some(last_idx) = app.messages.iter().rposition(|m| m.role == "assistant")
            {
                app.messages[last_idx]
                    .multi_model_responses
                    .push(SecondaryResponse {
                        model_name: name,
                        content,
                        latency_ms: metrics.total_latency_ms,
                        tokens: metrics.tokens_generated,
                    });
            }
        }
        StreamEvent::ApprovalNeeded(question) => app.approvals.ask(question),
        StreamEvent::SetPendingBatch(batch) => {
            app.pending_batch = Some(batch);
            app.batch_selected = 0;
            app.add_system_message(
                "🔧 Multi-file edit batch received. Use /approve or /reject to handle.".to_string(),
            );
        }
        StreamEvent::SetPendingSuggestion(suggestion) => {
            if suggestion.tool_name == "edit"
                && let Some(diff) = generate_edit_diff(&suggestion.args)
            {
                app.pending_diff = Some(diff);
                app.pending_suggestion = Some(suggestion);
                app.mode = AppMode::DiffPreview;
                app.diff_scroll = 0;
                return;
            }
            app.pending_suggestion = Some(suggestion);
            app.mode = AppMode::ToolApproval;
            app.tool_approval_shown_at = Some(Instant::now());
        }
        StreamEvent::Error(msg) => {
            app.is_streaming = false;
            app.is_reasoning = false;
            app.reasoning_content.clear();
            app.stream_start_time = None;
            app.add_system_message(msg);
        }
        StreamEvent::SystemMessage(msg) => {
            if msg.starts_with("🔧 Tool") {
                if let Some(idx) = app.last_progress_msg_idx
                    && idx < app.messages.len()
                {
                    app.messages[idx].content = msg;
                    return;
                }
                app.add_system_message(msg);
                app.last_progress_msg_idx = Some(app.messages.len() - 1);
            } else {
                app.last_progress_msg_idx = None;
                app.add_system_message(msg);
            }
        }
        StreamEvent::AssistantToolCall {
            content,
            reasoning,
            tool_calls,
        } => {
            // Add the assistant message with tool_calls to model_messages so that
            // subsequent tool result messages have a matching tool_call_id.
            std::sync::Arc::make_mut(&mut app.model_messages).push(Message {
                role: "assistant".to_string(),
                content,
                images: None,
                tool_call_id: None,
                tool_calls: Some(tool_calls),
                reasoning_content: reasoning,
            });
        }
        StreamEvent::Done => {
            app.is_streaming = false;
            app.is_reasoning = false;
            app.reasoning_content.clear();
            app.stream_start_time = None;
        }
    }
}
