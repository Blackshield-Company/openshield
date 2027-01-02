//! Read sessions from `memory.db` and from SessionExport JSON files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use openshield_sdk::ModuleHost;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::redact::{RedactionReport, redact_json};
use crate::{estimate_cost_usd, sessions_dir};

/// One row in `openshield replay list` / `GET /api/v1/replay/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionListItem {
    pub id: String,
    pub started_at: String,
    pub model: String,
    pub message_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub tokens_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub cost_is_estimate: bool,
}

/// A shareable / openable session pack. Field names stay compatible with
/// the host `SessionExport` JSON so a file dropped on `replay open` works.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharePack {
    pub version: String,
    pub exported_at: DateTime<Utc>,
    pub session_id: String,
    pub model: String,
    #[serde(default)]
    pub messages: Vec<PackMessage>,
    #[serde(default)]
    pub branches: Vec<serde_json::Value>,
    #[serde(default)]
    pub metadata: PackMetadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<PackToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<PackApproval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit: Vec<PackAudit>,
    /// Filled only when the pack was produced with `--redact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redaction: Option<RedactionReport>,
    /// Merged timeline for API/CLI display. Omitted from older files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<TimelineEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PackMetadata {
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub tool_calls_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_is_estimate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_used: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackToolCall {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    pub tool_name: String,
    pub args: String,
    pub result: String,
    pub success: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackApproval {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    pub tool: String,
    pub args: String,
    pub risk: String,
    pub reason: String,
    pub decision: String,
    pub created_at: DateTime<Utc>,
    pub resolved_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackAudit {
    #[serde(default)]
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub action: String,
    pub tool: String,
    #[serde(default)]
    pub args: String,
    pub approved: bool,
    pub risk_level: String,
    pub reason: String,
}

/// Ordered event used by `replay open` and `GET /sessions/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TimelineEvent {
    Message {
        timestamp: DateTime<Utc>,
        role: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens_used: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        estimated_cost_usd: Option<f64>,
    },
    ToolCall {
        timestamp: DateTime<Utc>,
        id: String,
        tool_name: String,
        args: String,
        result: String,
        success: bool,
    },
    Approval {
        timestamp: DateTime<Utc>,
        id: String,
        tool: String,
        args: String,
        risk: String,
        reason: String,
        decision: String,
    },
    Audit {
        timestamp: DateTime<Utc>,
        tool: String,
        approved: bool,
        risk_level: String,
        reason: String,
    },
}

impl TimelineEvent {
    fn timestamp(&self) -> DateTime<Utc> {
        match self {
            TimelineEvent::Message { timestamp, .. }
            | TimelineEvent::ToolCall { timestamp, .. }
            | TimelineEvent::Approval { timestamp, .. }
            | TimelineEvent::Audit { timestamp, .. } => *timestamp,
        }
    }

    fn order_key(&self) -> u8 {
        match self {
            TimelineEvent::Message { .. } => 0,
            TimelineEvent::ToolCall { .. } => 1,
            TimelineEvent::Approval { .. } => 2,
            TimelineEvent::Audit { .. } => 3,
        }
    }
}

impl SharePack {
    /// Rebuild the merged timeline from the packed collections.
    pub fn rebuild_timeline(&mut self, rates: Option<(f64, f64)>) {
        let mut events = Vec::new();
        for m in &self.messages {
            let cost = match (m.tokens_used, rates) {
                (Some(tok), Some((inp, out))) => Some(estimate_cost_usd(tok as u64, inp, out)),
                _ => None,
            };
            events.push(TimelineEvent::Message {
                timestamp: m.timestamp,
                role: m.role.clone(),
                content: m.content.clone(),
                tokens_used: m.tokens_used,
                estimated_cost_usd: cost,
            });
        }
        for t in &self.tool_calls {
            events.push(TimelineEvent::ToolCall {
                timestamp: t.created_at,
                id: t.id.clone(),
                tool_name: t.tool_name.clone(),
                args: t.args.clone(),
                result: t.result.clone(),
                success: t.success,
            });
        }
        for a in &self.approvals {
            events.push(TimelineEvent::Approval {
                timestamp: a.resolved_at,
                id: a.id.clone(),
                tool: a.tool.clone(),
                args: a.args.clone(),
                risk: a.risk.clone(),
                reason: a.reason.clone(),
                decision: a.decision.clone(),
            });
        }
        for a in &self.audit {
            events.push(TimelineEvent::Audit {
                timestamp: a.timestamp,
                tool: a.tool.clone(),
                approved: a.approved,
                risk_level: a.risk_level.clone(),
                reason: a.reason.clone(),
            });
        }
        events.sort_by(|a, b| {
            a.timestamp()
                .cmp(&b.timestamp())
                .then(a.order_key().cmp(&b.order_key()))
        });
        self.timeline = events;
    }

    /// Apply redaction to every string in this pack and attach the report.
    pub fn redact(&mut self, denylist: &[String]) -> Result<()> {
        let value = serde_json::to_value(&self)?;
        let (redacted, report) = redact_json(&value, denylist);
        let mut pack: SharePack = serde_json::from_value(redacted)?;
        pack.redaction = Some(report);
        *self = pack;
        Ok(())
    }
}

/// Open the host memory database, or another sqlite file, read-only.
pub fn open_db(path: &Path) -> Result<Connection> {
    if !path.exists() {
        bail!("memory database not found at {}", path.display());
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {}", path.display()))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |_| Ok(()),
    )
    .optional()
    .map(|value| value.is_some())
    .with_context(|| format!("failed to inspect SQLite table {name}"))
}

fn parse_dt(raw: &str) -> std::result::Result<DateTime<Utc>, chrono::ParseError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .or_else(|_| raw.parse::<DateTime<Utc>>())
}

fn parse_dt_sql(raw: &str, column: usize) -> rusqlite::Result<DateTime<Utc>> {
    parse_dt(raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(err),
        )
    })
}

fn checked_u64(value: i64, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(err),
        )
    })
}

fn checked_u32(value: i64, column: usize) -> rusqlite::Result<u32> {
    u32::try_from(value).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(err),
        )
    })
}

/// List sessions from a database, annotating cost from `host` rates.
pub fn list_sessions(
    conn: &Connection,
    host: &ModuleHost,
    limit: usize,
) -> Result<Vec<SessionListItem>> {
    if !table_exists(conn, "sessions")? {
        return Ok(Vec::new());
    }
    let has_archived = {
        let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        names.iter().any(|name| name == "archived")
    };
    let sql = if has_archived {
        "SELECT s.id, s.started_at, s.model,
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                (SELECT substr(m2.content, 1, 80) FROM messages m2
                  WHERE m2.session_id = s.id AND m2.role = 'user'
                  ORDER BY m2.created_at ASC LIMIT 1),
                (SELECT COALESCE(SUM(m3.tokens_used), 0) FROM messages m3
                  WHERE m3.session_id = s.id)
         FROM sessions s
         WHERE s.archived = 0
         ORDER BY s.started_at DESC
         LIMIT ?1"
    } else {
        "SELECT s.id, s.started_at, s.model,
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                (SELECT substr(m2.content, 1, 80) FROM messages m2
                  WHERE m2.session_id = s.id AND m2.role = 'user'
                  ORDER BY m2.created_at ASC LIMIT 1),
                (SELECT COALESCE(SUM(m3.tokens_used), 0) FROM messages m3
                  WHERE m3.session_id = s.id)
         FROM sessions s
         ORDER BY s.started_at DESC
         LIMIT ?1"
    };
    // SUM(tokens_used) fails on very old DBs without the column — fall back.
    let sql_no_tokens = if has_archived {
        "SELECT s.id, s.started_at, s.model,
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                (SELECT substr(m2.content, 1, 80) FROM messages m2
                  WHERE m2.session_id = s.id AND m2.role = 'user'
                  ORDER BY m2.created_at ASC LIMIT 1),
                0
         FROM sessions s
         WHERE s.archived = 0
         ORDER BY s.started_at DESC
         LIMIT ?1"
    } else {
        "SELECT s.id, s.started_at, s.model,
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                (SELECT substr(m2.content, 1, 80) FROM messages m2
                  WHERE m2.session_id = s.id AND m2.role = 'user'
                  ORDER BY m2.created_at ASC LIMIT 1),
                0
         FROM sessions s
         ORDER BY s.started_at DESC
         LIMIT ?1"
    };

    let mut stmt = conn.prepare(sql).or_else(|_| conn.prepare(sql_no_tokens))?;
    let rows = stmt
        .query_map(params![limit as i64], |row| {
            let id: String = row.get(0)?;
            let started_at: String = row.get(1)?;
            let model: String = row.get(2)?;
            let message_count: i64 = row.get(3)?;
            let title: Option<String> = row.get(4)?;
            let tokens_used = checked_u64(row.get::<_, i64>(5)?, 5)?;
            Ok((id, started_at, model, message_count, title, tokens_used))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to list sessions")?;

    Ok(rows
        .into_iter()
        .map(
            |(id, started_at, model, message_count, title, tokens_used)| {
                let (estimated_cost_usd, cost_is_estimate) = match host.cost_rates_for(&model) {
                    Some((inp, out)) if tokens_used > 0 => {
                        (Some(estimate_cost_usd(tokens_used, inp, out)), true)
                    }
                    _ => (None, false),
                };
                SessionListItem {
                    id,
                    started_at,
                    model,
                    message_count,
                    title,
                    tokens_used,
                    estimated_cost_usd,
                    cost_is_estimate,
                }
            },
        )
        .collect())
}

/// Load one session from a database as a share pack.
pub fn load_session(conn: &Connection, host: &ModuleHost, id: &str) -> Result<Option<SharePack>> {
    if !table_exists(conn, "sessions")? {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT id, started_at, model FROM sessions WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .context("failed to load session")?;
    let Some((session_id, started_at, model)) = row else {
        return Ok(None);
    };
    parse_dt(&started_at).with_context(|| format!("invalid started_at for session {id}"))?;

    let mut messages = Vec::new();
    if table_exists(conn, "messages")? {
        let sql_tokens = "SELECT role, content, created_at, tokens_used
             FROM messages WHERE session_id = ?1 ORDER BY created_at ASC";
        let sql_plain = "SELECT role, content, created_at
             FROM messages WHERE session_id = ?1 ORDER BY created_at ASC";
        if let Ok(mut stmt) = conn.prepare(sql_tokens) {
            let rows = stmt.query_map(params![id], |row| {
                let tokens = row
                    .get::<_, Option<i64>>(3)?
                    .map(|value| checked_u32(value, 3))
                    .transpose()?;
                Ok(PackMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                    images: None,
                    reasoning: None,
                    timestamp: parse_dt_sql(&row.get::<_, String>(2)?, 2)?,
                    tokens_used: tokens,
                })
            })?;
            for r in rows {
                messages.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(sql_plain)?;
            let rows = stmt.query_map(params![id], |row| {
                Ok(PackMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                    images: None,
                    reasoning: None,
                    timestamp: parse_dt_sql(&row.get::<_, String>(2)?, 2)?,
                    tokens_used: None,
                })
            })?;
            for r in rows {
                messages.push(r?);
            }
        }
    }

    let mut tool_calls = Vec::new();
    if table_exists(conn, "tool_calls")? {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, tool_name, args, result, success, created_at
             FROM tool_calls WHERE session_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(PackToolCall {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tool_name: row.get(2)?,
                args: row.get(3)?,
                result: row.get(4)?,
                success: row.get::<_, i64>(5)? != 0,
                created_at: parse_dt_sql(&row.get::<_, String>(6)?, 6)?,
            })
        })?;
        for r in rows {
            tool_calls.push(r?);
        }
    }

    let mut approvals = Vec::new();
    if table_exists(conn, "approvals")? {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, tool, args, risk, reason, decision, created_at, resolved_at
             FROM approvals WHERE session_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(PackApproval {
                id: row.get(0)?,
                session_id: row.get(1)?,
                tool: row.get(2)?,
                args: row.get(3)?,
                risk: row.get(4)?,
                reason: row.get(5)?,
                decision: row.get(6)?,
                created_at: parse_dt_sql(&row.get::<_, String>(7)?, 7)?,
                resolved_at: parse_dt_sql(&row.get::<_, String>(8)?, 8)?,
            })
        })?;
        for r in rows {
            approvals.push(r?);
        }
    }

    let mut audit = Vec::new();
    if table_exists(conn, "audit_log")? {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, timestamp, action, tool, args, approved, risk_level, reason
             FROM audit_log WHERE session_id = ?1 ORDER BY timestamp ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(PackAudit {
                id: row.get(0)?,
                session_id: row.get(1)?,
                timestamp: parse_dt_sql(&row.get::<_, String>(2)?, 2)?,
                action: row.get(3)?,
                tool: row.get(4)?,
                args: row.get(5)?,
                approved: row.get::<_, i64>(6)? != 0,
                risk_level: row.get(7)?,
                reason: row.get(8)?,
            })
        })?;
        for r in rows {
            audit.push(r?);
        }
    }

    let tokens_used: u64 = messages
        .iter()
        .map(|m| m.tokens_used.unwrap_or(0) as u64)
        .sum();
    let rates = host.cost_rates_for(&model);
    let (estimated_cost_usd, cost_is_estimate) = match rates {
        Some((inp, out)) if tokens_used > 0 => {
            (Some(estimate_cost_usd(tokens_used, inp, out)), true)
        }
        _ => (None, false),
    };

    let mut pack = SharePack {
        version: env!("CARGO_PKG_VERSION").to_string(),
        exported_at: Utc::now(),
        session_id,
        model,
        metadata: PackMetadata {
            tokens_used,
            tool_calls_count: tool_calls.len(),
            summary: None,
            estimated_cost_usd,
            cost_is_estimate,
        },
        messages,
        branches: Vec::new(),
        tool_calls,
        approvals,
        audit,
        redaction: None,
        timeline: Vec::new(),
    };
    pack.rebuild_timeline(rates);
    Ok(Some(pack))
}

/// Load a previously written export / share pack from disk.
pub fn load_pack_file(path: &Path, host: &ModuleHost) -> Result<SharePack> {
    let json = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut pack: SharePack = serde_json::from_str(&json)
        .with_context(|| format!("failed to parse session export {}", path.display()))?;
    if pack.timeline.is_empty() {
        pack.rebuild_timeline(host.cost_rates_for(&pack.model));
    }
    if pack.metadata.estimated_cost_usd.is_none()
        && pack.metadata.tokens_used > 0
        && let Some((inp, out)) = host.cost_rates_for(&pack.model)
    {
        pack.metadata.estimated_cost_usd =
            Some(estimate_cost_usd(pack.metadata.tokens_used, inp, out));
        pack.metadata.cost_is_estimate = true;
    }
    Ok(pack)
}

/// True if `path` looks like a SQLite database (extension or file magic).
pub fn looks_like_sqlite(path: &Path) -> bool {
    if matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("db") | Some("sqlite") | Some("sqlite3")
    ) {
        return true;
    }
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read;
        let mut buf = [0u8; 16];
        if f.read(&mut buf).ok() == Some(16) {
            return buf.starts_with(b"SQLite format 3");
        }
    }
    false
}

/// A session id reduced to `[A-Za-z0-9_-]` (max 64 chars) for use in a
/// file name. Session ids come from clients, so `/`, `\\`, `..`, `:` and
/// anything else that could leave the sessions directory is replaced.
pub fn file_safe_session_id(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if safe.is_empty() {
        "session".to_string()
    } else {
        safe
    }
}

/// Default output path for a share pack, always directly inside
/// [`sessions_dir`].
pub fn default_export_path(session_id: &str, redacted: bool) -> PathBuf {
    let session_id = file_safe_session_id(session_id);
    let stamp = Utc::now().format("%Y%m%d_%H%M%S");
    let name = if redacted {
        format!("openshield_session_{session_id}_{stamp}_redacted.json")
    } else {
        format!("openshield_session_{session_id}_{stamp}.json")
    };
    sessions_dir().join(name)
}

/// Write a pack as pretty JSON, creating the parent directory if needed.
pub fn write_pack(path: &Path, pack: &SharePack) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(pack).context("failed to serialize share pack")?;
    write_owner_only(path, json.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

/// A pack holds a whole conversation: owner-only, like memory.db.
fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `mode` counts for new files only.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)
}

/// Scan a pack for leftover secret material. Returns the number of hits.
pub fn leftover_secrets(pack: &SharePack) -> Result<usize> {
    let value = serde_json::to_value(pack)?;
    Ok(count_secrets(&value, true))
}

fn count_secrets(value: &serde_json::Value, root: bool) -> usize {
    match value {
        serde_json::Value::String(s) => {
            if crate::redact::contains_unredacted_secret(s) {
                1
            } else {
                0
            }
        }
        serde_json::Value::Array(items) => {
            items.iter().map(|item| count_secrets(item, false)).sum()
        }
        serde_json::Value::Object(map) => map
            .iter()
            .filter(|(key, _)| !(root && key.as_str() == "redaction"))
            .map(|(key, value)| {
                let key_hits = usize::from(crate::redact::contains_unredacted_secret(key));
                key_hits + count_secrets(value, false)
            })
            .sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn export_path_stays_in_sessions_dir_for_hostile_ids() {
        for id in [
            "x/../../../../tmp/pwn",
            "..\\..\\windows",
            "../",
            "a:b",
            "",
            "ok-id_1",
        ] {
            let path = default_export_path(id, true);
            assert_eq!(path.parent(), Some(sessions_dir().as_path()), "{id:?}");
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            assert!(!name.contains(".."), "{id:?} -> {name}");
            assert!(!name.contains('/') && !name.contains('\\'), "{name}");
        }
        assert_eq!(file_safe_session_id("ok-id_1"), "ok-id_1");
        assert_eq!(file_safe_session_id("../x"), "___x");
        assert_eq!(file_safe_session_id(&"a".repeat(200)).len(), 64);
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::*;

    fn host() -> ModuleHost {
        ModuleHost::new(PathBuf::new(), Default::default(), None)
    }

    fn session_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                started_at TEXT NOT NULL,
                model TEXT NOT NULL
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                tokens_used INTEGER
            );",
        )
        .unwrap();
        conn
    }

    fn insert_session(conn: &Connection) {
        conn.execute(
            "INSERT INTO sessions (id, started_at, model)
             VALUES ('s1', '2020-01-01T00:00:00Z', 'm1')",
            [],
        )
        .unwrap();
    }

    fn pack_with_branch(branch: serde_json::Value) -> SharePack {
        serde_json::from_value(serde_json::json!({
            "version": "1",
            "exported_at": "2026-01-01T00:00:00Z",
            "session_id": "s1",
            "model": "m1",
            "branches": [branch]
        }))
        .unwrap()
    }

    fn temp_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            let path = std::env::temp_dir().join(format!(
                "openshield-replay-store-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return path,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => panic!("failed to create test directory: {err}"),
            }
        }
        panic!("could not allocate a unique test directory");
    }

    #[test]
    fn corrupt_database_errors_instead_of_looking_empty() {
        let path = std::env::temp_dir().join(format!(
            "openshield-replay-corrupt-{}-{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::write(&path, b"not a sqlite database").unwrap();
        let conn = open_db(&path).unwrap();
        assert!(list_sessions(&conn, &host(), 20).is_err());
        assert!(load_session(&conn, &host(), "s1").is_err());
        drop(conn);
        let _ = std::fs::remove_file(path);

        let empty = Connection::open_in_memory().unwrap();
        assert!(list_sessions(&empty, &host(), 20).unwrap().is_empty());
        assert!(load_session(&empty, &host(), "s1").unwrap().is_none());
    }

    #[test]
    fn malformed_timestamps_error_and_export_time_is_current() {
        let conn = session_db();
        insert_session(&conn);
        conn.execute(
            "INSERT INTO messages (id, session_id, role, content, created_at, tokens_used)
             VALUES ('msg1', 's1', 'user', 'hello', 'not-a-time', 1)",
            [],
        )
        .unwrap();
        assert!(load_session(&conn, &host(), "s1").is_err());

        conn.execute(
            "UPDATE messages SET created_at = '2020-01-01T00:00:01Z' WHERE id = 'msg1'",
            [],
        )
        .unwrap();
        let before = Utc::now();
        let pack = load_session(&conn, &host(), "s1").unwrap().unwrap();
        let after = Utc::now();
        assert!(pack.exported_at >= before && pack.exported_at <= after);
        assert_eq!(
            pack.messages[0].timestamp,
            parse_dt("2020-01-01T00:00:01Z").unwrap()
        );

        conn.execute("UPDATE sessions SET started_at = 'bad' WHERE id = 's1'", [])
            .unwrap();
        assert!(load_session(&conn, &host(), "s1").is_err());
    }

    #[test]
    fn invalid_token_counts_are_rejected() {
        let conn = session_db();
        insert_session(&conn);
        conn.execute(
            "INSERT INTO messages (id, session_id, role, content, created_at, tokens_used)
             VALUES ('msg1', 's1', 'user', 'hello', '2020-01-01T00:00:01Z', -1)",
            [],
        )
        .unwrap();
        assert!(list_sessions(&conn, &host(), 20).is_err());
        assert!(load_session(&conn, &host(), "s1").is_err());

        conn.execute(
            "UPDATE messages SET tokens_used = 4294967296 WHERE id = 'msg1'",
            [],
        )
        .unwrap();
        assert_eq!(
            list_sessions(&conn, &host(), 20).unwrap()[0].tokens_used,
            4_294_967_296
        );
        assert!(load_session(&conn, &host(), "s1").is_err());
    }

    #[test]
    fn verification_scans_nested_redaction_fields_and_object_keys() {
        let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789AB";
        let nested = pack_with_branch(serde_json::json!({
            "redaction": {"text": secret}
        }));
        assert!(leftover_secrets(&nested).unwrap() > 0);

        let mut object = serde_json::Map::new();
        object.insert(secret.to_string(), serde_json::Value::Null);
        let key = pack_with_branch(serde_json::Value::Object(object));
        assert!(leftover_secrets(&key).unwrap() > 0);
    }

    #[test]
    fn rebuilt_timeline_orders_events_and_replaces_prior_output() {
        let timestamp = parse_dt("2020-01-02T03:04:05Z").unwrap();
        let mut pack = pack_with_branch(serde_json::Value::Null);
        pack.messages = vec![PackMessage {
            role: "assistant".into(),
            content: "answer".into(),
            images: None,
            reasoning: None,
            timestamp,
            tokens_used: Some(2000),
        }];
        pack.tool_calls = vec![PackToolCall {
            id: "tool".into(),
            session_id: "s1".into(),
            tool_name: "edit".into(),
            args: "{}".into(),
            result: "ok".into(),
            success: true,
            created_at: timestamp,
        }];
        pack.approvals = vec![PackApproval {
            id: "approval".into(),
            session_id: "s1".into(),
            tool: "edit".into(),
            args: "{}".into(),
            risk: "low".into(),
            reason: "review".into(),
            decision: "approved".into(),
            created_at: parse_dt("2019-01-01T00:00:00Z").unwrap(),
            resolved_at: timestamp,
        }];
        pack.audit = vec![PackAudit {
            id: 1,
            session_id: Some("s1".into()),
            timestamp,
            action: "tool_execution".into(),
            tool: "edit".into(),
            args: "{}".into(),
            approved: true,
            risk_level: "low".into(),
            reason: "approved".into(),
        }];

        pack.rebuild_timeline(Some((0.001, 0.003)));
        assert_eq!(
            pack.timeline
                .iter()
                .map(TimelineEvent::order_key)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(matches!(
            pack.timeline[0],
            TimelineEvent::Message {
                estimated_cost_usd: Some(cost),
                ..
            } if (cost - 0.004).abs() < 1e-12
        ));

        pack.rebuild_timeline(None);
        assert_eq!(pack.timeline.len(), 4);
        assert!(matches!(
            pack.timeline[0],
            TimelineEvent::Message {
                estimated_cost_usd: None,
                ..
            }
        ));
    }

    #[test]
    fn legacy_schema_lists_sessions_without_token_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                started_at TEXT NOT NULL,
                model TEXT NOT NULL
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            INSERT INTO sessions VALUES
                ('old', '2020-01-01T00:00:00Z', 'm1'),
                ('new', '2021-01-01T00:00:00Z', 'm2');
            INSERT INTO messages VALUES
                ('m1', 'old', 'assistant', 'answer', '2020-01-01T00:00:01Z'),
                ('m2', 'old', 'user', 'later question', '2020-01-01T00:00:03Z'),
                ('m3', 'old', 'user', 'first question', '2020-01-01T00:00:02Z');",
        )
        .unwrap();

        let items = list_sessions(&conn, &host(), 10).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "new");
        assert_eq!(items[0].message_count, 0);
        assert_eq!(items[0].title, None);
        assert_eq!(items[1].id, "old");
        assert_eq!(items[1].message_count, 3);
        assert_eq!(items[1].title.as_deref(), Some("first question"));
        assert_eq!(items[1].tokens_used, 0);
        assert_eq!(items[1].estimated_cost_usd, None);
        assert!(!items[1].cost_is_estimate);

        let limited = list_sessions(&conn, &host(), 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, "new");
    }

    #[test]
    fn pack_files_rebuild_missing_data_and_preserve_explicit_values() {
        let root = temp_dir();
        let host = ModuleHost::new(PathBuf::new(), Default::default(), None)
            .with_model_cost_rates(vec![("k3".into(), 0.001, 0.003)]);
        let mut pack = pack_with_branch(serde_json::Value::Null);
        pack.model = "k3".into();
        pack.metadata.tokens_used = 2000;
        pack.messages = vec![PackMessage {
            role: "user".into(),
            content: "question".into(),
            images: None,
            reasoning: None,
            timestamp: parse_dt("2020-01-02T03:04:05Z").unwrap(),
            tokens_used: Some(1000),
        }];

        let path = root.join("nested").join("pack.json");
        write_pack(&path, &pack).unwrap();
        let mut loaded = load_pack_file(&path, &host).unwrap();
        assert_eq!(loaded.timeline.len(), 1);
        assert!((loaded.metadata.estimated_cost_usd.unwrap() - 0.004).abs() < 1e-12);
        assert!(loaded.metadata.cost_is_estimate);
        assert!(matches!(
            loaded.timeline[0],
            TimelineEvent::Message {
                estimated_cost_usd: Some(cost),
                ..
            } if (cost - 0.002).abs() < 1e-12
        ));

        loaded.metadata.estimated_cost_usd = Some(0.9);
        loaded.metadata.cost_is_estimate = false;
        loaded.timeline = vec![TimelineEvent::Audit {
            timestamp: parse_dt("2020-01-02T03:04:06Z").unwrap(),
            tool: "read".into(),
            approved: true,
            risk_level: "low".into(),
            reason: "existing timeline".into(),
        }];
        let explicit_path = root.join("explicit.json");
        write_pack(&explicit_path, &loaded).unwrap();
        let explicit = load_pack_file(&explicit_path, &host).unwrap();
        assert_eq!(explicit.metadata.estimated_cost_usd, Some(0.9));
        assert!(!explicit.metadata.cost_is_estimate);
        assert_eq!(explicit.timeline, loaded.timeline);

        let malformed = root.join("malformed.json");
        std::fs::write(&malformed, "{").unwrap();
        assert!(
            load_pack_file(&malformed, &host)
                .unwrap_err()
                .to_string()
                .contains("failed to parse session export")
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
