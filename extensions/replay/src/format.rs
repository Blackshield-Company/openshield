//! Plain-text formatting for `openshield replay list` and `open`.

use crate::store::{SessionListItem, SharePack, TimelineEvent};

/// Format a session list as a table.
pub fn format_list(items: &[SessionListItem]) -> String {
    if items.is_empty() {
        return "no sessions found".to_string();
    }
    let mut lines = vec![format!(
        "{:<24} {:<16} {:>6} {:>8} {:>12}  {}",
        "SESSION", "MODEL", "MSGS", "TOKENS", "COST(est)", "TITLE"
    )];
    for item in items {
        let cost = item
            .estimated_cost_usd
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "-".to_string());
        let title = item.title.clone().unwrap_or_default();
        let title = title.replace('\n', " ");
        lines.push(format!(
            "{:<24} {:<16} {:>6} {:>8} {:>12}  {}",
            trunc(&item.id, 24),
            trunc(&item.model, 16),
            item.message_count,
            item.tokens_used,
            cost,
            title
        ));
    }
    lines.join("\n")
}

/// Format a session timeline for the terminal.
pub fn format_timeline(pack: &SharePack) -> String {
    let mut lines = Vec::new();
    let cost = pack
        .metadata
        .estimated_cost_usd
        .map(|c| {
            if pack.metadata.cost_is_estimate {
                format!("{c:.6} (estimate)")
            } else {
                format!("{c:.6}")
            }
        })
        .unwrap_or_else(|| "-".to_string());
    lines.push(format!(
        "session: {}  model: {}  tokens: {}  cost: {}",
        pack.session_id, pack.model, pack.metadata.tokens_used, cost
    ));
    if let Some(report) = &pack.redaction {
        lines.push(format!(
            "redaction: {} replacement(s) in {:?}",
            report.replacements, report.categories
        ));
    }
    lines.push(String::new());
    for event in &pack.timeline {
        match event {
            TimelineEvent::Message {
                timestamp,
                role,
                content,
                tokens_used,
                estimated_cost_usd,
            } => {
                let extra = match (tokens_used, estimated_cost_usd) {
                    (Some(t), Some(c)) => format!("  tokens={t} cost≈${c:.6}"),
                    (Some(t), None) => format!("  tokens={t}"),
                    _ => String::new(),
                };
                lines.push(format!(
                    "[{}] message {role}{extra}",
                    timestamp.to_rfc3339()
                ));
                lines.push(indent(content));
            }
            TimelineEvent::ToolCall {
                timestamp,
                id,
                tool_name,
                args,
                result,
                success,
            } => {
                let status = if *success { "ok" } else { "fail" };
                lines.push(format!(
                    "[{}] tool {tool_name} {status}  id={id}",
                    timestamp.to_rfc3339()
                ));
                lines.push(indent(&format!("args: {args}")));
                lines.push(indent(&format!("result: {result}")));
            }
            TimelineEvent::Approval {
                timestamp,
                id,
                tool,
                args,
                risk,
                reason,
                decision,
            } => {
                lines.push(format!(
                    "[{}] approval {decision}  tool={tool} risk={risk} id={id}",
                    timestamp.to_rfc3339()
                ));
                lines.push(indent(&format!("reason: {reason}")));
                lines.push(indent(&format!("args: {args}")));
            }
            TimelineEvent::Audit {
                timestamp,
                tool,
                approved,
                risk_level,
                reason,
            } => {
                let decision = if *approved { "allowed" } else { "denied" };
                lines.push(format!(
                    "[{}] audit {decision}  tool={tool} risk={risk_level}",
                    timestamp.to_rfc3339()
                ));
                lines.push(indent(&format!("reason: {reason}")));
            }
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn trunc(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else if max <= 1 {
        s.chars().take(max).collect()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn timestamp() -> DateTime<Utc> {
        "2020-01-02T03:04:05Z".parse().unwrap()
    }

    fn pack() -> SharePack {
        serde_json::from_value(serde_json::json!({
            "version": "1",
            "exported_at": "2020-01-02T03:04:05Z",
            "session_id": "session-1",
            "model": "model-1"
        }))
        .unwrap()
    }

    #[test]
    fn list_formats_empty_truncated_and_multiline_rows() {
        assert_eq!(format_list(&[]), "no sessions found");
        let items = vec![
            SessionListItem {
                id: "abcdefghijklmnopqrstuvwxyz".into(),
                started_at: "2020-01-02T03:04:05Z".into(),
                model: "model-name-that-is-long".into(),
                message_count: 12,
                title: Some("first line\nsecond line".into()),
                tokens_used: 3456,
                estimated_cost_usd: Some(0.0125),
                cost_is_estimate: true,
            },
            SessionListItem {
                id: "short".into(),
                started_at: "2020-01-02T03:04:05Z".into(),
                model: "m".into(),
                message_count: 0,
                title: None,
                tokens_used: 0,
                estimated_cost_usd: None,
                cost_is_estimate: false,
            },
        ];
        let output = format_list(&items);
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            "SESSION                  MODEL              MSGS   TOKENS    COST(est)  TITLE"
        );
        assert!(lines[1].contains("abcdefghijklmnopqrstuvw…"));
        assert!(lines[1].contains("model-name-that…"));
        assert!(lines[1].contains("12"));
        assert!(lines[1].contains("3456"));
        assert!(lines[1].contains("$0.0125"));
        assert!(lines[1].ends_with("first line second line"));
        assert!(lines[2].starts_with("short"));
        assert!(lines[2].contains("         -"));
    }

    #[test]
    fn timeline_formats_metadata_failures_and_indented_content() {
        let mut pack = pack();
        pack.metadata.tokens_used = 99;
        pack.metadata.estimated_cost_usd = Some(0.125);
        pack.metadata.cost_is_estimate = true;
        pack.redaction = Some(crate::redact::RedactionReport {
            redacted: true,
            replacements: 2,
            categories: [("api_key".to_string(), 2)].into_iter().collect(),
        });
        pack.timeline = vec![
            TimelineEvent::Message {
                timestamp: timestamp(),
                role: "assistant".into(),
                content: "hello\nworld".into(),
                tokens_used: Some(12),
                estimated_cost_usd: Some(0.001),
            },
            TimelineEvent::Message {
                timestamp: timestamp(),
                role: "user".into(),
                content: "next".into(),
                tokens_used: Some(3),
                estimated_cost_usd: None,
            },
            TimelineEvent::ToolCall {
                timestamp: timestamp(),
                id: "tool-1".into(),
                tool_name: "edit".into(),
                args: "{\"path\":\"a\"}".into(),
                result: "first\nsecond".into(),
                success: false,
            },
            TimelineEvent::Approval {
                timestamp: timestamp(),
                id: "approval-1".into(),
                tool: "bash".into(),
                args: "rm file".into(),
                risk: "high".into(),
                reason: "destructive".into(),
                decision: "denied".into(),
            },
            TimelineEvent::Audit {
                timestamp: timestamp(),
                tool: "write".into(),
                approved: false,
                risk_level: "critical".into(),
                reason: "blocked".into(),
            },
        ];

        let output = format_timeline(&pack);
        assert!(output.starts_with(
            "session: session-1  model: model-1  tokens: 99  cost: 0.125000 (estimate)"
        ));
        assert!(output.contains("redaction: 2 replacement(s) in {\"api_key\": 2}"));
        assert!(output.contains(
            "[2020-01-02T03:04:05+00:00] message assistant  tokens=12 cost≈$0.001000\n    hello\n    world"
        ));
        assert!(output.contains("message user  tokens=3\n    next"));
        assert!(output.contains(
            "tool edit fail  id=tool-1\n    args: {\"path\":\"a\"}\n    result: first\n    second"
        ));
        assert!(output.contains(
            "approval denied  tool=bash risk=high id=approval-1\n    reason: destructive\n    args: rm file"
        ));
        assert!(output.contains("audit denied  tool=write risk=critical\n    reason: blocked"));
    }
}
