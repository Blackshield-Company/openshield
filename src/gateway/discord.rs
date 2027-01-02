//! Discord adapter: Gateway websocket via serenity.
//!
//! No public Interactions endpoint. `/shield` opens a session thread.
//! Approvals use message component buttons. DMs are used for `/pair`.

use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use serenity::all::{
    ButtonStyle, ChannelId, ChannelType, CommandInteraction, ComponentInteraction, CreateActionRow,
    CreateAllowedMentions, CreateButton, CreateCommand, CreateCommandOption,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    CreateMessage, CreateThread, EditMessage, GatewayIntents, Interaction, Ready,
};
use serenity::async_trait;
use serenity::client::{Context as SerenityContext, EventHandler};
use serenity::http::Http;
use serenity::model::channel::Message;
use serenity::model::id::GuildId;
use serenity::prelude::*;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use crate::config::Config;
use crate::gateway::adapter::{
    ApprovalHandle, ApprovalView, ChannelAdapter, Destination, Inbound, InboundKind, Outbound,
    PermanentFailure, approval_messages,
};
use crate::gateway::parse::{
    BuiltinCommand, ButtonDecision, encode_approval_button, parse_approval_button,
    parse_text_command,
};
use crate::gateway::platform::Platform;

/// Discord's limit for one message.
const MAX_MESSAGE_UNITS: usize = 2000;

/// Shared HTTP client, set when the Gateway is ready.
type HttpSlot = Arc<OnceLock<Arc<Http>>>;

/// Discord Gateway adapter.
#[derive(Clone)]
pub struct DiscordAdapter {
    token: String,
    application_id: Option<String>,
    guild_ids: Vec<u64>,
    allowed_channels: Vec<u64>,
    thread_per_session: bool,
    max_message_length: usize,
    typing_indicator: bool,
    max_inbound_bytes: usize,
    http: HttpSlot,
    /// Supervisor's pairing check, installed before `start`.
    user_gate: Arc<OnceLock<crate::gateway::adapter::UserGate>>,
}

impl DiscordAdapter {
    pub fn new(config: Config) -> Self {
        let dc = &config.gateway.discord;
        Self {
            token: dc.bot_token.clone().unwrap_or_default(),
            application_id: dc.application_id.clone(),
            guild_ids: dc.guild_ids.clone(),
            allowed_channels: dc.allowed_channels.clone(),
            thread_per_session: dc.thread_per_session,
            max_message_length: dc.max_message_length.clamp(1, MAX_MESSAGE_UNITS),
            typing_indicator: dc.typing_indicator,
            max_inbound_bytes: dc.max_inbound_bytes.max(1),
            http: Arc::new(OnceLock::new()),
            user_gate: Arc::new(OnceLock::new()),
        }
    }

    fn http(&self) -> Result<Arc<Http>> {
        self.http
            .get()
            .cloned()
            .context("Discord client is not ready yet")
    }

    /// A guild channel is usable when it, or the parent of the thread it
    /// is, is on `allowed_channels`. DMs are always usable (the supervisor
    /// still enforces the user allowlist). Any other thread is not: being a
    /// thread is not the same as being one of ours.
    fn channel_allowed(&self, channel_id: u64, is_dm: bool, thread_parent: Option<u64>) -> bool {
        if is_dm {
            return true;
        }
        self.allowed_channels.contains(&channel_id)
            || thread_parent.is_some_and(|parent| self.allowed_channels.contains(&parent))
    }

    /// Paired users only; without a gate (never installed) nobody is.
    fn user_allowed(&self, user_id: &str) -> bool {
        self.user_gate.get().is_some_and(|gate| gate(user_id))
    }

    /// For a guild channel not directly on the allowlist, the parent id if
    /// it is a thread. `None` when it is not a thread or the lookup fails.
    async fn thread_parent(ctx: &SerenityContext, channel: ChannelId) -> Option<u64> {
        let guild_channel = ctx.http.get_channel(channel).await.ok()?.guild()?;
        if matches!(
            guild_channel.kind,
            ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
        ) {
            guild_channel.parent_id.map(|p| p.get())
        } else {
            None
        }
    }
}

#[async_trait::async_trait]
impl ChannelAdapter for DiscordAdapter {
    fn platform(&self) -> Platform {
        Platform::Discord
    }

    fn set_user_gate(&self, gate: crate::gateway::adapter::UserGate) {
        let _ = self.user_gate.set(gate);
    }

    async fn start(
        &self,
        tx: mpsc::Sender<Inbound>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let intents = GatewayIntents::GUILDS
            | GatewayIntents::GUILD_MESSAGES
            | GatewayIntents::DIRECT_MESSAGES
            | GatewayIntents::MESSAGE_CONTENT;

        let handler = Handler {
            event_tx: tx,
            adapter: self.clone(),
        };

        let mut client = Client::builder(&self.token, intents)
            .event_handler(handler)
            .await
            .context("Failed to create Discord client")?;

        // Stash HTTP before start so send() works as soon as ready fires.
        let _ = self.http.set(client.http.clone());

        info!("Discord adapter starting (Gateway websocket)");
        tokio::select! {
            result = client.start() => {
                result.map_err(start_error)?;
                anyhow::bail!("the Discord connection ended");
            }
            _ = shutdown.changed() => {
                info!("Discord adapter shutting down");
            }
        }
        Ok(())
    }

    async fn send(&self, dest: &Destination, msg: Outbound) -> Result<()> {
        let http = self.http()?;
        let channel_id = dest
            .thread_id
            .as_ref()
            .or(Some(&dest.chat_id))
            .and_then(|s| s.parse::<u64>().ok())
            .map(ChannelId::new)
            .context("invalid discord channel id")?;
        for chunk in super::adapter::split_message(&msg.text, self.max_message_length) {
            channel_id
                .send_message(&http, quiet_message(chunk))
                .await
                .context("sending Discord message")?;
        }
        Ok(())
    }

    async fn send_approval(
        &self,
        dest: &Destination,
        req: &ApprovalView,
    ) -> Result<ApprovalHandle> {
        let http = self.http()?;
        let channel_id = dest
            .thread_id
            .as_ref()
            .or(Some(&dest.chat_id))
            .and_then(|s| s.parse::<u64>().ok())
            .map(ChannelId::new)
            .context("invalid discord channel id")?;
        let (before, card) = approval_messages(req, format_approval, MAX_MESSAGE_UNITS)?;
        for part in before {
            channel_id
                .send_message(&http, quiet_message(part))
                .await
                .context("sending the call to approve")?;
        }
        let row = CreateActionRow::Buttons(vec![
            CreateButton::new(encode_approval_button(ButtonDecision::Approve, &req.id))
                .label("Approve")
                .style(ButtonStyle::Success),
            CreateButton::new(encode_approval_button(ButtonDecision::Reject, &req.id))
                .label("Deny")
                .style(ButtonStyle::Danger),
            CreateButton::new(encode_approval_button(
                ButtonDecision::ApproveAlways,
                &req.id,
            ))
            .label("Always")
            .style(ButtonStyle::Secondary),
        ]);
        let sent = channel_id
            .send_message(&http, quiet_message(card).components(vec![row]))
            .await
            .context("sending Discord approval card")?;
        Ok(ApprovalHandle {
            dest: dest.clone(),
            message_id: sent.id.get().to_string(),
        })
    }

    async fn edit_approval(&self, handle: &ApprovalHandle, req: &ApprovalView) -> Result<()> {
        let http = self.http()?;
        let channel_id = handle
            .dest
            .thread_id
            .as_ref()
            .or(Some(&handle.dest.chat_id))
            .and_then(|s| s.parse::<u64>().ok())
            .map(ChannelId::new)
            .context("invalid discord channel id")?;
        let mid = handle
            .message_id
            .parse::<u64>()
            .map(serenity::model::id::MessageId::new)
            .context("invalid discord message id")?;
        let _ = channel_id
            .edit_message(
                &http,
                mid,
                EditMessage::new()
                    .content(format_approval(req))
                    .components(Vec::new()),
            )
            .await;
        Ok(())
    }

    async fn delete_message(&self, dest: &Destination, message_id: &str) -> Result<()> {
        let http = self.http()?;
        let channel_id = dest
            .chat_id
            .parse::<u64>()
            .map(ChannelId::new)
            .context("invalid discord channel id")?;
        let mid = message_id
            .parse::<u64>()
            .map(serenity::model::id::MessageId::new)
            .context("invalid discord message id")?;
        let _ = http.delete_message(channel_id, mid, None).await;
        Ok(())
    }
}

/// A message that pings nobody: "@everyone" in the text of a model or a tool
/// is only text.
fn quiet_message(text: String) -> CreateMessage {
    CreateMessage::new()
        .content(text)
        .allowed_mentions(CreateAllowedMentions::new())
}

/// Failures that repeat until the operator changes something. Discord takes
/// a token away that keeps on connecting in vain.
fn start_error(e: serenity::Error) -> anyhow::Error {
    use serenity::gateway::GatewayError;
    let permanent = match &e {
        serenity::Error::Http(http) if http.status_code().is_some_and(|s| s.as_u16() == 401) => {
            "Discord refused the bot token"
        }
        serenity::Error::Gateway(
            GatewayError::InvalidAuthentication | GatewayError::NoAuthentication,
        ) => "Discord refused the bot token",
        serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents) => {
            "Discord refused the connection: turn on the Message Content intent for the bot"
        }
        _ => return anyhow::Error::new(e).context("Discord client error"),
    };
    PermanentFailure(permanent).into()
}

fn format_approval(req: &ApprovalView) -> String {
    if let Some(decision) = &req.decision {
        return format!("Approval {} — {decision}", req.id);
    }
    format!(
        "**Approval needed**\n\
         session: `{}`\n\
         tool: `{}`\n\
         risk: {}\n\
         args: {}\n\
         {}\n\
         {}",
        req.session,
        req.tool,
        req.risk,
        req.args,
        req.reason,
        req.expires
            .as_deref()
            .map(|e| format!("expires {e}"))
            .unwrap_or_default()
    )
}

struct Handler {
    event_tx: mpsc::Sender<Inbound>,
    adapter: DiscordAdapter,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: SerenityContext, ready: Ready) {
        info!("Discord bot connected as {}", ready.user.name);
        let _ = self.adapter.http.set(ctx.http.clone());
        if let Err(e) = register_slash_commands(&ctx, &self.adapter).await {
            warn!("Failed to register Discord slash commands: {e:#}");
        }
    }

    async fn message(&self, ctx: SerenityContext, msg: Message) {
        if msg.author.bot {
            return;
        }
        let is_dm = msg.guild_id.is_none();
        let channel_id = msg.channel_id.get();
        let command = parse_text_command(&msg.content);
        // A pairing code posted in a guild is visible to everybody there. The
        // supervisor revokes it, also in channels the bot is not used in.
        if let Some(BuiltinCommand::Pair { code }) = &command
            && !is_dm
        {
            let inbound = Inbound {
                platform: Platform::Discord,
                kind: InboundKind::Pair { code: code.clone() },
                user_id: msg.author.id.get().to_string(),
                username: msg.author.name.clone(),
                dest: session_dest(channel_id, None, Some(msg.id.get().to_string())),
                attachments: Vec::new(),
                raw_message_id: Some(msg.id.get().to_string()),
                is_dm,
            };
            if let Err(e) = self.event_tx.send(inbound).await {
                error!("Failed to enqueue Discord message: {e}");
            }
            return;
        }
        // Guild messages are only read in allowed channels and in threads
        // under them; the supervisor still enforces the user allowlist.
        // Nothing allowed → no REST lookup for every guild message.
        if !is_dm && self.adapter.allowed_channels.is_empty() {
            return;
        }
        let thread_parent = if is_dm || self.adapter.allowed_channels.contains(&channel_id) {
            None
        } else {
            DiscordAdapter::thread_parent(&ctx, msg.channel_id).await
        };
        let in_thread = thread_parent.is_some();
        if !self
            .adapter
            .channel_allowed(channel_id, is_dm, thread_parent)
        {
            return;
        }
        // In a parent allowlisted channel (not a thread, not a DM), ignore
        // free-form chat — users should use /shield to open a session.
        if !is_dm && !in_thread {
            return;
        }
        if self.adapter.typing_indicator
            && self.adapter.user_allowed(&msg.author.id.get().to_string())
        {
            let _ = msg.channel_id.broadcast_typing(&ctx.http).await;
        }

        let kind = match command {
            Some(BuiltinCommand::Pair { code }) => InboundKind::Pair { code },
            Some(other) => InboundKind::Command(other),
            None => InboundKind::Message {
                text: msg.content.clone(),
            },
        };

        let dest = session_dest(
            channel_id,
            in_thread.then_some(channel_id),
            Some(msg.id.get().to_string()),
        );

        let inbound = Inbound {
            platform: Platform::Discord,
            kind,
            user_id: msg.author.id.get().to_string(),
            username: msg.author.name.clone(),
            dest,
            attachments: Vec::new(),
            raw_message_id: Some(msg.id.get().to_string()),
            is_dm,
        };

        if let Err(e) = self.event_tx.send(inbound).await {
            error!("Failed to enqueue Discord message: {e}");
        }
        let _ = (self.adapter.max_inbound_bytes, ctx);
    }

    async fn interaction_create(&self, ctx: SerenityContext, interaction: Interaction) {
        if let Some(component) = interaction.as_message_component() {
            handle_component(&self.event_tx, &ctx, component).await;
            return;
        }
        if let Some(command) = interaction.as_command() {
            handle_slash(&self.event_tx, &self.adapter, &ctx, command).await;
        }
    }
}

async fn handle_component(
    tx: &mpsc::Sender<Inbound>,
    ctx: &SerenityContext,
    component: &ComponentInteraction,
) {
    let Some((decision, approval_id)) = parse_approval_button(&component.data.custom_id) else {
        return;
    };
    let ack = CreateInteractionResponse::Acknowledge;
    if let Err(e) = component.create_response(&ctx.http, ack).await {
        error!("Failed to ack Discord button: {e}");
        return;
    }
    let is_dm = component.guild_id.is_none();
    let channel_id = component.channel_id.get();
    let inbound = Inbound {
        platform: Platform::Discord,
        kind: InboundKind::ApprovalClick {
            approval_id,
            decision,
        },
        user_id: component.user.id.get().to_string(),
        username: component.user.name.clone(),
        dest: Destination::chat(channel_id.to_string()).with_ids(
            Some(channel_id.to_string()),
            Some(component.message.id.get().to_string()),
        ),
        attachments: vec![],
        raw_message_id: Some(component.message.id.get().to_string()),
        is_dm,
    };
    if let Err(e) = tx.send(inbound).await {
        error!("Failed to enqueue Discord button: {e}");
    }
}

async fn handle_slash(
    tx: &mpsc::Sender<Inbound>,
    adapter: &DiscordAdapter,
    ctx: &SerenityContext,
    command: &CommandInteraction,
) {
    let deferred = CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new());
    if let Err(e) = command.create_response(&ctx.http, deferred).await {
        error!("Failed to defer Discord slash command: {e}");
        return;
    }

    let name = command.data.name.as_str();
    let options = &command.data.options;
    let arg = |key: &str| -> String {
        options
            .iter()
            .find(|o| o.name == key)
            .and_then(|o| o.value.as_str())
            .unwrap_or("")
            .to_string()
    };

    let is_dm = command.guild_id.is_none();
    let parent_id = command.channel_id.get();

    // /pair works in direct messages only. The options of a command used in a
    // guild can be seen there, so the supervisor revokes the code.
    if name == "pair" && !is_dm {
        let inbound = Inbound {
            platform: Platform::Discord,
            kind: InboundKind::Pair { code: arg("code") },
            user_id: command.user.id.get().to_string(),
            username: command.user.name.clone(),
            dest: session_dest(parent_id, None, None),
            attachments: vec![],
            raw_message_id: None,
            is_dm,
        };
        if let Err(e) = tx.send(inbound).await {
            error!("Failed to enqueue Discord slash command: {e}");
        }
        let _ = command
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content("Pairing is only allowed in a direct message.")
                    .ephemeral(true),
            )
            .await;
        return;
    }

    // Same channel rule as messages: slash commands in guild channels that
    // are not allowed (or threads outside them) are refused before a thread
    // is opened or anything is queued.
    let mut in_thread = false;
    if !is_dm {
        let thread_parent = if adapter.allowed_channels.contains(&parent_id) {
            None
        } else {
            DiscordAdapter::thread_parent(ctx, command.channel_id).await
        };
        in_thread = thread_parent.is_some();
        if !adapter.channel_allowed(parent_id, false, thread_parent) {
            let _ = command
                .create_followup(
                    &ctx.http,
                    CreateInteractionResponseFollowup::new()
                        .content("OpenShield is not enabled in this channel.")
                        .ephemeral(true),
                )
                .await;
            return;
        }
    }
    // Only paired users may open session threads.
    if name != "pair" && !adapter.user_allowed(&command.user.id.get().to_string()) {
        let _ = command
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content("This account is not paired. DM the bot /pair <code> first.")
                    .ephemeral(true),
            )
            .await;
        return;
    }

    // /shield in a guild channel opens a thread that becomes the session.
    // Used inside a session thread, a command is about that thread: it
    // must reach the session the thread's messages use (`/new` and
    // `/status` once looked at another one), and `/shield` there continues
    // the thread instead of trying to open a thread inside a thread.
    let mut working = "Working…".to_string();
    let dest = if in_thread {
        session_dest(parent_id, Some(parent_id), None)
    } else if name == "shield" && !is_dm && adapter.thread_per_session {
        match open_session_thread(ctx, command).await {
            Ok(thread) => {
                working = format!("Working in <#{thread}>…");
                session_dest(parent_id, Some(thread), None)
            }
            Err(e) => {
                let _ = command
                    .create_followup(
                        &ctx.http,
                        CreateInteractionResponseFollowup::new()
                            .content(format!("Could not open a session thread: {e:#}")),
                    )
                    .await;
                return;
            }
        }
    } else {
        session_dest(parent_id, None, None)
    };

    let kind = match name {
        "pair" => InboundKind::Pair { code: arg("code") },
        "new" => InboundKind::Command(BuiltinCommand::New),
        "status" => InboundKind::Command(BuiltinCommand::Status),
        "help" => InboundKind::Command(BuiltinCommand::Help),
        "shield" | "chat" => {
            let message = arg("message");
            if message.is_empty() {
                InboundKind::Command(BuiltinCommand::Shield { message: None })
            } else {
                InboundKind::Command(BuiltinCommand::Shield {
                    message: Some(message),
                })
            }
        }
        _ => {
            let _ = command
                .create_followup(
                    &ctx.http,
                    CreateInteractionResponseFollowup::new().content("Unknown command."),
                )
                .await;
            return;
        }
    };

    let inbound = Inbound {
        platform: Platform::Discord,
        kind,
        user_id: command.user.id.get().to_string(),
        username: command.user.name.clone(),
        dest,
        attachments: vec![],
        raw_message_id: None,
        is_dm,
    };
    if let Err(e) = tx.send(inbound).await {
        error!("Failed to enqueue Discord slash command: {e}");
    }
    // The supervisor will send the real reply in the thread / DM.
    let _ = command
        .create_followup(
            &ctx.http,
            CreateInteractionResponseFollowup::new().content(working),
        )
        .await;
}

/// Where a conversation lives, the same for everything said in it.
///
/// The session is looked up by chat and thread id. A thread is a channel of
/// its own on Discord, and a message typed in one arrives with the thread
/// as its channel. So a thread is always named by its own id in both
/// places: the `/shield` command that opened a thread once named it by the
/// parent channel, and the first message typed in the thread started a
/// second session that knew nothing of the first turn.
fn session_dest(
    channel_id: u64,
    thread_id: Option<u64>,
    message_id: Option<String>,
) -> Destination {
    match thread_id {
        Some(thread) => {
            Destination::chat(thread.to_string()).with_ids(Some(thread.to_string()), message_id)
        }
        None => Destination::chat(channel_id.to_string()).with_ids(None, message_id),
    }
}

async fn open_session_thread(ctx: &SerenityContext, command: &CommandInteraction) -> Result<u64> {
    let name = format!(
        "openshield-{}",
        command.user.name.chars().take(16).collect::<String>()
    );
    let builder = CreateThread::new(name).kind(ChannelType::PrivateThread);
    if let Ok(thread) = command.channel_id.create_thread(&ctx.http, builder).await {
        // Only its members see a private thread, and the bot opened this one.
        match thread
            .id
            .add_thread_member(&ctx.http, command.user.id)
            .await
        {
            Ok(()) => return Ok(thread.id.get()),
            Err(e) => {
                warn!("could not add the user to a private thread: {e}");
                let _ = thread.id.delete(&ctx.http).await;
            }
        }
    }
    let public = CreateThread::new("openshield").kind(ChannelType::PublicThread);
    let thread = command
        .channel_id
        .create_thread(&ctx.http, public)
        .await
        .context("creating public session thread")?;
    Ok(thread.id.get())
}

async fn register_slash_commands(ctx: &SerenityContext, adapter: &DiscordAdapter) -> Result<()> {
    let commands = vec![
        CreateCommand::new("shield")
            .description("Start or continue an OpenShield session")
            .add_option(
                CreateCommandOption::new(
                    serenity::all::CommandOptionType::String,
                    "message",
                    "Your message",
                )
                .required(false),
            ),
        CreateCommand::new("pair")
            .description("Pair this Discord account with a one-time code (DM only)")
            .add_option(
                CreateCommandOption::new(
                    serenity::all::CommandOptionType::String,
                    "code",
                    "Pairing code from `openshield pair`",
                )
                .required(true),
            ),
        CreateCommand::new("new").description("Start a fresh OpenShield session"),
        CreateCommand::new("status").description("Show the current session and model"),
        CreateCommand::new("help").description("Show OpenShield channel commands"),
    ];
    if adapter.guild_ids.is_empty() {
        serenity::all::Command::set_global_commands(&ctx.http, commands)
            .await
            .context("registering global commands")?;
    } else {
        for guild_id in &adapter.guild_ids {
            GuildId::new(*guild_id)
                .set_commands(&ctx.http, commands.clone())
                .await
                .with_context(|| format!("registering commands for guild {guild_id}"))?;
        }
    }
    let _ = &adapter.application_id;
    Ok(())
}

fn option_str<'a>(options: &'a [serenity::all::CommandDataOption], name: &str) -> Option<&'a str> {
    options
        .iter()
        .find(|o| o.name == name)
        .and_then(|o| o.value.as_str())
}

/// Legacy event type, kept so `unified_router` still compiles.
#[derive(Debug, Clone)]
#[allow(dead_code, clippy::large_enum_variant)]
pub enum DiscordEvent {
    UserMessage {
        channel_id: u64,
        user_id: u64,
        username: String,
        content: String,
        reply_tx: mpsc::UnboundedSender<String>,
    },
    SlashCommand {
        interaction: Interaction,
        reply_tx: mpsc::UnboundedSender<String>,
    },
    Ready,
    Disconnected,
}

/// Legacy host, unused. Channels now run inside `openshield serve`.
#[deprecated(note = "channels now run inside openshield serve")]
#[allow(dead_code)]
pub fn spawn_bot(_config: Config) -> mpsc::UnboundedReceiver<DiscordEvent> {
    let (_tx, rx) = mpsc::unbounded_channel();
    rx
}

#[allow(dead_code)]
fn unused_helpers() {
    let _ = option_str;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(allowed: Vec<u64>) -> DiscordAdapter {
        let mut config = Config::default();
        config.gateway.discord.allowed_channels = allowed;
        DiscordAdapter::new(config)
    }

    #[test]
    fn a_thread_has_one_session_however_it_is_reached() {
        use crate::gateway::session_map::ChannelKey;
        let key = |dest: &Destination| {
            ChannelKey::new("discord", dest.chat_id.clone(), dest.thread_id.as_deref())
        };
        let (parent, thread) = (100u64, 200u64);
        // `/shield` in the parent channel, which opened the thread.
        let opened = session_dest(parent, Some(thread), None);
        // A message typed in the thread: the thread is its channel.
        let typed = session_dest(thread, Some(thread), Some("9".to_string()));
        // `/new` or `/status` used inside the thread.
        let command = session_dest(thread, Some(thread), None);
        assert_eq!(key(&opened), key(&typed));
        assert_eq!(key(&opened), key(&command));
        assert_eq!(typed.message_id.as_deref(), Some("9"));
        // Replies go to the thread.
        assert_eq!(opened.thread_id.as_deref(), Some("200"));

        // A channel or DM without a thread is keyed by itself, apart from
        // any thread under it.
        let channel = session_dest(parent, None, None);
        assert_eq!(key(&channel), ChannelKey::new("discord", "100", None));
        assert_ne!(key(&channel), key(&opened));
    }

    #[test]
    fn only_allowed_channels_and_their_threads_are_accepted() {
        let a = adapter(vec![10]);
        assert!(a.channel_allowed(10, false, None));
        assert!(
            a.channel_allowed(77, false, Some(10)),
            "thread under an allowed channel"
        );
        assert!(
            !a.channel_allowed(77, false, Some(99)),
            "thread elsewhere is not ours"
        );
        assert!(!a.channel_allowed(99, false, None));
        assert!(a.channel_allowed(5, true, None), "DMs are allowed");
        let none = adapter(vec![]);
        assert!(!none.channel_allowed(77, false, Some(10)));
    }

    #[test]
    fn messages_fit_and_ping_nobody() {
        let mut config = Config::default();
        config.gateway.discord.max_message_length = 6000;
        assert_eq!(DiscordAdapter::new(config).max_message_length, 2000);

        let sent = serde_json::to_value(quiet_message("@everyone hi".into())).unwrap();
        assert_eq!(sent["content"], "@everyone hi");
        assert_eq!(sent["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    #[test]
    fn only_a_refusal_is_permanent() {
        use serenity::gateway::GatewayError;
        let refused = serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents);
        assert!(start_error(refused).is::<PermanentFailure>());
        let lost = serenity::Error::Gateway(GatewayError::ReconnectFailure);
        assert!(!start_error(lost).is::<PermanentFailure>());
    }

    #[test]
    fn users_are_refused_until_a_gate_says_otherwise() {
        let a = adapter(vec![10]);
        assert!(!a.user_allowed("1"));
        a.set_user_gate(Arc::new(|id: &str| id == "1"));
        assert!(a.user_allowed("1"));
        assert!(!a.user_allowed("2"));
    }
}
