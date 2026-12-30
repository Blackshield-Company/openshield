//! Channel supervisor — hosts adapters inside `openshield serve`.
//!
//! Policy lives here: allowlist, pairing against `AuthState`, rate limits,
//! session mapping, redaction, and the same harness / approval path that
//! `/ws/v1/chat` uses.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use crate::api::AppState;
use crate::api::approvals::ApprovalDecision;
use crate::gateway::adapter::{
    ApprovalHandle, ApprovalView, ChannelAdapter, Destination, Inbound, InboundKind, Outbound,
    PermanentFailure, RateLimiter,
};
use crate::gateway::allowlist::Allowlist;
#[cfg(any(feature = "discord", feature = "telegram"))]
use crate::gateway::parse::token_is_resolved;
use crate::gateway::parse::{BuiltinCommand, ButtonDecision, redact_outbound};
use crate::gateway::platform::Platform;
use crate::gateway::session_map::{ChannelKey, SessionMap};

/// Drop guard so a panicking supervisor still releases the human-client slot.
struct ClientGuard(Arc<crate::api::approvals::ApprovalsState>);
impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.client_disconnected();
    }
}

/// Shared mutable state for one running supervisor.
pub struct ChannelSupervisor {
    state: AppState,
    adapters: HashMap<Platform, Arc<dyn ChannelAdapter>>,
    allowlist: Arc<Allowlist>,
    sessions: SessionMap,
    rate: RateLimiter,
    in_flight: Mutex<HashSet<String>>,
    /// Where each session lives: approval cards go only to this platform
    /// and destination.
    dest_by_session: Mutex<HashMap<String, (Platform, Destination)>>,
    approval_handles: Mutex<HashMap<String, (Platform, ApprovalHandle)>>,
    /// True once `serve` is ending: running turns stop.
    stopping: watch::Sender<bool>,
}

impl ChannelSupervisor {
    fn new(
        state: AppState,
        adapters: HashMap<Platform, Arc<dyn ChannelAdapter>>,
        allowlist: Allowlist,
        sessions: SessionMap,
        per_min: usize,
    ) -> Self {
        Self {
            state,
            adapters,
            allowlist: Arc::new(allowlist),
            sessions,
            rate: RateLimiter::new(per_min),
            in_flight: Mutex::new(HashSet::new()),
            dest_by_session: Mutex::new(HashMap::new()),
            approval_handles: Mutex::new(HashMap::new()),
            stopping: watch::channel(false).0,
        }
    }

    /// Handle one inbound event once there is room for it. An approval click
    /// must not queue behind the very turns that wait for one.
    async fn handle_queued(&self, inbound: Inbound, permits: &tokio::sync::Semaphore) {
        let click = matches!(inbound.kind, InboundKind::ApprovalClick { .. });
        let _permit = match click {
            true => None,
            false => permits.acquire().await.ok(),
        };
        self.handle_inbound(inbound).await;
    }

    /// Handle one inbound event. Public for tests (mock adapters).
    pub async fn handle_inbound(&self, inbound: Inbound) {
        if let Err(e) = self.handle_inbound_inner(inbound).await {
            error!("channel inbound failed: {e:#}");
        }
    }

    async fn handle_inbound_inner(&self, inbound: Inbound) -> Result<()> {
        match inbound.kind.clone() {
            InboundKind::Pair { code } => self.handle_pair(&inbound, &code).await,
            InboundKind::ApprovalClick {
                approval_id,
                decision,
            } => {
                self.handle_approval_click(&inbound, &approval_id, decision)
                    .await
            }
            InboundKind::Command(cmd) => self.handle_command(&inbound, cmd).await,
            InboundKind::Message { text } => self.handle_message(&inbound, text).await,
        }
    }

    async fn handle_pair(&self, inbound: &Inbound, code: &str) -> Result<()> {
        if !inbound.is_dm {
            // The code is now visible to the whole channel: revoke it and
            // try to delete the message. Anything else said in a group is
            // left alone: `/pair` may be meant for another bot there.
            let revoked = self
                .state
                .auth
                .as_ref()
                .is_some_and(|auth| auth.consume_pair_token(code.trim()));
            if !revoked {
                return Ok(());
            }
            return self
                .delete_and_send(
                    inbound,
                    "Pairing is only allowed in a direct message. That code was posted in a \
                     shared channel and has been revoked; create a new one.",
                )
                .await;
        }
        if !self.rate.allow(inbound.platform, inbound.user_id.as_str()) {
            self.reply(inbound, "Rate limit exceeded. Try again in a minute.")
                .await?;
            return Ok(());
        }
        let Some(auth) = &self.state.auth else {
            self.reply(
                inbound,
                "Pairing is not available (auth is not configured).",
            )
            .await?;
            return Ok(());
        };
        // A pairing code works once, and the master token is never a code.
        // Guesses count against this user only: the budget of the API's own
        // `/pair` is not for strangers to use up.
        let ok = !code.trim().is_empty() && auth.consume_pair_token(code.trim());
        if !ok {
            self.reply(inbound, "Invalid or expired pairing code.")
                .await?;
            return Ok(());
        }
        self.allowlist.add(inbound.platform, &inbound.user_id)?;
        let who = if inbound.username.trim().is_empty() {
            inbound.user_id.as_str()
        } else {
            inbound.username.as_str()
        };
        self.delete_and_send(
            inbound,
            &format!(
                "Paired {who}. This account can now talk to OpenShield in this chat. Use /new for a fresh session, /help for commands."
            ),
        )
        .await
    }

    /// Delete the message that holds a pairing code, then answer. Not as a
    /// reply: there is nothing left to reply to.
    async fn delete_and_send(&self, inbound: &Inbound, text: &str) -> Result<()> {
        if let Some(mid) = &inbound.raw_message_id
            && let Some(adapter) = self.adapters.get(&inbound.platform)
        {
            let _ = adapter.delete_message(&inbound.dest, mid).await;
        }
        self.send(inbound.platform, &inbound.dest, text, None).await
    }

    async fn handle_approval_click(
        &self,
        inbound: &Inbound,
        approval_id: &str,
        decision: ButtonDecision,
    ) -> Result<()> {
        if !self
            .allowlist
            .is_allowed(inbound.platform, &inbound.user_id)
        {
            self.reply(inbound, "You are not allowlisted to approve tool calls.")
                .await?;
            return Ok(());
        }
        let api_decision = match decision {
            ButtonDecision::Approve => ApprovalDecision::Approve,
            ButtonDecision::Reject => ApprovalDecision::Reject,
            ButtonDecision::ApproveAlways => ApprovalDecision::ApproveAlways,
        };
        tracing::debug!(
            approval_id,
            decision = decision.as_str(),
            user = %inbound.user_id,
            "channel approval click"
        );
        if self.state.approvals.resolve(approval_id, api_decision) {
            // approval_res broadcast edits the card; a short ack is enough.
            let _ = inbound;
            Ok(())
        } else {
            self.reply(inbound, "That approval is no longer pending.")
                .await
        }
    }

    async fn handle_command(&self, inbound: &Inbound, cmd: BuiltinCommand) -> Result<()> {
        match cmd {
            BuiltinCommand::Pair { code } => self.handle_pair(inbound, &code).await,
            BuiltinCommand::Help => {
                if !self.require_allowed(inbound).await? {
                    return Ok(());
                }
                self.reply(
                    inbound,
                    "OpenShield commands:\n\
                     /pair <code> — pair this account (DM only)\n\
                     /new — start a fresh session\n\
                     /shield <message> — talk to the harness\n\
                     /status — session and model\n\
                     /help — this message\n\
                     Risky tools wait for an Approve / Deny button (or Pocket).",
                )
                .await
            }
            BuiltinCommand::Status => {
                if !self.require_allowed(inbound).await? {
                    return Ok(());
                }
                let key = self.channel_key(inbound);
                let session = self.sessions.get(&key)?.unwrap_or_else(|| "none".into());
                let model = self
                    .state
                    .reload_config()
                    .map(|c| c.default_model)
                    .unwrap_or_else(|_| self.state.config.default_model.clone());
                let pending = self.state.approvals.pending_list().len();
                let prefix: String = session.chars().take(8).collect();
                self.reply(
                    inbound,
                    &format!("session {prefix}…\nmodel {model}\npending approvals {pending}"),
                )
                .await
            }
            BuiltinCommand::New => {
                if !self.require_allowed(inbound).await? {
                    return Ok(());
                }
                self.fresh_session(inbound)?;
                self.reply(inbound, "New session started.").await
            }
            BuiltinCommand::Shield { message } => {
                if !self.require_allowed(inbound).await? {
                    return Ok(());
                }
                match message {
                    Some(text) => self.handle_message(inbound, text).await,
                    None => {
                        self.fresh_session(inbound)?;
                        self.reply(inbound, "New session started. Send a message.")
                            .await
                    }
                }
            }
        }
    }

    async fn handle_message(&self, inbound: &Inbound, text: String) -> Result<()> {
        if !self.require_allowed(inbound).await? {
            return Ok(());
        }
        if !self.rate.allow(inbound.platform, inbound.user_id.as_str()) {
            self.reply(inbound, "Rate limit exceeded. Try again in a minute.")
                .await?;
            return Ok(());
        }
        let session = self.get_or_create_session(inbound)?;
        let already_busy = {
            let mut busy = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            !busy.insert(session.clone())
        };
        if already_busy {
            self.reply(inbound, "This session already has a turn in flight.")
                .await?;
            return Ok(());
        }
        self.dest_by_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.clone(), (inbound.platform, inbound.dest.clone()));

        let mut prompt = text;
        for att in &inbound.attachments {
            let mime = att
                .mime
                .as_deref()
                .map(|m| format!(", {m}"))
                .unwrap_or_default();
            if att.is_image {
                prompt.push_str(&format!("\n\n[attached image: {}{mime}]", att.filename));
            } else {
                prompt.push_str(&format!(
                    "\n\n[attached file: {} ({}){mime}]",
                    att.filename,
                    att.path.display()
                ));
            }
        }

        let result = self.run_turn(&session, &prompt).await;
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session);
        match result {
            Ok(body) if body.trim().is_empty() => self.reply(inbound, "(no response)").await,
            Ok(body) => self.reply(inbound, &redact_outbound(&body)).await,
            Err(e) => {
                self.reply(inbound, &redact_outbound(&format!("Error: {e:#}")))
                    .await
            }
        }
    }

    async fn require_allowed(&self, inbound: &Inbound) -> Result<bool> {
        if self
            .allowlist
            .is_allowed(inbound.platform, &inbound.user_id)
        {
            return Ok(true);
        }
        // Unpaired users are ignored (default deny). A short hint on a DM
        // /command is useful; silent-drop bare messages so a public bot
        // username does not leak "this is an openshield instance" in groups.
        if inbound.is_dm && matches!(&inbound.kind, InboundKind::Command(_)) {
            self.reply(
                inbound,
                "This account is not paired. Ask the operator for a code and send /pair <code> in this DM.",
            )
            .await?;
        }
        Ok(false)
    }

    fn channel_key(&self, inbound: &Inbound) -> ChannelKey {
        ChannelKey::new(
            inbound.platform.to_string(),
            inbound.dest.chat_id.clone(),
            inbound.dest.thread_id.as_deref(),
        )
    }

    fn get_or_create_session(&self, inbound: &Inbound) -> Result<String> {
        let key = self.channel_key(inbound);
        if let Some(id) = self.sessions.get(&key)? {
            return Ok(id);
        }
        self.create_session(inbound, &key)
    }

    fn fresh_session(&self, inbound: &Inbound) -> Result<String> {
        let key = self.channel_key(inbound);
        if let Some(old) = self.sessions.get(&key)? {
            if let Ok(memory) = crate::memory::MemoryStore::new(&self.memory_path()) {
                let _ = memory.archive_session(&old);
            }
            let _ = self.sessions.remove(&key);
        }
        self.create_session(inbound, &key)
    }

    fn memory_path(&self) -> std::path::PathBuf {
        self.state
            .reload_config()
            .map(|c| c.memory_db_path)
            .unwrap_or_else(|_| self.state.config.memory_db_path.clone())
    }

    fn create_session(&self, inbound: &Inbound, key: &ChannelKey) -> Result<String> {
        let config = self
            .state
            .reload_config()
            .unwrap_or_else(|_| self.state.config.as_ref().clone());
        let id = uuid::Uuid::new_v4().to_string();
        let label = format!("{}:{}", inbound.platform, inbound.dest.chat_id);
        let memory = crate::memory::MemoryStore::new(&config.memory_db_path)?;
        memory.create_session_with_project(&id, &config.default_model, "chat", &label)?;
        self.sessions.put(key, &inbound.user_id, &id)?;
        self.dest_by_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), (inbound.platform, inbound.dest.clone()));
        Ok(id)
    }

    async fn run_turn(&self, session: &str, message: &str) -> Result<String> {
        let config = self
            .state
            .reload_config()
            .unwrap_or_else(|_| self.state.config.as_ref().clone());
        let model = config.default_model.clone();
        let (h_tx, mut h_rx) = mpsc::unbounded_channel();
        // The turn runs on a blocking thread, which dropping this future does
        // not stop: it ends when `_running` is dropped, or when serve ends.
        let (_running, dropped) = tokio::sync::oneshot::channel::<()>();
        let mut stopping = self.stopping.subscribe();
        crate::api::ws::spawn_harness_turn(
            config,
            model,
            session.to_string(),
            message.to_string(),
            h_tx,
            self.state.approvals.clone(),
            async move {
                tokio::select! {
                    _ = dropped => {}
                    _ = stopping.wait_for(|stop| *stop) => {}
                }
            },
        );
        let mut body = String::new();
        let mut done = false;
        while let Some(ev) = h_rx.recv().await {
            use crate::harness::HarnessEvent as HE;
            match ev {
                HE::Chunk(t) => body.push_str(&t),
                // The whole final text again, as a rule already streamed in
                // chunks (see `api::ws::TurnMapper`).
                HE::FollowUp(t) if !body.contains(t.trim()) => body.push_str(&t),
                // What the model says after a tool is a paragraph of its own.
                HE::ToolResult { .. } if !body.is_empty() && !body.ends_with('\n') => {
                    body.push_str("\n\n");
                }
                HE::Error(e) => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(&format!("Error: {e}"));
                }
                HE::Done => done = true,
                _ => {}
            }
        }
        if !done && *self.stopping.borrow() {
            body.push_str("\n\nStopped before it was finished: OpenShield is shutting down.");
        }
        Ok(body.trim().to_string())
    }

    async fn reply(&self, inbound: &Inbound, text: &str) -> Result<()> {
        let reply_to = inbound.raw_message_id.clone();
        self.send(inbound.platform, &inbound.dest, text, reply_to)
            .await
    }

    async fn send(
        &self,
        platform: Platform,
        dest: &Destination,
        text: &str,
        reply_to: Option<String>,
    ) -> Result<()> {
        let Some(adapter) = self.adapters.get(&platform) else {
            return Ok(());
        };
        let text = redact_outbound(text);
        adapter.send(dest, Outbound { text, reply_to }).await
    }

    async fn on_approval_event(&self, ev: serde_json::Value) {
        let typ = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let session = ev
            .get("session")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let data = ev.get("data").cloned().unwrap_or(serde_json::Value::Null);
        if typ == "approval_req" {
            let id = data
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                return;
            }
            let dest = self
                .dest_by_session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session)
                .cloned();
            let Some((platform, dest)) = dest else {
                return;
            };
            let view = ApprovalView {
                id: id.clone(),
                session: session.clone(),
                risk: data
                    .get("risk")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                tool: data
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                args: redact_outbound(&data.get("args").map(|v| v.to_string()).unwrap_or_default()),
                reason: data
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                expires: data
                    .get("expires")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                decision: None,
            };
            // Only the platform the session lives on: a Telegram chat id
            // means nothing to Discord (and vice versa).
            let Some(adapter) = self.adapters.get(&platform) else {
                return;
            };
            match adapter.send_approval(&dest, &view).await {
                Ok(handle) => {
                    self.approval_handles
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id.clone(), (platform, handle));
                }
                Err(e) => {
                    warn!("failed to send approval card on {platform}: {e:#}");
                    // Nobody in this chat can answer what they were not
                    // shown, so do not leave the turn waiting for it.
                    self.state.approvals.resolve(&id, ApprovalDecision::Reject);
                    let text = format!(
                        "Refused a `{}` call: it needs approval and could not be shown here in \
                         full. Ask for it in smaller steps, or run it from another client.",
                        view.tool
                    );
                    if let Err(e) = self.send(platform, &dest, &text, None).await {
                        warn!("failed to report the refused call on {platform}: {e:#}");
                    }
                }
            }
        } else if typ == "approval_res" {
            let id = data
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let decision = data
                .get("decision")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let handle = self
                .approval_handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some((platform, handle)) = handle
                && let Some(adapter) = self.adapters.get(&platform)
            {
                let view = ApprovalView {
                    id,
                    session,
                    risk: String::new(),
                    tool: String::new(),
                    args: String::new(),
                    reason: String::new(),
                    expires: None,
                    decision: Some(decision),
                };
                let _ = adapter.edit_approval(&handle, &view).await;
            }
        }
    }
}

/// The running supervisor.
pub struct Channels {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Channels {
    /// Stop the running turns and wait briefly until the last replies are out.
    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(REPLY_GRACE, self.task).await;
    }
}

/// How long replies may take to go out once serve is ending.
const REPLY_GRACE: Duration = Duration::from_secs(3);

/// Spawn the supervisor if any channel is enabled and has a resolved token.
/// The caller should [`Channels::stop`] it when serve exits.
pub fn spawn(state: AppState) -> Option<Channels> {
    if !channels_configured(&state.config) {
        return None;
    }
    let (shutdown, rx) = watch::channel(false);
    let on_signal = shutdown.clone();
    let task = tokio::spawn(async move {
        // Stop the turns at the signal, not only once the API has closed.
        let signal = async {
            crate::shutdown::requested().await;
            let _ = on_signal.send(true);
            std::future::pending::<()>().await
        };
        tokio::select! {
            result = run(state, rx) => {
                if let Err(e) = result {
                    error!("channel supervisor exited: {e:#}");
                }
            }
            _ = signal => {}
        }
    });
    Some(Channels { shutdown, task })
}

/// True when the config asks for a channel, even if the feature is off.
pub fn channels_configured(config: &crate::config::Config) -> bool {
    config.gateway.telegram.enabled
        || config.gateway.discord.enabled
        || config.gateway.slack.enabled
        || config.gateway.matrix.enabled
}

async fn run(state: AppState, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    #[cfg_attr(not(any(feature = "discord", feature = "telegram")), allow(unused_mut))]
    let mut adapters: HashMap<Platform, Arc<dyn ChannelAdapter>> = HashMap::new();

    for (platform, enabled, compiled) in [
        (
            "telegram",
            state.config.gateway.telegram.enabled,
            cfg!(feature = "telegram"),
        ),
        (
            "discord",
            state.config.gateway.discord.enabled,
            cfg!(feature = "discord"),
        ),
        (
            "slack",
            state.config.gateway.slack.enabled,
            cfg!(feature = "slack"),
        ),
        (
            "matrix",
            state.config.gateway.matrix.enabled,
            cfg!(feature = "matrix"),
        ),
    ] {
        if let Some(message) = crate::gateway::missing_feature_warning(platform, enabled, compiled)
        {
            warn!("{message}");
        }
    }

    #[cfg(feature = "telegram")]
    {
        let tg = &state.config.gateway.telegram;
        if tg.enabled {
            if token_is_resolved(&tg.bot_token) {
                let adapter =
                    crate::gateway::telegram::TelegramAdapter::new((*state.config).clone());
                adapters.insert(Platform::Telegram, Arc::new(adapter));
            } else {
                warn!(
                    "Telegram is enabled in config but no bot token is resolved — adapter not started"
                );
            }
        }
    }
    #[cfg(feature = "discord")]
    {
        let dc = &state.config.gateway.discord;
        if dc.enabled {
            if token_is_resolved(&dc.bot_token) {
                let adapter = crate::gateway::discord::DiscordAdapter::new((*state.config).clone());
                adapters.insert(Platform::Discord, Arc::new(adapter));
            } else {
                warn!(
                    "Discord is enabled in config but no bot token is resolved — adapter not started"
                );
            }
        }
    }
    if state.config.gateway.slack.enabled {
        warn!("Slack gateway is scaffolding only and is not started by openshield serve");
    }
    if state.config.gateway.matrix.enabled {
        warn!("Matrix gateway is scaffolding only and is not started by openshield serve");
    }

    if adapters.is_empty() {
        // Still park until shutdown so spawn()'s task is well-behaved when
        // the user enables a channel later? No — they must restart serve.
        let _ = shutdown.changed().await;
        return Ok(());
    }

    let allowlist = build_allowlist(&state.config)?;
    let sessions = SessionMap::open_beside_memory(&state.config.memory_db_path)?;
    let per_min = state
        .config
        .gateway
        .telegram
        .rate_limit_per_min
        .max(state.config.gateway.discord.rate_limit_per_min)
        .max(1);
    let platforms: Vec<String> = adapters.keys().map(|p| p.to_string()).collect();
    info!("channel supervisor starting ({})", platforms.join(", "));

    let supervisor = Arc::new(ChannelSupervisor::new(
        state.clone(),
        adapters.clone(),
        allowlist,
        sessions,
        per_min,
    ));
    for (platform, adapter) in &adapters {
        let allowlist = supervisor.allowlist.clone();
        let platform = *platform;
        adapter.set_user_gate(Arc::new(move |user_id: &str| {
            allowlist.is_allowed(platform, user_id)
        }));
    }

    state.approvals.client_connected();
    let _guard = ClientGuard(state.approvals.clone());

    let (in_tx, mut in_rx) = mpsc::channel::<Inbound>(64);
    for adapter in adapters.values() {
        tokio::spawn(keep_running(
            adapter.clone(),
            in_tx.clone(),
            shutdown.clone(),
            FIRST_RETRY,
        ));
    }
    drop(in_tx);

    let mut turns = tokio::task::JoinSet::new();
    let turn_permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_INBOUND));
    let mut events = state.approvals.subscribe();
    loop {
        tokio::select! {
            biased;
            Ok(_) = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            Some(inbound) = in_rx.recv() => {
                // Each inbound runs on its own task: a turn waiting on an
                // approval must not stop this loop from delivering the
                // approval card and the click that resolves it.
                let supervisor = supervisor.clone();
                let permits = turn_permits.clone();
                turns.spawn(async move { supervisor.handle_queued(inbound, &permits).await });
            }
            Some(_) = turns.join_next() => {}
            ev = events.recv() => {
                match ev {
                    Ok(ev) => supervisor.on_approval_event(ev).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    info!("channel supervisor shutting down");
    // The turns stop and answer with what they have. Approval cards still
    // open are marked as over. Dropping `turns` ends whatever is left.
    let _ = supervisor.stopping.send_replace(true);
    let _ = tokio::time::timeout(REPLY_GRACE, async {
        loop {
            tokio::select! {
                biased;
                Ok(ev) = events.recv() => supervisor.on_approval_event(ev).await,
                ended = turns.join_next() => {
                    if ended.is_none() {
                        break;
                    }
                }
            }
        }
    })
    .await;
    Ok(())
}

const FIRST_RETRY: Duration = Duration::from_secs(2);
const LONGEST_RETRY: Duration = Duration::from_secs(60);

/// Run an adapter until shutdown, starting it again when it fails: on a phone
/// or right after boot there is often no network yet.
async fn keep_running(
    adapter: Arc<dyn ChannelAdapter>,
    tx: mpsc::Sender<Inbound>,
    mut shutdown: watch::Receiver<bool>,
    first_retry: Duration,
) {
    let platform = adapter.platform();
    let mut delay = first_retry;
    loop {
        let began = tokio::time::Instant::now();
        // On a task of its own, so that a panic in a platform library counts
        // as a failure too.
        let (this, tx, stop) = (adapter.clone(), tx.clone(), shutdown.clone());
        let ended = tokio::spawn(async move { this.start(tx, stop).await }).await;
        if *shutdown.borrow() {
            return;
        }
        let why = match ended {
            Ok(Ok(())) => "it ended".to_string(),
            Ok(Err(e)) if e.is::<PermanentFailure>() => {
                error!("{platform} adapter stopped: {e:#}. Fix this and restart openshield serve");
                return;
            }
            Ok(Err(e)) => format!("{e:#}"),
            Err(e) => e.to_string(),
        };
        // It worked for a while: this is a new problem.
        if began.elapsed() > LONGEST_RETRY {
            delay = first_retry;
        }
        error!("{platform} adapter stopped: {why}. Trying again in {delay:?}");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.changed() => return,
        }
        delay = (delay * 2).min(LONGEST_RETRY);
    }
}

/// Inbound messages handled at once across all channels.
const MAX_CONCURRENT_INBOUND: usize = 16;

fn build_allowlist(config: &crate::config::Config) -> Result<Allowlist> {
    crate::gateway::allowlist::from_config(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::adapter::{ApprovalHandle, ApprovalView, Outbound};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    type Start = fn() -> Result<()>;

    struct MockAdapter {
        platform: Platform,
        sent: Arc<StdMutex<Vec<String>>>,
        deleted: Arc<StdMutex<Vec<String>>>,
        approvals: Arc<StdMutex<Vec<String>>>,
        /// Whether each sent message was a reply.
        replies: StdMutex<Vec<bool>>,
        cards_fail: bool,
        /// What `start` does, one entry a call; then it runs until shutdown.
        starts: StdMutex<Vec<Start>>,
        started: AtomicU64,
    }

    impl MockAdapter {
        fn new(platform: Platform) -> Self {
            Self {
                platform,
                sent: Default::default(),
                deleted: Default::default(),
                approvals: Default::default(),
                replies: Default::default(),
                cards_fail: false,
                starts: Default::default(),
                started: AtomicU64::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ChannelAdapter for MockAdapter {
        fn platform(&self) -> Platform {
            self.platform
        }
        async fn start(
            &self,
            _tx: mpsc::Sender<Inbound>,
            mut shutdown: watch::Receiver<bool>,
        ) -> Result<()> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let next = self.starts.lock().unwrap().pop();
            if let Some(outcome) = next {
                return outcome();
            }
            let _ = shutdown.wait_for(|stop| *stop).await;
            Ok(())
        }
        async fn send(&self, _dest: &Destination, msg: Outbound) -> Result<()> {
            self.sent.lock().unwrap().push(msg.text);
            self.replies.lock().unwrap().push(msg.reply_to.is_some());
            Ok(())
        }
        async fn send_approval(
            &self,
            dest: &Destination,
            req: &ApprovalView,
        ) -> Result<ApprovalHandle> {
            anyhow::ensure!(!self.cards_fail, "too long");
            self.approvals.lock().unwrap().push(req.id.clone());
            Ok(ApprovalHandle {
                dest: dest.clone(),
                message_id: "1".into(),
            })
        }
        async fn edit_approval(&self, _handle: &ApprovalHandle, req: &ApprovalView) -> Result<()> {
            if let Some(d) = &req.decision {
                self.approvals.lock().unwrap().push(format!("res:{d}"));
            }
            Ok(())
        }
        async fn delete_message(&self, _dest: &Destination, message_id: &str) -> Result<()> {
            self.deleted.lock().unwrap().push(message_id.to_string());
            Ok(())
        }
    }

    fn temp_paths() -> (std::path::PathBuf, std::path::PathBuf) {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let base =
            std::env::temp_dir().join(format!("openshield-ch-sup-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&base);
        (base.join("memory.db"), base.join("allow.toml"))
    }

    fn test_state(memory: &std::path::Path) -> (AppState, Arc<crate::api::auth::AuthState>) {
        let config = crate::config::Config {
            memory_db_path: memory.to_path_buf(),
            ..Default::default()
        };
        let auth = crate::api::auth::AuthState::new("master-token-for-tests".into(), true);
        let state = AppState {
            config: Arc::new(config),
            running_tasks: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            config_dir: None,
            auth: Some(auth.clone()),
            approvals: Arc::new(crate::api::approvals::ApprovalsState::new()),
            swarm: Arc::new(crate::api::swarm::SwarmState::new()),
            started: std::time::Instant::now(),
            mcp: Default::default(),
        };
        (state, auth)
    }

    fn make_supervisor(
        state: AppState,
        allow_path: std::path::PathBuf,
        adapter: Arc<MockAdapter>,
    ) -> ChannelSupervisor {
        let allowlist = Allowlist::load(allow_path, true, BTreeMap::new()).unwrap();
        let sessions = SessionMap::open_beside_memory(&state.config.memory_db_path).unwrap();
        let mut adapters = HashMap::new();
        adapters.insert(adapter.platform(), adapter as Arc<dyn ChannelAdapter>);
        ChannelSupervisor::new(state, adapters, allowlist, sessions, 20)
    }

    fn inbound(kind: InboundKind, user: &str, is_dm: bool) -> Inbound {
        Inbound {
            platform: Platform::Telegram,
            kind,
            user_id: user.into(),
            username: "tester".into(),
            dest: Destination::chat("99"),
            attachments: vec![],
            raw_message_id: Some("42".into()),
            is_dm,
        }
    }

    #[tokio::test]
    async fn unpaired_is_ignored() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let adapter = Arc::new(MockAdapter {
            sent: sent.clone(),
            ..MockAdapter::new(Platform::Telegram)
        });
        let sup = make_supervisor(state, allow, adapter);
        sup.handle_inbound(inbound(
            InboundKind::Message {
                text: "hello".into(),
            },
            "100",
            true,
        ))
        .await;
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pair_rejects_wrong_code_and_accepts_valid() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        let expires = chrono::Utc::now() + chrono::Duration::seconds(120);
        auth.store_pair_token("one-time-pair-code".into(), expires);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let deleted = Arc::new(StdMutex::new(Vec::new()));
        let adapter = Arc::new(MockAdapter {
            sent: sent.clone(),
            deleted: deleted.clone(),
            ..MockAdapter::new(Platform::Telegram)
        });
        let sup = make_supervisor(state, allow, adapter);

        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "wrong".into(),
            },
            "100",
            true,
        ))
        .await;
        {
            let msgs = sent.lock().unwrap();
            assert_eq!(msgs.len(), 1);
            assert!(msgs[0].to_lowercase().contains("invalid"));
            assert!(!msgs[0].contains("wrong"));
            assert!(!msgs[0].contains("one-time-pair-code"));
        }

        sent.lock().unwrap().clear();
        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "one-time-pair-code".into(),
            },
            "100",
            true,
        ))
        .await;
        {
            let msgs = sent.lock().unwrap();
            assert_eq!(msgs.len(), 1);
            assert!(msgs[0].to_lowercase().contains("paired"));
        }
        assert_eq!(deleted.lock().unwrap().as_slice(), ["42"]);
        assert!(sup.allowlist.is_allowed(Platform::Telegram, "100"));
    }

    #[tokio::test]
    async fn pair_refused_in_group() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        let expires = chrono::Utc::now() + chrono::Duration::seconds(120);
        auth.store_pair_token("code".into(), expires);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let adapter = Arc::new(MockAdapter {
            sent: sent.clone(),
            ..MockAdapter::new(Platform::Telegram)
        });
        let sup = make_supervisor(state, allow, adapter);
        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "code".into(),
            },
            "100",
            false,
        ))
        .await;
        let msgs = sent.lock().unwrap();
        assert!(msgs[0].to_lowercase().contains("direct message"));
        assert!(!sup.allowlist.is_allowed(Platform::Telegram, "100"));
    }

    #[tokio::test]
    async fn approval_click_from_allowlisted_user_resolves() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let adapter = Arc::new(MockAdapter {
            sent: sent.clone(),
            ..MockAdapter::new(Platform::Telegram)
        });
        let sup = make_supervisor(state, allow, adapter);
        sup.allowlist.add(Platform::Telegram, "100").unwrap();

        // No pending approval → a helpful message, not a panic.
        sup.handle_inbound(inbound(
            InboundKind::ApprovalClick {
                approval_id: "missing".into(),
                decision: ButtonDecision::Approve,
            },
            "100",
            true,
        ))
        .await;
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .any(|m| m.to_lowercase().contains("no longer pending"))
        );
    }

    fn mock(platform: Platform) -> (Arc<MockAdapter>, Arc<StdMutex<Vec<String>>>) {
        let approvals = Arc::new(StdMutex::new(Vec::new()));
        (
            Arc::new(MockAdapter {
                approvals: approvals.clone(),
                ..MockAdapter::new(platform)
            }),
            approvals,
        )
    }

    #[tokio::test]
    async fn pair_code_is_single_use_and_master_token_is_not_a_code() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        auth.store_pair_token(
            "single-use-code".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let (adapter, _) = mock(Platform::Telegram);
        let sent = adapter.sent.clone();
        let sup = make_supervisor(state, allow, adapter);

        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "master-token-for-tests".into(),
            },
            "7",
            true,
        ))
        .await;
        assert!(
            !sup.allowlist.is_allowed(Platform::Telegram, "7"),
            "master token must not pair"
        );

        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "single-use-code".into(),
            },
            "100",
            true,
        ))
        .await;
        assert!(sup.allowlist.is_allowed(Platform::Telegram, "100"));
        // Second account, same code: refused.
        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "single-use-code".into(),
            },
            "200",
            true,
        ))
        .await;
        assert!(!sup.allowlist.is_allowed(Platform::Telegram, "200"));
        assert!(
            sent.lock()
                .unwrap()
                .last()
                .unwrap()
                .to_lowercase()
                .contains("invalid")
        );
        // The HTTP side no longer accepts the consumed code either.
        assert!(!auth.accepts("single-use-code"));
    }

    #[tokio::test]
    async fn pair_code_posted_in_group_is_revoked_and_deleted() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        auth.store_pair_token(
            "leaked-code".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let (adapter, _) = mock(Platform::Telegram);
        let deleted = adapter.deleted.clone();
        let sup = make_supervisor(state, allow, adapter);
        sup.handle_inbound(inbound(
            InboundKind::Pair {
                code: "leaked-code".into(),
            },
            "100",
            false,
        ))
        .await;
        assert!(
            !auth.accepts("leaked-code"),
            "a code posted in a group must be revoked"
        );
        assert_eq!(deleted.lock().unwrap().as_slice(), ["42"]);
    }

    #[tokio::test]
    async fn approval_card_goes_only_to_the_sessions_platform() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let (tg, tg_cards) = mock(Platform::Telegram);
        let (dc, dc_cards) = mock(Platform::Discord);
        let allowlist = Allowlist::load(allow, true, BTreeMap::new()).unwrap();
        let sessions = SessionMap::open_beside_memory(&state.config.memory_db_path).unwrap();
        let mut adapters: HashMap<Platform, Arc<dyn ChannelAdapter>> = HashMap::new();
        adapters.insert(Platform::Telegram, tg);
        adapters.insert(Platform::Discord, dc);
        let sup = ChannelSupervisor::new(state, adapters, allowlist, sessions, 20);
        sup.dest_by_session.lock().unwrap().insert(
            "sess-tg".into(),
            (Platform::Telegram, Destination::chat("99")),
        );
        sup.on_approval_event(serde_json::json!({
            "type": "approval_req",
            "session": "sess-tg",
            "data": { "id": "ap-1", "risk": "high", "tool": "terminal", "args": "x", "reason": "r" }
        }))
        .await;
        assert_eq!(tg_cards.lock().unwrap().len(), 1);
        assert!(
            dc_cards.lock().unwrap().is_empty(),
            "Discord must not get a Telegram card"
        );
    }

    fn pair(user: &str, code: &str, is_dm: bool) -> Inbound {
        inbound(InboundKind::Pair { code: code.into() }, user, is_dm)
    }

    #[tokio::test]
    async fn strangers_cannot_use_up_pairing_for_the_others() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        auth.store_pair_token(
            "good".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let (adapter, _) = mock(Platform::Telegram);
        let sup = make_supervisor(state, allow, adapter);
        for _ in 0..6 {
            sup.handle_inbound(pair("stranger", "guess", true)).await;
        }
        sup.handle_inbound(pair("100", "good", true)).await;
        assert!(sup.allowlist.is_allowed(Platform::Telegram, "100"));
        assert!(auth.allow_pair(), "the API's budget is untouched");
    }

    #[tokio::test]
    async fn the_answer_to_a_deleted_pairing_code_is_not_a_reply() {
        let (memory, allow) = temp_paths();
        let (state, auth) = test_state(&memory);
        auth.store_pair_token(
            "good".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let (adapter, _) = mock(Platform::Telegram);
        let sup = make_supervisor(state, allow, adapter.clone());
        sup.handle_inbound(pair("100", "good", true)).await;
        assert!(adapter.sent.lock().unwrap()[0].starts_with("Paired"));
        assert_eq!(*adapter.replies.lock().unwrap(), [false]);
        // A code that is not ours, in a group: none of our business.
        sup.handle_inbound(pair("100", "for another bot", false))
            .await;
        assert_eq!(adapter.sent.lock().unwrap().len(), 1);
        assert_eq!(adapter.deleted.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn help_is_for_paired_users() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let (adapter, _) = mock(Platform::Telegram);
        let sup = make_supervisor(state, allow, adapter.clone());
        let help = InboundKind::Command(BuiltinCommand::Help);
        sup.handle_inbound(inbound(help.clone(), "100", false))
            .await;
        assert!(adapter.sent.lock().unwrap().is_empty());
        sup.allowlist.add(Platform::Telegram, "100").unwrap();
        sup.handle_inbound(inbound(help, "100", false)).await;
        assert!(adapter.sent.lock().unwrap()[0].contains("/new"));
    }

    /// An approval of session "s" that waits for an answer, and its id.
    async fn pending_approval(state: &AppState) -> (tokio::task::JoinHandle<bool>, String) {
        let approvals = state.approvals.clone();
        let waiting = tokio::spawn(async move {
            let request = crate::harness::ApprovalRequest {
                tool_name: "terminal".into(),
                args: "{}".into(),
                risk: crate::security::RiskLevel::High,
                reason: "test".into(),
            };
            approvals.request("s".into(), request).await
        });
        loop {
            if let Some(view) = state.approvals.pending_list().first() {
                return (waiting, view.id.clone());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_call_that_cannot_be_shown_is_refused_at_once() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let adapter = Arc::new(MockAdapter {
            cards_fail: true,
            ..MockAdapter::new(Platform::Telegram)
        });
        let sup = make_supervisor(state.clone(), allow, adapter.clone());
        sup.dest_by_session
            .lock()
            .unwrap()
            .insert("s".into(), (Platform::Telegram, Destination::chat("99")));
        let mut events = state.approvals.subscribe();
        let (waiting, _) = pending_approval(&state).await;
        sup.on_approval_event(events.recv().await.unwrap()).await;
        let approved = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("no wait for an answer that cannot come")
            .unwrap();
        assert!(!approved);
        assert!(adapter.sent.lock().unwrap()[0].contains("Refused"));
    }

    #[tokio::test]
    async fn an_approval_click_does_not_wait_for_a_free_turn() {
        let (memory, allow) = temp_paths();
        let (state, _) = test_state(&memory);
        let (adapter, _) = mock(Platform::Telegram);
        let sup = make_supervisor(state.clone(), allow, adapter);
        sup.allowlist.add(Platform::Telegram, "100").unwrap();
        let (waiting, approval_id) = pending_approval(&state).await;
        let click = InboundKind::ApprovalClick {
            approval_id,
            decision: ButtonDecision::Approve,
        };
        let no_room = tokio::sync::Semaphore::new(0);
        tokio::time::timeout(
            Duration::from_secs(5),
            sup.handle_queued(inbound(click, "100", true), &no_room),
        )
        .await
        .expect("handled without a permit");
        assert!(waiting.await.unwrap());
    }

    #[tokio::test]
    async fn an_adapter_is_started_again_until_it_works() {
        let mut mock = MockAdapter::new(Platform::Telegram);
        mock.starts = StdMutex::new(vec![|| panic!("in a library"), || {
            anyhow::bail!("no network")
        }]);
        let adapter = Arc::new(mock);
        let (tx, _rx) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let running = tokio::spawn(keep_running(
            adapter.clone(),
            tx,
            shutdown,
            Duration::from_millis(1),
        ));
        while adapter.started.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!running.is_finished());
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("ends at shutdown")
            .unwrap();
        assert_eq!(adapter.started.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_refused_token_is_not_tried_again() {
        let mut mock = MockAdapter::new(Platform::Discord);
        mock.starts = StdMutex::new(vec![|| Err(PermanentFailure("refused").into())]);
        let adapter = Arc::new(mock);
        let (tx, _rx) = mpsc::channel(1);
        let (_stop, shutdown) = watch::channel(false);
        let wait = Duration::from_millis(1);
        tokio::time::timeout(
            Duration::from_secs(5),
            keep_running(adapter.clone(), tx, shutdown, wait),
        )
        .await
        .expect("gives up");
        assert_eq!(adapter.started.load(Ordering::SeqCst), 1);
    }

    /// A model on loopback that gives `answers` in order and then never
    /// answers again. The receiver gets `true` for each request and `false`
    /// when a request that is left waiting is given up.
    async fn model(answers: Vec<serde_json::Value>) -> (String, mpsc::UnboundedReceiver<bool>) {
        struct GivenUp(mpsc::UnboundedSender<bool>);
        impl Drop for GivenUp {
            fn drop(&mut self) {
                let _ = self.0.send(false);
            }
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let answers = Arc::new(StdMutex::new(std::collections::VecDeque::from(answers)));
        let app = axum::Router::new().fallback(move || {
            let (tx, answers) = (tx.clone(), answers.clone());
            async move {
                let _ = tx.send(true);
                let next = answers.lock().unwrap().pop_front();
                let Some(message) = next else {
                    let _given_up = GivenUp(tx);
                    return std::future::pending().await;
                };
                axum::Json(serde_json::json!({
                    "id": "m", "object": "chat.completion", "created": 0, "model": "m",
                    "choices": [{ "index": 0, "message": message }],
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, rx)
    }

    /// A supervisor with user "100" paired, whose turns go to `base_url`.
    fn supervisor_with_model(base_url: String) -> (Arc<ChannelSupervisor>, Arc<MockAdapter>) {
        let (memory, allow) = temp_paths();
        let (mut state, _) = test_state(&memory);
        let dir = memory.parent().unwrap().join("config");
        let mut config = (*state.config).clone();
        config.default_model = "m".into();
        config.providers = [(
            "local".to_string(),
            crate::config::ProviderConfig {
                base_url,
                api_key: "test-key".into(),
                models: vec![],
                kind: crate::config::ProviderKind::OpenAiCompatible,
                headers: HashMap::new(),
                env_file: None,
            },
        )]
        .into();
        config.save_to_dir(&dir).unwrap();
        state.config = Arc::new(config);
        state.config_dir = Some(dir);
        let (adapter, _) = mock(Platform::Telegram);
        let sup = make_supervisor(state, allow, adapter.clone());
        sup.allowlist.add(Platform::Telegram, "100").unwrap();
        (Arc::new(sup), adapter)
    }

    fn message(text: &str) -> Inbound {
        inbound(InboundKind::Message { text: text.into() }, "100", true)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_is_sent_once_with_its_rounds_apart() {
        let (url, _requests) = model(vec![
            serde_json::json!({
                "role": "assistant",
                "content": "Let me look.",
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": { "name": "no_such_tool", "arguments": "{}" }
                }]
            }),
            serde_json::json!({ "role": "assistant", "content": "The answer is 42." }),
        ])
        .await;
        let (sup, adapter) = supervisor_with_model(url);
        sup.handle_inbound(message("what is it")).await;
        assert_eq!(
            *adapter.sent.lock().unwrap(),
            ["Let me look.\n\nThe answer is 42."]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_ends_when_serve_stops_or_its_task_is_dropped() {
        let (url, mut requests) = model(vec![]).await;
        let (sup, adapter) = supervisor_with_model(url);
        let limit = Duration::from_secs(20);
        let mut next = async || tokio::time::timeout(limit, requests.recv()).await.unwrap();

        let turn = tokio::spawn({
            let sup = sup.clone();
            async move { sup.run_turn("dropped", "hello").await }
        });
        assert_eq!(next().await, Some(true));
        turn.abort();
        assert_eq!(next().await, Some(false), "the model request was given up");

        let turn = tokio::spawn({
            let sup = sup.clone();
            async move { sup.handle_inbound(message("hello")).await }
        });
        assert_eq!(next().await, Some(true));
        sup.stopping.send_replace(true);
        assert_eq!(next().await, Some(false));
        tokio::time::timeout(limit, turn).await.unwrap().unwrap();
        let sent = adapter.sent.lock().unwrap();
        assert!(sent[0].contains("shutting down"), "{sent:?}");
    }
}
