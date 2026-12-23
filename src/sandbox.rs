use anyhow::Result;
use std::path::Path;
use std::process::Command;

/// Detect code blocks in a message and extract them.
/// Returns Vec<(language, code)>.
pub fn extract_code_blocks(content: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut current_lang = String::new();
    let mut current_code = String::new();

    for line in content.lines() {
        if line.starts_with("```") {
            if in_block {
                // End of block
                blocks.push((current_lang.clone(), current_code.trim().to_string()));
                current_code.clear();
                current_lang.clear();
                in_block = false;
            } else {
                // Start of block
                current_lang = line.strip_prefix("```").unwrap_or("").trim().to_string();
                in_block = true;
            }
        } else if in_block {
            current_code.push_str(line);
            current_code.push('\n');
        }
    }

    blocks
}

/// Run one code block with the user's own rights (there is no isolation) in
/// a private scratch directory, under a time limit.
/// Returns (stdout, stderr, success).
pub fn execute_code(lang: &str, code: &str) -> Result<(String, String, bool)> {
    // A fresh owner-only directory per run: a fixed, shared name in the
    // system temp dir could be pre-created or swapped by another local user.
    let tmp_dir = std::env::temp_dir().join(format!("openshield_run_{}", uuid::Uuid::new_v4()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&tmp_dir)?;

    let result = match lang {
        "rust" | "rs" => execute_rust(code, &tmp_dir),
        "python" | "py" | "python3" => execute_python(code, &tmp_dir),
        "bash" | "sh" | "shell" | "zsh" => execute_bash(code, &tmp_dir),
        "javascript" | "js" | "node" => execute_javascript(code, &tmp_dir),
        _ if code.starts_with("#!/") => execute_shebang(code, &tmp_dir),
        // Data and prose fences (json, diff, toml, text, none) are not
        // programs; running them as shell would execute whatever they hold.
        other => Ok((
            String::new(),
            format!(
                "Skipped: no runner for a `{}` block (rust, python, bash and javascript are run).",
                if other.is_empty() { "plain" } else { other }
            ),
            false,
        )),
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

/// Run `program args...` and stop it, with everything it started, after
/// `secs`. Does not rely on a `timeout` binary, which stock macOS and Windows
/// lack.
fn run_limited(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    secs: u64,
) -> Result<std::process::Output> {
    let mut command = Command::new(program);
    command.args(args);
    match crate::process::output(&mut command, Some(std::time::Duration::from_secs(secs))) {
        Ok(output) => Ok(output),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            anyhow::bail!("stopped after {secs}s")
        }
        Err(e) => Err(e.into()),
    }
}

fn execute_rust(code: &str, tmp_dir: &Path) -> Result<(String, String, bool)> {
    let file_path = tmp_dir.join("sandbox.rs");
    let full_code = if code.contains("fn main") {
        code.to_string()
    } else {
        format!("fn main() {{\n{}\n}}", code)
    };
    std::fs::write(&file_path, full_code)?;

    let binary = tmp_dir.join("sandbox");
    let output = run_limited(
        "rustc".as_ref(),
        &[
            "--edition".as_ref(),
            "2021".as_ref(),
            "-o".as_ref(),
            binary.as_os_str(),
            file_path.as_os_str(),
        ],
        60,
    )?;

    if !output.status.success() {
        return Ok((
            String::new(),
            String::from_utf8_lossy(&output.stderr).to_string(),
            false,
        ));
    }

    let run_output = run_limited(binary.as_os_str(), &[], 10)?;

    Ok((
        String::from_utf8_lossy(&run_output.stdout).to_string(),
        String::from_utf8_lossy(&run_output.stderr).to_string(),
        run_output.status.success(),
    ))
}

fn execute_python(code: &str, tmp_dir: &Path) -> Result<(String, String, bool)> {
    let file_path = tmp_dir.join("sandbox.py");
    std::fs::write(&file_path, code)?;

    let output = run_limited("python3".as_ref(), &[file_path.as_os_str()], 10)?;

    Ok((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    ))
}

fn execute_bash(code: &str, tmp_dir: &Path) -> Result<(String, String, bool)> {
    let file_path = tmp_dir.join("sandbox.sh");
    std::fs::write(&file_path, code)?;

    let output = run_limited("bash".as_ref(), &[file_path.as_os_str()], 10)?;

    Ok((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    ))
}

fn execute_javascript(code: &str, tmp_dir: &Path) -> Result<(String, String, bool)> {
    let file_path = tmp_dir.join("sandbox.js");
    std::fs::write(&file_path, code)?;

    let output = run_limited("node".as_ref(), &[file_path.as_os_str()], 10)?;

    Ok((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    ))
}

fn execute_shebang(code: &str, tmp_dir: &Path) -> Result<(String, String, bool)> {
    let file_path = tmp_dir.join("sandbox_script");
    std::fs::write(&file_path, code)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&file_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&file_path, perms)?;
    }

    let output = run_limited(file_path.as_os_str(), &[], 10)?;

    Ok((
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.success(),
    ))
}

/// Run all code blocks from a message and return formatted results.
pub fn run_code_blocks(content: &str) -> Vec<(String, String, String, bool)> {
    let blocks = extract_code_blocks(content);
    let mut results = Vec::new();

    for (lang, code) in blocks {
        match execute_code(&lang, &code) {
            Ok((stdout, stderr, success)) => {
                results.push((lang, stdout, stderr, success));
            }
            Err(e) => {
                results.push((
                    lang,
                    String::new(),
                    format!("Execution error: {}", e),
                    false,
                ));
            }
        }
    }

    results
}
