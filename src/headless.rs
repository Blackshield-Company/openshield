//! Headless / CI-CD mode for OpenShield
//!
//! Run OpenShield non-interactively: `openshield headless "implement feature X"`
//! Outputs structured JSON or plain text for piping into other tools.
//!
//! Features:
//!   --yolo          Run every tool call but sudo and sensitive paths
//!   --autonomous    Like --yolo, and test and commit the result
//!   --json          Output NDJSON for structured consumption
//!   --timeout       Max seconds to run (default: 300)
//!   --max-turns     Max model requests for the whole run, tool rounds
//!                   included (default: 50)
//!   --model         Override model for this run
//!   --output        Write output to file instead of stdout

#![allow(dead_code)]

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::harness::{HarnessConfig, HarnessEngine, HarnessEvent};
use crate::security::SecurityEngine;

/// Structured output event for --json mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HeadlessEvent {
    Start {
        task: String,
        model: String,
        timestamp: String,
    },
    Thought {
        content: String,
        turn: usize,
        timestamp: String,
    },
    ToolCall {
        name: String,
        args: String,
        turn: usize,
        timestamp: String,
    },
    ToolResult {
        name: String,
        output: String,
        success: bool,
        turn: usize,
        timestamp: String,
    },
    Error {
        message: String,
        turn: usize,
        timestamp: String,
    },
    Complete {
        summary: String,
        total_turns: usize,
        duration_secs: u64,
        timestamp: String,
        /// Prompt/input tokens observed for the run. Missing in older events.
        #[serde(default)]
        input_tokens: u64,
        /// Input tokens excluding provider cache reads. Missing in older events.
        #[serde(default)]
        uncached_input_tokens: u64,
        /// Completion/output tokens observed for the run.
        #[serde(default)]
        output_tokens: u64,
        /// Reasoning tokens, when the provider reports them.
        #[serde(default)]
        reasoning_tokens: u64,
        /// Cache-read tokens, when the provider reports them.
        #[serde(default)]
        cache_read_tokens: u64,
        /// Estimated USD cost, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
}

type EngineOutcome = (
    String,
    usize,
    Option<String>,
    u64,
    u64,
    Option<f64>,
    u64,
    u64,
);

/// The run's allowance of model requests: `--max-turns`.
///
/// A turn is one request to the model plus one more for every round of
/// tool calls it makes. The limit once applied to the turns and again to
/// the tool rounds inside each turn, so `--max-turns 50` allowed 50 turns
/// of 50 rounds: 2,500 requests where 50 were asked for. Both now draw on
/// the one allowance.
struct TurnBudget {
    limit: usize,
    used: usize,
}

impl TurnBudget {
    fn new(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    /// Whether another turn may start.
    fn has_room(&self) -> bool {
        self.used < self.limit
    }

    /// Tool rounds the next turn may take: what is left after the turn's
    /// own first request.
    fn tool_rounds_for_next_turn(&self) -> usize {
        self.limit.saturating_sub(self.used + 1)
    }

    /// Count a finished turn that took `tool_rounds` tool rounds.
    fn charge(&mut self, tool_rounds: usize) {
        self.used = self.used.saturating_add(1 + tool_rounds);
    }
}

/// Headless execution configuration.
#[derive(Debug, Clone)]
pub struct HeadlessConfig {
    /// Directory holding config.toml for embedded hosts; `None` is the
    /// user's own config directory.
    pub config_dir: Option<std::path::PathBuf>,
    pub task: String,
    pub yolo: bool,
    /// Like `yolo` (every call but sudo and sensitive paths runs unasked),
    /// and tests and commits the result.
    pub autonomous: bool,
    pub json: bool,
    pub timeout_secs: u64,
    pub max_turns: usize,
    pub model: Option<String>,
    pub output_file: Option<String>,
    pub stream_stall_retries: Option<u32>,
    pub stream_stall_timeout: Option<Duration>,
    pub stream_retry_base_delay: Option<Duration>,
}

impl HeadlessConfig {
    fn load_app_config(&self) -> crate::config::Config {
        match &self.config_dir {
            Some(dir) => crate::config::Config::load_from_dir(dir),
            None => crate::config::Config::load_or_default(),
        }
        .unwrap_or_default()
    }
}

impl Default for HeadlessConfig {
    fn default() -> Self {
        Self {
            config_dir: None,
            task: String::new(),
            yolo: false,
            autonomous: false,
            json: false,
            timeout_secs: 300,
            max_turns: 50,
            model: None,
            output_file: None,
            stream_stall_retries: None,
            stream_stall_timeout: None,
            stream_retry_base_delay: None,
        }
    }
}

/// Run a task in headless mode with full tool execution.
/// Returns the final summary string.
///
/// The harness engine (and its `MemoryStore`) is not `Send`, so the actual engine
/// work is run inside `tokio::task::spawn_blocking` with a local single-threaded
/// runtime. The outer async future is therefore `Send` and can be spawned on the
/// main tokio runtime.
/// Run a headless task with the live MCP pool attached.
///
/// The pool is the process-wide one ([crate::mcp::session]): if `serve` or the
/// TUI already runs it, this run reuses those connections; otherwise it starts
/// them and stops them again when the run ends, on success and on error, so no
/// MCP server is left behind.
pub async fn run_headless(
    config: HeadlessConfig,
    provider: crate::providers::Provider,
    model: String,
    security: SecurityEngine,
    event_tx: Option<mpsc::UnboundedSender<HeadlessEvent>>,
) -> Result<String> {
    run_headless_until(
        config,
        provider,
        model,
        security,
        event_tx,
        std::future::pending(),
    )
    .await
}

/// [`run_headless`], stopped early when `cancel` resolves (the client that
/// asked for the run went away). The run's processes are killed and its MCP
/// servers released exactly as at a normal end.
pub async fn run_headless_until(
    config: HeadlessConfig,
    provider: crate::providers::Provider,
    model: String,
    security: SecurityEngine,
    event_tx: Option<mpsc::UnboundedSender<HeadlessEvent>>,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<String> {
    let process_owner = crate::process::new_owner();
    let app_config = config.load_app_config();
    let lease = crate::mcp::session::acquire(&app_config).await;
    // An embedded host watches its own directory (`AppState::start_background`).
    if config.config_dir.is_none()
        && let Some(dir) = crate::mcp::view::ConfigWatch::default_dir()
    {
        crate::mcp::session::watch_config(dir);
    }
    // The engine runs on a blocking thread, which dropping its future does
    // not stop. It watches this channel: a value, or the sender going away
    // (this future dropped), ends the run.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(());
    let run = async {
        // First chance for the servers to come up: the tool list of a run is
        // fixed when its first request is built.
        crate::mcp::session::wait_until_settled(Duration::from_secs(10)).await;
        run_headless_inner(
            config,
            provider,
            model,
            security,
            event_tx,
            process_owner,
            stop_rx,
        )
        .await
    };
    let result = tokio::select! {
        result = run => result,
        _ = cancel => Err(anyhow::anyhow!("Run cancelled")),
        _ = crate::shutdown::requested() => {
            Err(anyhow::anyhow!("Run stopped: OpenShield is shutting down"))
        }
        signal = crate::mcp::session::termination_signal(),
            if !crate::shutdown::signals_handled() =>
        {
            let _ = stop_tx.send(());
            crate::capabilities::web::close_browser_session();
            crate::process::kill_all();
            let _ = tokio::time::timeout(Duration::from_secs(5), lease.release()).await;
            crate::process::kill_all();
            std::process::exit(128 + signal);
        }
    };
    let _ = stop_tx.send(());
    crate::process::kill_owner(process_owner);
    // Once the engine is gone nothing starts a command any more. One that it
    // started while the others were being killed is caught by the second kill.
    let _ = tokio::time::timeout(Duration::from_secs(3), stop_tx.closed()).await;
    crate::capabilities::web::close_browser_session();
    crate::process::kill_owner(process_owner);
    let _ = tokio::time::timeout(Duration::from_secs(5), lease.release()).await;
    result
}

async fn run_headless_inner(
    config: HeadlessConfig,
    _provider: crate::providers::Provider,
    _model: String,
    security: SecurityEngine,
    event_tx: Option<mpsc::UnboundedSender<HeadlessEvent>>,
    process_owner: crate::process::ProcessOwner,
    mut stop: tokio::sync::watch::Receiver<()>,
) -> Result<String> {
    let start = Instant::now();
    // The counters are process-wide; `serve` and the TUI run many.
    let usage_before = crate::providers::session_token_usage();
    let is_autonomous = config.autonomous || config.yolo;
    // Unattended runs skip the risk prompts through the security engine, which
    // still refuses sudo and sensitive paths. Nothing here can answer a prompt,
    // so a call that still needs approval is not run.
    if is_autonomous {
        security.set_yolo_mode(true);
        security.set_autonomous_mode(true);
    }
    let now = || chrono::Utc::now().to_rfc3339();

    let app_config = config.load_app_config();
    let model = config
        .model
        .clone()
        .unwrap_or_else(|| app_config.default_model.clone());

    emit(
        &event_tx,
        HeadlessEvent::Start {
            task: config.task.clone(),
            model: model.clone(),
            timestamp: now(),
        },
    );

    // Move engine work into a blocking thread with a local runtime so that the
    // non-Send `MemoryStore` / `HarnessEngine` never cross a multi-threaded await.
    let event_tx_blocking = event_tx.clone();
    let config_blocking = config.clone();
    let model_for_blocking = model.clone();

    let handle = tokio::task::spawn_blocking(move || -> Result<EngineOutcome> {
        let _work = crate::shutdown::Work::start();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build local runtime for headless harness")?;

        let work = async {
            let mut app_config = config_blocking.load_app_config();
            if let Some(retries) = config_blocking.stream_stall_retries {
                app_config.autonomy.headless_stream_stall_retries = retries;
            }
            let harness_config = HarnessConfig {
                primary_model: model_for_blocking.clone(),
                max_tool_loops: config_blocking.max_turns,
                multi_model_enabled: false,
                memory_context_limit: 0,
                skills_enabled: false,
                secondary_models: Vec::new(),
                process_owner: Some(process_owner),
                headless_mode: true,
                stream_stall_timeout: config_blocking.stream_stall_timeout,
                stream_retry_base_delay: config_blocking.stream_retry_base_delay,
            };

            let memory = crate::memory::MemoryStore::new(&app_config.memory_db_path)?;
            let mut engine =
                HarnessEngine::new_with_security(harness_config, app_config, memory, security)?;

            let mut summary = String::new();
            let mut turn = 0usize;
            let mut output_tokens = 0u64;
            let mut cost_usd = 0.0f64;
            let mut saw_cost = false;
            let mut consecutive_errors = 0usize;
            let max_consecutive_errors = 3;
            let mut user_message = config_blocking.task.clone();
            // Set when the run is aborted because the model/provider kept failing.
            let mut fatal_error: Option<String> = None;
            let now = || chrono::Utc::now().to_rfc3339();
            let mut completed = false;
            let mut budget = TurnBudget::new(config_blocking.max_turns);

            while budget.has_room() {
                if start.elapsed() > Duration::from_secs(config_blocking.timeout_secs) {
                    let msg = format!("Timeout after {} seconds", config_blocking.timeout_secs);
                    emit(
                        &event_tx_blocking,
                        HeadlessEvent::Error {
                            message: msg.clone(),
                            turn,
                            timestamp: now(),
                        },
                    );
                    summary.push_str(&msg);
                    summary.push('\n');
                    fatal_error = Some(msg);
                    break;
                }

                turn += 1;
                engine.set_max_tool_loops(budget.tool_rounds_for_next_turn());
                let (h_tx, mut h_rx) = mpsc::unbounded_channel();

                let remaining = Duration::from_secs(config_blocking.timeout_secs)
                    .saturating_sub(start.elapsed());
                let deadline = tokio::time::Instant::now() + remaining;
                let (turn_result, turn_timed_out) = match tokio::time::timeout(
                    remaining,
                    engine.run_turn_streaming_with_deadline(
                        &user_message,
                        h_tx,
                        true,
                        Some(deadline),
                    ),
                )
                .await
                {
                    Ok(result) => (result, false),
                    Err(_) => (
                        Err(anyhow::anyhow!(
                            "Timeout after {} seconds",
                            config_blocking.timeout_secs
                        )),
                        true,
                    ),
                };

                if turn_timed_out {
                    h_rx.close();
                }
                budget.charge(engine.state().tool_rounds_last_turn);
                let mut turn_content = String::new();
                while let Some(event) = h_rx.recv().await {
                    match event {
                        HarnessEvent::Start
                        | HarnessEvent::Done
                        | HarnessEvent::SystemMessage(_) => {}
                        HarnessEvent::Chunk(c) => turn_content.push_str(&c),
                        HarnessEvent::ReasoningChunk(_) => {}
                        HarnessEvent::ToolCall {
                            id: _,
                            name,
                            arguments,
                            ..
                        } => {
                            emit(
                                &event_tx_blocking,
                                HeadlessEvent::ToolCall {
                                    name: name.clone(),
                                    args: arguments.clone(),
                                    turn,
                                    timestamp: now(),
                                },
                            );
                        }
                        HarnessEvent::ToolResult {
                            tool_call_id: _,
                            name,
                            args: _,
                            result,
                            success,
                            ..
                        } => {
                            emit(
                                &event_tx_blocking,
                                HeadlessEvent::ToolResult {
                                    name: name.clone(),
                                    output: result.clone(),
                                    success,
                                    turn,
                                    timestamp: now(),
                                },
                            );
                        }
                        HarnessEvent::AssistantComplete { content, .. } => {
                            turn_content = content;
                        }
                        HarnessEvent::FollowUp(content) => {
                            turn_content = content;
                        }
                        HarnessEvent::MultiModelResponse { .. } => {}
                        HarnessEvent::Error(e) => {
                            emit(
                                &event_tx_blocking,
                                HeadlessEvent::Error {
                                    message: e,
                                    turn,
                                    timestamp: now(),
                                },
                            );
                            consecutive_errors += 1;
                        }
                    }
                }

                if turn_timed_out {
                    let msg = format!("Timeout after {} seconds", config_blocking.timeout_secs);
                    emit(
                        &event_tx_blocking,
                        HeadlessEvent::Error {
                            message: msg.clone(),
                            turn,
                            timestamp: now(),
                        },
                    );
                    summary.push_str(&msg);
                    summary.push('\n');
                    fatal_error = Some(msg);
                    crate::process::kill_owner(process_owner);
                    break;
                }

                // An answer with neither text nor tool calls is a failure of
                // the provider, not a finished task.
                let turn_result = turn_result.and_then(|r| {
                    if r.had_tool_calls || !turn_content.trim().is_empty() {
                        Ok(r)
                    } else {
                        // Take the question and the empty answer out again:
                        // some providers refuse a history with an empty message.
                        let history = &mut engine.state_mut().messages;
                        history.truncate(history.len().saturating_sub(2));
                        Err(anyhow::anyhow!("the model returned an empty response"))
                    }
                });
                let response = match turn_result {
                    Ok(r) => {
                        consecutive_errors = 0;
                        if crate::providers::session_token_usage()
                            .since(&usage_before)
                            .output_tokens
                            == 0
                        {
                            output_tokens += r.total_tokens;
                        }
                        if r.total_cost_usd > 0.0 {
                            cost_usd += r.total_cost_usd;
                            saw_cost = true;
                        }
                        r
                    }
                    Err(e) => {
                        let msg = format!("Harness error: {}", e);
                        emit(
                            &event_tx_blocking,
                            HeadlessEvent::Error {
                                message: msg.clone(),
                                turn,
                                timestamp: now(),
                            },
                        );
                        consecutive_errors += 1;
                        if consecutive_errors >= max_consecutive_errors || is_fatal_turn_error(&e) {
                            summary.push_str(&msg);
                            summary.push('\n');
                            fatal_error = Some(e.to_string());
                            break;
                        }
                        // A failed turn leaves nothing in the history, so the
                        // message that was being answered goes out again as it
                        // was. Replacing it with a note about the failure would
                        // leave the model with no task at all. When tools
                        // already ran, their results are in the history:
                        // starting over would run them a second time.
                        if engine.state().tool_rounds_last_turn > 0 {
                            user_message = "The connection to the model failed partway. Continue the task from the tool results above; do not repeat steps that are done.".to_string();
                        }
                        tokio::time::sleep(Duration::from_secs(consecutive_errors as u64)).await;
                        continue;
                    }
                };

                emit(
                    &event_tx_blocking,
                    HeadlessEvent::Thought {
                        content: turn_content.clone(),
                        turn,
                        timestamp: now(),
                    },
                );
                summary.push_str(&turn_content);
                summary.push('\n');

                if turn_content.contains("TASK_COMPLETE")
                    || response.primary.finish_reason == Some("stop".to_string())
                {
                    completed = true;
                    break;
                }

                user_message = "Continue working on the task. If finished, respond with TASK_COMPLETE. If you need to use a tool, use the native tool_calls format.".to_string();
            }
            // Out of turns with the model still working is not success: a
            // script or CI job reading the exit status must be able to tell.
            if !completed && fatal_error.is_none() {
                fatal_error = Some(format!(
                    "stopped at the limit of {} model request(s) (--max-turns) before the task was finished",
                    config_blocking.max_turns
                ));
            }

            let session = crate::providers::session_token_usage().since(&usage_before);
            let input_tokens = session.input_tokens;
            let output_tokens = if session.output_tokens > 0 {
                session.output_tokens
            } else {
                output_tokens
            };
            let reasoning_tokens = session.reasoning_tokens;
            let cache_read_tokens = session.cache_read_tokens;
            let cost_usd = if session.cost_usd > 0.0 {
                Some(session.cost_usd)
            } else if saw_cost {
                Some(cost_usd)
            } else {
                None
            };
            Ok((
                summary,
                turn,
                fatal_error,
                input_tokens,
                output_tokens,
                cost_usd,
                reasoning_tokens,
                cache_read_tokens,
            ))
        };
        let result = rt.block_on(async {
            tokio::select! {
                biased;
                _ = stop.changed() => Err(anyhow::anyhow!("Run cancelled")),
                result = work => result,
            }
        });
        // Leaves a stuck tool behind, but not one that is about to finish.
        rt.shutdown_timeout(Duration::from_secs(1));
        result
    });

    let mut final_error = None;
    let (
        mut summary,
        turn,
        input_tokens,
        output_tokens,
        cost_usd,
        reasoning_tokens,
        cache_read_tokens,
    ) = match handle.await {
        Ok(Ok((
            summary,
            turn,
            fatal_error,
            input_tokens,
            output_tokens,
            cost_usd,
            reasoning_tokens,
            cache_read_tokens,
        ))) => {
            if let Some(err) = fatal_error {
                emit(
                    &event_tx,
                    HeadlessEvent::Error {
                        message: format!("Aborting after {} turn(s): {}", turn, err),
                        turn,
                        timestamp: now(),
                    },
                );
                final_error = Some(if err.starts_with("stopped at the limit") {
                    anyhow::anyhow!("{}", err)
                } else {
                    anyhow::anyhow!("model request failed: {}", err)
                });
            }
            (
                summary,
                turn,
                input_tokens,
                output_tokens,
                cost_usd,
                reasoning_tokens,
                cache_read_tokens,
            )
        }
        Ok(Err(e)) => {
            let message = format!("Headless run failed: {}", e);
            emit(
                &event_tx,
                HeadlessEvent::Error {
                    message: message.clone(),
                    turn: 0,
                    timestamp: now(),
                },
            );
            let session = crate::providers::session_token_usage().since(&usage_before);
            final_error = Some(e);
            (
                message,
                0,
                session.input_tokens,
                session.output_tokens,
                (session.cost_usd > 0.0).then_some(session.cost_usd),
                session.reasoning_tokens,
                session.cache_read_tokens,
            )
        }
        Err(e) => {
            let error = anyhow::anyhow!("Headless blocking task panicked: {}", e);
            let message = error.to_string();
            emit(
                &event_tx,
                HeadlessEvent::Error {
                    message: message.clone(),
                    turn: 0,
                    timestamp: now(),
                },
            );
            let session = crate::providers::session_token_usage().since(&usage_before);
            final_error = Some(error);
            (
                message,
                0,
                session.input_tokens,
                session.output_tokens,
                (session.cost_usd > 0.0).then_some(session.cost_usd),
                session.reasoning_tokens,
                session.cache_read_tokens,
            )
        }
    };

    // ── POST-COMPLETION: AUTO-VERIFY, AUTO-COMMIT, SELF-IMPROVE ───────
    if final_error.is_none()
        && config.autonomous
        && !summary.is_empty()
        && !summary.contains("Loop detected")
    {
        let remaining = Duration::from_secs(config.timeout_secs).saturating_sub(start.elapsed());
        let test_result = match tokio::time::timeout(remaining, auto_run_tests(process_owner)).await
        {
            Ok(result) => result,
            Err(_) => {
                crate::process::kill_owner(process_owner);
                Err(anyhow::anyhow!("Auto-test timed out"))
            }
        };
        match test_result {
            Ok(test_result) => {
                emit(
                    &event_tx,
                    HeadlessEvent::Thought {
                        content: test_result.clone(),
                        turn: turn + 1,
                        timestamp: now(),
                    },
                );
                summary.push('\n');
                summary.push_str(&test_result);
            }
            Err(e) => {
                let msg = format!("⚠️ Auto-test failed: {}", e);
                emit(
                    &event_tx,
                    HeadlessEvent::Error {
                        message: msg.clone(),
                        turn: turn + 1,
                        timestamp: now(),
                    },
                );
                summary.push('\n');
                summary.push_str(&msg);
            }
        }

        let remaining = Duration::from_secs(config.timeout_secs).saturating_sub(start.elapsed());
        let commit_result =
            match tokio::time::timeout(remaining, auto_commit_changes(&config.task, process_owner))
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    crate::process::kill_owner(process_owner);
                    Err(anyhow::anyhow!("Auto-commit timed out"))
                }
            };
        match commit_result {
            Ok(commit_result) => {
                emit(
                    &event_tx,
                    HeadlessEvent::Thought {
                        content: commit_result.clone(),
                        turn: turn + 1,
                        timestamp: now(),
                    },
                );
                summary.push('\n');
                summary.push_str(&commit_result);
            }
            Err(e) => {
                let msg = format!("⚠️ Auto-commit failed: {}", e);
                emit(
                    &event_tx,
                    HeadlessEvent::Error {
                        message: msg.clone(),
                        turn: turn + 1,
                        timestamp: now(),
                    },
                );
                summary.push('\n');
                summary.push_str(&msg);
            }
        }

        // The analysis prints a human-readable report to stdout, which would
        // corrupt the NDJSON stream in `--json` mode.
        if !config.json {
            tokio::spawn(async move {
                if let Err(e) = crate::self_improve::trigger_analysis(
                    &crate::config::Config::load_or_default().unwrap_or_default(),
                )
                .await
                {
                    tracing::warn!("Self-improvement analysis failed: {}", e);
                }
            });
        }
    }

    let duration = start.elapsed().as_secs();

    if let Some(ref path) = config.output_file
        && let Err(e) = tokio::fs::write(path, &summary).await
    {
        let msg = format!("⚠️ Failed to write output to {}: {}", path, e);
        emit(
            &event_tx,
            HeadlessEvent::Error {
                message: msg.clone(),
                turn: turn + 1,
                timestamp: now(),
            },
        );
        summary.push('\n');
        summary.push_str(&msg);
    }

    emit(
        &event_tx,
        HeadlessEvent::Complete {
            summary: summary.clone(),
            total_turns: turn,
            duration_secs: duration,
            timestamp: now(),
            input_tokens,
            uncached_input_tokens: input_tokens.saturating_sub(cache_read_tokens),
            output_tokens,
            reasoning_tokens,
            cache_read_tokens,
            cost_usd,
        },
    );

    if let Some(error) = final_error {
        Err(error)
    } else {
        Ok(summary)
    }
}

/// Errors that retrying cannot fix (bad config, missing key, context overflow,
/// 4xx client errors) abort the run immediately.
fn is_fatal_turn_error(e: &anyhow::Error) -> bool {
    let msg = format!("{:#}", e);
    e.downcast_ref::<crate::harness::engine::StalledStreamError>()
        .is_some()
        || e.downcast_ref::<crate::harness::engine::InterruptedStreamError>()
            .is_some()
        || crate::providers::is_context_overflow_error(&msg)
        || msg.contains("API key for provider")
        || msg.contains("No providers configured")
        || msg.contains("not configured in any provider")
        || (msg.contains("API error 4") && !msg.contains("API error 429"))
}

/// Helper: emit an event if a channel is available.
fn emit(tx: &Option<mpsc::UnboundedSender<HeadlessEvent>>, event: HeadlessEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

/// Auto-commit any changes after a successful autonomous run.
async fn auto_commit_changes(
    task: &str,
    process_owner: crate::process::ProcessOwner,
) -> Result<String> {
    let task = task.to_string();
    tokio::task::spawn_blocking(move || {
        crate::process::with_owner(process_owner, || {
            use crate::tools::Tool;
            use crate::tools::git::GitTool;

            let git = GitTool;
            if !GitTool::has_changes() {
                return Ok("No changes to commit.".to_string());
            }
            let _ = git.execute("add .")?;
            let commit_msg = format!(
                "openshield: {}\n\nAutonomous changes by OpenShield coding agent.",
                task.lines().next().unwrap_or(&task).trim()
            );
            let result = git.execute(&format!("commit {}", commit_msg))?;
            Ok(format!("Auto-commit result:\n{}", result))
        })
    })
    .await
    .context("Auto-commit task panicked")?
}

/// Auto-run tests to verify changes after a successful autonomous run.
async fn auto_run_tests(process_owner: crate::process::ProcessOwner) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        crate::process::with_owner(process_owner, || {
            use crate::tools::Tool;
            use crate::tools::test_runner::TestTool;

            let test_tool = TestTool;
            match test_tool.execute("run") {
                Ok(result) => Ok(format!("Auto-test result:\n{}", result)),
                Err(e) => Err(anyhow::anyhow!("Auto-test failed: {}", e)),
            }
        })
    })
    .await
    .context("Auto-test task panicked")?
}

pub fn format_ndjson(event: &HeadlessEvent) -> String {
    match serde_json::to_string(event) {
        Ok(json) => json,
        Err(e) => format!("{{\"type\":\"error\",\"message\":\"{}\"}}", e),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fatal_turn_errors_are_detected() {
        use super::is_fatal_turn_error;
        assert!(is_fatal_turn_error(&anyhow::anyhow!(
            "API error 400 Bad Request: {{\"error\":{{\"type\":\"exceed_context_size_error\"}}}}"
        )));
        assert!(is_fatal_turn_error(&anyhow::anyhow!(
            "API key for provider 'openai' is not set"
        )));
        assert!(is_fatal_turn_error(&anyhow::anyhow!(
            "API error 401 Unauthorized: bad key"
        )));
        assert!(!is_fatal_turn_error(&anyhow::anyhow!(
            "API error 429 Too Many Requests"
        )));
        assert!(!is_fatal_turn_error(&anyhow::anyhow!("connection reset")));
        assert!(is_fatal_turn_error(
            &crate::harness::engine::StalledStreamError {
                attempts: 3,
                timeout: std::time::Duration::from_secs(120),
                deadline_exhausted: false,
            }
            .into()
        ));
    }

    use super::*;

    #[test]
    fn test_headless_config_default() {
        let config = HeadlessConfig::default();
        assert!(!config.yolo);
        assert!(!config.autonomous);
        assert!(!config.json);
        assert_eq!(config.timeout_secs, 300);
        assert_eq!(config.max_turns, 50);
    }

    #[test]
    fn the_turn_limit_is_one_allowance_for_turns_and_tool_rounds() {
        // A model that uses every tool round it is given, every turn.
        let mut budget = TurnBudget::new(50);
        let (mut requests, mut turns) = (0, 0);
        while budget.has_room() {
            let rounds = budget.tool_rounds_for_next_turn();
            requests += 1 + rounds;
            turns += 1;
            budget.charge(rounds);
        }
        assert_eq!((requests, turns), (50, 1), "not 50 x 50");

        // Three tool rounds a turn: four requests each, never past the limit.
        let mut budget = TurnBudget::new(10);
        let mut requests = 0;
        while budget.has_room() {
            let rounds = budget.tool_rounds_for_next_turn().min(3);
            requests += 1 + rounds;
            budget.charge(rounds);
        }
        assert_eq!(requests, 10);

        // Turns without tools: one request each, as many as the limit.
        let mut budget = TurnBudget::new(3);
        let mut turns = 0;
        while budget.has_room() {
            assert_eq!(budget.tool_rounds_for_next_turn(), 2 - turns);
            budget.charge(0);
            turns += 1;
        }
        assert_eq!(turns, 3);

        let none = TurnBudget::new(0);
        assert!(!none.has_room());
        assert_eq!(none.tool_rounds_for_next_turn(), 0);
    }

    #[test]
    fn test_autonomous_mode_flag() {
        let config = HeadlessConfig {
            autonomous: true,
            ..Default::default()
        };
        assert!(config.autonomous);
    }

    #[test]
    fn test_event_serialization() {
        let event = HeadlessEvent::Start {
            task: "test".to_string(),
            model: "gpt-4".to_string(),
            timestamp: "2024-01-01T00:00:00Z".to_string(),
        };
        let json =
            serde_json::to_string(&event).expect("Headless event serialization should not fail");
        assert!(json.contains("\"type\":\"start\""));
        assert!(json.contains("test"));
    }

    #[test]
    fn test_ndjson_format() {
        let event = HeadlessEvent::Complete {
            summary: "done".to_string(),
            total_turns: 5,
            duration_secs: 10,
            timestamp: "2024-01-01T00:00:00Z".to_string(),
            input_tokens: 0,
            uncached_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cost_usd: None,
        };
        let json = format_ndjson(&event);
        assert!(json.contains("\"type\":\"complete\""));
        assert!(json.contains("5"));
        assert!(json.contains("\"input_tokens\":0"));
        assert!(json.contains("\"uncached_input_tokens\":0"));
        assert!(json.contains("\"output_tokens\":0"));
    }

    #[test]
    fn complete_event_carries_token_usage_and_old_events_still_parse() {
        let event = HeadlessEvent::Complete {
            summary: "done".to_string(),
            total_turns: 2,
            duration_secs: 3,
            timestamp: "2024-01-01T00:00:00Z".to_string(),
            input_tokens: 11,
            uncached_input_tokens: 9,
            output_tokens: 7,
            reasoning_tokens: 1,
            cache_read_tokens: 2,
            cost_usd: Some(0.01),
        };
        let json = serde_json::to_string(&event).expect("serialize");
        assert!(json.contains("\"input_tokens\":11"));
        assert!(json.contains("\"uncached_input_tokens\":9"));
        assert!(json.contains("\"output_tokens\":7"));
        assert!(json.contains("\"reasoning_tokens\":1"));
        assert!(json.contains("\"cache_read_tokens\":2"));
        assert!(json.contains("\"cost_usd\":0.01"));
        let old = r#"{"type":"complete","summary":"done","total_turns":1,"duration_secs":1,"timestamp":"t"}"#;
        let parsed: HeadlessEvent = serde_json::from_str(old).expect("old complete event");
        match parsed {
            HeadlessEvent::Complete {
                input_tokens,
                uncached_input_tokens,
                output_tokens,
                reasoning_tokens,
                cache_read_tokens,
                cost_usd,
                ..
            } => {
                assert_eq!(input_tokens, 0);
                assert_eq!(uncached_input_tokens, 0);
                assert_eq!(output_tokens, 0);
                assert_eq!(reasoning_tokens, 0);
                assert_eq!(cache_read_tokens, 0);
                assert!(cost_usd.is_none());
            }
            other => panic!("expected complete, got {other:?}"),
        }
    }

    #[test]
    fn test_system_prompt_includes_tools() {
        let prompt = crate::harness::engine::HarnessEngine::build_system_prompt_static();
        assert!(prompt.contains("AVAILABLE TOOLS"));
    }

    #[test]
    fn test_system_prompt_autonomous() {
        let prompt = crate::harness::engine::HarnessEngine::build_system_prompt_static();
        assert!(prompt.contains("OpenShield"));
    }

    #[test]
    fn test_system_prompt_guarded() {
        let prompt = crate::harness::engine::HarnessEngine::build_system_prompt_static();
        assert!(prompt.contains("OpenShield"));
    }
}
