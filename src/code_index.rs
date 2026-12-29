//! Code Index — Persistent SQLite-backed symbol index with background refresh.
//!
//! Provides instant symbol lookup across the codebase.

#![allow(dead_code)]

use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A single indexed symbol.
#[derive(Debug, Clone)]
pub struct IndexedSymbol {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub context: String,
}

/// Persistent code index backed by SQLite.
pub struct CodeIndex {
    db: Arc<Mutex<rusqlite::Connection>>,
    root: String,
    last_refresh: Arc<Mutex<u64>>,
}

impl CodeIndex {
    /// Open or create the code index at the given database path.
    pub fn open(db_path: &str, root: &str) -> Result<Self> {
        let conn = rusqlite::Connection::open(db_path)
            .with_context(|| format!("Failed to open code index DB: {}", db_path))?;

        // Cap SQLite's page cache (~2 MB) so repeated full-table rewrites
        // don't pin the whole index in RAM.
        conn.pragma_update(None, "cache_size", -2000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS symbols (
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                file TEXT NOT NULL,
                line INTEGER NOT NULL,
                context TEXT
            )",
            [],
        )?;

        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name)",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file)",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT
            )",
            [],
        )?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Ok(Self {
            db: Arc::new(Mutex::new(conn)),
            root: root.to_string(),
            last_refresh: Arc::new(Mutex::new(now)),
        })
    }

    /// Build the index from scratch by scanning the repo.
    /// Skips the scan+rewrite entirely when the tree fingerprint is unchanged.
    pub fn rebuild(&self) -> Result<usize> {
        let root_path = std::path::Path::new(&self.root);
        if !crate::repo_map::looks_like_project_root(root_path) {
            tracing::info!(
                "Code index: '{}' is not a project root — skipping rebuild",
                self.root
            );
            return Ok(0);
        }

        let map = crate::repo_map::build_repo_map(&self.root)?;

        let mut conn = self.db.lock().unwrap();

        let stored_fingerprint: u64 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'fingerprint'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if stored_fingerprint == map.fingerprint {
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
                .unwrap_or(0);
            tracing::debug!(
                "Code index unchanged ({} symbols) — skipping rewrite",
                count
            );
            return Ok(count as usize);
        }

        let tx = conn.transaction()?;
        tx.execute("DELETE FROM symbols", [])?;

        for sym in &map.symbols {
            tx.execute(
                "INSERT INTO symbols (name, kind, file, line, context)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    &sym.name,
                    &sym.kind.to_string(),
                    &sym.file,
                    sym.line as i64,
                    &sym.context
                ],
            )?;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_refresh', ?1)",
            [now.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('symbol_count', ?1)",
            [map.symbols.len().to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('fingerprint', ?1)",
            [map.fingerprint.to_string()],
        )?;

        tx.commit()?;
        drop(conn);

        *self
            .last_refresh
            .lock()
            .expect("CodeIndex last_refresh mutex poisoned") = now;

        Ok(map.symbols.len())
    }

    /// Search symbols by name (partial match).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<IndexedSymbol>> {
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{}%", escaped);
        let conn = self.db.lock().expect("CodeIndex db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT name, kind, file, line, context FROM symbols
             WHERE name LIKE ?1 ESCAPE '\\'
             ORDER BY name
             LIMIT ?2",
        )?;

        let rows = stmt.query_map(rusqlite::params![pattern, limit as i64], |row| {
            Ok(IndexedSymbol {
                name: row.get(0)?,
                kind: row.get(1)?,
                file: row.get(2)?,
                line: row.get::<_, i64>(3)? as usize,
                context: row.get(4)?,
            })
        })?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Get all symbols in a file.
    pub fn symbols_in_file(&self, file: &str) -> Result<Vec<IndexedSymbol>> {
        let conn = self.db.lock().expect("CodeIndex db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT name, kind, file, line, context FROM symbols
             WHERE file = ?1
             ORDER BY line",
        )?;

        let rows = stmt.query_map([file], |row| {
            Ok(IndexedSymbol {
                name: row.get(0)?,
                kind: row.get(1)?,
                file: row.get(2)?,
                line: row.get::<_, i64>(3)? as usize,
                context: row.get(4)?,
            })
        })?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }

    /// Get index statistics.
    pub fn stats(&self) -> Result<(usize, u64)> {
        let conn = self.db.lock().expect("CodeIndex db mutex poisoned");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
            .unwrap_or(0);
        let last_refresh = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'last_refresh'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default()
            .parse::<u64>()
            .unwrap_or(0);
        Ok((count as usize, last_refresh))
    }

    /// Spawn a background thread that refreshes the index every `interval`.
    /// Stops after a reasonable number of iterations to avoid wasting resources.
    pub fn spawn_background_refresh(self: &Arc<Self>, interval: Duration) {
        let this = Arc::clone(self);
        std::thread::spawn(move || {
            // Skip first refresh — the DB is likely empty from open(), and the first
            // rebuild can be expensive on large repos. Let the user settle in first.
            std::thread::sleep(interval);
            const MAX_REFRESHES: u32 = 12; // ~1 hour at 5-min intervals
            let mut count = 0;
            while count < MAX_REFRESHES {
                std::thread::sleep(interval);
                if let Err(e) = this.rebuild() {
                    tracing::warn!("Background code index refresh failed: {}", e);
                } else {
                    tracing::info!("Background code index refreshed");
                }
                count += 1;
            }
            tracing::info!(
                "Background code index refresh stopped after {} cycles",
                count
            );
        });
    }
}

/// Format search results for display.
pub fn format_search_results(query: &str, results: &[IndexedSymbol]) -> String {
    if results.is_empty() {
        return format!("🔍 No symbols found matching '{}'", query);
    }

    let mut lines = vec![
        format!("🔍 Symbol Search: '{}' ({} results)", query, results.len()),
        "─".repeat(60),
    ];

    for sym in results {
        lines.push(format!(
            "  {:10} {:25} → {}:{}",
            sym.kind, sym.name, sym.file, sym.line
        ));
        if !sym.context.is_empty() {
            lines.push(format!("             {}", sym.context));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            "/tmp/openshield_code_index_test_{}_{}.db",
            std::process::id(),
            id
        )
    }

    #[test]
    fn test_code_index_lifecycle() {
        let db_path = temp_db();
        let _ = std::fs::remove_file(&db_path);

        // Create a temp project dir so we're not scanning the real project root
        let proj_dir = db_path.replace(".db", "_proj").to_string();
        let _ = std::fs::remove_dir_all(&proj_dir);
        std::fs::create_dir_all(format!("{}/src", proj_dir)).unwrap();
        std::fs::write(format!("{}/src/main.rs", proj_dir), "fn main() {}\n").unwrap();
        std::fs::write(
            format!("{}/Cargo.toml", proj_dir),
            "[package]\nname = \"t\"\n",
        )
        .unwrap();

        let index = CodeIndex::open(&db_path, &proj_dir).unwrap();
        let count = index.rebuild().unwrap();
        assert!(count > 0);

        let results = index.search("main", 10).unwrap();
        assert!(!results.is_empty());

        let (stats_count, _) = index.stats().unwrap();
        assert_eq!(stats_count, count);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn test_search_treats_like_wildcards_and_escape_as_literals() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("index.db");
        let index = CodeIndex::open(db_path.to_str().unwrap(), "").unwrap();
        {
            let conn = index.db.lock().unwrap();
            for name in ["alpha_beta", "alphaXbeta", "100%_done", "alpha\\beta"] {
                conn.execute(
                    "INSERT INTO symbols (name, kind, file, line, context) VALUES (?1, 'function', 'main.rs', 1, '')",
                    [name],
                )
                .unwrap();
            }
        }

        let names = |query: &str| {
            index
                .search(query, 10)
                .unwrap()
                .into_iter()
                .map(|symbol| symbol.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("alpha_beta"), ["alpha_beta"]);
        assert_eq!(names("_"), ["100%_done", "alpha_beta"]);
        assert_eq!(names("%"), ["100%_done"]);
        assert_eq!(names("\\"), ["alpha\\beta"]);
    }

    #[test]
    fn test_rebuild_skips_unchanged_tree_and_non_project_roots() {
        let db_path = temp_db();
        let _ = std::fs::remove_file(&db_path);
        let proj_dir = db_path.replace(".db", "_proj").to_string();
        let _ = std::fs::remove_dir_all(&proj_dir);
        std::fs::create_dir_all(format!("{}/src", proj_dir)).unwrap();
        std::fs::write(format!("{}/src/main.rs", proj_dir), "fn main() {}\n").unwrap();
        std::fs::write(
            format!("{}/Cargo.toml", proj_dir),
            "[package]\nname = \"t\"\n",
        )
        .unwrap();

        let index = CodeIndex::open(&db_path, &proj_dir).unwrap();
        let count = index.rebuild().unwrap();
        assert!(count > 0);

        // Wipe the table: a fingerprint-honoring rebuild must NOT repopulate it.
        {
            let conn = index.db.lock().unwrap();
            conn.execute("DELETE FROM symbols", []).unwrap();
        }
        assert_eq!(
            index.rebuild().unwrap(),
            0,
            "unchanged fingerprint must skip the DELETE+INSERT rewrite"
        );

        // A directory with no project markers must not be scanned at all.
        let plain_dir = db_path.replace(".db", "_plain").to_string();
        let _ = std::fs::remove_dir_all(&plain_dir);
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::write(format!("{}/notes.rs", plain_dir), "fn notes() {}\n").unwrap();
        let plain_db = temp_db();
        let _ = std::fs::remove_file(&plain_db);
        let plain_index = CodeIndex::open(&plain_db, &plain_dir).unwrap();
        assert_eq!(plain_index.rebuild().unwrap(), 0);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&plain_db);
        let _ = std::fs::remove_dir_all(&proj_dir);
        let _ = std::fs::remove_dir_all(&plain_dir);
    }
}
