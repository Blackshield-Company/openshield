//! Execution capabilities — Python code execution.

use anyhow::{Context, Result};
use std::process::Stdio;

use crate::tools::Tool;

// ─── Code Execution Tool ────────────────────────────────────────────────────

pub struct CodeExecutionTool;

impl Tool for CodeExecutionTool {
    fn name(&self) -> &str {
        "code_execution"
    }
    fn description(&self) -> &str {
        "Execute Python code. Args: <python_code> [--timeout <secs>] [--venv <path>]"
    }
    fn execute(&self, args: &str) -> Result<String> {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            return Ok(
                "Usage: code_execution <python_code> [--timeout <secs>] [--venv <path>]"
                    .to_string(),
            );
        }

        // Options are read only from the end of the arguments, so the same
        // words inside the program (`add_argument("--timeout")`) are code.
        let mut code = trimmed;
        let mut timeout_secs = 30u64;
        let mut venv: Option<String> = None;
        loop {
            let mut words = code.rsplitn(3, char::is_whitespace);
            let (Some(value), Some(flag)) = (words.next(), words.next()) else {
                break;
            };
            let rest = words.next().unwrap_or("");
            match flag {
                "--timeout" => match value.parse::<u64>() {
                    Ok(secs) => timeout_secs = secs.clamp(1, 3600),
                    Err(_) => break,
                },
                "--venv" => venv = Some(value.to_string()),
                _ => break,
            }
            code = rest.trim_end();
        }

        // Strip markdown code block wrappers if present
        // Handles ```python, ```, ~~~python, etc.
        let code = if code.starts_with("```") || code.starts_with("~~~") {
            let mut lines: Vec<&str> = code.lines().collect();
            // Remove first line if it's a code fence with optional language
            if !lines.is_empty() && (lines[0].starts_with("```") || lines[0].starts_with("~~~")) {
                lines.remove(0);
            }
            // Remove last line if it's a code fence
            if !lines.is_empty()
                && (lines[lines.len() - 1].trim() == "```"
                    || lines[lines.len() - 1].trim() == "~~~")
            {
                lines.pop();
            }
            lines.join("\n")
        } else if code.starts_with("python ")
            || code.starts_with("Python ")
            || code.starts_with("python\n")
            || code.starts_with("Python\n")
        {
            // Strip a leading "python"/"Python" language identifier.
            // Word-boundary guard: never mangle code that merely starts with a
            // variable like `python_version`. Also: strip ONCE — chaining
            // .unwrap_or(code) resurrects the original string on the second
            // strip (that bug wrote "python import ..." into the temp file).
            let stripped = code
                .strip_prefix("python")
                .or_else(|| code.strip_prefix("Python"))
                .unwrap_or(code);
            stripped.trim().to_string()
        } else {
            code.to_string()
        };

        if code.is_empty() {
            return Ok("No Python code provided.".to_string());
        }

        // Write code to temp file and execute
        let tmp_dir = std::env::temp_dir();
        let tmp_file = tmp_dir.join(format!("openshield_exec_{}.py", uuid::Uuid::new_v4()));

        std::fs::write(&tmp_file, &code)
            .with_context(|| format!("Failed to write temp file: {:?}", tmp_file))?;

        let python = match &venv {
            Some(dir) => crate::paths::resolve_user_path(dir).join(if cfg!(windows) {
                "Scripts/python.exe"
            } else {
                "bin/python3"
            }),
            None => std::path::PathBuf::from("python3"),
        };
        let mut command = std::process::Command::new(python);
        command
            .arg(&tmp_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Through the tracked runner: the time limit is enforced and the
        // whole process group dies with the turn.
        let output = crate::process::output(
            &mut command,
            Some(std::time::Duration::from_secs(timeout_secs)),
        );

        // Clean up temp file
        let _ = std::fs::remove_file(&tmp_file);
        let output = match output {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                return Ok(format!(
                    "Python code stopped: it ran longer than {timeout_secs}s (raise it with --timeout <secs>)."
                ));
            }
            Err(e) => return Err(e).with_context(|| "Failed to execute Python code"),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        let mut result = String::new();
        if !stdout.is_empty() {
            result.push_str("Output:\n");
            result.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !result.is_empty() {
                result.push('\n');
            }
            result.push_str("Stderr:\n");
            result.push_str(&stderr);
        }
        if result.is_empty() {
            result = "Code executed successfully (no output).".to_string();
        }

        if !output.status.success() {
            result.push_str(&format!("\nExit code: {:?}", output.status.code()));
        }

        Ok(result)
    }
}
