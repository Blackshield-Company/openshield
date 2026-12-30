//! Platform-neutral channel adapter trait.
//!
//! Adapters only speak their network. Policy (allowlist, pairing, rate
//! limits, redaction, approvals, sessions) lives in the supervisor.

use anyhow::Result;
use tokio::sync::{mpsc, watch};

use crate::gateway::parse::ButtonDecision;
use crate::gateway::platform::Platform;

/// Where a reply or approval card should be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
}

impl Destination {
    pub fn chat(chat_id: impl Into<String>) -> Self {
        Self {
            chat_id: chat_id.into(),
            thread_id: None,
            message_id: None,
        }
    }

    pub fn with_ids(mut self, thread_id: Option<String>, message_id: Option<String>) -> Self {
        self.thread_id = thread_id;
        self.message_id = message_id;
        self
    }
}

/// Split a reply into parts a platform will accept.
///
/// `max_units` is the platform's limit in UTF-16 code units, which is how
/// Telegram (4096) and Discord (2000) count: an emoji is two. Counting
/// bytes or characters instead let a part through that the platform then
/// refused, and that part of the answer was lost.
///
/// A part ends at a paragraph, else a line, else a word, when one of those
/// lies in its second half; only a longer run without a break is cut
/// inside, and never inside a character. A code block cut in two is closed
/// in the one part and opened again in the next. Parts are never blank.
pub fn split_message(text: &str, max_units: usize) -> Vec<String> {
    const FENCE: &str = "```";
    let units = |s: &str| s.encode_utf16().count();
    if text.trim().is_empty() {
        return Vec::new();
    }
    if units(text) <= max_units {
        return vec![text.to_string()];
    }
    // Room for a fence closed at the end and opened at the start.
    let mend_fences = max_units >= 64;
    let budget = if mend_fences {
        max_units - 2 * (FENCE.len() + 1)
    } else {
        max_units.max(2)
    };

    let mut pieces: Vec<&str> = Vec::new();
    let mut rest = text;
    while units(rest) > budget {
        // The longest start of `rest` that fits.
        let (mut used, mut limit) = (0, 0);
        for (at, c) in rest.char_indices() {
            if used + c.len_utf16() > budget {
                break;
            }
            used += c.len_utf16();
            limit = at + c.len_utf8();
        }
        let window = &rest[..limit];
        let late_enough = |at: &usize| *at >= limit / 2 && *at > 0;
        let cut = window
            .rfind("\n\n")
            .filter(late_enough)
            .or_else(|| window.rfind('\n').filter(late_enough))
            .or_else(|| window.rfind(char::is_whitespace).filter(late_enough))
            .unwrap_or(limit);
        let (piece, tail) = rest.split_at(cut);
        pieces.push(piece);
        // The break itself is not repeated; indentation after it is kept.
        rest = if tail.starts_with(['\n', '\r']) {
            tail.trim_start_matches(['\n', '\r'])
        } else if cut < limit {
            let mut chars = tail.chars();
            chars.next();
            chars.as_str()
        } else {
            tail
        };
    }
    pieces.push(rest);

    let mut parts = Vec::new();
    let mut in_code = false;
    for piece in pieces {
        let piece = piece.trim_end();
        if piece.trim().is_empty() {
            continue;
        }
        let mut part = String::new();
        if mend_fences && in_code {
            part.push_str(FENCE);
            part.push('\n');
        }
        part.push_str(piece);
        if piece.matches(FENCE).count() % 2 == 1 {
            in_code = !in_code;
        }
        if mend_fences && in_code {
            part.push('\n');
            part.push_str(FENCE);
        }
        parts.push(part);
    }
    parts
}

/// A file or image pulled off a chat message, already downloaded to disk.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub filename: String,
    pub path: std::path::PathBuf,
    pub mime: Option<String>,
    pub is_image: bool,
}

/// Outbound text (already redacted by the supervisor).
#[derive(Debug, Clone)]
pub struct Outbound {
    pub text: String,
    pub reply_to: Option<String>,
}

/// Pending or resolved approval card.
#[derive(Debug, Clone)]
pub struct ApprovalView {
    pub id: String,
    pub session: String,
    pub risk: String,
    pub tool: String,
    pub args: String,
    pub reason: String,
    pub expires: Option<String>,
    pub decision: Option<String>,
}

/// Most messages that may go ahead of an approval card.
pub const MAX_APPROVAL_PARTS: usize = 10;

/// The text of an approval card in at most `max_units` UTF-16 units, and the
/// messages to send ahead of it. A call that does not fit on the card is
/// shown in full first, never cut: the end of it may be the dangerous part.
/// An error when it is too long even for that, so nobody approves it unseen.
pub fn approval_messages(
    req: &ApprovalView,
    format: impl Fn(&ApprovalView) -> String,
    max_units: usize,
) -> Result<(Vec<String>, String)> {
    let units = |s: &str| s.encode_utf16().count();
    let card = format(req);
    if units(&card) <= max_units {
        return Ok((Vec::new(), card));
    }
    let length = req.args.chars().count();
    let parts = split_message(
        &format!(
            "Full call waiting for approval, {}:\n{}",
            req.tool, req.args
        ),
        max_units,
    );
    let card = format(&ApprovalView {
        args: format!(
            "see the full call above ({length} characters in {} messages)",
            parts.len()
        ),
        ..req.clone()
    });
    if parts.len() > MAX_APPROVAL_PARTS || units(&card) > max_units {
        anyhow::bail!("the call is too long to show ({length} characters)");
    }
    Ok((parts, card))
}

/// An adapter failure that trying again cannot fix, like a refused token.
#[derive(Debug)]
pub struct PermanentFailure(pub &'static str);

impl std::fmt::Display for PermanentFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PermanentFailure {}

/// Handle returned by [`ChannelAdapter::send_approval`] so the card can be edited.
#[derive(Debug, Clone)]
pub struct ApprovalHandle {
    pub dest: Destination,
    pub message_id: String,
}

/// Kind of inbound event from a platform adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundKind {
    Message {
        text: String,
    },
    Command(crate::gateway::parse::BuiltinCommand),
    ApprovalClick {
        approval_id: String,
        decision: ButtonDecision,
    },
    Pair {
        code: String,
    },
}

/// An event from a platform, already normalized.
#[derive(Debug, Clone)]
pub struct Inbound {
    pub platform: Platform,
    pub kind: InboundKind,
    pub user_id: String,
    pub username: String,
    pub dest: Destination,
    pub attachments: Vec<Attachment>,
    /// Platform message id, used to delete a `/pair` message after success.
    pub raw_message_id: Option<String>,
    pub is_dm: bool,
}

/// A chat-platform adapter. Implementors must be cheap to clone (the
/// supervisor holds one copy for sending, `start` may hold another).
#[async_trait::async_trait]
pub trait ChannelAdapter: Send + Sync + 'static {
    fn platform(&self) -> Platform;

    /// Connect and run until `shutdown` is set or the connection ends. The
    /// supervisor calls it again after a failure, unless that is a
    /// [`PermanentFailure`].
    async fn start(&self, tx: mpsc::Sender<Inbound>, shutdown: watch::Receiver<bool>)
    -> Result<()>;

    async fn send(&self, dest: &Destination, msg: Outbound) -> Result<()>;

    async fn send_approval(&self, dest: &Destination, req: &ApprovalView)
    -> Result<ApprovalHandle>;

    async fn edit_approval(&self, handle: &ApprovalHandle, req: &ApprovalView) -> Result<()>;

    /// Best-effort deletion of a message (used to drop `/pair` codes).
    async fn delete_message(&self, dest: &Destination, message_id: &str) -> Result<()> {
        let _ = (dest, message_id);
        Ok(())
    }

    /// Install the supervisor's "is this user paired" check before `start`.
    /// Adapters that do work before handing an event to the supervisor
    /// (downloading attachments) must skip it for users this returns false
    /// for. Default: ignored.
    fn set_user_gate(&self, gate: UserGate) {
        let _ = gate;
    }
}

/// `user_id → allowed?` for one platform (see [`ChannelAdapter::set_user_gate`]).
pub type UserGate = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A file name from a chat platform reduced to a safe base name: no
/// directories, no leading dots, only `[A-Za-z0-9._-]`, at most 100 chars.
pub fn safe_attachment_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    let mut out: String = trimmed.chars().take(100).collect();
    if out.is_empty() {
        out = "file.bin".to_string();
    }
    out
}

#[cfg(test)]
mod safe_name_tests {
    use super::safe_attachment_name;

    #[test]
    fn attachment_names_cannot_traverse() {
        assert_eq!(safe_attachment_name("../../.bashrc"), "bashrc");
        assert_eq!(safe_attachment_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(safe_attachment_name("report 2026.pdf"), "report_2026.pdf");
        assert_eq!(safe_attachment_name(""), "file.bin");
        assert_eq!(safe_attachment_name("..."), "file.bin");
        assert_eq!(safe_attachment_name(&"a".repeat(300)).len(), 100);
    }
}

/// Shared rate limiter: at most `per_min` events per (platform, user) per 60s.
pub struct RateLimiter {
    per_min: usize,
    hits: std::sync::Mutex<
        std::collections::HashMap<(String, String), std::collections::VecDeque<std::time::Instant>>,
    >,
}

impl RateLimiter {
    pub fn new(per_min: usize) -> Self {
        Self {
            per_min: per_min.max(1),
            hits: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Returns true if the event is allowed (and records it).
    pub fn allow(&self, platform: Platform, user_id: &str) -> bool {
        use std::time::{Duration, Instant};
        let key = (platform.to_string(), user_id.to_string());
        let mut hits = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let entry = hits.entry(key).or_default();
        while entry
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= window)
        {
            entry.pop_front();
        }
        if entry.len() >= self.per_min {
            return false;
        }
        entry.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_caps() {
        let lim = RateLimiter::new(3);
        assert!(lim.allow(Platform::Telegram, "u"));
        assert!(lim.allow(Platform::Telegram, "u"));
        assert!(lim.allow(Platform::Telegram, "u"));
        assert!(!lim.allow(Platform::Telegram, "u"));
        // A different user is unaffected.
        assert!(lim.allow(Platform::Telegram, "other"));
        assert!(lim.allow(Platform::Discord, "u"));
    }
}

#[cfg(test)]
mod approval_tests {
    use super::*;

    fn request(args: String) -> ApprovalView {
        ApprovalView {
            id: "id-1".into(),
            session: "s".into(),
            risk: "high".into(),
            tool: "terminal".into(),
            args,
            reason: "r".into(),
            expires: None,
            decision: None,
        }
    }
    fn plain(req: &ApprovalView) -> String {
        format!("card {} {}", req.id, req.args)
    }

    #[test]
    fn a_long_call_is_shown_whole_ahead_of_a_short_card() {
        let (before, card) = approval_messages(&request("ls".into()), plain, 2000).unwrap();
        assert!(before.is_empty());
        assert_eq!(card, "card id-1 ls");

        let args = format!("{} && rm -rf /srv", "echo 🦞 ".repeat(1400));
        let (before, card) = approval_messages(&request(args.clone()), plain, 2000).unwrap();
        assert!(before.len() > 1);
        for part in before.iter().chain([&card]) {
            assert!(part.encode_utf16().count() <= 2000);
        }
        let shown: String = before.concat().split_whitespace().collect();
        let whole: String = args.split_whitespace().collect();
        assert!(shown.ends_with(&whole), "nothing of the call is left out");
        assert!(card.contains("full call above"), "{card}");
    }

    #[test]
    fn a_call_too_long_to_show_is_an_error() {
        assert!(approval_messages(&request("x".repeat(50_000)), plain, 2000).is_err());
        // The rest of the card can be too long as well.
        let mut req = request("ls".into());
        req.id = "x".repeat(3000);
        assert!(approval_messages(&req, plain, 2000).is_err());
    }
}

#[cfg(test)]
mod split_tests {
    use super::split_message;

    fn units(s: &str) -> usize {
        s.encode_utf16().count()
    }

    #[test]
    fn short_and_blank_messages() {
        assert_eq!(split_message("hello", 4096), vec!["hello"]);
        assert!(split_message("", 4096).is_empty());
        assert!(split_message(" \n\t ", 4096).is_empty());
        let exact = "a".repeat(4096);
        assert_eq!(split_message(&exact, 4096), vec![exact]);
    }

    #[test]
    fn parts_fit_when_characters_take_two_units() {
        // 3000 emoji: 3000 characters, 6000 units, 12000 bytes.
        let text = "🦞".repeat(3000);
        let parts = split_message(&text, 4096);
        assert!(parts.len() >= 2);
        for part in &parts {
            assert!(units(part) <= 4096, "{} units", units(part));
            assert!(part.chars().all(|c| c == '🦞'));
        }
        assert_eq!(parts.concat(), text);

        // Mixed text of every width, at a size that forces many parts.
        let text = "naïve 🦞 日本語 word ".repeat(400);
        let parts = split_message(&text, 100);
        for part in &parts {
            assert!(units(part) <= 100 && !part.trim().is_empty());
        }
        let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            words(&parts.join(" ")),
            words(&text),
            "nothing lost, no word cut"
        );
    }

    #[test]
    fn parts_end_at_paragraphs_then_lines_then_words() {
        let paragraph = "word ".repeat(30).trim_end().to_string();
        let text = format!("{paragraph}\n\n{paragraph}\n\n{paragraph}");
        let parts = split_message(&text, 400);
        assert_eq!(
            parts,
            vec![format!("{paragraph}\n\n{paragraph}"), paragraph.clone()]
        );

        let lines = (0..40)
            .map(|n| format!("    line {n} of the listing"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = split_message(&lines, 300);
        assert!(parts.len() > 3);
        for part in &parts {
            assert!(units(part) <= 300);
            // Whole lines, indentation kept.
            assert!(
                part.lines()
                    .all(|l| l.starts_with("    line ") && l.ends_with("listing"))
            );
        }

        // Nothing to break at: cut inside, every part full.
        let parts = split_message(&"x".repeat(1000), 300);
        assert_eq!(parts.concat().len(), 1000);
        assert!(parts.iter().all(|p| units(p) <= 300));
    }

    #[test]
    fn a_code_block_cut_in_two_is_closed_and_opened_again() {
        let code = (0..60)
            .map(|n| format!("let value_{n} = compute({n});"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("Here is the code:\n```rust\n{code}\n```\nThat is all.");
        let parts = split_message(&text, 500);
        assert!(parts.len() > 2);
        for part in &parts {
            assert!(units(part) <= 500, "{}", units(part));
            assert_eq!(part.matches("```").count() % 2, 0, "balanced: {part}");
        }
        assert!(parts[1].starts_with("```\n"));
        assert!(parts.last().unwrap().ends_with("That is all."));
        for n in 0..60 {
            let line = format!("let value_{n} = compute({n});");
            assert_eq!(parts.iter().filter(|p| p.contains(&line)).count(), 1);
        }
    }
}
