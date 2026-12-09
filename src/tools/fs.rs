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

pub(crate) fn read_file_window(path_str: &str, offset: usize, limit: usize) -> Result<String> {
    let path = expand_path(path_str);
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
    let path = expand_path(write_parts[0]);

    // Auto-create parent directories if needed
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory for {}", path.display()))?;
    }

    fs::write(&path, write_parts[1])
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

fn cmd_glob(pattern: &str) -> Result<String> {
    let expanded = shellexpand::tilde(pattern).to_string();
    let mut results = Vec::new();
    const MAX_RESULTS: usize = 100;

    // Simple glob: split into base dir and pattern
    let (base, pat) = if let Some(last_slash) = expanded.rfind('/') {
        let base = &expanded[..last_slash + 1];
        let pat = &expanded[last_slash + 1..];
        (base.to_string(), pat.to_string())
    } else {
        (".".to_string(), expanded.clone())
    };

    let base_path = expand_path(&base);
    let regex_pat = glob_to_regex(&pat);
    let re = regex::Regex::new(&regex_pat)?;

    for entry in WalkDir::new(&base_path)
        .max_depth(5)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let name = entry.file_name().to_string_lossy();
        if re.is_match(&name) {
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
        .into_iter()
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
