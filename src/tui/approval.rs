//! Asks the person at the terminal before a held tool call runs.
//!
//! The security engine holds some calls for a human. The harness waits on a
//! gate for the answer; here that gate is a box with yes, always and no.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

use super::stream::StreamEvent;
use crate::harness::{ApprovalGate, ApprovalRequest};
use crate::security::RiskLevel;

/// A key pressed this soon after the box appears was meant for the input line.
const SETTLE: Duration = Duration::from_millis(400);

/// Most lines of a call shown in the box.
const MAX_CALL_LINES: usize = 12;

/// A tool call on its way to the box, with the line back to the harness.
/// Dropping it refuses the call.
#[derive(Debug)]
pub(crate) struct Question {
    pub request: ApprovalRequest,
    pub reply: oneshot::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Answer {
    Yes,
    /// Yes, and to this tool's later calls in this session.
    Always,
    No,
}

/// Calls waiting for an answer, oldest first.
#[derive(Default)]
pub(crate) struct Approvals {
    waiting: VecDeque<Question>,
    shown_at: Option<Instant>,
    always: HashSet<String>,
}

/// The gate for the harness: sends each held call to the interface and waits.
pub(crate) fn make_gate(tx: UnboundedSender<StreamEvent>) -> ApprovalGate {
    std::sync::Arc::new(move |request| {
        let tx = tx.clone();
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            if tx
                .send(StreamEvent::ApprovalNeeded(Question { request, reply }))
                .is_err()
            {
                return false;
            }
            // The interface closed or the turn was cancelled: refuse.
            answer.await.unwrap_or(false)
        })
    })
}

impl Approvals {
    /// Take in a held call. One the user said "always" to runs at once, but a
    /// critical one (`rm -rf`) is shown every time.
    pub fn ask(&mut self, question: Question) {
        let request = &question.request;
        if request.risk < RiskLevel::Critical && self.always.contains(&request.tool_name) {
            let _ = question.reply.send(true);
            return;
        }
        self.waiting.push_back(question);
        self.shown_at.get_or_insert_with(Instant::now);
    }

    pub fn current(&self) -> Option<&ApprovalRequest> {
        self.waiting.front().map(|question| &question.request)
    }

    pub fn shown_for(&self) -> Option<Duration> {
        self.shown_at.map(|at| at.elapsed())
    }

    /// Drop calls whose turn is over, so no box is left behind.
    /// True when one was dropped.
    pub fn drop_abandoned(&mut self) -> bool {
        let before = self.waiting.len();
        self.waiting.retain(|question| !question.reply.is_closed());
        let dropped = self.waiting.len() < before;
        if dropped {
            // In particular, a newly exposed front call must not inherit the
            // old call's settle time and accept a key queued for that call.
            self.shown_at = (!self.waiting.is_empty()).then(Instant::now);
        }
        dropped
    }

    /// Refuse everything still waiting.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.shown_at = None;
    }

    /// Answer the call on screen and return the line for the feed.
    pub fn answer(&mut self, answer: Answer) -> Option<String> {
        let Question { request, reply } = self.waiting.pop_front()?;
        self.shown_at = (!self.waiting.is_empty()).then(Instant::now);
        let tool = printable(&request.tool_name);
        let note = match answer {
            Answer::No => format!("⛔ Refused: {tool}"),
            Answer::Always if request.risk < RiskLevel::Critical => {
                self.always.insert(request.tool_name);
                format!("✅ Allowed: {tool}, and its later calls in this session")
            }
            Answer::Yes | Answer::Always => format!("✅ Allowed once: {tool}"),
        };
        let _ = reply.send(answer != Answer::No);
        Some(note)
    }

    /// The answer a key gives, if it is one and the box has been seen.
    pub fn answer_for(&self, key: &KeyEvent) -> Option<Answer> {
        if self.shown_for()? < SETTLE
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match key.code {
            KeyCode::Char('y' | 'Y') => Some(Answer::Yes),
            KeyCode::Char('a' | 'A') => Some(Answer::Always),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(Answer::No),
            _ => None,
        }
    }
}

/// Text that cannot move the cursor or recolour the box it is shown in.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The lines of the box, each at most `width` columns.
pub(crate) fn box_lines(request: &ApprovalRequest, width: usize) -> Vec<String> {
    let mut lines = wrap(
        &format!("OpenShield wants to use: {}", request.tool_name),
        width,
    );
    lines.push(String::new());

    let args = crate::security::redact_secrets(&request.args);
    let call = match serde_json::from_str::<serde_json::Value>(&args) {
        Ok(serde_json::Value::Object(fields)) => fields
            .iter()
            .map(|(name, value)| match value {
                serde_json::Value::String(text) => format!("{name}: {text}"),
                other => format!("{name}: {other}"),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => args,
    };
    let mut shown: Vec<String> = call.lines().flat_map(|line| wrap(line, width)).collect();
    if shown.len() > MAX_CALL_LINES {
        let hidden = shown.len() - MAX_CALL_LINES + 1;
        shown.truncate(MAX_CALL_LINES - 1);
        shown.extend(wrap(&format!("… and {hidden} more lines"), width));
    }
    lines.extend(shown);

    lines.push(String::new());
    lines.extend(wrap(&format!("Why it asks: {}", request.reason), width));
    lines.push(String::new());
    lines.extend(wrap(
        if request.risk < RiskLevel::Critical {
            "[y] yes   [a] always, for this tool in this session   [n] no"
        } else {
            "[y] yes, this once   [n] no"
        },
        width,
    ));
    lines
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let (mut lines, mut line, mut used) = (Vec::new(), String::new(), 0);
    for c in printable(text).chars() {
        let wide = c.width().unwrap_or(0);
        if used + wide > width.max(1) && !line.is_empty() {
            // Break at the last space when there is one.
            let rest = match line.rfind(' ') {
                Some(at) if at > 0 => line.split_off(at).trim_start().to_string(),
                _ => String::new(),
            };
            lines.push(std::mem::replace(&mut line, rest));
            used = unicode_width::UnicodeWidthStr::width(line.as_str());
        }
        line.push(c);
        used += wide;
    }
    lines.push(line);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(tool: &str, risk: RiskLevel) -> (Question, oneshot::Receiver<bool>) {
        let (reply, answer) = oneshot::channel();
        let request = ApprovalRequest {
            tool_name: tool.to_string(),
            args: r#"{"operation":"read","path":"~/.ssh/config"}"#.to_string(),
            risk,
            reason: "Access to sensitive path '~/.ssh' requires approval".to_string(),
        };
        (Question { request, reply }, answer)
    }

    #[test]
    fn each_answer_reaches_the_call_it_was_given_for() {
        let mut approvals = Approvals::default();
        let (first, mut first_answer) = question("fs", RiskLevel::High);
        let (second, mut second_answer) = question("terminal", RiskLevel::High);
        approvals.ask(first);
        approvals.ask(second);
        assert!(first_answer.try_recv().is_err(), "ran without an answer");
        approvals.answer(Answer::Yes);
        assert_eq!(first_answer.try_recv(), Ok(true));
        assert!(second_answer.try_recv().is_err());
        approvals.answer(Answer::No);
        assert_eq!(second_answer.try_recv(), Ok(false));
        assert!(approvals.current().is_none());
    }

    #[test]
    fn always_covers_one_tool_and_never_a_critical_call() {
        let mut approvals = Approvals::default();
        let (first, _keep) = question("terminal", RiskLevel::High);
        approvals.ask(first);
        approvals.answer(Answer::Always);

        let (again, mut answer) = question("terminal", RiskLevel::High);
        approvals.ask(again);
        assert_eq!(answer.try_recv(), Ok(true));

        for (tool, risk) in [("terminal", RiskLevel::Critical), ("fs", RiskLevel::High)] {
            let (held, mut answer) = question(tool, risk);
            approvals.ask(held);
            assert!(answer.try_recv().is_err(), "{tool} ran unasked");
            approvals.answer(Answer::No);
        }

        // "Always" on a critical call is only a yes.
        let (critical, _keep) = question("git", RiskLevel::Critical);
        approvals.ask(critical);
        approvals.answer(Answer::Always);
        let (later, mut answer) = question("git", RiskLevel::High);
        approvals.ask(later);
        assert!(answer.try_recv().is_err());
    }

    #[test]
    fn a_cancelled_turn_refuses_and_leaves_no_box() {
        let mut approvals = Approvals::default();
        let (held, mut answer) = question("fs", RiskLevel::High);
        approvals.ask(held);
        approvals.clear();
        assert!(answer.try_recv().is_err());

        let (held, answer) = question("fs", RiskLevel::High);
        approvals.ask(held);
        drop(answer);
        assert!(approvals.drop_abandoned());
        assert!(approvals.current().is_none());
    }

    #[test]
    fn typing_does_not_answer_a_box_that_just_appeared() {
        let mut approvals = Approvals::default();
        let (held, _keep) = question("fs", RiskLevel::High);
        approvals.ask(held);
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(approvals.answer_for(&y), None);
        approvals.shown_at = Instant::now().checked_sub(SETTLE);
        assert_eq!(approvals.answer_for(&y), Some(Answer::Yes));
        let ctrl_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(approvals.answer_for(&ctrl_y), None);
    }

    #[test]
    fn a_queued_call_gets_its_own_settle_time_when_the_first_is_abandoned() {
        let mut approvals = Approvals::default();
        let (first, first_answer) = question("fs", RiskLevel::High);
        let (second, _keep) = question("terminal", RiskLevel::High);
        approvals.ask(first);
        approvals.ask(second);
        approvals.shown_at = Instant::now().checked_sub(SETTLE * 2);

        drop(first_answer);
        assert!(approvals.drop_abandoned());
        assert_eq!(
            approvals
                .current()
                .map(|request| request.tool_name.as_str()),
            Some("terminal")
        );
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(
            approvals.answer_for(&y),
            None,
            "a key queued for the old call approved the next one"
        );
    }

    #[test]
    fn the_box_shows_the_call_and_nothing_the_terminal_would_obey() {
        let (mut held, _keep) = question("fs", RiskLevel::High);
        let text = box_lines(&held.request, 40).join("\n");
        assert!(text.contains("path: ~/.ssh/config"), "{text}");
        assert!(text.contains("[a] always"), "{text}");

        held.request.risk = RiskLevel::Critical;
        held.request.args = format!("rm -rf \u{1b}[2J{}", "x/ ".repeat(900));
        let lines = box_lines(&held.request, 40);
        assert!(lines.iter().all(|line| !line.contains('\u{1b}')));
        assert!(lines.iter().all(|line| line.chars().count() <= 40));
        let text = lines.join("\n");
        assert!(text.contains("more lines"), "{text}");
        assert!(!text.contains("[a]"), "{text}");
    }

    #[tokio::test]
    async fn the_gate_waits_for_the_answer_and_refuses_when_nobody_listens() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = make_gate(tx);
        let (held, _) = question("fs", RiskLevel::High);
        let asked = tokio::spawn(gate(held.request.clone()));
        let Some(StreamEvent::ApprovalNeeded(sent)) = rx.recv().await else {
            panic!("no question was sent");
        };
        assert!(!asked.is_finished());
        sent.reply.send(true).expect("harness is waiting");
        assert!(asked.await.expect("gate"));

        drop(rx);
        assert!(!gate(held.request).await);
    }
}
