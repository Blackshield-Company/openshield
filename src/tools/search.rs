use super::Tool;
use anyhow::{Context, Result};
use regex::RegexBuilder;
use std::borrow::Cow;
use std::process::Command;

const MAX_SEARCH_OUTPUT_BYTES: usize = 24 * 1024;

pub struct SearchTool;

pub(crate) struct SearchArgs<'a> {
    pub pattern: String,
    pub path: Cow<'a, str>,
    pub ext: Option<Cow<'a, str>>,
    pub ignore_case: bool,
}

/// The fields of a call that stayed JSON because its path has a space in it.
fn json_fields(args: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    if !args.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(args).ok()
}

/// Read the tool's text form, or the JSON call. `Err` is the message for the
/// model.
pub(crate) fn parse_search_args(args: &str) -> std::result::Result<SearchArgs<'_>, String> {
    if let Some(fields) = json_fields(args) {
        let text = |key: &str| {
            let value = fields.get(key).and_then(|value| value.as_str())?;
            (!value.trim().is_empty()).then(|| value.to_string())
        };
        if let Some(pattern) = text("query") {
            return Ok(SearchArgs {
                pattern,
                path: Cow::Owned(text("path").unwrap_or_else(|| ".".to_string())),
                ext: text("ext").map(Cow::Owned),
                ignore_case: fields.get("ignore_case").and_then(|v| v.as_bool()) == Some(true),
            });
        }
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return Err(
            "Usage: search [--path <path>] [--ext <type>] [--ignore-case] -- <pattern>".to_string(),
        );
    }

    let mut pattern_parts: Vec<&str> = Vec::new();
    let mut path: Option<&str> = None;
    let mut ext: Option<&str> = None;
    let mut ignore_case = false;
    let mut explicit_pattern = false;
    let mut index = 0;
    while index < parts.len() {
        match parts[index] {
            "--ext" | "-e" => {
                index += 1;
                let Some(value) = parts.get(index) else {
                    return Err("Missing file type after --ext.".to_string());
                };
                ext = Some(*value);
            }
            "--path" => {
                index += 1;
                let Some(value) = parts.get(index) else {
                    return Err("Missing search path after --path.".to_string());
                };
                path = Some(*value);
            }
            "--ignore-case" | "-i" => ignore_case = true,
            "--" => {
                pattern_parts.extend_from_slice(&parts[index + 1..]);
                explicit_pattern = true;
                break;
            }
            option if option.starts_with('-') => {
                return Err(format!(
                    "Unknown search option {option}; put -- before a pattern that starts with '-'."
                ));
            }
            part => pattern_parts.push(part),
        }
        index += 1;
    }

    if pattern_parts.is_empty() {
        return Err(
            "Usage: search [--path <path>] [--ext <type>] [--ignore-case] -- <pattern>".to_string(),
        );
    }
    if !explicit_pattern && path.is_none() && pattern_parts.len() >= 2 {
        path = pattern_parts.pop();
    }
    let pattern = pattern_parts.join(" ");
    Ok(SearchArgs {
        pattern,
        path: Cow::Borrowed(path.unwrap_or(".")),
        ext: ext.map(Cow::Borrowed),
        ignore_case,
    })
}

/// Pattern and path of a `grep` call, in its text form or as JSON.
pub(crate) fn parse_grep_args(args: &str) -> Option<(String, String)> {
    let (pattern, path) = match json_fields(args) {
        Some(fields) => {
            let text = |key: &str| Some(fields.get(key)?.as_str()?.to_string());
            (text("pattern")?, text("path")?)
        }
        None => {
            let (pattern, path) = args.rsplit_once(' ')?;
            (pattern.to_string(), path.to_string())
        }
    };
    let (pattern, path) = (pattern.trim(), path.trim());
    (!pattern.is_empty() && !path.is_empty()).then(|| (pattern.to_string(), path.to_string()))
}

impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Regex search with line numbers. Narrow by relative path and file type."
    }

    fn execute(&self, args: &str) -> Result<String> {
        let SearchArgs {
            pattern,
            path,
            ext,
            ignore_case,
        } = match parse_search_args(args) {
            Ok(parsed) => parsed,
            Err(message) => return Ok(message),
        };
        let path = path.as_ref();
        if !std::path::Path::new(path).exists() {
            anyhow::bail!(
                "Search path does not exist: {}. Use an existing path relative to the current directory, or omit path for '.'.",
                path
            );
        }

        let mut cmd = Command::new("rg");
        cmd.arg("--line-number")
            .arg("--with-filename")
            .arg("--color=never")
            .arg("--max-count=50")
            .arg("--max-columns=500")
            .arg("--max-columns-preview");

        if ignore_case {
            cmd.arg("--ignore-case");
        }
        if let Some(e) = ext {
            cmd.arg("--type").arg(e.as_ref());
        }
        // `--regexp` and `--` keep a pattern or path that starts with '-' from
        // being read as a ripgrep flag (`--pre=<cmd>` would run a program).
        cmd.arg("--regexp").arg(&pattern).arg("--").arg(path);

        let output = match crate::process::output(&mut cmd, None) {
            Ok(o) => o,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return self.fallback_to_grep(&pattern, path);
                }
                return Err(anyhow::anyhow!("Failed to run ripgrep: {}", e));
            }
        };
        format_search_result(
            &pattern,
            path,
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
    }
}

fn format_search_result(
    pattern: &str,
    path: &str,
    status: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<String> {
    match status {
        Some(0) => {}
        Some(1) => return Ok(format!("No matches found for '{pattern}' in {path}")),
        // ripgrep also exits with 2 when it could not read some of the files.
        // What it found in the others still counts; stderr is added below.
        Some(2) if !stdout.is_empty() => {}
        Some(code) => anyhow::bail!("Search failed with exit code {code}: {}", stderr.trim()),
        None => anyhow::bail!("Search process terminated without an exit code"),
    }
    let mut result = stdout.to_string();
    if !stderr.is_empty() && !stderr.contains("No files were searched") {
        result.push_str(&format!("\n[stderr]: {stderr}"));
    }
    if result.trim().is_empty() {
        result = format!("No matches found for '{pattern}' in {path}");
    }
    if result.len() > MAX_SEARCH_OUTPUT_BYTES {
        let head_bytes = MAX_SEARCH_OUTPUT_BYTES / 2;
        let tail_bytes = MAX_SEARCH_OUTPUT_BYTES - head_bytes;
        let head = crate::utils::truncate_str(&result, head_bytes);
        let mut tail_start = result.len().saturating_sub(tail_bytes);
        while !result.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        let tail = &result[tail_start..];
        result = format!(
            "{}\n\n[Search output truncated: {} bytes total, showing first {} and last {} bytes; narrow the path or pattern]\n\n{}",
            head,
            result.len(),
            head.len(),
            tail.len(),
            tail
        );
    }
    Ok(result)
}

impl SearchTool {
    fn fallback_to_grep(&self, pattern: &str, path: &str) -> Result<String> {
        let grep = GrepTool;
        let result =
            grep.execute(&serde_json::json!({ "pattern": pattern, "path": path }).to_string())?;
        Ok(format!(
            "[Note: ripgrep (rg) not found, using internal grep fallback]\n{}",
            result
        ))
    }
}

pub struct GrepTool;

impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Regex search in file contents (fallback when rg unavailable)"
    }

    fn execute(&self, args: &str) -> Result<String> {
        let Some((pattern, path)) = parse_grep_args(args) else {
            return Ok("Usage: grep <pattern> <path>".to_string());
        };
        let (pattern, path) = (pattern.as_str(), path.as_str());
        if !std::path::Path::new(path).exists() {
            anyhow::bail!("Search path does not exist: {}", path);
        }

        let regex = RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .with_context(|| format!("Invalid regex: {}", pattern))?;

        let mut results = Vec::new();
        for entry in walkdir::WalkDir::new(path)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
        {
            let path = entry.path();
            if let Ok(content) = std::fs::read_to_string(path) {
                for (line_num, line) in content.lines().enumerate() {
                    if regex.is_match(line) {
                        results.push(format!(
                            "{}:{}:{}",
                            path.display(),
                            line_num + 1,
                            line.trim()
                        ));
                        if results.len() >= 100 {
                            break;
                        }
                    }
                }
            }
            if results.len() >= 100 {
                break;
            }
        }

        if results.is_empty() {
            Ok(format!("No matches found for '{}' in {}", pattern, path))
        } else {
            let limited = results.len() == 100;
            let mut output = results.join("\n");
            if limited {
                output.push_str(
                    "\n[Match limit of 100 reached; additional matches were omitted. Narrow the path or pattern.]",
                );
            }
            Ok(output)
        }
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
        let dir = std::env::temp_dir().join(format!(
            "openshield_search_test_{}_{}",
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
    fn search_status_distinguishes_no_matches_from_failure() {
        let no_matches = format_search_result("needle", ".", Some(1), "", "").unwrap();
        assert!(no_matches.contains("No matches found"));
        let error = format_search_result("needle", "missing", Some(2), "", "bad path");
        assert!(error.is_err());
        assert!(error.unwrap_err().to_string().contains("bad path"));
    }

    #[test]
    fn an_unreadable_file_does_not_hide_the_matches() {
        let found = format_search_result(
            "n",
            ".",
            Some(2),
            "a.txt:1:n\n",
            "rg: ./db: Permission denied (os error 13)",
        )
        .unwrap();
        assert!(found.contains("a.txt:1:n"), "{found}");
        assert!(found.contains("Permission denied"), "{found}");
    }

    #[test]
    fn a_folder_with_a_space_in_its_name_is_searched() {
        let dir = temp_dir();
        let folder = format!("{dir}/My Project");
        fs::create_dir_all(&folder).unwrap();
        fs::write(format!("{folder}/a.rs"), "needle here\n").unwrap();
        for (tool, key) in [("search", "query"), ("grep", "pattern")] {
            let call = serde_json::json!({ key: "needle here", "path": folder }).to_string();
            let args = crate::tools::normalize_tool_args(tool, &call);
            let out = match tool {
                "search" => SearchTool.execute(&args),
                _ => GrepTool.execute(&args),
            }
            .unwrap();
            assert!(out.contains("a.rs:1:needle here"), "{tool}: {out}");
        }
        cleanup(&dir);
    }

    #[test]
    fn search_truncation_preserves_beginning_and_final_diagnostic() {
        let stdout = format!(
            "BEGIN-MATCH\n{}\nFINAL-DIAGNOSTIC",
            "x".repeat(MAX_SEARCH_OUTPUT_BYTES)
        );
        let result = format_search_result("x", ".", Some(0), &stdout, "").unwrap();
        assert!(result.contains("BEGIN-MATCH"));
        assert!(result.contains("FINAL-DIAGNOSTIC"));
        assert!(result.contains("showing first"));
    }

    #[test]
    fn test_grep_tool_finds_matches() {
        let dir = temp_dir();
        fs::write(
            format!("{}/test.txt", dir),
            "Hello world\nRust is great\nHello again",
        )
        .unwrap();

        let tool = GrepTool;
        let result = tool.execute(&format!("Hello {}", dir)).unwrap();

        assert!(result.contains("Hello world"));
        cleanup(&dir);
    }

    #[test]
    fn test_grep_tool_preserves_multi_word_pattern() {
        let dir = temp_dir();
        fs::write(format!("{}/test.txt", dir), "class Pow:\nclass Other:\n").unwrap();

        let tool = GrepTool;
        let result = tool.execute(&format!("class Pow {}", dir)).unwrap();

        assert!(result.contains("class Pow"));
        assert!(!result.contains("class Other"));
        cleanup(&dir);
    }

    #[test]
    fn test_grep_tool_reports_missing_path() {
        let tool = GrepTool;
        let result = tool.execute("class Pow /path/that/does/not/exist");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("does not exist"));
    }

    #[test]
    fn test_grep_tool_no_matches() {
        let dir = temp_dir();
        fs::write(format!("{}/test.txt", dir), "Hello world").unwrap();

        let tool = GrepTool;
        let result = tool.execute(&format!("nonexistent {}", dir)).unwrap();

        assert!(result.contains("No matches found"));
        cleanup(&dir);
    }

    #[test]
    fn test_grep_tool_invalid_regex() {
        let tool = GrepTool;
        let result = tool.execute("[invalid( /tmp");
        match result {
            Ok(output) => {
                assert!(output.contains("Invalid regex"));
            }
            Err(e) => {
                assert!(e.to_string().contains("Invalid regex"));
            }
        }
    }

    #[test]
    fn test_grep_tool_empty_args() {
        let tool = GrepTool;
        let result = tool.execute("").unwrap();
        assert!(result.contains("Usage"));
    }

    #[test]
    fn test_grep_tool_case_insensitive() {
        let dir = temp_dir();
        fs::write(format!("{}/test.txt", dir), "HELLO WORLD").unwrap();

        let tool = GrepTool;
        let result = tool.execute(&format!("hello {}", dir)).unwrap();

        assert!(result.contains("HELLO WORLD") || result.contains("hello world"));
        cleanup(&dir);
    }
}
