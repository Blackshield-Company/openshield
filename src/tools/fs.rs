use super::Tool;
use anyhow::{Context, Result};
use std::fs;
use std::path::PathBuf;
use walkdir::WalkDir;

pub struct FsTool;

impl Tool for FsTool {
    fn name(&self) -> &str {
        "fs"
    }

    fn description(&self) -> &str {
        "Filesystem reads/writes, listings, and path search. read/cat return numbered lines (250 by default)."
    }

    fn execute(&self, args: &str) -> Result<String> {
        // A path with a space cannot survive the space-separated text form,
        // so such calls arrive as the original JSON and run from its fields.
        if args.trim_start().starts_with('{')
            && let Ok(serde_json::Value::Object(fields)) =
                serde_json::from_str::<serde_json::Value>(args.trim())
            && let Some(result) = execute_fields(&fields)
        {
            return result;
        }
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.len() < 2 {
            return Ok(USAGE.to_string());
        }

        let cmd = parts[0];
        let rest = parts[1];

        match cmd {
            "read" => cmd_read(rest),
            "write" => cmd_write(rest),
            "list" => cmd_list(rest),
            "tree" => cmd_tree(rest),
            "stat" => cmd_stat(rest),
            "glob" => cmd_glob(rest),
            "find" => cmd_find(rest),
            "cat" => cmd_cat(rest),
            _ => Ok(format!("Unknown fs command: {}\n{}", cmd, USAGE)),
        }
    }
}

fn execute_fields(fields: &serde_json::Map<String, serde_json::Value>) -> Option<Result<String>> {
    let text = |key: &str| fields.get(key).and_then(|v| v.as_str());
    let number = |key: &str| {
        fields.get(key).and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
    };
    let path = text("path")?;
    Some(match text("operation")? {
        "read" | "cat" => read_file_window(
            path,
            number("offset").unwrap_or(0),
            number("limit").unwrap_or(DEFAULT_READ_LIMIT),
        ),
        "write" => write_path(path, text("content")?),
        "list" => cmd_list(path),
        "stat" => cmd_stat(path),
        _ => return None,
    })
}

const USAGE: &str = r#"Filesystem tool usage:
  fs read <path>                    — Read numbered lines (default first 250)
  fs cat <path> [offset] [limit]    — Read a numbered line range
  fs write <path> <content>         — Write content to file
  fs list <path>                    — List directory entries
  fs tree <path> [depth]            — Recursive directory tree (default depth 3)
  fs stat <path>                    — File/directory metadata
  fs glob <pattern>                 — Find files matching glob pattern
  fs find <path> <name>             — Find files by name under path
"#;

fn expand_path(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path).to_string())
}

pub(crate) const DEFAULT_READ_LIMIT: usize = 250;
const MAX_READ_LIMIT: usize = 1000;

fn cmd_read(path_str: &str) -> Result<String> {
    read_file_window(path_str, 0, DEFAULT_READ_LIMIT)
}

fn cmd_cat(args: &str) -> Result<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens.is_empty() {
        return Ok("Usage: fs cat <path> [offset] [limit]".to_string());
    }
    let offset: usize = tokens.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let limit: usize = tokens
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_READ_LIMIT);
    read_file_window(tokens[0], offset, limit)
}

/// Largest file `fs read` loads.
const MAX_READ_FILE_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn read_file_window(path_str: &str, offset: usize, limit: usize) -> Result<String> {
    let path = expand_path(path_str);
    // A device or pipe never ends (`/dev/zero`) or never answers (a FIFO),
    // and a huge file would be loaded whole just to show a window of it.
    let meta = fs::metadata(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    if meta.is_dir() {
        anyhow::bail!("{} is a directory; use `fs list`.", path.display());
    }
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file.", path.display());
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        anyhow::bail!(
            "{} is {} MB, over the {} MB limit for reading. Search it instead, or cut out the part you need with a terminal command.",
            path.display(),
            meta.len() / (1024 * 1024),
            MAX_READ_FILE_BYTES / (1024 * 1024)
        );
    }
    let content =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(format_file_window(
        path_str,
        &content,
        offset,
        limit.clamp(1, MAX_READ_LIMIT),
    ))
}

fn format_file_window(path_str: &str, content: &str, offset: usize, limit: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start = offset.min(lines.len());
    let end = start.saturating_add(limit).min(lines.len());
    let selected = &lines[start..end];
    let first_displayed = if selected.is_empty() {
        start
    } else {
        start + 1
    };
    let mut result = format!(
        "--- {} (lines {}-{} of {}) ---\n",
        path_str,
        first_displayed,
        end,
        lines.len()
    );
    if end < lines.len() {
        result.push_str(&format!(
            "--- next: fs cat {} {} {} ---\n",
            path_str, end, limit
        ));
    }
    for (i, line) in selected.iter().enumerate() {
        result.push_str(&format!("{:6} | {}\n", start + i + 1, line));
    }
    result
}

fn cmd_write(args: &str) -> Result<String> {
    let write_parts: Vec<&str> = args.splitn(2, ' ').collect();
    if write_parts.len() < 2 {
        return Ok("Usage: fs write <path> <content>".to_string());
    }
    write_path(write_parts[0], write_parts[1])
}

fn write_path(path_str: &str, content: &str) -> Result<String> {
    let path = expand_path(path_str);

    // Auto-create parent directories if needed
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory for {}", path.display()))?;
    }

    crate::utils::write_atomic(&path, content)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(format!("Written successfully to {}", path.display()))
}

fn cmd_list(path_str: &str) -> Result<String> {
    let path = expand_path(path_str);
    let entries =
        fs::read_dir(&path).with_context(|| format!("Failed to list {}", path.display()))?;

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total = 0usize;
    const MAX_ENTRIES: usize = 1000;

    for entry in entries {
        if total >= MAX_ENTRIES {
            break;
        }
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata()?;
        let size = if meta.is_file() {
            format_size(meta.len())
        } else {
            "DIR".to_string()
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| format_time(d.as_secs()))
            .unwrap_or_else(|| "?".to_string());

        let line = format!("{:>10}  {:>12}  {}", modified, size, name);
        if meta.is_dir() {
            dirs.push(line);
        } else {
            files.push(line);
        }
        total += 1;
    }

    dirs.sort();
    files.sort();

    let mut result = format!("Directory: {}\n", path.display());
    result.push_str("MODIFIED       SIZE         NAME\n");
    result.push_str("────────────────────────────────\n");
    for d in &dirs {
        result.push_str(&format!("{}\n", d));
    }
    for f in &files {
        result.push_str(&format!("{}\n", f));
    }
    let note = if total >= MAX_ENTRIES {
        format!(" (truncated to {} entries)", MAX_ENTRIES)
    } else {
        String::new()
    };
    result.push_str(&format!(
        "\n{} dirs, {} files{}\n",
        dirs.len(),
        files.len(),
        note
    ));
    Ok(result)
}

fn cmd_tree(args: &str) -> Result<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let path = expand_path(tokens.first().unwrap_or(&"."));
    let max_depth: usize = tokens.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);

    let mut result = format!("{}\n", path.display());
    let mut file_count = 0;
    let mut dir_count = 0;
    const MAX_ENTRIES: usize = 1000;

    for entry in WalkDir::new(&path)
        .max_depth(max_depth)
        .into_iter()
        .filter_map(|e| e.ok())
        .skip(1)
    {
        if file_count + dir_count >= MAX_ENTRIES {
            result.push_str(&format!("\n[... truncated at {} entries]\n", MAX_ENTRIES));
            break;
        }
        let depth = entry.depth();
        let indent = "  ".repeat(depth - 1);
        let name = entry.file_name().to_string_lossy();
        let prefix = if depth > 1 { "└─ " } else { "├─ " };

        if entry.file_type().is_dir() {
            result.push_str(&format!("{}{}{}/\n", indent, prefix, name));
            dir_count += 1;
        } else {
            let size = entry
                .metadata()
                .map(|m| format_size(m.len()))
                .unwrap_or_default();
            result.push_str(&format!("{}{}{}  {}\n", indent, prefix, name, size));
            file_count += 1;
        }
    }

    result.push_str(&format!(
        "\n{} dirs, {} files (depth ≤ {})\n",
        dir_count, file_count, max_depth
    ));
    Ok(result)
}

fn cmd_stat(path_str: &str) -> Result<String> {
    let path = expand_path(path_str);
    let meta = fs::metadata(&path).with_context(|| format!("Failed to stat {}", path.display()))?;

    let mut result = format!("Path: {}\n", path.display());
    result.push_str(&format!(
        "Type: {}\n",
        if meta.is_dir() { "directory" } else { "file" }
    ));
    result.push_str(&format!(
        "Size: {} ({} bytes)\n",
        format_size(meta.len()),
        meta.len()
    ));

    if let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH)
    {
        result.push_str(&format!("Modified: {}\n", format_time(dur.as_secs())));
    }
    if let Ok(created) = meta.created()
        && let Ok(dur) = created.duration_since(std::time::UNIX_EPOCH)
    {
        result.push_str(&format!("Created:  {}\n", format_time(dur.as_secs())));
    }
    if let Ok(accessed) = meta.accessed()
        && let Ok(dur) = accessed.duration_since(std::time::UNIX_EPOCH)
    {
        result.push_str(&format!("Accessed: {}\n", format_time(dur.as_secs())));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        result.push_str(&format!("Permissions: {:o}\n", mode & 0o777));
    }

    Ok(result)
}

/// The directory part of a pattern before the first wildcard, where the walk
/// starts, and the rest, which is matched against each path below it.
pub(crate) fn split_glob(expanded: &str) -> (String, String) {
    #[cfg(windows)]
    let expanded = &expanded.replace('\\', "/");
    let parts: Vec<&str> = expanded.split('/').collect();
    let first_wild = parts
        .iter()
        .position(|part| part.contains(['*', '?']))
        .unwrap_or(parts.len().saturating_sub(1));
    let base = match parts[..first_wild].join("/") {
        base if base.is_empty() && expanded.starts_with('/') => "/".to_string(),
        base if base.is_empty() => ".".to_string(),
        base => base,
    };
    (base, parts[first_wild..].join("/"))
}

fn cmd_glob(pattern: &str) -> Result<String> {
    let expanded = shellexpand::tilde(pattern).to_string();
    let mut results = Vec::new();
    const MAX_RESULTS: usize = 100;

    let (base, pat) = split_glob(&expanded);
    let base_path = expand_path(&base);
    // A bare name pattern (`*.rs`) matches that name at any depth, as before;
    // a pattern with directories (`src/**/*.rs`, `*/mod.rs`) matches the path.
    let by_path = pat.contains('/');
    let re = regex::Regex::new(&if by_path {
        glob_path_to_regex(&pat)
    } else {
        glob_to_regex(&pat)
    })?;

    for entry in WalkDir::new(&base_path)
        .max_depth(if pat.contains("**") { 16 } else { 5 })
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_bulk_dir(e))
        .filter_map(|e| e.ok())
    {
        let matched = if by_path {
            entry
                .path()
                .strip_prefix(&base_path)
                .is_ok_and(|rel| re.is_match(&rel.to_string_lossy().replace('\\', "/")))
        } else {
            re.is_match(&entry.file_name().to_string_lossy())
        };
        if matched {
            results.push(entry.path().display().to_string());
            if results.len() >= MAX_RESULTS {
                break;
            }
        }
    }

    results.sort();
    let mut result = format!(
        "Glob: {}\nFound {} matches (showing {}):\n",
        expanded,
        results.len(),
        results.len().min(MAX_RESULTS)
    );
    for r in &results {
        result.push_str(&format!("  {}\n", r));
    }
    if results.len() >= MAX_RESULTS {
        result.push_str("\n[... results truncated at 100]\n");
    }
    Ok(result)
}

fn cmd_find(args: &str) -> Result<String> {
    let tokens: Vec<&str> = args.splitn(2, ' ').collect();
    if tokens.len() < 2 {
        return Ok("Usage: fs find <path> <name>".to_string());
    }
    let path = expand_path(tokens[0]);
    let name = tokens[1];
    const MAX_RESULTS: usize = 100;

    let mut results = Vec::new();
    for entry in WalkDir::new(&path)
        .max_depth(5)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_bulk_dir(e))
        .filter_map(|e| e.ok())
    {
        let entry_name = entry.file_name().to_string_lossy();
        if entry_name.contains(name) {
            results.push(entry.path().display().to_string());
            if results.len() >= MAX_RESULTS {
                break;
            }
        }
    }

    results.sort();
    let mut result = format!(
        "Find '{}' under {}\nFound {} matches (showing {}):\n",
        name,
        path.display(),
        results.len(),
        results.len().min(MAX_RESULTS)
    );
    for r in &results {
        result.push_str(&format!("  {}\n", r));
    }
    if results.len() >= MAX_RESULTS {
        result.push_str("\n[... results truncated at 100]\n");
    }
    Ok(result)
}

fn format_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit_idx = 0;
    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }
    format!("{:.1} {}", size, UNITS[unit_idx])
}

fn format_time(unix_secs: u64) -> String {
    let dt = chrono::DateTime::from_timestamp(unix_secs as i64, 0)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH);
    dt.format("%Y-%m-%d %H:%M").to_string()
}

/// Version-control data and build output: thousands of entries that are
/// never what a search is after and would use up the result limit.
fn is_bulk_dir(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir()
        && matches!(
            entry.file_name().to_str(),
            Some(".git" | "target" | "node_modules" | ".venv" | "__pycache__")
        )
}

/// A glob with directories as a regex over a `/`-separated relative path:
/// `**/` is any number of directories, `*` and `?` stay inside one name.
fn glob_path_to_regex(pattern: &str) -> String {
    let mut regex = String::from("^");
    let mut rest = pattern;
    while let Some(ch) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("**/") {
            regex.push_str("(?:.*/)?");
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix("**") {
            regex.push_str(".*");
            rest = after;
            continue;
        }
        match ch {
            '*' => regex.push_str("[^/]*"),
            '?' => regex.push_str("[^/]"),
            c => regex.push_str(&regex::escape(&c.to_string())),
        }
        rest = &rest[ch.len_utf8()..];
    }
    regex.push('$');
    regex
}

fn glob_to_regex(pattern: &str) -> String {
    let mut regex = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            '.' => regex.push_str("\\."),
            '+' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\' => {
                regex.push('\\');
                regex.push(ch);
            }
            _ => regex.push(ch),
        }
    }
    regex.push('$');
    regex
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn glob_with_directories_matches_paths_and_skips_build_output() {
        let dir = std::env::temp_dir().join(format!("openshield_glob_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for file in [
            "src/a.rs",
            "src/deep/er/b.rs",
            "src/notes.md",
            "target/debug/c.rs",
        ] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        let root = dir.to_string_lossy();

        let out = cmd_glob(&format!("{root}/src/**/*.rs")).unwrap();
        assert!(out.contains("a.rs") && out.contains("b.rs"), "{out}");
        assert!(!out.contains("notes.md"), "{out}");

        // A bare name still matches at any depth, but not inside target/.
        let out = cmd_glob(&format!("{root}/*.rs")).unwrap();
        assert!(out.contains("b.rs"), "{out}");
        assert!(!out.contains("c.rs"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_dir() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "openshield_fs_test_{}_{}",
            std::process::id(),
            count
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_fs_read() {
        let dir = temp_dir();
        let path = format!("{}/test_read.txt", dir);
        fs::write(&path, "Hello, World!").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("read {}", path)).unwrap();

        assert!(result.contains("lines 1-1 of 1"));
        assert!(result.contains("1 | Hello, World!"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_cat() {
        let dir = temp_dir();
        let path = format!("{}/test_cat.txt", dir);
        let lines: Vec<String> = (1..=20).map(|i| format!("line {}", i)).collect();
        fs::write(&path, lines.join("\n")).unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("cat {} 5 5", path)).unwrap();

        assert!(result.contains("line 6"));
        assert!(result.contains("line 10"));
        assert!(!result.contains("line 5"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_json_read_range() {
        let dir = temp_dir();
        let path = format!("{}/test_range.txt", dir);
        fs::write(&path, "line 1\nline 2\nline 3\nline 4").unwrap();
        let args = serde_json::json!({
            "operation": "read",
            "path": path,
            "offset": 1,
            "limit": 2
        })
        .to_string();

        let result = crate::tools::execute_tool("fs", &args).unwrap().unwrap();

        assert!(result.contains("line 2"));
        assert!(result.contains("line 3"));
        assert!(!result.contains("line 1"));
        assert!(!result.contains("line 4"));
        assert!(result.contains("lines 2-3 of 4"));
        cleanup(&dir);
    }

    #[test]
    fn default_read_returns_250_numbered_lines_and_a_continuation() {
        let dir = temp_dir();
        let path = format!("{}/test_default_window.txt", dir);
        let lines: Vec<String> = (1..=300).map(|i| format!("line {i}")).collect();
        fs::write(&path, lines.join("\n")).unwrap();

        let first = FsTool.execute(&format!("read {path}")).unwrap();
        assert!(first.contains("lines 1-250 of 300"));
        assert!(first.contains(&format!("next: fs cat {path} 250 250")));
        assert!(first.contains("250 | line 250"));
        assert!(!first.contains("251 | line 251"));

        let second = FsTool.execute(&format!("cat {path} 250 250")).unwrap();
        assert!(second.contains("lines 251-300 of 300"));
        assert!(second.contains("251 | line 251"));
        assert!(second.contains("300 | line 300"));
        assert!(!second.contains("250 | line 250"));
        assert!(!second.contains("next: fs cat"));
        cleanup(&dir);
    }

    #[test]
    fn default_window_covers_a_250_line_file_in_one_read() {
        let content = (1..=250)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = format_file_window("src/lib.rs", &content, 0, DEFAULT_READ_LIMIT);
        assert!(result.contains("lines 1-250 of 250"));
        assert!(!result.contains("next: fs cat"));
    }

    #[test]
    fn test_fs_write() {
        let dir = temp_dir();
        let path = format!("{}/test_write.txt", dir);

        let tool = FsTool;
        let result = tool
            .execute(&format!("write {} Hello World", path))
            .unwrap();

        assert!(result.contains("Written successfully"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "Hello World");
        cleanup(&dir);
    }

    #[test]
    fn test_fs_list() {
        let dir = temp_dir();
        fs::write(format!("{}/file1.txt", dir), "").unwrap();
        fs::write(format!("{}/file2.txt", dir), "").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("list {}", dir)).unwrap();

        assert!(result.contains("file1.txt"));
        assert!(result.contains("file2.txt"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_tree() {
        let dir = temp_dir();
        fs::create_dir(format!("{}/subdir", dir)).unwrap();
        fs::write(format!("{}/subdir/nested.txt", dir), "").unwrap();
        fs::write(format!("{}/root.txt", dir), "").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("tree {}", dir)).unwrap();

        assert!(result.contains("subdir/"));
        assert!(result.contains("nested.txt"));
        assert!(result.contains("root.txt"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_stat() {
        let dir = temp_dir();
        let path = format!("{}/test_stat.txt", dir);
        fs::write(&path, "test content").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("stat {}", path)).unwrap();

        assert!(result.contains("Type: file"));
        assert!(result.contains("Size:"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_find() {
        let dir = temp_dir();
        fs::write(format!("{}/foo.txt", dir), "").unwrap();
        fs::write(format!("{}/bar.txt", dir), "").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("find {} foo", dir)).unwrap();

        assert!(result.contains("foo.txt"));
        assert!(!result.contains("bar.txt"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_glob() {
        let dir = temp_dir();
        fs::write(format!("{}/test.txt", dir), "").unwrap();
        fs::write(format!("{}/test.md", dir), "").unwrap();

        let tool = FsTool;
        let result = tool.execute(&format!("glob {}/test.*", dir)).unwrap();

        assert!(result.contains("test.txt"));
        assert!(result.contains("test.md"));
        cleanup(&dir);
    }

    #[test]
    fn test_fs_unknown_command() {
        let tool = FsTool;
        let result = tool.execute("unknown /tmp").unwrap();
        assert!(result.contains("Unknown fs command"));
    }

    #[test]
    fn test_fs_empty_args() {
        let tool = FsTool;
        let result = tool.execute("").unwrap();
        assert!(result.contains("Filesystem") || result.contains("filesystem"));
    }
}
