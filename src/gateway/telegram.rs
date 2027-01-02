//! Telegram adapter: Bot API long polling via teloxide.
//!
//! No webhook and no public server. Approvals use inline keyboard buttons.
//! Group chats are ignored when `dm_only` is true (the default).

use anyhow::{Context, Result};
use teloxide::error_handlers::LoggingErrorHandler;
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, MaybeInaccessibleMessage, MessageKind,
};
use teloxide::update_listeners::polling_default;
use teloxide::{ApiError, RequestError};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use crate::config::Config;
use crate::gateway::adapter::{
    ApprovalHandle, ApprovalView, ChannelAdapter, Destination, Inbound, InboundKind, Outbound,
    PermanentFailure, approval_messages,
};
use crate::gateway::parse::{
    BuiltinCommand, ButtonDecision, encode_approval_button, is_for_another_bot,
    parse_approval_button, parse_text_command,
};
use crate::gateway::platform::Platform;

/// Telegram Bot API adapter.
#[derive(Clone)]
pub struct TelegramAdapter {
    bot: Bot,
    dm_only: bool,
    allowed_chats: Vec<i64>,
    require_command_prefix: bool,
    max_inbound_bytes: usize,
    /// The bot's own user name, known once `start` has reached Telegram.
    bot_name: std::sync::Arc<std::sync::OnceLock<String>>,
    /// Supervisor's pairing check, installed before `start`.
    user_gate: std::sync::Arc<std::sync::OnceLock<crate::gateway::adapter::UserGate>>,
}

impl TelegramAdapter {
    pub fn new(config: Config) -> Self {
        let tg = &config.gateway.telegram;
        let token = tg.bot_token.clone().unwrap_or_default();
        Self {
            bot: Bot::new(token),
            dm_only: tg.dm_only,
            allowed_chats: tg.allowed_chats.clone(),
            require_command_prefix: tg.require_command_prefix,
            max_inbound_bytes: tg.max_inbound_bytes.max(1),
            bot_name: Default::default(),
            user_gate: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Paired users only; without a gate (never installed) nobody is.
    fn user_allowed(&self, user_id: &str) -> bool {
        self.user_gate.get().is_some_and(|gate| gate(user_id))
    }

    fn chat_accepted(&self, chat: &teloxide::types::Chat) -> bool {
        let is_private = chat.is_private();
        if self.dm_only && !is_private {
            return false;
        }
        if !is_private && self.allowed_chats.is_empty() {
            // Groups only when explicitly listed.
            return false;
        }
        if !self.allowed_chats.is_empty() && !self.allowed_chats.contains(&chat.id.0) && !is_private
        {
            return false;
        }
        true
    }

    /// What a message asks for; `None` when it is not for this bot.
    fn message_kind(&self, accepted: bool, text: &str, has_file: bool) -> Option<InboundKind> {
        // A pairing code posted in a group is visible to everybody there. The
        // supervisor revokes it, also in groups the bot is not used in.
        if let Some(BuiltinCommand::Pair { code }) = parse_text_command(text) {
            return Some(InboundKind::Pair { code });
        }
        let elsewhere = self
            .bot_name
            .get()
            .is_some_and(|name| is_for_another_bot(text, name));
        if !accepted
            || elsewhere
            || (self.require_command_prefix && !text.starts_with('/') && !has_file)
        {
            return None;
        }
        match parse_text_command(text) {
            Some(command) => Some(InboundKind::Command(command)),
            None if text.is_empty() && !has_file => None,
            None => Some(InboundKind::Message { text: text.into() }),
        }
    }
}

#[async_trait::async_trait]
impl ChannelAdapter for TelegramAdapter {
    fn platform(&self) -> Platform {
        Platform::Telegram
    }

    fn set_user_gate(&self, gate: crate::gateway::adapter::UserGate) {
        let _ = self.user_gate.set(gate);
    }

    async fn start(
        &self,
        tx: mpsc::Sender<Inbound>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        info!("Telegram adapter starting (long polling)");
        let me = tokio::select! {
            me = self.bot.get_me() => me.map_err(start_error)?,
            _ = shutdown.changed() => return Ok(()),
        };
        let _ = self.bot_name.set(me.username().to_string());

        let adapter = self.clone();
        let tx_msg = tx.clone();
        let handler = dptree::entry()
            .branch(Update::filter_message().endpoint({
                let adapter = adapter.clone();
                move |bot: Bot, msg: Message| {
                    let adapter = adapter.clone();
                    let tx = tx_msg.clone();
                    async move {
                        handle_message(&adapter, &bot, msg, tx).await;
                        respond(())
                    }
                }
            }))
            .branch(Update::filter_callback_query().endpoint({
                let adapter = adapter.clone();
                let tx_cb = tx.clone();
                move |bot: Bot, q: CallbackQuery| {
                    let adapter = adapter.clone();
                    let tx = tx_cb.clone();
                    async move {
                        handle_callback(&adapter, &bot, q, tx).await;
                        respond(())
                    }
                }
            }));

        // `dispatch()` would panic when Telegram cannot be reached.
        let mut dispatcher = Dispatcher::builder(self.bot.clone(), handler).build();
        let listener = polling_default(self.bot.clone()).await;
        let on_error = LoggingErrorHandler::with_custom_text("Telegram long poll");
        tokio::select! {
            ended = dispatcher.try_dispatch_with_listener(listener, on_error) => {
                ended.map_err(start_error)?;
                anyhow::bail!("the Telegram long poll ended");
            }
            _ = shutdown.changed() => {
                info!("Telegram adapter shutting down");
            }
        }
        Ok(())
    }

    async fn send(&self, dest: &Destination, msg: Outbound) -> Result<()> {
        let chat_id = dest.chat_id.parse::<i64>().map(ChatId).unwrap_or(ChatId(0));
        send_chunks(
            &self.bot,
            chat_id,
            dest.thread_id.as_deref(),
            msg.reply_to.as_deref(),
            &msg.text,
        )
        .await
    }

    async fn send_approval(
        &self,
        dest: &Destination,
        req: &ApprovalView,
    ) -> Result<ApprovalHandle> {
        let chat_id = dest
            .chat_id
            .parse::<i64>()
            .map(ChatId)
            .context("invalid telegram chat id")?;
        let (before, text) = approval_messages(req, format_approval, MAX_MESSAGE_UNITS)?;
        for part in before {
            send_chunks(&self.bot, chat_id, dest.thread_id.as_deref(), None, &part).await?;
        }
        let keyboard = InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback(
                "Approve",
                encode_approval_button(ButtonDecision::Approve, &req.id),
            ),
            InlineKeyboardButton::callback(
                "Deny",
                encode_approval_button(ButtonDecision::Reject, &req.id),
            ),
            InlineKeyboardButton::callback(
                "Always",
                encode_approval_button(ButtonDecision::ApproveAlways, &req.id),
            ),
        ]]);
        let mut reqst = self.bot.send_message(chat_id, text).reply_markup(keyboard);
        if let Some(thread) = &dest.thread_id
            && let Ok(id) = thread.parse::<i32>()
        {
            reqst =
                reqst.message_thread_id(teloxide::types::ThreadId(teloxide::types::MessageId(id)));
        }
        let sent = reqst.await.context("sending telegram approval card")?;
        Ok(ApprovalHandle {
            dest: dest.clone(),
            message_id: sent.id.0.to_string(),
        })
    }

    async fn edit_approval(&self, handle: &ApprovalHandle, req: &ApprovalView) -> Result<()> {
        let chat_id = handle
            .dest
            .chat_id
            .parse::<i64>()
            .map(ChatId)
            .context("invalid telegram chat id")?;
        let mid = teloxide::types::MessageId(
            handle
                .message_id
                .parse()
                .context("invalid telegram message id")?,
        );
        let text = format_approval(req);
        let _ = self
            .bot
            .edit_message_text(chat_id, mid, text)
            .reply_markup(InlineKeyboardMarkup::new(
                Vec::<Vec<InlineKeyboardButton>>::new(),
            ))
            .await;
        Ok(())
    }

    async fn delete_message(&self, dest: &Destination, message_id: &str) -> Result<()> {
        let chat_id = dest
            .chat_id
            .parse::<i64>()
            .map(ChatId)
            .context("invalid telegram chat id")?;
        let mid =
            teloxide::types::MessageId(message_id.parse().context("invalid telegram message id")?);
        let _ = self.bot.delete_message(chat_id, mid).await;
        Ok(())
    }
}

/// A refused token stays refused; anything else may pass.
fn start_error(e: RequestError) -> anyhow::Error {
    match e {
        RequestError::Api(ApiError::InvalidToken) => {
            PermanentFailure("Telegram refused the bot token").into()
        }
        e => anyhow::Error::new(e).context("connecting to Telegram"),
    }
}

fn format_approval(req: &ApprovalView) -> String {
    if let Some(decision) = &req.decision {
        return format!("Approval {} — {decision}", req.id);
    }
    format!(
        "Approval needed\n\
         session: {}\n\
         tool: {}\n\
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

/// Telegram's limit for one message, in UTF-16 code units.
const MAX_MESSAGE_UNITS: usize = 4096;

/// Send `text` as one or more messages. Stops at the first part Telegram
/// refuses and reports it: the parts after it would arrive without their
/// beginning, and the caller once heard "sent" for a reply that was not.
async fn send_chunks(
    bot: &Bot,
    chat_id: ChatId,
    thread_id: Option<&str>,
    reply_to: Option<&str>,
    text: &str,
) -> Result<()> {
    let parts = super::adapter::split_message(text, MAX_MESSAGE_UNITS);
    let total = parts.len();
    for (i, chunk) in parts.into_iter().enumerate() {
        let mut req = bot.send_message(chat_id, chunk);
        if let Some(thread) = thread_id
            && let Ok(id) = thread.parse::<i32>()
        {
            req = req.message_thread_id(teloxide::types::ThreadId(teloxide::types::MessageId(id)));
        }
        if i == 0
            && let Some(reply) = reply_to
            && let Ok(id) = reply.parse::<i32>()
        {
            // The question may have been deleted meanwhile.
            req = req.reply_parameters(
                teloxide::types::ReplyParameters::new(teloxide::types::MessageId(id))
                    .allow_sending_without_reply(),
            );
        }
        req.await
            .with_context(|| format!("sending Telegram message (part {} of {total})", i + 1))?;
    }
    Ok(())
}

async fn handle_message(
    adapter: &TelegramAdapter,
    _bot: &Bot,
    msg: Message,
    tx: mpsc::Sender<Inbound>,
) {
    if matches!(msg.kind, MessageKind::Empty {}) {
        return;
    }
    let is_dm = msg.chat.is_private();
    let text = msg.text().or_else(|| msg.caption()).unwrap_or("");
    let has_file = msg.photo().is_some() || msg.document().is_some();
    let accepted = adapter.chat_accepted(&msg.chat);
    let Some(kind) = adapter.message_kind(accepted, text, has_file) else {
        return;
    };

    let user = msg.from.clone();
    let username = user
        .as_ref()
        .map(|u| {
            u.username.clone().unwrap_or_else(|| {
                format!(
                    "{} {}",
                    u.first_name,
                    u.last_name.clone().unwrap_or_default()
                )
                .trim()
                .to_string()
            })
        })
        .unwrap_or_else(|| "Unknown".to_string());
    let user_id = user
        .map(|u| u.id.0.to_string())
        .unwrap_or_else(|| "0".into());

    let dest = Destination::chat(msg.chat.id.0.to_string()).with_ids(
        msg.thread_id.map(|t| t.0.0.to_string()),
        Some(msg.id.0.to_string()),
    );

    let inbound = Inbound {
        platform: Platform::Telegram,
        kind,
        user_id,
        username,
        dest,
        attachments: Vec::new(), // media download is best-effort, added below
        raw_message_id: Some(msg.id.0.to_string()),
        is_dm,
    };

    // Best-effort attachment scan; skip if over the cap. We do not fail the
    // message if a download does not work (tests never hit this path).
    // Only paired users' files are downloaded: an unpaired sender could
    // otherwise fill the disk before the supervisor drops the message.
    if !adapter.user_allowed(&inbound.user_id) {
        if let Err(e) = tx.send(inbound).await {
            error!("Failed to enqueue Telegram event: {e}");
        }
        return;
    }
    let inbound = match collect_attachments(adapter, _bot, &msg).await {
        Ok(atts) => Inbound {
            attachments: atts,
            ..inbound
        },
        Err(e) => {
            warn!("telegram attachment skipped: {e:#}");
            inbound
        }
    };

    if let Err(e) = tx.send(inbound).await {
        error!("Failed to enqueue Telegram event: {e}");
    }
}

async fn collect_attachments(
    adapter: &TelegramAdapter,
    bot: &Bot,
    msg: &Message,
) -> Result<Vec<crate::gateway::adapter::Attachment>> {
    let mut out = Vec::new();
    if let Some(photos) = msg.photo()
        && let Some(best) = photos.last()
        && (best.file.size as usize) <= adapter.max_inbound_bytes
        && let Some(att) = download_file(bot, &best.file.id.0, "photo.jpg", true).await?
    {
        out.push(att);
    }
    if let Some(doc) = msg.document()
        && (doc.file.size as usize) <= adapter.max_inbound_bytes
    {
        let name = doc
            .file_name
            .clone()
            .unwrap_or_else(|| "file.bin".to_string());
        let is_image = name.rsplit('.').next().is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        });
        if let Some(att) = download_file(bot, &doc.file.id.0, &name, is_image).await? {
            out.push(att);
        }
    }
    Ok(out)
}

async fn download_file(
    bot: &Bot,
    file_id: &str,
    name: &str,
    is_image: bool,
) -> Result<Option<crate::gateway::adapter::Attachment>> {
    let file = bot.get_file(file_id.to_owned().into()).await?;
    let dir = crate::paths::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from(".").join("openshield"))
        .join("inbox");
    std::fs::create_dir_all(&dir)?;
    // Unique and sanitised: two uploads with the same name in the same
    // second must not overwrite each other, and the name is user input.
    let name = crate::gateway::adapter::safe_attachment_name(name);
    let path = dir.join(format!(
        "{}-{}-{name}",
        chrono::Utc::now().format("%Y%m%d%H%M%S"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut dst = Vec::new();
    bot.download_file(&file.path, &mut dst).await?;
    std::fs::write(&path, &dst)?;
    Ok(Some(crate::gateway::adapter::Attachment {
        filename: name.clone(),
        path,
        mime: None,
        is_image,
    }))
}

async fn handle_callback(
    adapter: &TelegramAdapter,
    bot: &Bot,
    q: CallbackQuery,
    tx: mpsc::Sender<Inbound>,
) {
    let Some(data) = q.data.clone() else {
        return;
    };
    let Some((decision, approval_id)) = parse_approval_button(&data) else {
        return;
    };
    let (chat, message_id, is_dm) = match &q.message {
        Some(MaybeInaccessibleMessage::Regular(msg)) => {
            if !adapter.chat_accepted(&msg.chat) {
                return;
            }
            (
                msg.chat.id.0.to_string(),
                Some(msg.id.0.to_string()),
                msg.chat.is_private(),
            )
        }
        _ => return,
    };
    // Clear the client-side spinner. Ignore errors (message may be old).
    let _ = bot.answer_callback_query(q.id).await;

    let user_id = q.from.id.0.to_string();
    let username = q
        .from
        .username
        .clone()
        .unwrap_or_else(|| q.from.first_name.clone());
    let inbound = Inbound {
        platform: Platform::Telegram,
        kind: InboundKind::ApprovalClick {
            approval_id,
            decision,
        },
        user_id,
        username,
        dest: Destination::chat(chat).with_ids(None, message_id.clone()),
        attachments: vec![],
        raw_message_id: message_id,
        is_dm,
    };
    if let Err(e) = tx.send(inbound).await {
        error!("Failed to enqueue Telegram callback: {e}");
    }
}

/// Kept so existing `spawn_bot` call sites in tests (if any) still type-check
/// during the transition. The supervisor is the only production host.
#[deprecated(note = "channels now run inside openshield serve")]
#[allow(dead_code)]
pub fn spawn_bot(config: Config) -> (mpsc::UnboundedReceiver<TelegramEvent>, TelegramReplySender) {
    let (tx, rx) = mpsc::unbounded_channel();
    let token = config
        .gateway
        .telegram
        .bot_token
        .clone()
        .unwrap_or_default();
    let bot = Bot::new(token);
    let reply_sender = TelegramReplySender { bot };
    drop(tx);
    (rx, reply_sender)
}

/// Legacy event type, kept so `unified_router` still compiles.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum TelegramEvent {
    UserMessage {
        chat_id: i64,
        user_id: u64,
        username: String,
        content: String,
    },
    Ready,
    Disconnected,
}

/// Legacy reply helper, kept so `unified_router` still compiles.
#[derive(Clone)]
#[allow(dead_code)]
pub struct TelegramReplySender {
    pub bot: Bot,
}

#[allow(dead_code)]
impl TelegramReplySender {
    pub async fn send_message(&self, chat_id: i64, text: &str) {
        if let Err(e) = send_chunks(&self.bot, ChatId(chat_id), None, None, text).await {
            error!("Failed to send Telegram message: {e:#}");
        }
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn attachments_need_a_paired_user() {
        let adapter = TelegramAdapter::new(Config::default());
        assert!(!adapter.user_allowed("42"), "no gate installed: nobody");
        adapter.set_user_gate(std::sync::Arc::new(|id: &str| id == "42"));
        assert!(adapter.user_allowed("42"));
        assert!(!adapter.user_allowed("43"));
    }

    #[test]
    fn a_pairing_code_in_a_group_reaches_the_supervisor() {
        let adapter = TelegramAdapter::new(Config::default());
        let pair = Some(InboundKind::Pair { code: "abc".into() });
        for text in ["/pair abc", "/pair@OurBot abc", "/pair@OtherBot abc"] {
            assert_eq!(adapter.message_kind(false, text, false), pair, "{text}");
        }
        // Nothing else from a chat the bot is not used in.
        for text in ["/help", "/new", "hello", ""] {
            assert_eq!(adapter.message_kind(false, text, true), None, "{text}");
        }
    }

    #[test]
    fn commands_for_other_bots_are_ignored() {
        let adapter = TelegramAdapter::new(Config::default());
        adapter.bot_name.set("OurBot".into()).unwrap();
        assert_eq!(adapter.message_kind(true, "/new@OtherBot", false), None);
        assert_eq!(
            adapter.message_kind(true, "/new@OurBot", false),
            Some(InboundKind::Command(BuiltinCommand::New))
        );
        assert_eq!(
            adapter.message_kind(true, "hello", false),
            Some(InboundKind::Message {
                text: "hello".into()
            })
        );
    }

    /// A Bot API on loopback. Answers every request with `reply` and hands
    /// out the bodies it got.
    fn fake_api(
        reply: &'static str,
    ) -> (
        TelegramAdapter,
        std::sync::mpsc::Receiver<serde_json::Value>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                        break;
                    }
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let _ = tx.send(serde_json::from_slice(&body).unwrap_or_default());
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        let mut adapter = TelegramAdapter::new(Config::default());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        adapter.bot = Bot::with_client("1:test", client).set_api_url(url.parse().unwrap());
        (adapter, rx)
    }

    const SENT: &str = r#"{"ok":true,"result":{"message_id":5,"date":0,"text":"x","chat":{"id":7,"type":"private","first_name":"a"}}}"#;

    #[tokio::test]
    async fn a_long_call_goes_out_in_parts_before_its_card() {
        let (adapter, requests) = fake_api(SENT);
        let req = ApprovalView {
            id: "id-1".into(),
            session: "s".into(),
            risk: "high".into(),
            tool: "terminal".into(),
            args: "tee /etc/x ".repeat(600),
            reason: "r".into(),
            expires: None,
            decision: None,
        };
        let handle = adapter
            .send_approval(&Destination::chat("7"), &req)
            .await
            .unwrap();
        assert_eq!(handle.message_id, "5");
        let sent: Vec<_> = requests.try_iter().collect();
        assert!(sent.len() >= 3, "{}", sent.len());
        for (i, body) in sent.iter().enumerate() {
            let units = body["text"].as_str().unwrap().encode_utf16().count();
            assert!(units <= MAX_MESSAGE_UNITS);
            let is_card = i == sent.len() - 1;
            assert_eq!(body.get("reply_markup").is_some(), is_card, "message {i}");
        }
    }

    #[tokio::test]
    async fn a_reply_goes_out_when_the_question_was_deleted() {
        let (adapter, requests) = fake_api(SENT);
        let msg = Outbound {
            text: "hi".into(),
            reply_to: Some("42".into()),
        };
        adapter.send(&Destination::chat("7"), msg).await.unwrap();
        let body = requests.recv().unwrap();
        assert_eq!(
            body["reply_parameters"]["allow_sending_without_reply"],
            true
        );
    }

    #[tokio::test]
    async fn an_unreachable_or_refusing_api_is_an_error_not_a_panic() {
        let start = async |adapter: TelegramAdapter| {
            let (tx, _rx) = mpsc::channel(1);
            let (_stop, shutdown) = watch::channel(false);
            adapter.start(tx, shutdown).await.unwrap_err()
        };
        let (adapter, _requests) =
            fake_api(r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#);
        assert!(start(adapter).await.is::<PermanentFailure>());

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let mut adapter = TelegramAdapter::new(Config::default());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        adapter.bot = Bot::with_client("1:test", client).set_api_url(url.parse().unwrap());
        assert!(!start(adapter).await.is::<PermanentFailure>());
    }
}
