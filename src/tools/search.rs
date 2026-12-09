use super::Tool;
use anyhow::{Context, Result};
use regex::RegexBuilder;
use std::process::Command;

const MAX_SEARCH_OUTPUT_BYTES: usize = 24 * 1024;

pub struct SearchTool;

impl Tool for SearchTool {
    fn name(&self) -> &str {
        "search"
    }

    fn description(&self) -> &str {
        "Search codebase with ripgrep. Usage: search <pattern> [path] [--ext rust]"
    }

    fn execute(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.split_whitespace().collect();
        if parts.is_empty() {
            return Ok("Usage: search <pattern> [path] [--ext <ext>]".to_string());
        }

        let mut pattern_parts: Vec<&str> = Vec::new();
        let mut path = ".";
        let mut ext: Option<&str> = None;
        let mut ignore_case = false;
        let mut skip_next = false;

        for (i, part) in parts.iter().enumerate() {
            if skip_next {
                skip_next = false;
                continue;
            }
            match *part {
                "--ext" | "-e" => {
                    if i + 1 < parts.len() {
                        ext = Some(parts[i + 1]);
                    }
                    skip_next = true;
                }
                "--ignore-case" | "-i" => {
                    ignore_case = true;
                }
                _ => {
                    if !part.starts_with('-') {
                        pattern_parts.push(part);
                    }
                }
            }
        }

        if pattern_parts.is_empty() {
            return Ok("Usage: search <pattern> [path] [--ext <ext>]".to_string());
        }

        if pattern_parts.len() >= 2 {
            path = pattern_parts
                .pop()
                .expect("pattern_parts has at least 2 elements");
        }
        let pattern = pattern_parts.join(" ");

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
            cmd.arg("--type").arg(e);
        }

        cmd.arg(&pattern).arg(path);

        let output = match crate::process::output(&mut cmd, None) {
            Ok(o) => o,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    return self.fallback_to_grep(&pattern, path);
                }
                return Err(anyhow::anyhow!(
                    "Failed to run ripgrep: {}. Try using grep instead.",
                    e
                ));
            }
        };

        let mut result = String::new();
        if !output.stdout.is_empty() {
            result.push_str(&String::from_utf8_lossy(&output.stdout));
        }
        if !output.stderr.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("No files were searched") {
                result.push_str(&format!("\n[stderr]: {}", stderr));
            }
        }

        if result.trim().is_empty() {
            result = format!("No matches found for '{}' in {}", pattern, path);
        }
        if result.len() > MAX_SEARCH_OUTPUT_BYTES {
            result = format!(
                "{}\n\n[Search output truncated to {} of {} bytes; narrow the path or pattern for more results]",
                crate::utils::truncate_str(&result, MAX_SEARCH_OUTPUT_BYTES),
                MAX_SEARCH_OUTPUT_BYTES,
                result.len()
            );
        }

        Ok(result)
    }
}

impl SearchTool {
    fn fallback_to_grep(&self, pattern: &str, path: &str) -> Result<String> {
        let grep = GrepTool;
        let result = grep.execute(&format!("{} {}", pattern, path))?;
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
        let Some((pattern, path)) = args.rsplit_once(' ') else {
            return Ok("Usage: grep <pattern> <path>".to_string());
        };
        let pattern = pattern.trim();
        let path = path.trim();
        if pattern.is_empty() || path.is_empty() {
            return Ok("Usage: grep <pattern> <path>".to_string());
        }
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
        let dir = format!(
            "/tmp/openshield_search_test_{}_{}",
            std::process::id(),
            count
        );
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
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
