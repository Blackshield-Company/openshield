use super::Tool;
use anyhow::{Context, Result};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type BackupPair = (PathBuf, PathBuf);
type BackupStore = Arc<Mutex<Option<BackupPair>>>;

static LAST_BACKUP: std::sync::OnceLock<BackupStore> = std::sync::OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_BACKUP_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn get_backup_store() -> BackupStore {
    LAST_BACKUP
        .get_or_init(|| Arc::new(Mutex::new(None)))
        .clone()
}

fn backup_root() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(root) = TEST_BACKUP_ROOT.with(|root| root.borrow().clone()) {
        return Ok(root);
    }
    crate::paths::data_dir()
        .map(|dir| dir.join("edit-backups").join("v1"))
        .context("No OpenShield data directory is available for edit backups")
}

fn backup_before_edit(path: &Path) -> Result<PathBuf> {
    backup_before_edit_in(path, &backup_root()?, &get_backup_store())
}

fn backup_before_edit_in(path: &Path, root: &Path, store: &BackupStore) -> Result<PathBuf> {
    let original = fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve {} for backup", path.display()))?;
    let key = blake3::hash(original.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let directory = root.join(key);
    fs::create_dir_all(&directory).with_context(|| {
        format!(
            "Failed to create edit backup directory {}",
            directory.display()
        )
    })?;
    let id = uuid::Uuid::new_v4();
    let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let backup_path = directory.join(format!("{timestamp}-{id}.snapshot"));
    let temporary_path = directory.join(format!(".{id}.tmp"));
    fs::copy(&original, &temporary_path)
        .with_context(|| format!("Failed to create backup of {}", path.display()))?;
    if let Err(error) = fs::rename(&temporary_path, &backup_path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("Failed to finalize edit backup {}", backup_path.display()));
    }
    *store.lock().unwrap() = Some((original, backup_path.clone()));
    Ok(backup_path)
}

pub fn undo_last_edit() -> Result<String> {
    undo_last_edit_from(&get_backup_store())
}

fn undo_last_edit_from(store: &BackupStore) -> Result<String> {
    let mut guard = store.lock().unwrap();
    let Some((original, backup)) = guard.as_ref() else {
        return Ok("Nothing to undo".to_string());
    };
    fs::copy(backup, original)
        .with_context(|| format!("Failed to restore backup to {}", original.display()))?;
    let _ = fs::remove_file(backup);
    let (original, _) = guard.take().expect("backup was present");
    Ok(format!("Undo successful: restored {}", original.display()))
}

fn normalized_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn replacement_miss(path: &str, content: &str, old: &str, kind: &str) -> String {
    let mut message = format!(
        "{kind} not found in {path}. Exact text, whitespace, and newlines are required; no edit was made."
    );
    let old_lines = normalized_lines(old);
    let content_lines = normalized_lines(content);
    let raw_lines: Vec<&str> = content.lines().collect();
    let mut candidate = None;
    let mut whitespace_only = false;
    if !old_lines.is_empty() && old_lines.iter().any(|line| !line.is_empty()) {
        for start in 0..=content_lines.len().saturating_sub(old_lines.len()) {
            if content_lines.get(start..start + old_lines.len()) == Some(old_lines.as_slice()) {
                candidate = Some(start);
                whitespace_only = true;
                break;
            }
        }
        if candidate.is_none()
            && let Some(token) = old
                .split_whitespace()
                .filter(|token| token.len() >= 3)
                .max_by_key(|token| token.len())
        {
            candidate = raw_lines.iter().position(|line| line.contains(token));
        }
    }
    if let Some(start) = candidate {
        let context_start = start.saturating_sub(1);
        let context_end = (start + old_lines.len().max(1) + 1).min(raw_lines.len());
        if whitespace_only {
            message.push_str(" The numbered lines differ only in whitespace:");
        } else {
            message.push_str(" Closest numbered context:");
        }
        for (index, line) in raw_lines
            .iter()
            .enumerate()
            .take(context_end)
            .skip(context_start)
        {
            message.push_str(&format!("\n{:6} | {}", index + 1, line));
        }
        message.push_str(&format!(
            "\nRetry with exact old_string; inspect with: fs cat {path} {context_start} {}",
            context_end - context_start
        ));
    } else {
        message.push_str(&format!(
            " Inspect a narrow numbered range with: fs cat {path} 0 {}",
            super::fs::DEFAULT_READ_LIMIT
        ));
    }
    message
}

fn replacement_match_error(path: &str, content: &str, old: &str, kind: &str) -> Option<String> {
    if old.is_empty() {
        return Some("old_string must not be empty; no edit was made.".to_string());
    }
    let mut matches = content.match_indices(old);
    let Some((first, _)) = matches.next() else {
        return Some(replacement_miss(path, content, old, kind));
    };
    let count = 1 + matches.count();
    if count > 1 {
        let line = content[..first].lines().count() + 1;
        return Some(format!(
            "{kind} matched {count} locations in {path} (first at line {line}); include more surrounding context so old_string is unique. No edit was made."
        ));
    }
    None
}

pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit files with exact replacements or patches. Use fs for numbered file reads."
    }

    fn execute(&self, args: &str) -> Result<String> {
        if args.trim_start().starts_with('{') {
            return Ok("Invalid edit arguments: provide operation and file; write requires new_string, while replace/patch require old_string and new_string. Use fs for reads.".to_string());
        }
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.len() < 2 {
            return Ok(self.usage());
        }

        let cmd = parts[0];
        let rest = parts[1];

        match cmd {
            "read" => self.read_file(rest),
            "write" => self.write_file(rest),
            "replace" => self.replace_in_file(rest),
            "patch" => self.apply_patch(rest),
            "diff" => self.apply_unified_diff(rest),
            "rewrite" => self.rewrite_file(rest),
            "lines" => self.replace_lines(rest),
            _ => Ok(format!("Unknown edit command: {}\n{}", cmd, self.usage())),
        }
    }
}

impl EditTool {
    fn read_file(&self, args: &str) -> Result<String> {
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let Some(path) = tokens.first() else {
            return Ok("Usage: edit read <path> [offset] [limit]".to_string());
        };
        let offset = tokens
            .get(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let limit = tokens
            .get(2)
            .and_then(|value| value.parse().ok())
            .unwrap_or(super::fs::DEFAULT_READ_LIMIT);
        super::fs::read_file_window(path, offset, limit)
    }

    fn write_file(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.len() < 2 {
            return Ok("Usage: edit write <path> <content>".to_string());
        }

        let path = parts[0];
        let content = parts[1];

        // Create parent dirs if needed
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory for {}", path))?;
        }

        // Backup existing file before overwriting
        if Path::new(path).exists() {
            backup_before_edit(Path::new(path))?;
        }

        fs::write(path, content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Written {} bytes to {}", content.len(), path))
    }

    fn replace_in_file(&self, args: &str) -> Result<String> {
        // Format: edit replace <path> <old_string> <new_string>
        // We use a delimiter approach: path, then old|||new
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit replace <path>{}<old_string>{}<new_string>",
                delimiter, delimiter
            ));
        }

        let path_part = parts[0];
        let path_parts: Vec<&str> = path_part.splitn(2, ' ').collect();
        if path_parts.len() < 2 {
            return Ok("Usage: edit replace <path> <old_string> ||| <new_string>".to_string());
        }

        let path = path_parts[0];
        let old_str = path_parts[1];
        let new_str = parts[1];

        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;

        if let Some(error) = replacement_match_error(path, &content, old_str, "String") {
            return Ok(error);
        }

        backup_before_edit(Path::new(path))?;

        let new_content = content.replacen(old_str, new_str, 1);
        fs::write(path, new_content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Replaced in {}", path))
    }

    fn apply_patch(&self, args: &str) -> Result<String> {
        // Format: edit patch <path> <old_lines> ||| <new_lines>
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit patch <path>{}<old_lines>{}<new_lines>",
                delimiter, delimiter
            ));
        }

        let path_part = parts[0];
        let path_parts: Vec<&str> = path_part.splitn(2, ' ').collect();
        if path_parts.len() < 2 {
            return Ok("Usage: edit patch <path> <old_lines> ||| <new_lines>".to_string());
        }

        let path = path_parts[0];
        let old_lines = path_parts[1];
        let new_lines = parts[1];

        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;

        if let Some(error) = replacement_match_error(path, &content, old_lines, "Patch context") {
            return Ok(error);
        }

        backup_before_edit(Path::new(path))?;

        let new_content = content.replacen(old_lines, new_lines, 1);
        fs::write(path, new_content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Patched {}", path))
    }

    /// Apply a unified diff (git diff format) to a file.
    ///
    /// Format: edit diff `<path>`
    /// --- `<content with unified diff markers>`
    ///
    /// The diff must be a unified diff with @@ -start,count +start,count @@ headers.
    fn apply_unified_diff(&self, args: &str) -> Result<String> {
        // First line is path, rest is the diff content
        let mut lines = args.lines();
        let path = lines.next().unwrap_or("").trim();
        if path.is_empty() {
            return Ok("Usage: edit diff <path>\n<unified diff content>".to_string());
        }

        let diff_content: String = lines.collect::<Vec<_>>().join("\n");
        if diff_content.trim().is_empty() {
            return Ok("No diff content provided.".to_string());
        }

        let file_content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;

        let file_lines: Vec<&str> = file_content.lines().collect();
        let mut result_lines: Vec<String> = file_lines.iter().map(|s| s.to_string()).collect();

        // Parse unified diff hunks: @@ -start,count +start,count @@
        let hunk_re = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap();

        let diff_lines: Vec<&str> = diff_content.lines().collect();
        let mut i = 0;
        let mut hunk_count = 0;

        // We process hunks in reverse order so line numbers stay valid
        let mut hunks: Vec<(usize, usize, Vec<&str>)> = Vec::new();

        while i < diff_lines.len() {
            let line = diff_lines[i];
            if let Some(cap) = hunk_re.captures(line) {
                let old_start: usize = cap[1].parse().unwrap_or(1);
                let _old_count: usize = cap
                    .get(2)
                    .map(|m| m.as_str().parse().unwrap_or(0))
                    .unwrap_or(0);
                let new_start: usize = cap[3].parse().unwrap_or(1);
                let _new_count: usize = cap
                    .get(4)
                    .map(|m| m.as_str().parse().unwrap_or(0))
                    .unwrap_or(0);

                // Collect hunk body lines
                let mut hunk_body: Vec<&str> = Vec::new();
                i += 1;
                while i < diff_lines.len() && !diff_lines[i].starts_with("@@") {
                    hunk_body.push(diff_lines[i]);
                    i += 1;
                }

                hunks.push((old_start, new_start, hunk_body));
                hunk_count += 1;
            } else {
                i += 1;
            }
        }

        if hunk_count == 0 {
            return Ok(
                "No valid diff hunks found. Expected @@ -start,count +start,count @@ headers."
                    .to_string(),
            );
        }

        // Process hunks in reverse order (by old_start descending) so line numbers don't shift
        hunks.sort_by_key(|b| std::cmp::Reverse(b.0));

        for (old_start, _new_start, hunk_body) in hunks {
            let start_idx = old_start.saturating_sub(1); // 1-based to 0-based
            let mut offset: isize = 0;

            for hunk_line in &hunk_body {
                let idx = (start_idx as isize + offset) as usize;
                if hunk_line.starts_with('-') {
                    // Remove line at current position
                    if idx < result_lines.len() {
                        result_lines.remove(idx);
                    }
                    // offset stays same since we removed current line
                } else if let Some(rest) = hunk_line.strip_prefix('+') {
                    // Insert after current position
                    result_lines.insert(idx, rest.to_string());
                    offset += 1; // we added a line, so advance
                } else if hunk_line.starts_with(' ') {
                    // Context line — just advance
                    offset += 1;
                }
            }
        }

        backup_before_edit(Path::new(path))?;

        let new_content = result_lines.join("\n");
        fs::write(path, new_content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Applied diff to {} ({} hunks)", path, hunk_count))
    }

    /// Rewrite an entire file with new content.
    ///
    /// Format: edit rewrite <path>
    /// ---
    /// <new content>
    fn rewrite_file(&self, args: &str) -> Result<String> {
        // First line is path, rest is content
        let mut lines = args.lines();
        let path = lines.next().unwrap_or("").trim();
        if path.is_empty() {
            return Ok("Usage: edit rewrite <path>\n<new content>".to_string());
        }

        let content: String = lines.collect::<Vec<_>>().join("\n");

        // Create parent dirs if needed
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory for {}", path))?;
        }

        // Backup existing file
        if Path::new(path).exists() {
            backup_before_edit(Path::new(path))?;
        }

        fs::write(path, &content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!(
            "Rewrote {} ({} bytes, {} lines)",
            path,
            content.len(),
            content.lines().count()
        ))
    }

    /// Replace a range of lines by line numbers.
    ///
    /// Format: edit lines `<path>` `<start>-<end>` ||| `<new_lines>`
    /// Replaces lines start through end (1-based, inclusive) with new_lines.
    fn replace_lines(&self, args: &str) -> Result<String> {
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit lines <path> <start>-<end>{}<new_lines>",
                delimiter
            ));
        }

        let path_range = parts[0].trim();
        let new_lines = parts[1];

        // Parse path and range
        let space_idx = path_range.rfind(' ').unwrap_or(0);
        let path = &path_range[..space_idx].trim();
        let range_str = &path_range[space_idx..].trim();

        if path.is_empty() || range_str.is_empty() {
            return Ok("Usage: edit lines <path> <start>-<end> ||| <new_lines>".to_string());
        }

        let range_parts: Vec<&str> = range_str.split('-').collect();
        if range_parts.len() != 2 {
            return Ok("Range must be <start>-<end> (e.g., 5-10)".to_string());
        }

        let start: usize = range_parts[0].parse().unwrap_or(0);
        let end: usize = range_parts[1].parse().unwrap_or(0);

        if start == 0 || end == 0 || start > end {
            return Ok("Invalid line range. Must be 1-based and start <= end.".to_string());
        }

        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;
        let mut file_lines: Vec<&str> = content.lines().collect();

        let start_idx = start.saturating_sub(1);
        let end_idx = end.saturating_sub(1);

        if start_idx >= file_lines.len() {
            return Ok(format!(
                "Start line {} is beyond file length ({} lines)",
                start,
                file_lines.len()
            ));
        }

        backup_before_edit(Path::new(path))?;

        // Replace the range
        let new_lines_vec: Vec<&str> = new_lines.lines().collect();
        file_lines.splice(start_idx..=end_idx.min(file_lines.len() - 1), new_lines_vec);

        let new_content = file_lines.join("\n");
        fs::write(path, new_content).with_context(|| format!("Failed to write {}", path))?;

        Ok(format!(
            "Replaced lines {}-{} in {} (now {} lines)",
            start,
            end,
            path,
            file_lines.len()
        ))
    }

    fn usage(&self) -> String {
        "Edit tool usage:\n\
         edit read <path> [offset] [limit]             - Legacy numbered read; prefer fs\n\
         edit write <path> <content>                   - Write file (creates dirs)\n\
         edit replace <path> <old> ||| <new>           - Replace first occurrence\n\
         edit patch <path> <old> ||| <new>             - Multi-line patch\n\
         edit diff <path>\n<unified diff>             - Apply unified diff\n\
         edit rewrite <path>\n<new content>            - Rewrite entire file\n\
         edit lines <path> <start>-<end> ||| <new>     - Replace line range"
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = format!("/tmp/openshield_edit_test_{}_{}", std::process::id(), count);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TEST_BACKUP_ROOT.with(|root| {
            *root.borrow_mut() = Some(PathBuf::from(&dir).join("state"));
        });
        dir
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
    }

    fn snapshot_files(root: &Path) -> Vec<PathBuf> {
        if !root.exists() {
            return Vec::new();
        }
        walkdir::WalkDir::new(root)
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "snapshot"))
            .collect()
    }

    #[test]
    fn test_read_file() {
        let dir = temp_dir();
        let path = format!("{}/test_read.txt", dir);
        fs::write(&path, "line1\nline2\nline3").unwrap();

        let tool = EditTool;
        let result = tool.execute(&format!("read {}", path)).unwrap();

        assert!(result.contains("line1"));
        assert!(result.contains("line2"));
        assert!(result.contains("line3"));
        cleanup(&dir);
    }

    #[test]
    fn replace_miss_returns_numbered_whitespace_context_without_editing() {
        let dir = temp_dir();
        let path = format!("{}/test_replace_context.txt", dir);
        let original = "fn main() {\n    println!(\"x\");\n}";
        fs::write(&path, original).unwrap();
        let old = "fn main() {\n  println!(\"x\");\n}";

        let result = EditTool
            .execute(&format!("replace {path} {old} ||| fn main() {{}}\n"))
            .unwrap();
        assert!(result.contains("differ only in whitespace"), "{result}");
        assert!(result.contains("2 |     println!"), "{result}");
        assert!(result.contains("fs cat"), "{result}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(snapshot_files(&Path::new(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn ambiguous_replace_requires_unique_context_without_editing() {
        let dir = temp_dir();
        let path = format!("{}/test_ambiguous_replace.txt", dir);
        let original = "let value = 1;\nlet value = 1;";
        fs::write(&path, original).unwrap();

        let result = EditTool
            .execute(&format!("replace {path} let value = 1; ||| let value = 2;"))
            .unwrap();
        assert!(result.contains("matched 2 locations"), "{result}");
        assert!(result.contains("unique"), "{result}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(snapshot_files(&Path::new(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn test_write_file() {
        let dir = temp_dir();
        let path = format!("{}/test_write.txt", dir);

        let tool = EditTool;
        let result = tool
            .execute(&format!("write {} Hello World", path))
            .unwrap();

        assert!(result.contains("Written"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "Hello World");
        assert!(snapshot_files(&PathBuf::from(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn test_write_existing_file_backs_up_outside_worktree() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        fs::write(&path, "before").unwrap();

        let tool = EditTool;
        tool.execute(&format!("write {} after", path.display()))
            .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
        assert!(!path.with_extension("openshield_backup").exists());
        let snapshots = snapshot_files(&state);
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots[0].starts_with(&state));
        assert!(!snapshots[0].starts_with(&work));
        assert_eq!(fs::read_to_string(&snapshots[0]).unwrap(), "before");
        cleanup(&dir);
    }

    #[test]
    fn test_write_file_creates_dirs() {
        let dir = temp_dir();
        let path = format!("{}/subdir/nested/test.txt", dir);

        let tool = EditTool;
        let result = tool.execute(&format!("write {} content", path)).unwrap();

        assert!(result.contains("Written"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("content"));
        cleanup(&dir);
    }

    #[test]
    fn test_replace_in_file() {
        let dir = temp_dir();
        let path = format!("{}/test_replace.txt", dir);
        fs::write(&path, "Hello old world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("replace {} old ||| new", path))
            .unwrap();

        assert!(result.contains("Replaced"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "Hello new world");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_string_not_found() {
        let dir = temp_dir();
        let path = format!("{}/test_replace_notfound.txt", dir);
        fs::write(&path, "Hello world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("replace {} nonexistent ||| new", path))
            .unwrap();

        assert!(result.contains("not found"));
        cleanup(&dir);
    }

    #[test]
    fn test_patch_file() {
        let dir = temp_dir();
        let path = format!("{}/test_patch.txt", dir);
        fs::write(&path, "line1\nline2\nline3").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!(
                "patch {} line2\nline3 ||| line2_new\nline3_new",
                path
            ))
            .unwrap();

        assert!(result.contains("Patched"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("line2_new"));
        cleanup(&dir);
    }

    #[test]
    fn test_patch_context_not_found() {
        let dir = temp_dir();
        let path = format!("{}/test_patch_notfound.txt", dir);
        fs::write(&path, "Hello world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("patch {} nonexistent ||| new", path))
            .unwrap();

        assert!(result.contains("not found"));
        cleanup(&dir);
    }

    #[test]
    fn test_unknown_command() {
        let tool = EditTool;
        let result = tool.execute("unknown something").unwrap();
        assert!(result.contains("Unknown edit command"));
    }

    #[test]
    fn test_empty_args() {
        let tool = EditTool;
        let result = tool.execute("").unwrap();
        assert!(result.contains("Edit tool usage"));
    }

    #[test]
    fn test_rewrite_file() {
        let dir = temp_dir();
        let path = format!("{}/test_rewrite.txt", dir);
        fs::write(&path, "old content").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("rewrite {}\nnew line 1\nnew line 2", path))
            .unwrap();

        assert!(result.contains("Rewrote"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("new line 1"));
        assert!(content.contains("new line 2"));
        assert!(!content.contains("old content"));
        cleanup(&dir);
    }

    #[test]
    fn test_rewrite_file_creates_new() {
        let dir = temp_dir();
        let path = format!("{}/new_file.txt", dir);

        let tool = EditTool;
        let result = tool
            .execute(&format!("rewrite {}\nbrand new content", path))
            .unwrap();

        assert!(result.contains("Rewrote"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "brand new content");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_lines() {
        let dir = temp_dir();
        let path = format!("{}/test_lines.txt", dir);
        fs::write(&path, "line1\nline2\nline3\nline4\nline5").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("lines {} 2-4 ||| new2\nnew3\nnew4", path))
            .unwrap();

        assert!(result.contains("Replaced lines 2-4"));
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines[0], "line1");
        assert_eq!(lines[1], "new2");
        assert_eq!(lines[2], "new3");
        assert_eq!(lines[3], "new4");
        assert_eq!(lines[4], "line5");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_lines_invalid_range() {
        let dir = temp_dir();
        let path = format!("{}/test_lines_invalid.txt", dir);
        fs::write(&path, "line1\nline2").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("lines {} 5-10 ||| new", path))
            .unwrap();

        assert!(result.contains("beyond file length"));
        cleanup(&dir);
    }

    #[test]
    fn test_apply_unified_diff() {
        let dir = temp_dir();
        let path = format!("{}/test_diff.txt", dir);
        fs::write(&path, "line1\nline2\nline3\nline4\nline5").unwrap();

        let diff = format!(
            "{}\n@@ -2,3 +2,3 @@\n-line2\n+line2_modified\n line3\n-line4\n+line4_modified",
            path
        );

        let tool = EditTool;
        let result = tool.execute(&format!("diff {}", diff)).unwrap();

        assert!(result.contains("Applied diff"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("line2_modified"));
        assert!(content.contains("line4_modified"));
        assert!(content.contains("line1"));
        assert!(content.contains("line3"));
        assert!(content.contains("line5"));
        cleanup(&dir);
    }

    #[test]
    fn test_apply_unified_diff_no_hunks() {
        let dir = temp_dir();
        let path = format!("{}/test_diff_nohunks.txt", dir);
        fs::write(&path, "some content").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("diff {}\nnot a valid diff", path))
            .unwrap();

        assert!(result.contains("No valid diff hunks"));
        cleanup(&dir);
    }

    #[test]
    fn test_external_backup_undo_round_trip() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        fs::write(&path, "original").unwrap();
        let store = Arc::new(Mutex::new(None));

        let backup = backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), "original");
        let resolved = fs::canonicalize(&path).unwrap();
        assert_eq!(
            undo_last_edit_from(&store).unwrap(),
            format!("Undo successful: restored {}", resolved.display())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert!(!backup.exists());
        assert_eq!(undo_last_edit_from(&store).unwrap(), "Nothing to undo");
        cleanup(&dir);
    }

    #[test]
    fn test_backup_keys_are_unique_across_projects_and_edits() {
        let dir = temp_dir();
        let state = PathBuf::from(&dir).join("state");
        let first_project = PathBuf::from(&dir).join("first");
        let second_project = PathBuf::from(&dir).join("second");
        fs::create_dir_all(&first_project).unwrap();
        fs::create_dir_all(&second_project).unwrap();
        let first_path = first_project.join("main.rs");
        let second_path = second_project.join("main.rs");
        fs::write(&first_path, "first-0").unwrap();
        fs::write(&second_path, "second-0").unwrap();
        let store = Arc::new(Mutex::new(None));

        let first = backup_before_edit_in(&first_path, &state, &store).unwrap();
        fs::write(&first_path, "first-1").unwrap();
        let latest = backup_before_edit_in(&first_path, &state, &store).unwrap();
        let other = backup_before_edit_in(&second_path, &state, &store).unwrap();

        assert_ne!(first, latest);
        assert_ne!(first.parent(), other.parent());
        assert_eq!(snapshot_files(&state).len(), 3);
        cleanup(&dir);
    }

    #[test]
    fn test_legacy_in_tree_backup_is_ignored() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        let legacy = path.with_extension("openshield_backup");
        fs::write(&path, "immediate-before").unwrap();
        fs::write(&legacy, "legacy-wrong").unwrap();
        let store = Arc::new(Mutex::new(None));

        backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        undo_last_edit_from(&store).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "immediate-before");
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "legacy-wrong");
        cleanup(&dir);
    }

    #[test]
    fn test_restore_failure_keeps_undo_available() {
        let dir = temp_dir();
        let path = PathBuf::from(&dir).join("work.rs");
        let state = PathBuf::from(&dir).join("state");
        fs::write(&path, "original").unwrap();
        let store = Arc::new(Mutex::new(None));
        let backup = backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        fs::remove_file(&backup).unwrap();

        assert!(undo_last_edit_from(&store).is_err());
        assert!(store.lock().unwrap().is_some());
        fs::write(&backup, "original").unwrap();
        undo_last_edit_from(&store).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        cleanup(&dir);
    }

    #[test]
    fn test_backup_failure_does_not_modify_source() {
        let dir = temp_dir();
        let path = PathBuf::from(&dir).join("main.rs");
        let invalid_root = PathBuf::from(&dir).join("not-a-directory");
        fs::write(&path, "original").unwrap();
        fs::write(&invalid_root, "file").unwrap();
        TEST_BACKUP_ROOT.with(|root| {
            *root.borrow_mut() = Some(invalid_root);
        });

        let result = EditTool.execute(&format!("write {} modified", path.display()));

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        cleanup(&dir);
    }
}
