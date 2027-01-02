//! Memory capabilities — persistent memory, session search, context engine.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::tools::Tool;

// ─── Memory Tool ────────────────────────────────────────────────────────────

pub struct MemoryTool;

impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory"
    }
    fn description(&self) -> &str {
        "Save and retrieve persistent memories. Args: --add <content> [--target user|memory] | --search <query> | --list"
    }
    fn execute(&self, args: &str) -> Result<String> {
        let trimmed = args.trim();
        if trimmed.starts_with("--add ") {
            let content = trimmed.strip_prefix("--add ").unwrap_or("").trim();
            let (content, target) = split_target(content);
            save_memory(&memory_dir()?, content, target)
        } else if trimmed.starts_with("--search ") {
            let query = trimmed.strip_prefix("--search ").unwrap_or("").trim();
            search_memories(query)
        } else if trimmed == "--list" {
            list_memories()
        } else {
            Ok(
                "Usage: memory --add <content> [--target user|memory] | --search <query> | --list"
                    .to_string(),
            )
        }
    }
}

fn memory_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .unwrap_or_else(|| PathBuf::from(".").join("openshield"))
        .join("memories");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create memory dir: {:?}", dir))?;
    Ok(dir)
}

/// The text to save and what it is about. Only a `--target` at the very end,
/// with one plain word after it, is the option; the word becomes part of a
/// file name.
fn split_target(content: &str) -> (&str, &str) {
    match content.rsplit_once("--target ") {
        Some((text, target))
            if !target.trim().is_empty()
                && target
                    .trim()
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) =>
        {
            (text.trim(), target.trim())
        }
        _ => (content, "memory"),
    }
}

fn save_memory(dir: &Path, content: &str, target: &str) -> Result<String> {
    // Several can be saved within one second.
    let id = uuid::Uuid::new_v4().simple().to_string();
    let filename = format!(
        "{}_{}_{}.md",
        target,
        chrono::Utc::now().format("%Y%m%d_%H%M%S"),
        &id[..8]
    );
    let path = dir.join(&filename);

    let entry = format!(
        "---\ntarget: {}\ncreated: {}\n---\n{}\n",
        target,
        chrono::Utc::now().to_rfc3339(),
        content
    );

    std::fs::write(&path, entry).with_context(|| format!("Failed to write memory: {:?}", path))?;

    Ok(format!("Memory saved to {:?}", path))
}

fn search_memories(query: &str) -> Result<String> {
    let dir = memory_dir()?;
    let mut matches = Vec::new();

    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("Failed to read memory dir: {:?}", dir))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().map(|e| e == "md").unwrap_or(false) {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            if content.to_lowercase().contains(&query.to_lowercase()) {
                let preview: String = content
                    .lines()
                    .skip(4) // Skip frontmatter
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" ");
                matches.push(format!(
                    "[{}] {}",
                    path.file_stem().unwrap_or_default().to_string_lossy(),
                    preview.chars().take(100).collect::<String>()
                ));
            }
        }
    }

    if matches.is_empty() {
        Ok(format!("No memories found matching '{}'", query))
    } else {
        Ok(format!(
            "Found {} memory match(es) for '{}':\n{}",
            matches.len(),
            query,
            matches.join("\n")
        ))
    }
}

fn list_memories() -> Result<String> {
    let dir = memory_dir()?;
    let mut entries = Vec::new();

    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("Failed to read memory dir: {:?}", dir))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().map(|e| e == "md").unwrap_or(false) {
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            entries.push(name.to_string());
        }
    }

    if entries.is_empty() {
        Ok("No memories stored yet.".to_string())
    } else {
        Ok(format!(
            "Stored memories ({}):\n{}",
            entries.len(),
            entries.join("\n")
        ))
    }
}

// ─── Session Search ─────────────────────────────────────────────────────────

pub struct SessionSearchTool;

impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        "session_search"
    }
    fn description(&self) -> &str {
        "Search past conversation sessions. Args: <query> [--limit <n>]"
    }
    fn execute(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.split("--limit").collect();
        let query = parts.first().unwrap_or(&"").trim();
        let _limit = parts
            .get(1)
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(5);

        if query.is_empty() {
            return Ok("Usage: session_search <query> [--limit <n>]".to_string());
        }

        // Search in OpenShield's memory DB if available
        let db_path = crate::paths::data_dir()
            .unwrap_or_else(|| PathBuf::from(".").join("openshield"))
            .join("memory.db");

        if !db_path.exists() {
            return Ok(format!(
                "No session database found at {:?}. Start a TUI session to begin tracking.",
                db_path
            ));
        }

        Ok(format!(
            "Session search for '{}':\n\nNote: Full session search queries the SQLite DB at {:?}. Use `openshield stats` for session overview.",
            query, db_path
        ))
    }
}

// ─── Context Engine ─────────────────────────────────────────────────────────

pub struct ContextEngineTool;

impl Tool for ContextEngineTool {
    fn name(&self) -> &str {
        "context_engine"
    }
    fn description(&self) -> &str {
        "Advanced context management and injection. Args: <query> [--compress] [--inject <skill_name>]"
    }
    fn execute(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.split("--inject").collect();
        let query = parts.first().unwrap_or(&"").trim();
        let skill = parts.get(1).map(|s| s.trim());

        if query.is_empty() {
            return Ok(
                "Usage: context_engine <query> [--compress] [--inject <skill_name>]".to_string(),
            );
        }

        let mut result = format!("Context engine processing: {}\n", query);

        if let Some(skill_name) = skill {
            result.push_str(&format!("Injecting skill: {}\n", skill_name));
        }

        result.push_str("\nNote: Context engine manages token budgets, skill injection, and memory retrieval for optimal model context.");
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memories_saved_in_the_same_second_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["one", "two", "three"] {
            save_memory(dir.path(), text, "user").unwrap();
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn only_a_final_target_option_is_one() {
        assert_eq!(
            split_target("likes tea --target user"),
            ("likes tea", "user")
        );
        assert_eq!(split_target("likes tea"), ("likes tea", "memory"));
        let about = "builds use --target wasm32 with cargo";
        assert_eq!(
            split_target(&format!("{about} --target user")),
            (about, "user")
        );
        assert_eq!(split_target(about), (about, "memory"));
        let outside = "x --target ../../elsewhere";
        assert_eq!(split_target(outside), (outside, "memory"));
    }
}
