//! WebSocket handlers for streaming chat and agent execution.

use axum::extract::{
    State, WebSocketUpgrade,
    ws::{Message, WebSocket},
};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::AppState;

/// WS message from client. The inbound chat frame is
/// `{type: "chat", session, message}` (design doc §4); `session` is accepted
/// under its legacy `session_id` spelling too.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Chat {
        message: String,
        #[serde(default, alias = "session_id")]
        session: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
    Agent {
        task: String,
        #[serde(default)]
        yolo: bool,
        #[serde(default = "default_max_turns")]
        max_turns: usize,
    },
    Ping,
}

fn default_max_turns() -> usize {
    50
}

/// Typed WS envelope for /ws/v1/chat, per design doc §4:
/// `{ "type": "token|tool_start|tool_result|approval_req|approval_res|turn_done|error", "session": "...", "data": {...} }`
/// The harness event system is serialized directly into this shape;
/// approval_req / approval_res arrive via the approvals broadcast (M3) and
/// are forwarded by the same send path.
#[derive(Debug, Serialize)]
struct WsEvent {
    #[serde(rename = "type")]
    event_type: &'static str,
    session: String,
    data: serde_json::Value,
}

impl WsEvent {
    fn new(event_type: &'static str, session: &str, data: serde_json::Value) -> Self {
        Self {
            event_type,
            session: session.to_string(),
            data,
        }
    }
}

/// What to do with a harness event on the WS chat stream.
enum Envelope {
    /// Emit this envelope to the client.
    Emit(WsEvent),
    /// The turn is finished — return to reading client messages.
    EndTurn,
    /// Send this final envelope (`turn_done`), then end the turn.
    EmitAndEnd(WsEvent),
    /// Internal event with no envelope equivalent — skip.
    Drop,
}

/// Per-turn state for mapping harness events onto the WS stream.
///
/// The harness sends `AssistantComplete` after the FIRST model response,
/// before any tool runs, and `FollowUp` with the full final text after the
/// tool loop. Mapping those 1:1 sent `turn_done` while tools were still
/// running (clients stopped listening for the rest of the turn) and echoed
/// the whole answer a second time as one big `token`. `turn_done` is sent
/// once, at `Done`, and `FollowUp` only when it carries text that was not
/// already streamed.
struct TurnMapper {
    started: std::time::Instant,
    streamed: String,
    tokens: u64,
}

impl TurnMapper {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            streamed: String::new(),
            tokens: 0,
        }
    }

    fn envelope(&mut self, session: &str, event: crate::harness::HarnessEvent) -> Envelope {
        use crate::harness::HarnessEvent as HE;
        match event {
            HE::Chunk(text) => {
                self.streamed.push_str(&text);
                harness_event_envelope(session, HE::Chunk(text))
            }
            HE::AssistantComplete { metrics, .. } => {
                self.tokens += metrics.tokens_generated as u64;
                Envelope::Drop
            }
            HE::FollowUp(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() || self.streamed.contains(trimmed) {
                    Envelope::Drop
                } else {
                    self.streamed.push_str(&text);
                    Envelope::Emit(WsEvent::new("token", session, json!({ "text": text })))
                }
            }
            HE::Done => Envelope::EmitAndEnd(WsEvent::new(
                "turn_done",
                session,
                json!({
                    "tokens": self.tokens,
                    "ms": self.started.elapsed().as_millis() as u64,
                }),
            )),
            other => harness_event_envelope(session, other),
        }
    }
}

/// Map a harness engine event to its typed WS envelope (design doc §4).
/// Stateless; `TurnMapper` handles the events whose meaning depends on the
/// rest of the turn (`AssistantComplete`, `FollowUp`, `Done`).
fn harness_event_envelope(session: &str, event: crate::harness::HarnessEvent) -> Envelope {
    use crate::harness::HarnessEvent as HE;
    match event {
        HE::Start | HE::SystemMessage(_) => Envelope::Drop,
        HE::Chunk(text) => Envelope::Emit(WsEvent::new("token", session, json!({ "text": text }))),
        HE::ReasoningChunk(text) => Envelope::Emit(WsEvent::new(
            "token",
            session,
            json!({ "text": text, "reasoning": true }),
        )),
        HE::ToolCall {
            id,
            name,
            arguments,
        } => Envelope::Emit(WsEvent::new(
            "tool_start",
            session,
            json!({
                "id": id,
                "name": name,
                "args": parse_tool_args(&arguments),
            }),
        )),
        HE::ToolResult {
            tool_call_id,
            name,
            result,
            success,
            ..
        } => Envelope::Emit(WsEvent::new(
            "tool_result",
            session,
            json!({
                "id": tool_call_id,
                "name": name,
                "ok": success,
                "output": result,
            }),
        )),
        HE::AssistantComplete { metrics, .. } => Envelope::Emit(WsEvent::new(
            "turn_done",
            session,
            json!({
                "tokens": metrics.tokens_generated,
                "ms": metrics.total_latency_ms,
            }),
        )),
        // Post-tool-loop content arrives as a follow-up — same stream as tokens.
        HE::FollowUp(text) => {
            Envelope::Emit(WsEvent::new("token", session, json!({ "text": text })))
        }
        HE::MultiModelResponse { .. } => Envelope::Drop,
        HE::Error(e) => Envelope::Emit(WsEvent::new("error", session, json!({ "message": e }))),
        HE::Done => Envelope::EndTurn,
    }
}

/// Tool arguments arrive as a JSON string from the provider; parse them into
/// a real object for the envelope, falling back to the raw string.
fn parse_tool_args(arguments: &str) -> serde_json::Value {
    serde_json::from_str(arguments)
        .unwrap_or_else(|_| serde_json::Value::String(arguments.to_string()))
}

/// Run one chat turn through the harness engine, streaming events over `h_tx`.
///
/// The engine and rusqlite's `MemoryStore` are non-Send, so this runs on a
/// blocking thread with its own current-thread runtime (the headless-mode
/// pattern). Any startup or turn error is surfaced to the client as a final
/// `error` event before the channel closes. The turn ends early when `stop`
/// resolves; pass [`std::future::pending`] for a turn nothing can stop.
pub(crate) async fn run_harness_turn(
    config: crate::config::Config,
    model: String,
    session_id: String,
    message: String,
    h_tx: mpsc::UnboundedSender<crate::harness::HarnessEvent>,
    approvals: Arc<crate::api::approvals::ApprovalsState>,
    stop: impl std::future::Future<Output = ()>,
) {
    let err_tx = h_tx.clone();
    let result = async {
        let memory = crate::memory::MemoryStore::new(&config.memory_db_path)?;
        let history = super::handlers::session_history_messages(&memory, &session_id, 40);
        // A broken security.toml fails the turn instead of silently
        // running with the default rules.
        let security = crate::security::SecurityEngine::new(
            crate::security::SecurityConfig::load_effective()?,
        )?;
        let harness_config = crate::harness::HarnessConfig {
            primary_model: model,
            max_tool_loops: 10,
            // The M3 human gate is installed on the engine below; this flag
            // keeps its legacy meaning (no interactive surface → don't block).
            multi_model_enabled: false,
            memory_context_limit: 5,
            skills_enabled: true,
            secondary_models: Vec::new(),
            process_owner: None,
            headless_mode: false,
            stream_stall_timeout: None,
            stream_retry_base_delay: None,
        };
        let mut engine = crate::harness::HarnessEngine::new_with_history_and_security(
            harness_config,
            config,
            memory,
            session_id.clone(),
            history,
            security,
        )?;
        // M3: High/Critical tool calls hold for a human when a desktop/pocket
        // client is connected to /ws/v1/chat (approval_req → POST
        // /api/v1/approvals/:id → resume, 120s timeout denies). With no
        // client connected the gate refuses: nobody can answer.
        engine.set_approval_gate(Some(crate::api::approvals::make_gate(
            approvals, session_id,
        )));
        // When `stop` resolves the turn is dropped where it stands: no
        // further model request is made and no further tool is started.
        tokio::select! {
            result = engine.run_turn_streaming(&message, h_tx, true) => {
                result?;
            }
            _ = stop => {}
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = result {
        let _ = err_tx.send(crate::harness::HarnessEvent::Error(e.to_string()));
    }
}

/// [`run_harness_turn`] on a blocking thread of its own. Events arrive on
/// the receiver of `h_tx`, which ends with the turn.
pub(crate) fn spawn_harness_turn(
    config: crate::config::Config,
    model: String,
    session_id: String,
    message: String,
    h_tx: mpsc::UnboundedSender<crate::harness::HarnessEvent>,
    approvals: Arc<crate::api::approvals::ApprovalsState>,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) {
    tokio::task::spawn_blocking(move || {
        let _work = crate::shutdown::Work::start();
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = h_tx.send(crate::harness::HarnessEvent::Error(format!(
                    "failed to start harness runtime: {e}"
                )));
                return;
            }
        };
        rt.block_on(run_harness_turn(
            config, model, session_id, message, h_tx, approvals, stop,
        ));
        // A tool that is still running (it timed out, or the turn was
        // stopped) gets a moment to finish what it is writing.
        rt.shutdown_timeout(std::time::Duration::from_secs(1));
    });
}

/// WS message to client (agent stream — /ws/v1/agent).
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Pong,
    Thinking {
        content: String,
    },
    ToolCall {
        name: String,
        args: String,
        turn: usize,
    },
    ToolResult {
        name: String,
        output: String,
        success: bool,
        turn: usize,
    },
    Error {
        message: String,
    },
    Complete {
        summary: String,
        total_turns: usize,
        duration_secs: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
}

/// GET /ws/v1/chat — upgrade to WebSocket for streaming chat.
pub async fn ws_chat(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> impl IntoResponse {
    let auth = super::auth::SocketAuth::from_parts(state.auth.as_ref(), &headers, &uri);
    ws.on_upgrade(move |socket| handle_chat_ws(socket, state, auth))
}

/// GET /ws/v1/agent — upgrade to WebSocket for streaming agent tasks.
pub async fn ws_agent(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> impl IntoResponse {
    let auth = super::auth::SocketAuth::from_parts(state.auth.as_ref(), &headers, &uri);
    ws.on_upgrade(move |socket| handle_agent_ws(socket, state, auth))
}

/// Error text sent before closing a socket whose credential expired.
const SOCKET_AUTH_EXPIRED: &str = "unauthorized: token expired or revoked; reconnect";

/// How often a socket with a run in progress checks its credential while
/// nothing is being sent: a model request or a tool can be silent for
/// minutes, and the run must not outlive the token by that long.
const AUTH_RECHECK: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(100)
} else {
    std::time::Duration::from_secs(5)
};

fn auth_recheck() -> tokio::time::Interval {
    let mut every = tokio::time::interval(AUTH_RECHECK);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every
}

/// Pre-dispatch checks shared by both sockets. `Err` carries the error to
/// send; `close` says whether to drop the connection afterwards.
fn screen_frame(
    state: &AppState,
    auth: &super::auth::SocketAuth,
    msg: &ClientMessage,
) -> Result<(), (String, bool)> {
    if !auth.still_valid(state.auth.as_ref()) {
        return Err((SOCKET_AUTH_EXPIRED.to_string(), true));
    }
    match msg {
        ClientMessage::Chat {
            session: Some(id), ..
        } if !super::valid_session_id(id) => Err((
            "invalid session: use 1-128 characters from A-Z a-z 0-9 _ - . :".to_string(),
            false,
        )),
        ClientMessage::Agent { yolo: true, .. } if !auth.master => {
            Err(("forbidden: yolo needs the master token".to_string(), false))
        }
        _ => Ok(()),
    }
}

fn build_provider(
    config: &crate::config::Config,
    model: &str,
) -> Option<(crate::providers::Provider, String)> {
    // Route to the provider that actually owns the requested model.
    // Unlisted models only fall back when a single provider is configured.
    let (name, pc) = config.require_provider_for_model(model).ok()?;
    let provider = crate::providers::Provider::new(
        name.clone(),
        pc.base_url.clone(),
        pc.api_key.clone(),
        pc.kind.clone(),
        pc.headers.clone(),
    );
    Some((provider, name.clone()))
}

async fn handle_chat_ws(socket: WebSocket, state: AppState, auth: super::auth::SocketAuth) {
    let mut socket = AuthedSocket::new(socket, &state, auth.clone(), |message| {
        json!(WsEvent::new("error", "", json!({ "message": message })))
    });
    // M3: connected-client count decides whether the High/Critical human
    // gate engages, and approval_req / approval_res events are forwarded to
    // every chat client (GUI dispatches by session + id).
    state.approvals.client_connected();
    let mut approval_events = state.approvals.subscribe();

    'conn: loop {
        tokio::select! {
            msg = socket.recv() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => break 'conn,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => break 'conn,
                };

                let client_msg: ClientMessage = match serde_json::from_str(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = socket.send_json(
                            &WsEvent::new(
                                "error",
                                "",
                                json!({ "message": format!("Invalid message: {}", e) }),
                            ),
                        )
                        .await;
                        continue;
                    }
                };

                if let Err((message, close)) = screen_frame(&state, &auth, &client_msg) {
                    let _ = socket.send_json(
                        &WsEvent::new("error", "", json!({ "message": message })),
                    )
                    .await;
                    if close {
                        break 'conn;
                    }
                    continue;
                }

                match client_msg {
                    ClientMessage::Ping => {
                        let _ = socket.send_json(&WsEvent::new("pong", "", json!({}))).await;
                    }
                    ClientMessage::Chat {
                        message,
                        session,
                        model,
                    } => {
                        let config = match state.reload_config() {
                            Ok(c) => c,
                            Err(e) => {
                                let _ = socket.send_json(
                                    &WsEvent::new(
                                        "error",
                                        "",
                                        json!({ "message": format!("Config error: {}", e) }),
                                    ),
                                )
                                .await;
                                continue;
                            }
                        };
                        if config.providers.is_empty() {
                            let _ = socket.send_json(
                                &WsEvent::new("error", "", json!({ "message": "No providers configured" })),
                            )
                            .await;
                            continue;
                        }
                        let model = model.unwrap_or_else(|| config.default_model.clone());
                        let session_id = session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

                        let (h_tx, mut h_rx) =
                            mpsc::unbounded_channel::<crate::harness::HarnessEvent>();
                        // A message on `stop_tx` (the credential is no
                        // longer accepted) ends the turn. A client that only
                        // lost its connection can read the answer from the
                        // session later, so that turn runs to its end.
                        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
                        spawn_harness_turn(
                            config,
                            model,
                            session_id.clone(),
                            message,
                            h_tx,
                            state.approvals.clone(),
                            async move {
                                let told = async {
                                    if stop_rx.await.is_err() {
                                        std::future::pending::<()>().await;
                                    }
                                };
                                tokio::select! {
                                    _ = told => {}
                                    _ = crate::shutdown::requested() => {}
                                }
                            },
                        );

                        // Serialize harness events into the typed envelope (§4),
                        // interleaved with approval_req / approval_res from the
                        // broadcast so a client mid-turn sees its own requests.
                        let mut mapper = TurnMapper::new();
                        let mut recheck = auth_recheck();
                        let connected = 'turn: loop {
                            tokio::select! {
                                event = h_rx.recv() => {
                                    match event {
                                        Some(event) => match mapper.envelope(&session_id, event) {
                                            Envelope::Emit(ev) => {
                                                if socket.send_json(&ev).await.is_err() {
                                                    break 'turn false;
                                                }
                                            }
                                            Envelope::EmitAndEnd(ev) => {
                                                break 'turn socket.send_json(&ev).await.is_ok();
                                            }
                                            Envelope::EndTurn => break 'turn true,
                                            Envelope::Drop => {}
                                        },
                                        None => break 'turn true,
                                    }
                                }
                                ev = approval_events.recv() => {
                                    if let Ok(ev) = ev
                                        && socket.send_json(&ev).await.is_err() {
                                            break 'turn false;
                                        }
                                }
                                _ = recheck.tick() => {
                                    if socket.close_if_expired().await {
                                        break 'turn false;
                                    }
                                }
                            }
                        };
                        if !connected {
                            if !socket.is_valid() {
                                let _ = stop_tx.send(());
                            }
                            break 'conn;
                        }
                    }
                    ClientMessage::Agent { .. } => {
                        let _ = socket.send_json(
                            &WsEvent::new(
                                "error",
                                "",
                                json!({ "message": "Use /ws/v1/agent for agent tasks" }),
                            ),
                        )
                        .await;
                    }
                }
            }
            ev = approval_events.recv() => {
                // Approval events broadcast while this client is idle
                // (between turns). Mid-turn forwarding happens above.
                if let Ok(ev) = ev
                    && socket.send_json(&ev).await.is_err() {
                        break 'conn;
                    }
            }
        }
    }

    state.approvals.client_disconnected();
}

fn agent_socket(
    socket: WebSocket,
    state: &AppState,
    auth: super::auth::SocketAuth,
) -> AuthedSocket {
    AuthedSocket::new(socket, state, auth, |message| {
        json!(ServerMessage::Error { message })
    })
}

async fn handle_agent_ws(socket: WebSocket, state: AppState, auth: super::auth::SocketAuth) {
    let mut socket = agent_socket(socket, &state, auth.clone());
    while let Some(Ok(msg)) = socket.recv().await {
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };

        let client_msg: ClientMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                let _ = socket
                    .send_json(&ServerMessage::Error {
                        message: format!("Invalid message: {}", e),
                    })
                    .await;
                continue;
            }
        };

        if let Err((message, close)) = screen_frame(&state, &auth, &client_msg) {
            let _ = socket.send_json(&ServerMessage::Error { message }).await;
            if close {
                break;
            }
            continue;
        }

        match client_msg {
            ClientMessage::Ping => {
                let _ = socket.send_json(&ServerMessage::Pong).await;
            }
            ClientMessage::Agent {
                task,
                yolo,
                max_turns,
            } => {
                let max_turns = max_turns.clamp(1, super::MAX_AGENT_TURNS);
                // Same limits as POST /api/v1/agent: one task size, one
                // shared count of running agents.
                if task.len() > super::MAX_AGENT_TASK_BYTES {
                    let _ = socket
                        .send_json(&ServerMessage::Error {
                            message: format!(
                                "task is longer than {} bytes",
                                super::MAX_AGENT_TASK_BYTES
                            ),
                        })
                        .await;
                    continue;
                }
                let config = match state.reload_config() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = socket
                            .send_json(&ServerMessage::Error {
                                message: format!("Config error: {}", e),
                            })
                            .await;
                        continue;
                    }
                };
                let model = config.default_model.clone();

                let (provider, _) = match build_provider(&config, &model) {
                    Some(p) => p,
                    None => {
                        let _ = socket
                            .send_json(&ServerMessage::Error {
                                message: "No providers configured".to_string(),
                            })
                            .await;
                        continue;
                    }
                };

                let headless_config = crate::headless::HeadlessConfig {
                    config_dir: state.config_dir.clone(),
                    task: task.clone(),
                    yolo,
                    autonomous: false,
                    json: false,
                    timeout_secs: 300,
                    max_turns,
                    model: None,
                    output_file: None,
                    stream_stall_retries: None,
                    stream_stall_timeout: None,
                    stream_retry_base_delay: None,
                };

                let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
                let security = match crate::security::SecurityConfig::load_effective()
                    .and_then(crate::security::SecurityEngine::new)
                {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = socket
                            .send_json(&ServerMessage::Error {
                                message: format!("Security engine failed: {}", e),
                            })
                            .await;
                        continue;
                    }
                };

                let task_id = uuid::Uuid::new_v4().to_string();
                {
                    let mut tasks = state.running_tasks.write().await;
                    let running = tasks
                        .iter()
                        .filter(|t| t.status == super::AgentTaskStatus::Running)
                        .count();
                    if running >= super::MAX_CONCURRENT_AGENT_TASKS {
                        drop(tasks);
                        let _ = socket.send_json(
                            &ServerMessage::Error {
                                message: format!(
                                    "{running} agent tasks are already running; wait for one to finish"
                                ),
                            },
                        )
                        .await;
                        continue;
                    }
                    let now = chrono::Utc::now().to_rfc3339();
                    tasks.push(super::AgentTask {
                        id: task_id.clone(),
                        task: task.clone(),
                        status: super::AgentTaskStatus::Running,
                        result: None,
                        created_at: now.clone(),
                        updated_at: now,
                    });
                    super::handlers::evict_finished_tasks(
                        &mut tasks,
                        super::MAX_TRACKED_AGENT_TASKS,
                    );
                }

                // Spawn headless agent in background. A message on
                // `cancel_tx` (the client went away) stops the run.
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
                let tasks_state = state.clone();
                let finished_id = task_id.clone();
                tokio::spawn(async move {
                    let result = crate::headless::run_headless_until(
                        headless_config,
                        provider,
                        model,
                        security,
                        Some(event_tx),
                        async move {
                            // Only an explicit send cancels; a dropped
                            // sender (the run ended normally) does not.
                            if cancel_rx.await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        },
                    )
                    .await;
                    let mut tasks = tasks_state.running_tasks.write().await;
                    if let Some(t) = tasks.iter_mut().find(|t| t.id == finished_id) {
                        match result {
                            Ok(summary) => {
                                t.status = super::AgentTaskStatus::Completed;
                                t.result = Some(summary);
                            }
                            Err(e) => {
                                t.status = super::AgentTaskStatus::Failed;
                                t.result = Some(e.to_string());
                            }
                        }
                        t.updated_at = chrono::Utc::now().to_rfc3339();
                    }
                });

                let client_gone = !forward_agent_events(&mut socket, &mut event_rx).await;
                if client_gone {
                    // Nobody is left to read the result: stop the run.
                    let _ = cancel_tx.send(());
                    break;
                }
            }
            ClientMessage::Chat { .. } => {
                let _ = socket
                    .send_json(&ServerMessage::Error {
                        message: "Use /ws/v1/chat for chat messages".to_string(),
                    })
                    .await;
            }
        }
    }
}

/// Forward the events of one agent run to the client until the run ends.
/// Returns false when the client is gone or its credential is no longer
/// accepted, so nobody is left to read the result.
async fn forward_agent_events(
    socket: &mut AuthedSocket,
    event_rx: &mut mpsc::UnboundedReceiver<crate::headless::HeadlessEvent>,
) -> bool {
    let mut recheck = auth_recheck();
    loop {
        let event = tokio::select! {
            event = event_rx.recv() => match event {
                Some(event) => event,
                None => return true,
            },
            _ = recheck.tick() => {
                if socket.close_if_expired().await {
                    return false;
                }
                continue;
            }
            frame = socket.recv() => match frame {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    return false;
                }
                // Frames sent while a run is in progress are
                // not queued.
                Some(Ok(_)) => continue,
            },
        };
        let server_msg = match event {
            crate::headless::HeadlessEvent::Start { .. } => ServerMessage::Thinking {
                content: "Agent started".to_string(),
            },
            crate::headless::HeadlessEvent::Thought { content, .. } => {
                ServerMessage::Thinking { content }
            }
            crate::headless::HeadlessEvent::ToolCall {
                name, args, turn, ..
            } => ServerMessage::ToolCall { name, args, turn },
            crate::headless::HeadlessEvent::ToolResult {
                name,
                output,
                success,
                turn,
                ..
            } => ServerMessage::ToolResult {
                name,
                output,
                success,
                turn,
            },
            crate::headless::HeadlessEvent::Error { message, .. } => {
                ServerMessage::Error { message }
            }
            crate::headless::HeadlessEvent::Complete {
                summary,
                total_turns,
                duration_secs,
                ..
            } => {
                let msg = ServerMessage::Complete {
                    summary,
                    total_turns,
                    duration_secs,
                    session_id: None,
                };
                return socket.send_json(&msg).await.is_ok();
            }
        };

        if socket.send_json(&server_msg).await.is_err() {
            return false;
        }
    }
}

/// A socket together with the credential it was opened with.
///
/// Every message to the client goes through [`AuthedSocket::send_json`],
/// which checks the credential again first: chat tokens, tool output and
/// approval requests are pushed without the client asking, so a check on
/// inbound frames alone leaves a revoked or expired token listening.
struct AuthedSocket {
    socket: WebSocket,
    auth: super::auth::SocketAuth,
    server: Option<Arc<super::auth::AuthState>>,
    /// Wraps [`SOCKET_AUTH_EXPIRED`] in the error frame of this endpoint.
    expired: fn(String) -> serde_json::Value,
}

impl AuthedSocket {
    fn new(
        socket: WebSocket,
        state: &AppState,
        auth: super::auth::SocketAuth,
        expired: fn(String) -> serde_json::Value,
    ) -> Self {
        Self {
            socket,
            auth,
            server: state.auth.clone(),
            expired,
        }
    }

    async fn recv(&mut self) -> Option<Result<Message, axum::Error>> {
        self.socket.recv().await
    }

    /// Whether the credential is still accepted right now.
    fn is_valid(&self) -> bool {
        self.auth.still_valid(self.server.as_ref())
    }

    /// When the credential is no longer accepted: tell the client why,
    /// close the socket and return true.
    async fn close_if_expired(&mut self) -> bool {
        if self.is_valid() {
            return false;
        }
        let notice = (self.expired)(SOCKET_AUTH_EXPIRED.to_string()).to_string();
        let _ = self.socket.send(Message::Text(notice.into())).await;
        let _ = self.socket.send(Message::Close(None)).await;
        true
    }

    /// Send a JSON-encoded message. When the credential is no longer
    /// accepted the message is dropped, the client is told why and the
    /// socket is closed. `Err` means the connection is over.
    async fn send_json(&mut self, msg: &impl Serialize) -> Result<(), ()> {
        if self.close_if_expired().await {
            return Err(());
        }
        let json = serde_json::to_string(msg).map_err(|_| ())?;
        self.socket
            .send(Message::Text(json.into()))
            .await
            .map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_message_parse_chat() {
        let msg: ClientMessage =
            serde_json::from_str(r#"{"type":"chat","message":"hello"}"#).unwrap();
        match msg {
            ClientMessage::Chat { message, .. } => assert_eq!(message, "hello"),
            _ => panic!("Expected Chat"),
        }
    }

    #[test]
    fn test_client_message_chat_frame_shape() {
        // Design doc §4 inbound frame: {type:"chat", session, message}.
        let msg: ClientMessage = serde_json::from_str(
            r#"{"type":"chat","session":"sess-1","message":"hi","model":"k3"}"#,
        )
        .unwrap();
        match msg {
            ClientMessage::Chat {
                message,
                session,
                model,
            } => {
                assert_eq!(message, "hi");
                assert_eq!(session.as_deref(), Some("sess-1"));
                assert_eq!(model.as_deref(), Some("k3"));
            }
            _ => panic!("Expected Chat"),
        }

        // Legacy `session_id` spelling still accepted.
        let msg: ClientMessage =
            serde_json::from_str(r#"{"type":"chat","session_id":"sess-2","message":"hi"}"#)
                .unwrap();
        match msg {
            ClientMessage::Chat { session, .. } => {
                assert_eq!(session.as_deref(), Some("sess-2"))
            }
            _ => panic!("Expected Chat"),
        }
    }

    #[test]
    fn test_client_message_parse_agent() {
        let msg: ClientMessage = serde_json::from_str(
            r#"{"type":"agent","task":"fix tests","yolo":true,"max_turns":10}"#,
        )
        .unwrap();
        match msg {
            ClientMessage::Agent {
                task,
                yolo,
                max_turns,
            } => {
                assert_eq!(task, "fix tests");
                assert!(yolo);
                assert_eq!(max_turns, 10);
            }
            _ => panic!("Expected Agent"),
        }
    }

    #[test]
    fn test_client_message_parse_ping() {
        let msg: ClientMessage = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
        assert!(matches!(msg, ClientMessage::Ping));
    }

    #[test]
    fn test_ws_event_envelope_shape() {
        let ev = WsEvent::new("token", "sess-1", json!({ "text": "hi" }));
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["type"], "token");
        assert_eq!(json["session"], "sess-1");
        assert_eq!(json["data"]["text"], "hi");
    }

    #[test]
    fn test_server_message_serialize_pong() {
        let msg = ServerMessage::Pong;
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("pong"));
    }

    #[test]
    fn test_server_message_serialize_complete() {
        let msg = ServerMessage::Complete {
            summary: "done".to_string(),
            total_turns: 5,
            duration_secs: 30,
            session_id: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("complete"));
    }

    #[test]
    fn test_build_provider_routes_to_model_owner() {
        use crate::config::{Config, ModelConfig, ProviderConfig, ProviderKind};
        use std::collections::HashMap;

        let model = |name: &str| ModelConfig {
            name: name.to_string(),
            context_length: 128000,
            cost_per_1k_input: 0.0,
            cost_per_1k_output: 0.0,
            capabilities: vec![],
        };
        let provider = |url: &str, models| ProviderConfig {
            base_url: url.to_string(),
            api_key: "test".to_string(),
            models,
            kind: ProviderKind::OpenAiCompatible,
            headers: HashMap::new(),
            env_file: None,
        };

        let mut config = Config::default();
        config.providers.clear();
        config.providers.insert(
            "kimi".to_string(),
            provider("https://api.kimi.com/coding/v1", vec![model("k3")]),
        );
        config.providers.insert(
            "llama-swap".to_string(),
            provider("http://127.0.0.1:8080/v1", vec![model("local-fast")]),
        );

        // Regression: default_model owned by kimi must route to kimi even
        // when HashMap order would surface llama-swap first.
        let (p, name) = build_provider(&config, "k3").unwrap();
        assert_eq!(name, "kimi");
        assert_eq!(p.base_url, "https://api.kimi.com/coding/v1");

        let (_, name) = build_provider(&config, "local-fast").unwrap();
        assert_eq!(name, "llama-swap");

        // Unlisted model with several providers → no provider (an error for
        // the client), never a random HashMap pick and never a panic.
        assert!(build_provider(&config, "unlisted-model").is_none());

        // With a single provider, unlisted names still go to it (proxies).
        config.providers.remove("llama-swap");
        let (_, name) = build_provider(&config, "unlisted-model").unwrap();
        assert_eq!(name, "kimi");
    }

    type Client = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

    /// A served router with one pairing token, and a client connected to
    /// `path` with that token.
    async fn paired_client(
        path: &str,
        test_route: axum::routing::MethodRouter<AppState>,
    ) -> (AppState, Arc<crate::api::auth::AuthState>, Client) {
        let auth = crate::api::auth::AuthState::new("master".into(), true);
        auth.store_pair_token(
            "pairing".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let state = AppState {
            config: Arc::new(crate::config::Config::default()),
            running_tasks: Default::default(),
            config_dir: None,
            auth: Some(auth.clone()),
            approvals: Arc::new(crate::api::approvals::ApprovalsState::with_timeout(
                std::time::Duration::from_millis(200),
            )),
            swarm: Arc::new(crate::api::swarm::SwarmState::new()),
            started: std::time::Instant::now(),
            mcp: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}{path}?token=pairing",
            listener.local_addr().unwrap()
        );
        let app = crate::api::build_router(state.clone()).merge(
            axum::Router::new()
                .route("/ws/test", test_route)
                .with_state(state.clone()),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = tokio::task::spawn_blocking(move || {
            let (client, _) = tungstenite::connect(url).unwrap();
            if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = client.get_ref() {
                tcp.set_read_timeout(Some(std::time::Duration::from_secs(20)))
                    .unwrap();
            }
            client
        })
        .await
        .unwrap();
        (state, auth, client)
    }

    /// The next text frame as JSON; `None` once the server closed.
    async fn next_frame(mut client: Client) -> (Client, Option<serde_json::Value>) {
        tokio::task::spawn_blocking(move || {
            loop {
                match client.read() {
                    Ok(tungstenite::Message::Text(t)) => {
                        let value = serde_json::from_str(t.as_str()).unwrap();
                        return (client, Some(value));
                    }
                    Ok(tungstenite::Message::Close(_)) => return (client, None),
                    Ok(_) => continue,
                    Err(e) => panic!("expected a frame or a close, got {e}"),
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_token_gets_no_more_pushed_approvals() {
        let (state, auth, mut client) = paired_client("/ws/v1/chat", Default::default()).await;
        client
            .send(tungstenite::Message::text(r#"{"type":"ping"}"#))
            .unwrap();
        let (client, frame) = next_frame(client).await;
        assert_eq!(frame.unwrap()["type"], "pong");

        let ask = |args: &str| crate::harness::ApprovalRequest {
            tool_name: "terminal".into(),
            args: args.into(),
            risk: crate::security::RiskLevel::High,
            reason: "test".into(),
        };
        // While the token is good, requests are pushed without being asked for.
        assert!(!state.approvals.request("s".into(), ask("first")).await);
        let (client, frame) = next_frame(client).await;
        assert_eq!(frame.unwrap()["type"], "approval_req");
        let (client, frame) = next_frame(client).await;
        assert_eq!(frame.unwrap()["type"], "approval_res");

        // The client sends nothing after the token is revoked.
        assert!(auth.consume_pair_token("pairing"));
        assert!(!state.approvals.request("s".into(), ask("second")).await);
        let (client, frame) = next_frame(client).await;
        let frame = frame.expect("an error frame");
        assert_eq!(frame["type"], "error", "{frame}");
        assert_eq!(frame["data"]["message"], SOCKET_AUTH_EXPIRED);
        let (_, frame) = next_frame(client).await;
        assert!(frame.is_none(), "closed, got {frame:?}");
    }

    /// Only the socket half of an agent run: a real run would open the
    /// user's own config and memory database.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_token_gets_no_more_agent_events() {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let run = Arc::new(std::sync::Mutex::new(Some((event_rx, done_tx))));
        let (_, auth, client) = paired_client(
            "/ws/test",
            axum::routing::get(
                move |ws: WebSocketUpgrade,
                      State(state): State<AppState>,
                      headers: axum::http::HeaderMap,
                      uri: axum::http::Uri| async move {
                    let auth = crate::api::auth::SocketAuth::from_parts(
                        state.auth.as_ref(),
                        &headers,
                        &uri,
                    );
                    let (mut event_rx, done_tx) = run.lock().unwrap().take().unwrap();
                    ws.on_upgrade(move |socket| async move {
                        let mut socket = agent_socket(socket, &state, auth);
                        let alive = forward_agent_events(&mut socket, &mut event_rx).await;
                        let _ = done_tx.send(alive);
                    })
                },
            ),
        )
        .await;
        let thought = |content: &str| crate::headless::HeadlessEvent::Thought {
            content: content.into(),
            turn: 1,
            timestamp: String::new(),
        };
        event_tx.send(thought("before")).unwrap();
        let (client, frame) = next_frame(client).await;
        assert_eq!(frame.unwrap()["content"], "before");

        assert!(auth.consume_pair_token("pairing"));
        event_tx.send(thought("after")).unwrap();
        let (client, frame) = next_frame(client).await;
        let frame = frame.expect("an error frame");
        assert_eq!(frame["type"], "error", "{frame}");
        assert_eq!(frame["message"], SOCKET_AUTH_EXPIRED);
        let (_, frame) = next_frame(client).await;
        assert!(frame.is_none(), "closed, got {frame:?}");
        assert!(!done_rx.await.unwrap(), "the run must be told to stop");
    }

    /// A run that is busy and sends nothing (a slow model request, a long
    /// tool) must not outlive its token until its next event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_token_ends_a_run_that_is_sending_nothing() {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let run = Arc::new(std::sync::Mutex::new(Some((event_rx, done_tx))));
        let (_, auth, client) = paired_client(
            "/ws/test",
            axum::routing::get(
                move |ws: WebSocketUpgrade,
                      State(state): State<AppState>,
                      headers: axum::http::HeaderMap,
                      uri: axum::http::Uri| async move {
                    let auth = crate::api::auth::SocketAuth::from_parts(
                        state.auth.as_ref(),
                        &headers,
                        &uri,
                    );
                    let (mut event_rx, done_tx) = run.lock().unwrap().take().unwrap();
                    ws.on_upgrade(move |socket| async move {
                        let mut socket = agent_socket(socket, &state, auth);
                        let alive = forward_agent_events(&mut socket, &mut event_rx).await;
                        let _ = done_tx.send(alive);
                    })
                },
            ),
        )
        .await;

        assert!(auth.consume_pair_token("pairing"));
        let (client, frame) = next_frame(client).await;
        let frame = frame.expect("an error frame");
        assert_eq!(frame["message"], SOCKET_AUTH_EXPIRED);
        let (_, frame) = next_frame(client).await;
        assert!(frame.is_none(), "closed, got {frame:?}");
        assert!(!done_rx.await.unwrap(), "the run must be told to stop");
        drop(event_tx);
    }

    /// A chat turn waiting on a model that never answers ends when it is
    /// told to stop, and keeps waiting when it is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_turn_ends_when_it_is_told_to_stop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (asked_tx, asked_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
                let _ = asked_tx.send(());
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.providers.clear();
        config.providers.insert(
            "silent".to_string(),
            crate::config::ProviderConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".to_string(),
                models: vec![],
                kind: crate::config::ProviderKind::OpenAiCompatible,
                headers: std::collections::HashMap::new(),
                env_file: None,
            },
        );
        config.memory_db_path = dir.path().join("memory.db");

        let (h_tx, mut h_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let approvals = Arc::new(crate::api::approvals::ApprovalsState::new());
        let turn = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(run_harness_turn(
                config,
                "any-model".to_string(),
                "stop-test".to_string(),
                "hello".to_string(),
                h_tx,
                approvals,
                async move {
                    let _ = stop_rx.await;
                },
            ));
        });

        // The model was asked and is not answering.
        tokio::task::spawn_blocking(move || {
            asked_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("a model request")
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!turn.is_finished(), "the turn waits for its model");

        stop_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .expect("the turn ends once stopped")
            .unwrap();
        // It was stopped, not failed: no error was reported.
        while let Ok(event) = h_rx.try_recv() {
            assert!(
                !matches!(event, crate::harness::HarnessEvent::Error(_)),
                "{event:?}"
            );
        }
    }

    fn mapped_types(events: Vec<crate::harness::HarnessEvent>) -> Vec<(String, serde_json::Value)> {
        let mut mapper = TurnMapper::new();
        let mut out = Vec::new();
        for event in events {
            match mapper.envelope("sess-1", event) {
                Envelope::Emit(ev) => {
                    let v = serde_json::to_value(&ev).unwrap();
                    out.push((v["type"].as_str().unwrap().to_string(), v["data"].clone()));
                }
                Envelope::EmitAndEnd(ev) => {
                    let v = serde_json::to_value(&ev).unwrap();
                    out.push((v["type"].as_str().unwrap().to_string(), v["data"].clone()));
                    out.push(("<end>".to_string(), serde_json::Value::Null));
                }
                Envelope::EndTurn => out.push(("<end>".to_string(), serde_json::Value::Null)),
                Envelope::Drop => {}
            }
        }
        out
    }

    fn metrics(tokens: u32) -> crate::providers::StreamMetrics {
        crate::providers::StreamMetrics {
            first_token_latency_ms: 1,
            total_latency_ms: 0,
            tokens_generated: tokens,
            cached: false,
        }
    }

    #[test]
    fn turn_done_comes_once_after_tools_and_final_text_is_not_echoed() {
        use crate::harness::HarnessEvent as HE;
        use crate::providers::ToolCallRequest;
        // The engine's real order for a tool-using turn.
        let events = vec![
            HE::Start,
            HE::Chunk("Writing the file.".into()),
            HE::AssistantComplete {
                content: "Writing the file.".into(),
                reasoning: None,
                tool_calls: Vec::<ToolCallRequest>::new(),
                metrics: metrics(5),
                finish_reason: Some("tool_calls".into()),
            },
            HE::ToolCall {
                id: "1".into(),
                name: "fs".into(),
                arguments: r#"{"operation":"write"}"#.into(),
            },
            HE::ToolResult {
                tool_call_id: "1".into(),
                name: "fs".into(),
                args: "{}".into(),
                result: "ok".into(),
                success: true,
            },
            HE::Chunk("Done, ".into()),
            HE::Chunk("file written.".into()),
            HE::FollowUp("Done, file written.".into()),
            HE::Done,
        ];
        let out = mapped_types(events);
        let types: Vec<&str> = out.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "token",
                "tool_start",
                "tool_result",
                "token",
                "token",
                "turn_done",
                "<end>"
            ],
            "turn_done must be last, after the tool result, with no full-text echo"
        );
        let done = &out[5].1;
        assert_eq!(done["tokens"], 5);
        assert!(done["ms"].is_u64());
    }

    #[test]
    fn follow_up_text_that_was_never_streamed_is_sent_once() {
        use crate::harness::HarnessEvent as HE;
        let out = mapped_types(vec![HE::FollowUp("non-streamed answer".into()), HE::Done]);
        let types: Vec<&str> = out.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(types, vec!["token", "turn_done", "<end>"]);
        assert_eq!(out[0].1["text"], "non-streamed answer");
    }

    #[test]
    fn test_harness_event_envelope_types() {
        use crate::harness::HarnessEvent as HE;
        use crate::providers::{StreamMetrics, ToolCallRequest};

        let metrics = StreamMetrics {
            first_token_latency_ms: 10,
            total_latency_ms: 9000,
            tokens_generated: 1234,
            cached: false,
        };

        let cases: Vec<(HE, &str)> = vec![
            (HE::Chunk("hi".into()), "token"),
            (
                HE::ToolCall {
                    id: "1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"x"}"#.into(),
                },
                "tool_start",
            ),
            (
                HE::ToolResult {
                    tool_call_id: "1".into(),
                    name: "read_file".into(),
                    args: "{}".into(),
                    result: "ok".into(),
                    success: true,
                },
                "tool_result",
            ),
            (
                HE::AssistantComplete {
                    content: "done".into(),
                    reasoning: None,
                    tool_calls: Vec::<ToolCallRequest>::new(),
                    metrics,
                    finish_reason: Some("stop".into()),
                },
                "turn_done",
            ),
            (HE::Error("boom".into()), "error"),
        ];

        for (event, expected_type) in cases {
            match harness_event_envelope("sess-1", event) {
                Envelope::Emit(ev) => {
                    let json = serde_json::to_value(&ev).unwrap();
                    assert_eq!(json["type"], expected_type);
                    assert_eq!(json["session"], "sess-1");
                }
                _ => panic!("expected Emit for {}", expected_type),
            }
        }

        assert!(matches!(
            harness_event_envelope("s", HE::Done),
            Envelope::EndTurn
        ));
        assert!(matches!(
            harness_event_envelope("s", HE::Start),
            Envelope::Drop
        ));
    }

    #[test]
    fn test_parse_tool_args_falls_back_to_raw_string() {
        assert_eq!(parse_tool_args(r#"{"a":1}"#), json!({ "a": 1 }));
        assert_eq!(
            parse_tool_args("not json"),
            serde_json::Value::String("not json".into())
        );
    }
}
