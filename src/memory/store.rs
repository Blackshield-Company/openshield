use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::memory::embeddings::{content_terms, cosine_similarity, generate_embedding};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    #[allow(dead_code)]
    pub started_at: DateTime<Utc>,
    pub model: String,
    pub task_type: String,
    pub project_path: Option<String>,
    #[serde(default)]
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub session_id: String,
    pub role: String,
    pub content: String,
    #[allow(dead_code)]
    pub created_at: DateTime<Utc>,
    pub tokens_used: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub session_id: String,
    pub tool_name: String,
    pub args: String,
    pub result: String,
    pub success: bool,
    #[allow(dead_code)]
    pub created_at: DateTime<Utc>,
}

/// A persisted human (or timeout) decision on a tool-call approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: String,
    pub session_id: String,
    pub tool: String,
    pub args: String,
    pub risk: String,
    pub reason: String,
    /// `approved`, `rejected`, or `approved_always`.
    pub decision: String,
    pub created_at: DateTime<Utc>,
    pub resolved_at: DateTime<Utc>,
}

/// A persisted security-audit row (mirrors the in-memory ring, but durable).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecord {
    pub id: i64,
    pub session_id: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub action: String,
    pub tool: String,
    pub args: String,
    pub approved: bool,
    pub risk_level: String,
    pub reason: String,
}

/// Lightweight session row for chat-session pickers: id, when, model,
/// message count, and a title derived from the first user message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg(feature = "web-api")]
pub struct SessionSummary {
    pub id: String,
    pub started_at: DateTime<Utc>,
    pub model: String,
    pub message_count: i64,
    pub title: Option<String>,
}

pub struct MemoryStore {
    conn: Connection,
    /// Embeddings read so far, shared by every store open on the same file.
    embeddings: std::sync::Arc<std::sync::Mutex<EmbeddingCache>>,
}

/// A recalled message must be at least this similar to the question.
const RECALL_MIN_SIMILARITY: f32 = 0.1;

/// And share this many distinct meaningful words with it. One shared word
/// ("tests", "file") or a hash collision made unrelated messages look
/// relevant, and they were put into the conversation.
const RECALL_MIN_SHARED_TERMS: usize = 2;

/// Message embeddings kept in memory, so that a turn reads only the rows
/// added since the last one. Each row is a 1000-number JSON text; parsing
/// all of them on every turn grew with the whole history.
#[derive(Default)]
struct EmbeddingCache {
    /// Highest `rowid` of `message_embeddings` read so far.
    last_rowid: i64,
    /// Message id to the non-zero entries of its embedding.
    vectors: std::collections::HashMap<String, Vec<(u16, f32)>>,
}

static EMBEDDING_CACHES: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            std::path::PathBuf,
            std::sync::Arc<std::sync::Mutex<EmbeddingCache>>,
        >,
    >,
> = std::sync::LazyLock::new(Default::default);

fn embedding_cache_for(db_path: &Path) -> std::sync::Arc<std::sync::Mutex<EmbeddingCache>> {
    // An in-memory database is its own world.
    if db_path.to_str() == Some(":memory:") {
        return Default::default();
    }
    let key = db_path
        .canonicalize()
        .unwrap_or_else(|_| db_path.to_path_buf());
    EMBEDDING_CACHES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_default()
        .clone()
}

fn parse_dt(raw: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_audit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRecord> {
    Ok(AuditRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        timestamp: parse_dt(row.get::<_, String>(2)?),
        action: row.get(3)?,
        tool: row.get(4)?,
        args: row.get(5)?,
        approved: row.get::<_, i64>(6)? != 0,
        risk_level: row.get(7)?,
        reason: row.get(8)?,
    })
}

/// `%text%` for a LIKE search, with the user's own `%`, `_` and `\\` taken
/// literally (queries use `ESCAPE '\\'`).
fn like_pattern(query: &str) -> String {
    let mut pattern = String::with_capacity(query.len() + 2);
    pattern.push('%');
    for ch in query.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

/// Best-effort chmod 600 of a data file and SQLite's side files.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.to_str() == Some(":memory:") {
            return;
        }
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let file = std::path::PathBuf::from(name);
            if file.is_file() {
                let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The schema version this build reads and writes (SQLite `user_version`).
/// Add a step to `migrate_locked` and raise this for every schema change.
const SCHEMA_VERSION: i64 = 2;

impl MemoryStore {
    pub fn new(db_path: &Path) -> Result<Self> {
        std::fs::create_dir_all(db_path.parent().unwrap_or(Path::new(".")))
            .context("Failed to create memory directory")?;

        let conn = Connection::open(db_path).context("Failed to open memory database")?;
        // Prompts, tool arguments and tool output live here, some of it
        // secret: keep the file to its owner, like config.toml and the log.
        restrict_to_owner(db_path);

        let store = Self {
            conn,
            embeddings: embedding_cache_for(db_path),
        };
        store.init_tables()?;
        Ok(store)
    }

    /// Bring the file to the schema this build uses.
    ///
    /// The schema's version is kept in SQLite's `user_version`. A file at
    /// the current version is left alone. An older one, or one from before
    /// versions were kept (version 0, whatever shape it has), is moved up
    /// step by step inside one transaction: when a step fails, or the
    /// process dies, the file is as it was. A file written by a newer build
    /// is used as it is; schema changes so far only add.
    fn init_tables(&self) -> Result<()> {
        // The TUI, `serve`, a gateway and a headless run can share the file:
        // wait for a writer instead of failing with "database is locked".
        self.conn
            .busy_timeout(std::time::Duration::from_secs(10))
            .context("Failed to set the database busy timeout")?;
        let version = self.schema_version()?;
        if version > SCHEMA_VERSION {
            tracing::warn!(
                "memory database has schema version {version}, newer than this build's \
                 {SCHEMA_VERSION}; using it as it is"
            );
        }
        if version >= SCHEMA_VERSION {
            return Ok(());
        }
        // IMMEDIATE takes the write lock now, so two processes starting at
        // once do the work one after the other and not half each.
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .context("Failed to lock the memory database for a schema update")?;
        match self.migrate_locked() {
            Ok(()) => self
                .conn
                .execute_batch("COMMIT")
                .context("Failed to save the memory database schema update"),
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn schema_version(&self) -> Result<i64> {
        self.conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .context("Failed to read the memory database schema version")
    }

    fn migrate_locked(&self) -> Result<()> {
        // Another process may have done it while this one waited.
        let version = self.schema_version()?;
        if version < 1 {
            self.migrate_to_baseline()
                .context("Failed to create the memory database tables")?;
        }
        if version < 2 {
            // An index on whole message texts: as large as the messages, and
            // of no use to the one query on `content`, a `LIKE '%…%'`.
            self.conn
                .execute_batch("DROP INDEX IF EXISTS idx_messages_content")
                .context("Failed to drop the message text index")?;
        }
        if version < SCHEMA_VERSION {
            self.conn
                .pragma_update(None, "user_version", SCHEMA_VERSION)
                .context("Failed to record the memory database schema version")?;
        }
        Ok(())
    }

    fn has_table(&self, table: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        )? > 0)
    }

    fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |row| row.get::<_, i64>(0),
        )? > 0)
    }

    /// Version 1: every table and index, from an empty file or from any
    /// file an earlier build left behind. Rows are kept.
    fn migrate_to_baseline(&self) -> Result<()> {
        // A `messages` table made by an old `doctor --fix` has an INTEGER id
        // and no `tokens_used`; uuid inserts do not fit it. It is set aside
        // (its rows stay readable) and a new one is made below.
        if self.has_table("messages")? && !self.has_column("messages", "tokens_used")? {
            let mut aside = "messages_legacy".to_string();
            let mut n = 1;
            while self.has_table(&aside)? {
                n += 1;
                aside = format!("messages_legacy_{n}");
            }
            // Embeddings point at message ids that are about to go away, and
            // a rename would make their foreign key follow the old table.
            self.conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS message_embeddings;
                 ALTER TABLE messages RENAME TO {aside};"
            ))?;
        }
        // An index follows its table through a rename. Earlier builds set the
        // old table aside and then found the index names taken, so the new
        // `messages` table had no index at all.
        let misplaced: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                 AND name IN ('idx_messages_session', 'idx_messages_content')
                 AND tbl_name != 'messages'",
            )?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for index in misplaced {
            self.conn.execute_batch(&format!("DROP INDEX {index}"))?;
        }

        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                started_at TEXT NOT NULL,
                model TEXT NOT NULL,
                task_type TEXT NOT NULL DEFAULT 'general',
                project_path TEXT,
                archived INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                tokens_used INTEGER,
                FOREIGN KEY (session_id) REFERENCES sessions(id)
            );

            CREATE TABLE IF NOT EXISTS tool_calls (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                args TEXT NOT NULL,
                result TEXT NOT NULL,
                success INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id)
            );

            CREATE TABLE IF NOT EXISTS analysis_results (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                category TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                created_at TEXT NOT NULL,
                UNIQUE(category, key)
            );

            CREATE TABLE IF NOT EXISTS message_embeddings (
                message_id TEXT PRIMARY KEY,
                embedding_json TEXT NOT NULL,
                FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS performance_metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                metric_type TEXT NOT NULL,
                metric_name TEXT NOT NULL,
                value_ms INTEGER NOT NULL,
                metadata TEXT,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                tool TEXT NOT NULL,
                args TEXT NOT NULL,
                risk TEXT NOT NULL,
                reason TEXT NOT NULL,
                decision TEXT NOT NULL,
                created_at TEXT NOT NULL,
                resolved_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id)
            );

            CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT,
                timestamp TEXT NOT NULL,
                action TEXT NOT NULL,
                tool TEXT NOT NULL,
                args TEXT NOT NULL,
                approved INTEGER NOT NULL,
                risk_level TEXT NOT NULL,
                reason TEXT NOT NULL
            );",
        )?;

        // Columns added after the first release. Only a missing column is
        // added: an error here is a real one (a full disk, a locked file).
        for (column, definition) in [
            ("project_path", "TEXT"),
            ("archived", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !self.has_column("sessions", column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE sessions ADD COLUMN {column} {definition}"
                ))?;
            }
        }

        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);
             CREATE INDEX IF NOT EXISTS idx_tool_calls_session ON tool_calls(session_id);
             CREATE INDEX IF NOT EXISTS idx_analysis_results_category ON analysis_results(category);
             CREATE INDEX IF NOT EXISTS idx_perf_metrics_type ON performance_metrics(metric_type);
             CREATE INDEX IF NOT EXISTS idx_perf_metrics_time ON performance_metrics(created_at);
             CREATE INDEX IF NOT EXISTS idx_approvals_session ON approvals(session_id);
             CREATE INDEX IF NOT EXISTS idx_audit_log_session ON audit_log(session_id);
             CREATE INDEX IF NOT EXISTS idx_audit_log_time ON audit_log(timestamp);",
        )?;
        Ok(())
    }

    /// Create a session row unless it already exists (idempotent — chat
    /// clients may pass the same session id on every message).
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub fn ensure_session(&self, id: &str, model: &str, task_type: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO sessions (id, started_at, model, task_type, project_path, archived) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, Utc::now().to_rfc3339(), model, task_type, None::<String>, 0],
        ).context("Failed to ensure session")?;
        Ok(())
    }

    /// Non-archived sessions with message counts and a title derived from
    /// the first user message — for chat session lists in API clients.
    #[cfg(feature = "web-api")]
    pub fn list_session_summaries(&self, limit: usize) -> Result<Vec<SessionSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.started_at, s.model,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                    (SELECT substr(m2.content, 1, 80) FROM messages m2
                      WHERE m2.session_id = s.id AND m2.role = 'user'
                      ORDER BY m2.created_at ASC, m2.rowid ASC LIMIT 1)
             FROM sessions s
             WHERE s.archived = 0
             ORDER BY s.started_at DESC
             LIMIT ?1",
        )?;

        let sessions = stmt
            .query_map(params![limit as i64], |row| {
                Ok(SessionSummary {
                    id: row.get(0)?,
                    started_at: row
                        .get::<_, String>(1)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    model: row.get(2)?,
                    message_count: row.get(3)?,
                    title: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to list session summaries")?;

        Ok(sessions)
    }

    /// Fetch one session row by id (archived or not). Returns Ok(None) for
    /// unknown ids — used by GET /api/v1/sessions/{id} to answer 404.
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, model, task_type, project_path, archived
             FROM sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(Session {
            id: row.get(0)?,
            started_at: row
                .get::<_, String>(1)?
                .parse()
                .unwrap_or_else(|_| Utc::now()),
            model: row.get(2)?,
            task_type: row.get(3)?,
            project_path: row.get(4)?,
            archived: row.get::<_, i32>(5).unwrap_or(0) != 0,
        }))
    }

    pub fn create_session(&self, id: &str, model: &str, task_type: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sessions (id, started_at, model, task_type, project_path, archived) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, Utc::now().to_rfc3339(), model, task_type, None::<String>, 0],
        ).context("Failed to create session")?;
        Ok(())
    }

    pub fn create_session_with_project(
        &self,
        id: &str,
        model: &str,
        task_type: &str,
        project_path: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sessions (id, started_at, model, task_type, project_path, archived) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, Utc::now().to_rfc3339(), model, task_type, project_path, 0],
        ).context("Failed to create session with project")?;
        Ok(())
    }

    pub fn get_sessions_by_project(&self, project_path: &str) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, model, task_type, project_path, archived
             FROM sessions
             WHERE project_path = ?1 AND archived = 0
             ORDER BY started_at DESC",
        )?;

        let sessions = stmt
            .query_map(params![project_path], |row| {
                Ok(Session {
                    id: row.get(0)?,
                    started_at: row
                        .get::<_, String>(1)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    model: row.get(2)?,
                    task_type: row.get(3)?,
                    project_path: row.get(4)?,
                    archived: row.get::<_, i32>(5).unwrap_or(0) != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get sessions by project")?;

        Ok(sessions)
    }

    #[allow(dead_code)]
    pub fn search_messages_by_project(
        &self,
        query: &str,
        project_path: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        let pattern = like_pattern(query);
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.session_id, m.role, m.content, m.created_at, m.tokens_used
             FROM messages m
             JOIN sessions s ON m.session_id = s.id
             WHERE m.content LIKE ?1 ESCAPE '\\' AND s.project_path = ?2
             ORDER BY m.created_at DESC
             LIMIT ?3",
        )?;

        let messages = stmt
            .query_map(params![pattern, project_path, limit as i64], |row| {
                Ok(Message {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at: row
                        .get::<_, String>(4)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    tokens_used: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search messages by project")?;

        Ok(messages)
    }

    pub fn save_message(&self, msg: &Message) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO messages (id, session_id, role, content, created_at, tokens_used) 
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    msg.id,
                    msg.session_id,
                    msg.role,
                    msg.content,
                    msg.created_at.to_rfc3339(),
                    msg.tokens_used
                ],
            )
            .context("Failed to save message")?;

        let embedding = generate_embedding(&msg.content);
        let embedding_json =
            serde_json::to_string(&embedding).context("Failed to serialize embedding")?;
        self.conn.execute(
            "INSERT OR REPLACE INTO message_embeddings (message_id, embedding_json) VALUES (?1, ?2)",
            params![msg.id, embedding_json],
        ).context("Failed to save message embedding")?;

        Ok(())
    }

    pub fn get_session_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, role, content, created_at, tokens_used 
             FROM messages 
             WHERE session_id = ?1 
             ORDER BY created_at",
        )?;

        let messages = stmt
            .query_map(params![session_id], |row| {
                Ok(Message {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at: row
                        .get::<_, String>(4)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    tokens_used: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to collect messages")?;

        Ok(messages)
    }

    pub fn save_tool_call(&self, call: &ToolCall) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tool_calls (id, session_id, tool_name, args, result, success, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                call.id,
                call.session_id,
                call.tool_name,
                call.args,
                call.result,
                if call.success { 1 } else { 0 },
                call.created_at.to_rfc3339(),
            ],
        ).context("Failed to save tool call")?;
        Ok(())
    }

    /// Persist an approval decision. Sessions that do not exist yet are
    /// created so a foreign key, if enforced, will not reject the row.
    #[cfg_attr(not(feature = "web-api"), allow(dead_code))]
    pub fn save_approval(&self, row: &ApprovalRecord) -> Result<()> {
        self.ensure_session(&row.session_id, "unknown", "general")?;
        self.conn
            .execute(
                "INSERT INTO approvals
                    (id, session_id, tool, args, risk, reason, decision, created_at, resolved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.id,
                    row.session_id,
                    row.tool,
                    row.args,
                    row.risk,
                    row.reason,
                    row.decision,
                    row.created_at.to_rfc3339(),
                    row.resolved_at.to_rfc3339(),
                ],
            )
            .context("Failed to save approval")?;
        Ok(())
    }

    /// Approvals for a session, oldest first (timeline order).
    pub fn list_approvals(&self, session_id: &str) -> Result<Vec<ApprovalRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, tool, args, risk, reason, decision, created_at, resolved_at
             FROM approvals
             WHERE session_id = ?1
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok(ApprovalRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    tool: row.get(2)?,
                    args: row.get(3)?,
                    risk: row.get(4)?,
                    reason: row.get(5)?,
                    decision: row.get(6)?,
                    created_at: parse_dt(row.get::<_, String>(7)?),
                    resolved_at: parse_dt(row.get::<_, String>(8)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Persist a security-audit event. `session_id` may be None when the
    /// engine does not have a session context.
    pub fn save_audit_record(&self, row: &AuditRecord) -> Result<i64> {
        if let Some(sid) = &row.session_id {
            self.ensure_session(sid, "unknown", "general")?;
        }
        self.conn
            .execute(
                "INSERT INTO audit_log
                    (session_id, timestamp, action, tool, args, approved, risk_level, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    row.session_id,
                    row.timestamp.to_rfc3339(),
                    row.action,
                    row.tool,
                    row.args,
                    if row.approved { 1 } else { 0 },
                    row.risk_level,
                    row.reason,
                ],
            )
            .context("Failed to save audit record")?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Audit rows for a session, oldest first. When `session_id` is empty,
    /// returns the most recent `limit` rows across all sessions.
    pub fn list_audit_records(
        &self,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditRecord>> {
        if let Some(sid) = session_id {
            let mut stmt = self.conn.prepare(
                "SELECT id, session_id, timestamp, action, tool, args, approved, risk_level, reason
                 FROM audit_log
                 WHERE session_id = ?1
                 ORDER BY timestamp ASC, id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![sid, limit as i64], map_audit_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, session_id, timestamp, action, tool, args, approved, risk_level, reason
                 FROM audit_log
                 ORDER BY timestamp DESC, id DESC
                 LIMIT ?1",
            )?;
            let mut rows = stmt
                .query_map(params![limit as i64], map_audit_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.reverse();
            Ok(rows)
        }
    }

    pub fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<Message>> {
        let pattern = like_pattern(query);
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, role, content, created_at, tokens_used 
             FROM messages 
             WHERE content LIKE ?1 ESCAPE '\\' 
             ORDER BY created_at DESC 
             LIMIT ?2",
        )?;

        let messages = stmt
            .query_map(params![pattern, limit as i64], |row| {
                Ok(Message {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at: row
                        .get::<_, String>(4)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    tokens_used: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search messages")?;

        Ok(messages)
    }

    /// Bring the embedding cache up to date with the table.
    fn refresh_embeddings(&self, cache: &mut EmbeddingCache) -> Result<()> {
        let (highest, rows): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(MAX(rowid), 0), COUNT(*) FROM message_embeddings",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // The table was rebuilt, or most of it deleted: start over.
        if highest < cache.last_rowid || (rows as usize) < cache.vectors.len() / 2 {
            *cache = EmbeddingCache::default();
        }
        if highest == cache.last_rowid {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "SELECT rowid, message_id, embedding_json FROM message_embeddings
             WHERE rowid > ?1 ORDER BY rowid",
        )?;
        let mut rows = stmt.query([cache.last_rowid])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let id: String = row.get(1)?;
            let json: String = row.get(2)?;
            cache.last_rowid = rowid;
            // A row that cannot be read is never recalled; it does not stop
            // the others.
            let Ok(dense) = serde_json::from_str::<Vec<f32>>(&json) else {
                continue;
            };
            let sparse = dense
                .iter()
                .enumerate()
                .filter(|(_, value)| **value != 0.0)
                .filter_map(|(index, value)| Some((u16::try_from(index).ok()?, *value)))
                .collect();
            cache.vectors.insert(id, sparse);
        }
        Ok(())
    }

    /// Past messages worth putting in front of the model for `query`, best
    /// first: similar enough ([`RECALL_MIN_SIMILARITY`]), sharing at least
    /// [`RECALL_MIN_SHARED_TERMS`] meaningful words with it, and not from
    /// `exclude_session` (the running conversation is already in the
    /// request). A question with fewer meaningful words ("ok", "thanks",
    /// "what's next") recalls nothing.
    pub fn recall(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> Result<Vec<(Message, f32)>> {
        let query_terms = content_terms(query);
        if limit == 0 || query_terms.len() < RECALL_MIN_SHARED_TERMS {
            return Ok(Vec::new());
        }
        let query_embedding = generate_embedding(query);

        let mut candidates: Vec<(String, f32)> = {
            let mut cache = self.embeddings.lock().unwrap_or_else(|e| e.into_inner());
            self.refresh_embeddings(&mut cache)?;
            cache
                .vectors
                .iter()
                .filter_map(|(id, sparse)| {
                    let similarity: f32 = sparse
                        .iter()
                        .map(|(index, value)| {
                            query_embedding.get(*index as usize).copied().unwrap_or(0.0) * value
                        })
                        .sum();
                    (similarity >= RECALL_MIN_SIMILARITY).then(|| (id.clone(), similarity))
                })
                .collect()
        };
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, role, content, created_at, tokens_used
             FROM messages WHERE id = ?1",
        )?;
        let mut recalled = Vec::new();
        // Only the best few are read back; the rest were less similar still.
        for (id, similarity) in candidates.into_iter().take(limit.saturating_mul(8)) {
            let found = stmt
                .query_row([&id], |row| {
                    Ok(Message {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        role: row.get(2)?,
                        content: row.get(3)?,
                        created_at: parse_dt(row.get::<_, String>(4)?),
                        tokens_used: row.get(5)?,
                    })
                })
                .optional()?;
            // Deleted since it was cached.
            let Some(message) = found else {
                continue;
            };
            if exclude_session == Some(message.session_id.as_str()) {
                continue;
            }
            let shared = content_terms(&message.content)
                .intersection(&query_terms)
                .count();
            if shared < RECALL_MIN_SHARED_TERMS {
                continue;
            }
            recalled.push((message, similarity));
            if recalled.len() == limit {
                break;
            }
        }
        Ok(recalled)
    }

    pub fn semantic_search(&self, query: &str, limit: usize) -> Result<Vec<(Message, f32)>> {
        let query_embedding = generate_embedding(query);

        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.session_id, m.role, m.content, m.created_at, m.tokens_used, e.embedding_json
             FROM messages m
             JOIN message_embeddings e ON m.id = e.message_id"
        )?;

        let rows = stmt.query_map([], |row| {
            let embedding_json: String = row.get(6)?;
            let embedding: Vec<f32> = serde_json::from_str(&embedding_json).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            let msg = Message {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                created_at: row
                    .get::<_, String>(4)?
                    .parse()
                    .unwrap_or_else(|_| Utc::now()),
                tokens_used: row.get(5)?,
            };
            Ok((msg, embedding))
        })?;

        let mut scored: Vec<(Message, f32)> = Vec::new();
        for row in rows {
            let (msg, embedding) = row.context("Failed to read message embedding row")?;
            let similarity = cosine_similarity(&query_embedding, &embedding);
            if similarity > 0.0 {
                scored.push((msg, similarity));
            }
        }

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);

        Ok(scored)
    }

    pub fn get_recent_sessions(&self, limit: usize) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, model, task_type, project_path, archived
             FROM sessions
             WHERE archived = 0
             ORDER BY started_at DESC
             LIMIT ?1",
        )?;

        let sessions = stmt
            .query_map(params![limit as i64], |row| {
                Ok(Session {
                    id: row.get(0)?,
                    started_at: row
                        .get::<_, String>(1)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    model: row.get(2)?,
                    task_type: row.get(3)?,
                    project_path: row.get(4)?,
                    archived: row.get::<_, i32>(5).unwrap_or(0) != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get sessions")?;

        Ok(sessions)
    }

    pub fn get_archived_sessions(&self, limit: usize) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, model, task_type, project_path, archived
             FROM sessions
             WHERE archived = 1
             ORDER BY started_at DESC
             LIMIT ?1",
        )?;

        let sessions = stmt
            .query_map(params![limit as i64], |row| {
                Ok(Session {
                    id: row.get(0)?,
                    started_at: row
                        .get::<_, String>(1)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    model: row.get(2)?,
                    task_type: row.get(3)?,
                    project_path: row.get(4)?,
                    archived: row.get::<_, i32>(5).unwrap_or(0) != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get archived sessions")?;

        Ok(sessions)
    }

    pub fn archive_session(&self, session_id: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE sessions SET archived = 1 WHERE id = ?1",
                params![session_id],
            )
            .context("Failed to archive session")?;
        Ok(())
    }

    pub fn unarchive_session(&self, session_id: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE sessions SET archived = 0 WHERE id = ?1",
                params![session_id],
            )
            .context("Failed to unarchive session")?;
        Ok(())
    }

    pub fn search_tool_calls_by_session(&self, session_id: &str) -> Result<Vec<ToolCall>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, tool_name, args, result, success, created_at 
             FROM tool_calls 
             WHERE session_id = ?1 
             ORDER BY created_at",
        )?;

        let calls = stmt
            .query_map(params![session_id], |row| {
                Ok(ToolCall {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    tool_name: row.get(2)?,
                    args: row.get(3)?,
                    result: row.get(4)?,
                    success: row.get::<_, i32>(5)? != 0,
                    created_at: row
                        .get::<_, String>(6)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to search tool calls")?;

        Ok(calls)
    }

    pub fn save_analysis_result(&self, category: &str, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO analysis_results (category, key, value, created_at)
             VALUES (?1, ?2, ?3, ?4)",
                params![category, key, value, Utc::now().to_rfc3339()],
            )
            .context("Failed to save analysis result")?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_analysis_results(
        &self,
        category: &str,
    ) -> Result<Vec<(String, String, DateTime<Utc>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, value, created_at FROM analysis_results WHERE category = ?1 ORDER BY created_at DESC"
        )?;
        let results = stmt
            .query_map(params![category], |row| {
                let created_at: String = row.get(2)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    created_at.parse().unwrap_or_else(|_| Utc::now()),
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get analysis results")?;
        Ok(results)
    }

    /// Get a single analysis result by category and key.
    pub fn get_analysis_result(&self, category: &str, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT value FROM analysis_results WHERE category = ?1 AND key = ?2 ORDER BY created_at DESC LIMIT 1"
        )?;
        let result = stmt
            .query_map(params![category, key], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get analysis result")?;
        Ok(result.into_iter().next())
    }

    #[allow(dead_code)]
    pub fn get_all_tool_calls_with_sessions(
        &self,
        limit: usize,
    ) -> Result<Vec<(ToolCall, Session)>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                tc.id, tc.session_id, tc.tool_name, tc.args, tc.result, tc.success, tc.created_at,
                s.id, s.started_at, s.model, s.task_type, s.project_path, s.archived
             FROM tool_calls tc
             JOIN sessions s ON tc.session_id = s.id
             ORDER BY tc.created_at DESC
             LIMIT ?1",
        )?;

        let results = stmt
            .query_map(params![limit as i64], |row| {
                let tool_call = ToolCall {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    tool_name: row.get(2)?,
                    args: row.get(3)?,
                    result: row.get(4)?,
                    success: row.get::<_, i32>(5)? != 0,
                    created_at: row
                        .get::<_, String>(6)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                };
                let session = Session {
                    id: row.get(7)?,
                    started_at: row
                        .get::<_, String>(8)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    model: row.get(9)?,
                    task_type: row.get(10)?,
                    project_path: row.get(11)?,
                    archived: row.get::<_, i32>(12).unwrap_or(0) != 0,
                };
                Ok((tool_call, session))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get tool calls with sessions")?;

        Ok(results)
    }

    pub fn get_tool_failure_patterns(&self, limit: usize) -> Result<Vec<(String, String, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT 
                a.tool_name as tool_a,
                b.tool_name as tool_b,
                COUNT(*) as co_fail_count
             FROM tool_calls a
             JOIN tool_calls b ON a.session_id = b.session_id
             WHERE a.success = 0 AND b.success = 0 AND a.tool_name < b.tool_name
             GROUP BY tool_a, tool_b
             HAVING co_fail_count >= 2
             ORDER BY co_fail_count DESC
             LIMIT ?1",
        )?;

        let patterns = stmt
            .query_map(params![limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, usize>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get tool failure patterns")?;

        Ok(patterns)
    }

    pub fn get_common_errors(&self, limit: usize) -> Result<Vec<(String, usize)>> {
        let mut stmt = self.conn.prepare(
            "SELECT result, COUNT(*) as error_count
             FROM tool_calls
             WHERE success = 0
             GROUP BY result
             HAVING error_count >= 1
             ORDER BY error_count DESC
             LIMIT ?1",
        )?;

        let errors = stmt
            .query_map(params![limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get common errors")?;

        Ok(errors)
    }

    pub fn get_prompt_effectiveness(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, usize, usize, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT 
                m.content as prompt,
                COUNT(tc.id) as total_calls,
                SUM(CASE WHEN tc.success = 1 THEN 1 ELSE 0 END) as success_calls
             FROM messages m
             JOIN sessions s ON m.session_id = s.id
             JOIN tool_calls tc ON s.id = tc.session_id
             WHERE m.role = 'system'
             GROUP BY m.content
             HAVING total_calls >= 2
             ORDER BY total_calls DESC
             LIMIT ?1",
        )?;

        let effectiveness = stmt
            .query_map(params![limit as i64], |row| {
                let prompt: String = row.get(0)?;
                let total_calls: usize = row.get(1)?;
                let success_calls: usize = row.get(2)?;
                let success_rate = if total_calls > 0 {
                    (success_calls as f64 / total_calls as f64) * 100.0
                } else {
                    0.0
                };
                Ok((prompt, total_calls, success_calls, success_rate))
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get prompt effectiveness")?;

        Ok(effectiveness)
    }

    pub fn get_session_quality_metrics(&self, limit: usize) -> Result<Vec<SessionQualityMetrics>> {
        let mut stmt = self.conn.prepare(
            "SELECT 
                s.id,
                s.model,
                s.task_type,
                s.started_at,
                COALESCE(msg_counts.message_count, 0) as message_count,
                COALESCE(tc_counts.tool_call_count, 0) as tool_call_count,
                COALESCE(tc_counts.tool_success_count, 0) as tool_success_count
             FROM sessions s
             LEFT JOIN (
                 SELECT session_id, COUNT(*) as message_count
                 FROM messages
                 GROUP BY session_id
             ) msg_counts ON s.id = msg_counts.session_id
             LEFT JOIN (
                 SELECT 
                     session_id, 
                     COUNT(*) as tool_call_count,
                     SUM(CASE WHEN success = 1 THEN 1 ELSE 0 END) as tool_success_count
                 FROM tool_calls
                 GROUP BY session_id
             ) tc_counts ON s.id = tc_counts.session_id
             ORDER BY s.started_at DESC
             LIMIT ?1",
        )?;

        let metrics = stmt
            .query_map(params![limit as i64], |row| {
                let tool_call_count: usize = row.get(5)?;
                let tool_success_count: usize = row.get(6)?;
                let tool_success_rate = if tool_call_count > 0 {
                    (tool_success_count as f64 / tool_call_count as f64) * 100.0
                } else {
                    0.0
                };

                Ok(SessionQualityMetrics {
                    session_id: row.get(0)?,
                    model: row.get(1)?,
                    task_type: row.get(2)?,
                    started_at: row
                        .get::<_, String>(3)?
                        .parse()
                        .unwrap_or_else(|_| Utc::now()),
                    message_count: row.get(4)?,
                    tool_call_count,
                    tool_success_count,
                    tool_success_rate,
                    quality_score: 0.0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get session quality metrics")?;

        Ok(metrics)
    }

    pub fn get_model_performance_trends(&self, limit: usize) -> Result<Vec<ModelTrendData>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                s.model,
                date(s.started_at) as day,
                COUNT(DISTINCT s.id) as session_count,
                COUNT(tc.id) as total_calls,
                SUM(CASE WHEN tc.success = 1 THEN 1 ELSE 0 END) as success_calls
             FROM sessions s
             LEFT JOIN tool_calls tc ON s.id = tc.session_id
             GROUP BY s.model, day
             HAVING total_calls > 0
             ORDER BY day DESC, s.model
             LIMIT ?1",
        )?;

        let trends = stmt
            .query_map(params![limit as i64], |row| {
                let total_calls: usize = row.get(3)?;
                let success_calls: usize = row.get(4)?;
                let success_rate = if total_calls > 0 {
                    (success_calls as f64 / total_calls as f64) * 100.0
                } else {
                    0.0
                };

                Ok(ModelTrendData {
                    model: row.get(0)?,
                    day: row.get(1)?,
                    session_count: row.get(2)?,
                    total_calls,
                    success_calls,
                    success_rate,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get model performance trends")?;

        Ok(trends)
    }

    pub fn get_stats_summary(&self) -> Result<MemoryStats> {
        let total_sessions: usize =
            self.conn
                .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;

        let total_messages: usize =
            self.conn
                .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;

        let total_tool_calls: usize =
            self.conn
                .query_row("SELECT COUNT(*) FROM tool_calls", [], |row| row.get(0))?;

        let successful_tool_calls: usize = self.conn.query_row(
            "SELECT COUNT(*) FROM tool_calls WHERE success = 1",
            [],
            |row| row.get(0),
        )?;

        let total_tokens: u64 = self.conn.query_row(
            "SELECT COALESCE(SUM(tokens_used), 0) FROM messages WHERE tokens_used IS NOT NULL",
            [],
            |row| row.get(0),
        )?;

        let unique_models: usize =
            self.conn
                .query_row("SELECT COUNT(DISTINCT model) FROM sessions", [], |row| {
                    row.get(0)
                })?;

        let first_session: Option<DateTime<Utc>> = self
            .conn
            .query_row(
                "SELECT started_at FROM sessions ORDER BY started_at ASC LIMIT 1",
                [],
                |row| {
                    let s: String = row.get(0)?;
                    Ok(s.parse().unwrap_or_else(|_| Utc::now()))
                },
            )
            .ok();

        let latest_session: Option<DateTime<Utc>> = self
            .conn
            .query_row(
                "SELECT started_at FROM sessions ORDER BY started_at DESC LIMIT 1",
                [],
                |row| {
                    let s: String = row.get(0)?;
                    Ok(s.parse().unwrap_or_else(|_| Utc::now()))
                },
            )
            .ok();

        let tool_success_rate = if total_tool_calls > 0 {
            (successful_tool_calls as f64 / total_tool_calls as f64) * 100.0
        } else {
            0.0
        };

        Ok(MemoryStats {
            total_sessions,
            total_messages,
            total_tool_calls,
            successful_tool_calls,
            total_tokens,
            unique_models,
            first_session,
            latest_session,
            tool_success_rate,
        })
    }

    pub fn get_model_usage_stats(&self) -> Result<Vec<ModelUsageStats>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                s.model,
                COUNT(DISTINCT s.id) as session_count,
                COALESCE(SUM(m.message_count), 0) as message_count,
                COALESCE(SUM(m.total_tokens), 0) as total_tokens,
                COALESCE(SUM(tc.tool_call_count), 0) as tool_call_count,
                COALESCE(SUM(tc.successful), 0) as successful_tool_calls
             FROM sessions s
             LEFT JOIN (
                SELECT session_id,
                       COUNT(*) as message_count,
                       COALESCE(SUM(tokens_used), 0) as total_tokens
                FROM messages GROUP BY session_id
             ) m ON s.id = m.session_id
             LEFT JOIN (
                SELECT session_id,
                       COUNT(*) as tool_call_count,
                       SUM(CASE WHEN success = 1 THEN 1 ELSE 0 END) as successful
                FROM tool_calls GROUP BY session_id
             ) tc ON s.id = tc.session_id
             GROUP BY s.model
             ORDER BY session_count DESC",
        )?;

        let stats = stmt
            .query_map([], |row| {
                let tool_call_count: usize = row.get(4)?;
                let successful_tool_calls: usize = row.get(5)?;
                let tool_success_rate = if tool_call_count > 0 {
                    (successful_tool_calls as f64 / tool_call_count as f64) * 100.0
                } else {
                    0.0
                };

                Ok(ModelUsageStats {
                    model: row.get(0)?,
                    session_count: row.get(1)?,
                    message_count: row.get(2)?,
                    total_tokens: row.get(3)?,
                    tool_call_count,
                    tool_success_rate,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get model usage stats")?;

        Ok(stats)
    }

    pub fn get_tool_usage_stats(&self) -> Result<Vec<ToolUsageStats>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                tool_name,
                COUNT(*) as total_calls,
                SUM(CASE WHEN success = 1 THEN 1 ELSE 0 END) as successful_calls,
                AVG(CASE WHEN success = 1 THEN 1.0 ELSE 0.0 END) * 100.0 as success_rate
             FROM tool_calls
             GROUP BY tool_name
             ORDER BY total_calls DESC",
        )?;

        let stats = stmt
            .query_map([], |row| {
                Ok(ToolUsageStats {
                    tool_name: row.get(0)?,
                    total_calls: row.get(1)?,
                    successful_calls: row.get(2)?,
                    success_rate: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get tool usage stats")?;

        Ok(stats)
    }

    pub fn get_daily_activity(&self, days: usize) -> Result<Vec<DailyActivity>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                date(started_at) as day,
                COUNT(DISTINCT id) as session_count,
                COUNT(DISTINCT model) as model_count
             FROM sessions
             WHERE started_at >= date('now', ?1)
             GROUP BY day
             ORDER BY day DESC",
        )?;

        let days_param = format!("-{} days", days);
        let activity = stmt
            .query_map(params![days_param], |row| {
                Ok(DailyActivity {
                    day: row.get(0)?,
                    session_count: row.get(1)?,
                    model_count: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get daily activity")?;

        Ok(activity)
    }

    pub fn save_performance_metric(
        &self,
        metric_type: &str,
        metric_name: &str,
        value_ms: u64,
        metadata: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO performance_metrics (metric_type, metric_name, value_ms, metadata, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                metric_type,
                metric_name,
                value_ms as i64,
                metadata,
                Utc::now().to_rfc3339()
            ],
        ).context("Failed to save performance metric")?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_performance_metrics(
        &self,
        metric_type: &str,
        limit: usize,
    ) -> Result<Vec<PerformanceMetric>> {
        let mut stmt = self.conn.prepare(
            "SELECT metric_type, metric_name, value_ms, metadata, created_at
             FROM performance_metrics
             WHERE metric_type = ?1
             ORDER BY created_at DESC
             LIMIT ?2",
        )?;

        let metrics = stmt
            .query_map(params![metric_type, limit as i64], |row| {
                let created_at: String = row.get(4)?;
                Ok(PerformanceMetric {
                    metric_type: row.get(0)?,
                    metric_name: row.get(1)?,
                    value_ms: row.get::<_, i64>(2)? as u64,
                    metadata: row.get(3)?,
                    created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()
            .context("Failed to get performance metrics")?;

        Ok(metrics)
    }

    pub fn get_performance_summary(&self) -> Result<PerformanceSummary> {
        let first_token_metrics: Vec<u64> = self.conn.prepare(
            "SELECT value_ms FROM performance_metrics WHERE metric_type = 'first_token' ORDER BY created_at DESC LIMIT 100"
        )?.query_map([], |row| {
            Ok(row.get::<_, i64>(0)? as u64)
        })?.collect::<Result<Vec<_>, _>>().unwrap_or_default();

        let total_latency_metrics: Vec<u64> = self.conn.prepare(
            "SELECT value_ms FROM performance_metrics WHERE metric_type = 'total_latency' ORDER BY created_at DESC LIMIT 100"
        )?.query_map([], |row| {
            Ok(row.get::<_, i64>(0)? as u64)
        })?.collect::<Result<Vec<_>, _>>().unwrap_or_default();

        let tool_metrics: Vec<u64> = self.conn.prepare(
            "SELECT value_ms FROM performance_metrics WHERE metric_type = 'tool_execution' ORDER BY created_at DESC LIMIT 100"
        )?.query_map([], |row| {
            Ok(row.get::<_, i64>(0)? as u64)
        })?.collect::<Result<Vec<_>, _>>().unwrap_or_default();

        let avg_first_token = if !first_token_metrics.is_empty() {
            first_token_metrics.iter().sum::<u64>() / first_token_metrics.len() as u64
        } else {
            0
        };

        let avg_total_latency = if !total_latency_metrics.is_empty() {
            total_latency_metrics.iter().sum::<u64>() / total_latency_metrics.len() as u64
        } else {
            0
        };

        let avg_tool = if !tool_metrics.is_empty() {
            tool_metrics.iter().sum::<u64>() / tool_metrics.len() as u64
        } else {
            0
        };

        let p95_first = calculate_p95(&first_token_metrics);
        let p95_tool = calculate_p95(&tool_metrics);

        Ok(PerformanceSummary {
            avg_first_token_ms: avg_first_token,
            avg_total_latency_ms: avg_total_latency,
            avg_tool_execution_ms: avg_tool,
            total_requests: first_token_metrics.len(),
            total_tools: tool_metrics.len(),
            p95_first_token_ms: p95_first,
            p95_tool_execution_ms: p95_tool,
        })
    }
}

fn calculate_p95(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() as f64) * 0.95).ceil() as usize - 1;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The tables as the release before schema versions made them.
    const UNVERSIONED: &str = "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, started_at TEXT NOT NULL,
            model TEXT NOT NULL, task_type TEXT NOT NULL DEFAULT 'general',
            project_path TEXT, archived INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL,
            tokens_used INTEGER, FOREIGN KEY (session_id) REFERENCES sessions(id));
        CREATE INDEX idx_messages_session ON messages(session_id);
        CREATE INDEX idx_messages_content ON messages(content);
        INSERT INTO sessions VALUES ('s', '2026-01-01T00:00:00Z', 'm', 'general', NULL, 0);
        INSERT INTO messages VALUES ('1', 's', 'user', 'kept', '2026-01-01T00:00:00Z', NULL);";

    /// What an old `doctor --fix` made, and a first-release `sessions`.
    const LEGACY: &str = "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, started_at TEXT NOT NULL,
            model TEXT NOT NULL, task_type TEXT NOT NULL DEFAULT 'general');
        CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL);
        CREATE INDEX idx_messages_session ON messages(session_id);
        INSERT INTO sessions VALUES ('s', '2026-01-01T00:00:00Z', 'm', 'general');
        INSERT INTO messages VALUES (7, 's', 'user', 'old row', '2026-01-01T00:00:00Z');";

    fn database_with(sql: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        (dir, path)
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn a_new_database_gets_the_current_schema_version() {
        let store = create_test_store();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(store.has_table("audit_log").unwrap());
        assert_eq!(
            one::<i64>(
                &store.conn,
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_messages_content'"
            ),
            0
        );
        // Opening it again changes nothing.
        store.init_tables().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn a_database_from_before_versions_keeps_its_rows() {
        let (_dir, path) = database_with(UNVERSIONED);
        let store = MemoryStore::new(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            one::<String>(&store.conn, "SELECT content FROM messages"),
            "kept"
        );
        assert_eq!(
            one::<i64>(
                &store.conn,
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_messages_content'"
            ),
            0
        );
        store
            .save_message(&create_test_message("s", "2", "user", "new"))
            .unwrap();
    }

    #[test]
    fn a_legacy_database_is_brought_up_and_its_rows_stay_readable() {
        let (_dir, path) = database_with(LEGACY);
        let store = MemoryStore::new(&path).unwrap();
        assert_eq!(
            one::<String>(&store.conn, "SELECT content FROM messages_legacy"),
            "old row"
        );
        assert_eq!(one::<i64>(&store.conn, "SELECT COUNT(*) FROM messages"), 0);
        assert!(store.has_column("sessions", "project_path").unwrap());
        assert!(store.has_column("sessions", "archived").unwrap());
        assert_eq!(
            one::<String>(&store.conn, "SELECT model FROM sessions WHERE archived = 0"),
            "m"
        );
        // The new table has its index; it used to stay on the old one.
        assert_eq!(
            one::<String>(
                &store.conn,
                "SELECT tbl_name FROM sqlite_master WHERE name = 'idx_messages_session'"
            ),
            "messages"
        );
        store
            .save_message(&create_test_message("s", "1", "user", "new row"))
            .unwrap();
        drop(store);
        // And a second open leaves all of it alone.
        let store = MemoryStore::new(&path).unwrap();
        assert_eq!(one::<i64>(&store.conn, "SELECT COUNT(*) FROM messages"), 1);
        assert!(!store.has_table("messages_legacy_2").unwrap());
    }

    #[test]
    fn a_database_an_earlier_build_half_migrated_gets_its_index_back() {
        // Earlier builds renamed the table and its index went with it.
        let (_dir, path) = database_with(&format!(
            "{UNVERSIONED}
             ALTER TABLE messages RENAME TO messages_legacy;
             CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                role TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL,
                tokens_used INTEGER);"
        ));
        let store = MemoryStore::new(&path).unwrap();
        assert_eq!(
            one::<String>(
                &store.conn,
                "SELECT tbl_name FROM sqlite_master WHERE name = 'idx_messages_session'"
            ),
            "messages"
        );
        assert_eq!(
            one::<String>(&store.conn, "SELECT content FROM messages_legacy"),
            "kept"
        );
    }

    #[test]
    fn a_failed_migration_leaves_the_database_as_it_was() {
        // `sessions` is a view here, so adding its columns fails, after the
        // old `messages` table has already been set aside.
        let (_dir, path) = database_with(
            "CREATE TABLE real_sessions (id TEXT PRIMARY KEY);
             CREATE VIEW sessions AS SELECT id FROM real_sessions;
             CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT NOT NULL);
             INSERT INTO messages VALUES (7, 'old row');",
        );
        assert!(MemoryStore::new(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(one::<i64>(&conn, "PRAGMA user_version"), 0);
        assert_eq!(
            one::<String>(&conn, "SELECT content FROM messages WHERE id = 7"),
            "old row"
        );
        assert_eq!(
            one::<i64>(
                &conn,
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN ('messages_legacy', 'tool_calls', 'audit_log')"
            ),
            0
        );
    }

    #[test]
    fn a_database_from_a_newer_build_is_used_as_it_is() {
        let (_dir, path) = database_with(&format!(
            "{UNVERSIONED}
             CREATE TABLE from_the_future (x);
             PRAGMA user_version = 99;"
        ));
        let store = MemoryStore::new(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 99);
        assert!(store.has_table("from_the_future").unwrap());
        // Not touched: the index this build would drop is still there.
        assert_eq!(
            one::<i64>(
                &store.conn,
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_messages_content'"
            ),
            1
        );
    }

    #[test]
    fn processes_starting_at_once_migrate_one_after_the_other() {
        let (_dir, path) = database_with(LEGACY);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || MemoryStore::new(&path).map(|_| ()))
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert_eq!(one::<i64>(&conn, "PRAGMA user_version"), SCHEMA_VERSION);
        assert_eq!(
            one::<i64>(
                &conn,
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'messages_legacy%'"
            ),
            1
        );
    }

    #[test]
    fn recall_leaves_unrelated_messages_out() {
        let store = create_test_store();
        for session in ["old", "now"] {
            store.create_session(session, "m", "general").unwrap();
        }
        let save = |session: &str, id: &str, text: &str| {
            store
                .save_message(&create_test_message(session, id, "assistant", text))
                .unwrap()
        };
        save(
            "old",
            "auth",
            "I fixed the login bug in the auth module: expired session tokens were accepted. Tests added in tests/auth.rs.",
        );
        save(
            "old",
            "bread",
            "Feed the sourdough starter twice a day and proof the dough overnight in the fridge.",
        );
        save("old", "hello", "Hello! How can I help you today?");
        save("old", "thanks", "ok thanks");
        save(
            "now",
            "same",
            "The auth module login bug is what we are fixing right now.",
        );

        let ids = |query: &str| -> Vec<String> {
            store
                .recall(query, 5, Some("now"))
                .unwrap()
                .into_iter()
                .map(|(message, _)| message.id)
                .collect()
        };
        assert_eq!(ids("fix the bug in the auth module"), vec!["auth"]);
        // One shared word, or none, is not relevance.
        assert!(ids("run the tests").is_empty());
        assert!(ids("make the shadows sharper").is_empty());
        // Nothing to go on.
        for trivial in ["ok", "thanks", "what's next", ""] {
            assert!(ids(trivial).is_empty(), "{trivial}");
        }
        // Without the exclusion the running session would repeat itself.
        assert_eq!(
            store
                .recall("fix the bug in the auth module", 5, None)
                .unwrap()
                .len(),
            2
        );
        assert!(store.recall("auth module bug", 0, None).unwrap().is_empty());
    }

    #[test]
    fn recall_reads_only_new_rows_and_forgets_deleted_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.db");
        let store = MemoryStore::new(&path).unwrap();
        store.create_session("s", "m", "general").unwrap();
        let save = |store: &MemoryStore, id: &str, text: &str| {
            store
                .save_message(&create_test_message("s", id, "user", text))
                .unwrap()
        };
        save(
            &store,
            "1",
            "the deploy pipeline pushes the docker image to staging",
        );
        let found = |store: &MemoryStore| {
            store
                .recall("deploy the docker image", 5, None)
                .unwrap()
                .len()
        };
        assert_eq!(found(&store), 1);
        let read_so_far = store.embeddings.lock().unwrap().last_rowid;

        // A second store on the same file (each chat turn opens one) shares
        // what was read, and sees what is added later.
        let second = MemoryStore::new(&path).unwrap();
        assert_eq!(second.embeddings.lock().unwrap().last_rowid, read_so_far);
        save(
            &second,
            "2",
            "rolling back the docker image deploy with helm",
        );
        assert_eq!(found(&store), 2);
        assert!(store.embeddings.lock().unwrap().last_rowid > read_so_far);

        // Saved again with other text: the old vector is replaced.
        store
            .conn
            .execute("DELETE FROM messages WHERE id = '2'", [])
            .unwrap();
        save(&store, "2", "nothing to do with it at all");
        assert_eq!(found(&second), 1);
        // Deleted behind the cache's back.
        store.conn.execute("DELETE FROM messages", []).unwrap();
        assert_eq!(found(&store), 0);
        // And a table emptied and refilled starts the cache over.
        store
            .conn
            .execute("DELETE FROM message_embeddings", [])
            .unwrap();
        store.conn.execute("DELETE FROM sqlite_sequence", []).ok();
        save(&store, "3", "deploy the docker image again");
        assert_eq!(found(&second), 1);
        assert_eq!(second.embeddings.lock().unwrap().vectors.len(), 1);
    }

    #[test]
    fn search_takes_percent_and_underscore_literally() {
        let store = create_test_store();
        store.create_session("s", "m", "general").unwrap();
        store
            .save_message(&create_test_message(
                "s",
                "1",
                "user",
                "progress is 100% today",
            ))
            .unwrap();
        store
            .save_message(&create_test_message(
                "s",
                "2",
                "user",
                "progress is 1000 today",
            ))
            .unwrap();
        let hits = store.search_messages("100%", 10).unwrap();
        assert_eq!(hits.len(), 1, "% must not act as a wildcard");
        assert_eq!(hits[0].id, "1");
    }

    #[test]
    fn model_usage_counts_each_message_and_tool_call_once() {
        let store = create_test_store();
        store.create_session("s", "model-x", "general").unwrap();
        for id in ["1", "2", "3"] {
            store
                .save_message(&create_test_message("s", id, "user", "hello"))
                .unwrap();
        }
        for n in 0..2 {
            store
                .conn
                .execute(
                    "INSERT INTO tool_calls (id, session_id, tool_name, args, result, success, created_at)
                     VALUES (?1, 's', 'fs', '', '', 1, '2026-01-01T00:00:00Z')",
                    params![format!("t{n}")],
                )
                .unwrap();
        }
        let stats = store.get_model_usage_stats().unwrap();
        let row = stats.iter().find(|s| s.model == "model-x").unwrap();
        // The old three-way join reported 6 messages and 6 tool calls.
        assert_eq!((row.message_count, row.tool_call_count), (3, 2));
    }

    fn create_test_store() -> MemoryStore {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let db_path = format!(
            "/tmp/openshield_memory_test_{}_{}.db",
            std::process::id(),
            count
        );
        let _ = std::fs::remove_file(&db_path);
        MemoryStore::new(Path::new(&db_path)).unwrap()
    }

    fn create_test_message(session_id: &str, id: &str, role: &str, content: &str) -> Message {
        Message {
            id: id.to_string(),
            session_id: session_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            created_at: Utc::now(),
            tokens_used: Some(100),
        }
    }

    fn create_test_tool_call(
        session_id: &str,
        id: &str,
        tool_name: &str,
        success: bool,
        result: &str,
    ) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            args: "{}".to_string(),
            result: result.to_string(),
            success,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn test_create_session() {
        let store = create_test_store();
        let result = store.create_session("sess-1", "model-a", "code");
        assert!(result.is_ok());

        let sessions = store.get_recent_sessions(10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "sess-1");
        assert_eq!(sessions[0].model, "model-a");
        assert_eq!(sessions[0].task_type, "code");
        assert!(sessions[0].project_path.is_none());
    }

    #[test]
    fn test_create_session_with_project() {
        let store = create_test_store();
        let result =
            store.create_session_with_project("sess-1", "model-a", "code", "/home/user/project");
        assert!(result.is_ok());

        let sessions = store.get_sessions_by_project("/home/user/project").unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "sess-1");
        assert_eq!(
            sessions[0].project_path.as_deref(),
            Some("/home/user/project")
        );
    }

    #[test]
    fn test_get_sessions_by_project() {
        let store = create_test_store();
        store
            .create_session_with_project("sess-1", "model-a", "code", "/project/a")
            .unwrap();
        store
            .create_session_with_project("sess-2", "model-b", "chat", "/project/a")
            .unwrap();
        store
            .create_session_with_project("sess-3", "model-c", "other", "/project/b")
            .unwrap();

        let sessions_a = store.get_sessions_by_project("/project/a").unwrap();
        assert_eq!(sessions_a.len(), 2);

        let sessions_b = store.get_sessions_by_project("/project/b").unwrap();
        assert_eq!(sessions_b.len(), 1);
        assert_eq!(sessions_b[0].id, "sess-3");

        let sessions_c = store.get_sessions_by_project("/nonexistent").unwrap();
        assert!(sessions_c.is_empty());
    }

    #[test]
    fn test_search_messages_by_project() {
        let store = create_test_store();
        store
            .create_session_with_project("sess-1", "model-a", "code", "/project/a")
            .unwrap();
        store
            .create_session_with_project("sess-2", "model-b", "chat", "/project/b")
            .unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "rust programming in project a");
        let msg2 = create_test_message("sess-2", "msg-2", "user", "rust programming in project b");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();

        let results_a = store
            .search_messages_by_project("rust", "/project/a", 10)
            .unwrap();
        assert_eq!(results_a.len(), 1);
        assert!(results_a[0].content.contains("project a"));

        let results_b = store
            .search_messages_by_project("rust", "/project/b", 10)
            .unwrap();
        assert_eq!(results_b.len(), 1);
        assert!(results_b[0].content.contains("project b"));
    }

    #[test]
    fn test_save_and_get_messages() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "Hello");
        let msg2 = create_test_message("sess-1", "msg-2", "assistant", "Hi there");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();

        let messages = store.get_session_messages("sess-1").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "Hello");
        assert_eq!(messages[1].content, "Hi there");
    }

    #[test]
    fn test_save_and_search_tool_calls() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let tc1 = create_test_tool_call("sess-1", "tc-1", "fs", true, "ok");
        let tc2 = create_test_tool_call("sess-1", "tc-2", "terminal", false, "error");

        store.save_tool_call(&tc1).unwrap();
        store.save_tool_call(&tc2).unwrap();

        let calls = store.search_tool_calls_by_session("sess-1").unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].success);
        assert!(!calls[1].success);
    }

    #[test]
    fn test_search_messages() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "Hello world");
        let msg2 = create_test_message("sess-1", "msg-2", "user", "Goodbye world");
        let msg3 = create_test_message("sess-1", "msg-3", "user", "Rust programming");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();
        store.save_message(&msg3).unwrap();

        let results = store.search_messages("world", 10).unwrap();
        assert_eq!(results.len(), 2);

        let results = store.search_messages("Rust", 10).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "Rust programming");
    }

    #[test]
    fn test_get_recent_sessions() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();
        store.create_session("sess-2", "model-b", "chat").unwrap();
        store
            .create_session("sess-3", "model-c", "analysis")
            .unwrap();

        let sessions = store.get_recent_sessions(2).unwrap();
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn test_save_and_get_analysis_results() {
        let store = create_test_store();
        store
            .save_analysis_result("model_performance", "model-a", "rate=0.95")
            .unwrap();
        store
            .save_analysis_result("model_performance", "model-b", "rate=0.80")
            .unwrap();

        let results = store.get_analysis_results("model_performance").unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_get_all_tool_calls_with_sessions() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();
        store.create_session("sess-2", "model-b", "chat").unwrap();

        let tc1 = create_test_tool_call("sess-1", "tc-1", "fs", true, "ok");
        let tc2 = create_test_tool_call("sess-2", "tc-2", "terminal", false, "err");

        store.save_tool_call(&tc1).unwrap();
        store.save_tool_call(&tc2).unwrap();

        let results = store.get_all_tool_calls_with_sessions(10).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_get_tool_failure_patterns() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();
        store.create_session("sess-2", "model-a", "code").unwrap();

        let tc1 = create_test_tool_call("sess-1", "tc-1", "fs", false, "err1");
        let tc2 = create_test_tool_call("sess-1", "tc-2", "terminal", false, "err2");
        let tc3 = create_test_tool_call("sess-2", "tc-3", "fs", false, "err1");
        let tc4 = create_test_tool_call("sess-2", "tc-4", "terminal", false, "err2");

        store.save_tool_call(&tc1).unwrap();
        store.save_tool_call(&tc2).unwrap();
        store.save_tool_call(&tc3).unwrap();
        store.save_tool_call(&tc4).unwrap();

        let patterns = store.get_tool_failure_patterns(10).unwrap();
        assert_eq!(patterns.len(), 1);
        assert_eq!(patterns[0].0, "fs");
        assert_eq!(patterns[0].1, "terminal");
        assert_eq!(patterns[0].2, 2);
    }

    #[test]
    fn test_get_common_errors() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let tc1 = create_test_tool_call("sess-1", "tc-1", "fs", false, "permission denied");
        let tc2 = create_test_tool_call("sess-1", "tc-2", "fs", false, "permission denied");
        let tc3 = create_test_tool_call("sess-1", "tc-3", "terminal", false, "not found");

        store.save_tool_call(&tc1).unwrap();
        store.save_tool_call(&tc2).unwrap();
        store.save_tool_call(&tc3).unwrap();

        let errors = store.get_common_errors(10).unwrap();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].0.contains("permission denied"));
        assert_eq!(errors[0].1, 2);
    }

    #[test]
    fn test_get_session_quality_metrics() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "Hello");
        let tc1 = create_test_tool_call("sess-1", "tc-1", "fs", true, "ok");

        store.save_message(&msg1).unwrap();
        store.save_tool_call(&tc1).unwrap();

        let metrics = store.get_session_quality_metrics(10).unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].message_count, 1);
        assert_eq!(metrics[0].tool_call_count, 1);
        assert_eq!(metrics[0].tool_success_count, 1);
    }

    #[test]
    fn test_multiple_sessions_isolation() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();
        store.create_session("sess-2", "model-b", "chat").unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "Hello");
        let msg2 = create_test_message("sess-2", "msg-2", "user", "World");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();

        let sess1_messages = store.get_session_messages("sess-1").unwrap();
        assert_eq!(sess1_messages.len(), 1);
        assert_eq!(sess1_messages[0].content, "Hello");

        let sess2_messages = store.get_session_messages("sess-2").unwrap();
        assert_eq!(sess2_messages.len(), 1);
        assert_eq!(sess2_messages[0].content, "World");
    }

    #[test]
    fn test_empty_search_returns_empty() {
        let store = create_test_store();
        let results = store.search_messages("nonexistent", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_analysis_results_update() {
        let store = create_test_store();
        store
            .save_analysis_result("test_cat", "key1", "value1")
            .unwrap();
        store
            .save_analysis_result("test_cat", "key1", "value2")
            .unwrap();

        let results = store.get_analysis_results("test_cat").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "value2");
    }

    #[test]
    fn test_semantic_search_basic() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg1 = create_test_message(
            "sess-1",
            "msg-1",
            "user",
            "How to write rust code for systems programming",
        );
        let msg2 =
            create_test_message("sess-1", "msg-2", "user", "Python scripting and automation");
        let msg3 = create_test_message(
            "sess-1",
            "msg-3",
            "user",
            "Rust memory management and ownership",
        );
        let msg4 = create_test_message("sess-1", "msg-4", "user", "Cooking recipes for beginners");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();
        store.save_message(&msg3).unwrap();
        store.save_message(&msg4).unwrap();

        let results = store.semantic_search("rust programming", 10).unwrap();
        assert!(!results.is_empty());

        let rust_count = results
            .iter()
            .filter(|(m, _)| m.content.contains("rust") || m.content.contains("Rust"))
            .count();
        assert!(rust_count >= 2, "Expected at least 2 rust-related results");
    }

    #[test]
    fn test_semantic_search_limit() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        for i in 0..5 {
            let msg = create_test_message(
                "sess-1",
                &format!("msg-{}", i),
                "user",
                &format!("topic {}", i),
            );
            store.save_message(&msg).unwrap();
        }

        let results = store.semantic_search("topic", 2).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_semantic_search_empty_query() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg = create_test_message("sess-1", "msg-1", "user", "Hello world");
        store.save_message(&msg).unwrap();

        let results = store.semantic_search("", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_semantic_search_no_results() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg = create_test_message("sess-1", "msg-1", "user", "Rust programming");
        store.save_message(&msg).unwrap();

        let results = store.semantic_search("quantum physics", 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_semantic_search_scores_descending() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg1 = create_test_message("sess-1", "msg-1", "user", "rust programming language");
        let msg2 = create_test_message("sess-1", "msg-2", "user", "python scripting");
        let msg3 = create_test_message("sess-1", "msg-3", "user", "rust coding and development");

        store.save_message(&msg1).unwrap();
        store.save_message(&msg2).unwrap();
        store.save_message(&msg3).unwrap();

        let results = store.semantic_search("rust programming", 10).unwrap();
        assert!(results.len() >= 2);

        for i in 1..results.len() {
            assert!(
                results[i - 1].1 >= results[i].1,
                "Scores should be descending: {:?}",
                results.iter().map(|(_, s)| s).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn test_embedding_saved_with_message() {
        let store = create_test_store();
        store.create_session("sess-1", "model-a", "code").unwrap();

        let msg = create_test_message("sess-1", "msg-1", "user", "Hello world");
        store.save_message(&msg).unwrap();

        let mut stmt = store
            .conn
            .prepare("SELECT embedding_json FROM message_embeddings WHERE message_id = ?1")
            .unwrap();
        let embedding_json: String = stmt.query_row(params!["msg-1"], |row| row.get(0)).unwrap();
        let embedding: Vec<f32> = serde_json::from_str(&embedding_json).unwrap();
        assert_eq!(embedding.len(), crate::memory::embeddings::EMBEDDING_DIM);
    }

    #[test]
    fn approvals_and_audit_round_trip() {
        let store = create_test_store();
        store.create_session("sess-a", "k3", "code").unwrap();

        let created = Utc::now();
        let resolved = created + chrono::Duration::seconds(3);
        store
            .save_approval(&ApprovalRecord {
                id: "appr-1".into(),
                session_id: "sess-a".into(),
                tool: "terminal".into(),
                args: r#"{"command":"rm -rf /tmp/x"}"#.into(),
                risk: "high".into(),
                reason: "destructive command".into(),
                decision: "approved".into(),
                created_at: created,
                resolved_at: resolved,
            })
            .unwrap();

        let listed = store.list_approvals("sess-a").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "appr-1");
        assert_eq!(listed[0].decision, "approved");
        assert_eq!(listed[0].tool, "terminal");
        assert!(store.list_approvals("other").unwrap().is_empty());

        let id = store
            .save_audit_record(&AuditRecord {
                id: 0,
                session_id: Some("sess-a".into()),
                timestamp: Utc::now(),
                action: "tool_execution".into(),
                tool: "terminal".into(),
                args: r#"{"command":"ls"}"#.into(),
                approved: true,
                risk_level: "low".into(),
                reason: "approved".into(),
            })
            .unwrap();
        assert!(id > 0);

        let audit = store.list_audit_records(Some("sess-a"), 10).unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].tool, "terminal");
        assert!(audit[0].approved);
        assert!(
            store
                .list_audit_records(Some("missing"), 10)
                .unwrap()
                .is_empty()
        );
    }
}

#[derive(Debug, Clone)]
pub struct SessionQualityMetrics {
    pub session_id: String,
    pub model: String,
    pub task_type: String,
    #[allow(dead_code)]
    pub started_at: DateTime<Utc>,
    pub message_count: usize,
    #[allow(dead_code)]
    pub tool_call_count: usize,
    #[allow(dead_code)]
    pub tool_success_count: usize,
    pub tool_success_rate: f64,
    pub quality_score: f64,
}

#[derive(Debug, Clone)]
pub struct ModelTrendData {
    pub model: String,
    pub day: String,
    pub session_count: usize,
    pub total_calls: usize,
    #[allow(dead_code)]
    pub success_calls: usize,
    pub success_rate: f64,
}

#[derive(Debug, Clone)]
pub struct MemoryStats {
    pub total_sessions: usize,
    pub total_messages: usize,
    pub total_tool_calls: usize,
    pub successful_tool_calls: usize,
    pub total_tokens: u64,
    pub unique_models: usize,
    pub first_session: Option<DateTime<Utc>>,
    pub latest_session: Option<DateTime<Utc>>,
    pub tool_success_rate: f64,
}

#[derive(Debug, Clone)]
pub struct ModelUsageStats {
    pub model: String,
    pub session_count: usize,
    pub message_count: usize,
    pub total_tokens: u64,
    #[allow(dead_code)]
    pub tool_call_count: usize,
    pub tool_success_rate: f64,
}

#[derive(Debug, Clone)]
pub struct ToolUsageStats {
    pub tool_name: String,
    pub total_calls: usize,
    pub successful_calls: usize,
    pub success_rate: f64,
}

#[derive(Debug, Clone)]
pub struct DailyActivity {
    pub day: String,
    pub session_count: usize,
    pub model_count: usize,
}

#[derive(Debug, Clone)]
pub struct PerformanceMetric {
    #[allow(dead_code)]
    pub metric_type: String,
    #[allow(dead_code)]
    pub metric_name: String,
    #[allow(dead_code)]
    pub value_ms: u64,
    #[allow(dead_code)]
    pub metadata: Option<String>,
    #[allow(dead_code)]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct PerformanceSummary {
    pub avg_first_token_ms: u64,
    pub avg_total_latency_ms: u64,
    pub avg_tool_execution_ms: u64,
    pub total_requests: usize,
    pub total_tools: usize,
    pub p95_first_token_ms: u64,
    pub p95_tool_execution_ms: u64,
}
