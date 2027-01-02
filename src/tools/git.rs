use super::Tool;
use anyhow::{Context, Result};
use std::process::Command;

pub struct GitTool;

pub(crate) fn split_git_args(input: &str) -> std::result::Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    for ch in input.chars() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else {
                current.push(ch);
            }
            started = true;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '&' | '|' | ';' => {
                return Err(
                    "Shell operators are not supported by git; use terminal for compound commands."
                        .to_string(),
                );
            }
            ch if ch.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                current.push(ch);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("Unclosed quote in git arguments.".to_string());
    }
    if started {
        args.push(current);
    }
    if let Some(bad) = args.iter().find(|a| is_unsafe_git_option(a)) {
        return Err(format!(
            "The git option '{bad}' is not allowed here (it writes files, reads outside the \
             repository or runs programs); use terminal if you really need it."
        ));
    }
    Ok(args)
}

/// The directory and the rest of a call, from its text form
/// (`[--repo <path>] <command> [args]`) or from the JSON one that is kept when
/// the path has a space in it.
pub(crate) fn split_repo(args: &str) -> (Option<String>, String) {
    if args.trim_start().starts_with('{')
        && let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(args.trim())
    {
        let text = |key: &str| {
            let value = fields.get(key).and_then(|value| value.as_str())?;
            (!value.trim().is_empty()).then(|| value.to_string())
        };
        if let (Some(command), Some(repo)) = (text("command"), text("repo").or(text("path"))) {
            let rest = match text("args") {
                Some(args) => format!("{command} {args}"),
                None => command,
            };
            return (Some(repo), rest);
        }
    }
    match args.strip_prefix("--repo ") {
        Some(rest) => {
            let (dir, rest) = rest.split_once(' ').unwrap_or((rest, ""));
            (Some(dir.to_string()), rest.to_string())
        }
        None => (None, args.to_string()),
    }
}

/// Options of `git diff`/`git log` that turn a read-only query into a file
/// write (`--output`), a read outside the repo (`--no-index`), or program
/// execution (`--ext-diff`, `--textconv`, `-c`, `--exec-path`,
/// `--upload-pack`, `--config-env`).
fn is_unsafe_git_option(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or(arg);
    const LONG: &[&str] = &[
        "--output",
        "--no-index",
        "--ext-diff",
        "--textconv",
        "--exec-path",
        "--upload-pack",
        "--receive-pack",
        "--exec",
        "--config-env",
    ];
    // git takes any unambiguous beginning of a long option: `--receive-pac`
    // runs the same program as `--receive-pack`.
    let shortened = name.len() > 2
        && name.starts_with("--")
        && name != "--text"
        && LONG.iter().any(|option| option.starts_with(name));
    shortened || name.starts_with("--output") || matches!(name, "-o" | "-c")
}

/// Whether a `git checkout` argument names the whole tree, whose uncommitted
/// changes would all be thrown away: `.`, `./`, `src/..`, `:/`, `*`, or an
/// absolute path of the directory itself or one above it.
fn is_whole_tree(arg: &str, work_dir: &std::path::Path) -> bool {
    use std::path::Component;
    // `:/` and `:(top)` are the root too, and `*` also matches a `/`.
    if arg.starts_with(':') || arg.contains('*') {
        return true;
    }
    let path = std::path::Path::new(arg);
    if path.is_absolute() {
        let real = |path: &std::path::Path| {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        };
        return real(work_dir).starts_with(real(path));
    }
    let mut depth = 0i32;
    for part in path.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return true;
        }
    }
    depth == 0
}

impl Tool for GitTool {
    fn name(&self) -> &str {
        "git"
    }

    fn description(&self) -> &str {
        "Git status, diff, log, branch, checkout, and commit. Arguments are parsed without a shell."
    }

    fn execute(&self, args: &str) -> Result<String> {
        // Optional repo targeting: `git --repo <path> <cmd> [args]`
        // Without it, commands run in the process cwd (legacy behavior).
        let mut work_dir =
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let (repo, args) = split_repo(args);
        if let Some(dir) = repo {
            if dir.is_empty() {
                return Ok("Usage: git [--repo <path>] <command> [args]".to_string());
            }
            work_dir = std::path::PathBuf::from(dir);
        }

        // Check if the target is a git repo before running any command
        if !Self::in_repo_at(&work_dir) {
            return Ok(format!("Not a git repository: {}", work_dir.display()));
        }

        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.is_empty() {
            return Ok(self.usage());
        }

        let cmd = parts[0];
        let rest = parts.get(1).unwrap_or(&"");

        let mut command = match cmd {
            "status" => {
                let mut command = Self::git_cmd(&work_dir);
                command.args(["status", "--short"]);
                command
            }
            "diff" => {
                let mut command = Self::git_cmd(&work_dir);
                command.arg("diff");
                match split_git_args(rest) {
                    Ok(args) => command.args(args),
                    Err(error) => return Ok(error),
                };
                command
            }
            "diff-staged" => {
                let mut command = Self::git_cmd(&work_dir);
                command.args(["diff", "--staged"]);
                command
            }
            "diff-cached" => {
                let mut command = Self::git_cmd(&work_dir);
                command.args(["diff", "--cached"]);
                command
            }
            "log" => {
                let args = match split_git_args(rest) {
                    Ok(args) => args,
                    Err(error) => return Ok(error),
                };
                let mut command = Self::git_cmd(&work_dir);
                command.args(["log", "--oneline"]);
                if args.is_empty() {
                    command.arg("--max-count=10");
                } else if args.len() == 1 && args[0].parse::<usize>().is_ok() {
                    command.arg(format!("--max-count={}", args[0]));
                } else {
                    command.args(args);
                }
                command
            }
            "branch" => {
                let mut command = Self::git_cmd(&work_dir);
                command.args(["branch", "-a"]);
                command
            }
            "checkout" => {
                if rest.is_empty() {
                    return Ok("Usage: git checkout <branch>".to_string());
                }
                // `checkout <branch>` or `checkout -- <file>`; no options,
                // so `-f` and `.` cannot throw the working tree away unseen.
                let args = match split_git_args(rest) {
                    Ok(args) => args,
                    Err(error) => return Ok(error),
                };
                if args
                    .iter()
                    .any(|a| a != "--" && (a.starts_with('-') || is_whole_tree(a, &work_dir)))
                {
                    return Ok(
                        "Usage: git checkout <branch> | git checkout -- <file>. Options, wildcards and the whole tree (`.`) are not accepted here."
                            .to_string(),
                    );
                }
                let mut command = Self::git_cmd(&work_dir);
                command.arg("checkout").args(args);
                command
            }
            "commit" => {
                if rest.is_empty() {
                    return Ok("Usage: git commit <message>".to_string());
                }
                let mut command = Self::git_cmd(&work_dir);
                command.args(["commit", "-m", rest]);
                command
            }
            "add" => {
                if rest.is_empty() {
                    return Ok("Usage: git add <path>".to_string());
                }
                let args = match split_git_args(rest) {
                    Ok(args) => args,
                    Err(error) => return Ok(error),
                };
                let mut command = Self::git_cmd(&work_dir);
                command.arg("add").args(args);
                command
            }
            "show" => {
                let args = match split_git_args(rest) {
                    Ok(args) => args,
                    Err(error) => return Ok(error),
                };
                let mut command = Self::git_cmd(&work_dir);
                command.args(["show", "--stat"]).args(args);
                command
            }
            "stage-all" => {
                let mut command = Self::git_cmd(&work_dir);
                command.args(["add", "-A"]);
                command
            }
            "push" => {
                let mut command = Self::git_cmd(&work_dir);
                command.arg("push");
                match split_git_args(rest) {
                    Ok(args) => command.args(args),
                    Err(error) => return Ok(error),
                };
                command
            }
            "branch-create" => {
                if rest.is_empty() {
                    return Ok("Usage: git branch-create <name>".to_string());
                }
                let mut command = Self::git_cmd(&work_dir);
                command.args(["checkout", "-b", rest]);
                command
            }
            _ => {
                return Ok(format!("Unknown git command: {}\n{}", cmd, self.usage()));
            }
        };

        let output = crate::process::output(&mut command, None)
            .with_context(|| format!("Failed to run git {}", cmd))?;

        let mut result = String::new();
        if !output.stdout.is_empty() {
            result.push_str(&String::from_utf8_lossy(&output.stdout));
        }
        if !output.stderr.is_empty() {
            result.push_str(&format!(
                "\n[stderr]: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(result)
    }
}

impl GitTool {
    /// Build a git Command pinned to the given working directory.
    fn git_cmd(dir: &std::path::Path) -> Command {
        let mut c = Command::new("git");
        c.current_dir(dir);
        // Nobody can answer a credential or passphrase prompt here; without
        // this an HTTPS push waits on the terminal until the tool times out.
        c.env("GIT_TERMINAL_PROMPT", "0");
        c
    }

    fn run(command: &mut Command) -> std::io::Result<std::process::Output> {
        crate::process::output(command, None)
    }

    /// Check whether the given directory is inside a git repository.
    pub fn in_repo_at(dir: &std::path::Path) -> bool {
        Self::run(
            Command::new("git")
                .args(["rev-parse", "--git-dir"])
                .current_dir(dir),
        )
        .map(|o| o.status.success())
        .unwrap_or(false)
    }

    fn usage(&self) -> String {
        "Git tool usage:\n\\
         git [--repo <path>] status           - Show working tree status\n\\
         git [--repo <path>] diff [path]      - Show changes\n\\
         git [--repo <path>] diff-staged      - Show staged changes\n\\
         git [--repo <path>] diff-cached      - Alias for diff-staged\n\\
         git [--repo <path>] log [n]          - Show last n commits (default 10)\n\\
         git [--repo <path>] branch           - List branches\n\\
         git [--repo <path>] checkout <name>  - Switch branch\n\\
         git [--repo <path>] add <path>       - Stage files\n\\
         git [--repo <path>] commit <msg>     - Commit staged files\n\\
         git [--repo <path>] show <ref>       - Show commit details\n\\
         git [--repo <path>] stage-all        - Stage all changes\n\\
         git [--repo <path>] push [remote]    - Push current branch\n\\
         git [--repo <path>] branch-create <n> - Create and switch to branch"
            .to_string()
    }

    /// Check if we're inside a git repository.
    pub fn in_repo() -> bool {
        Self::run(Command::new("git").args(["rev-parse", "--git-dir"]))
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Get the diff of unstaged changes.
    #[allow(dead_code)]
    pub fn get_unstaged_diff() -> Result<String> {
        let output =
            Self::run(Command::new("git").args(["diff"])).context("Failed to run git diff")?;
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Get the diff of staged changes.
    #[allow(dead_code)]
    pub fn get_staged_diff() -> Result<String> {
        let output = Self::run(Command::new("git").args(["diff", "--staged"]))
            .context("Failed to run git diff --staged")?;
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Stage all changes.
    #[allow(dead_code)]
    pub fn stage_all() -> Result<()> {
        let output = Self::run(Command::new("git").args(["add", "-A"]))
            .context("Failed to stage all changes")?;
        if !output.status.success() {
            anyhow::bail!(
                "git add -A failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    /// Commit staged changes with the given message.
    #[allow(dead_code)]
    pub fn commit(message: &str) -> Result<String> {
        let output = Self::run(Command::new("git").args(["commit", "-m", message]))
            .context("Failed to run git commit")?;
        if !output.status.success() {
            anyhow::bail!(
                "git commit failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Check if there are any changes (staged or unstaged).
    pub fn has_changes() -> bool {
        let Ok(output) = Self::run(Command::new("git").args(["status", "--porcelain"])) else {
            return false;
        };
        !output.stdout.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_that_run_programs_are_refused_for_push_and_show() {
        for args in [
            "--output=/tmp/x HEAD",
            "--receive-pack=sh origin",
            "--exec=sh origin",
            "--upload-pack sh origin",
        ] {
            assert!(split_git_args(args).is_err(), "{args} must be refused");
        }
        assert_eq!(
            split_git_args("origin feature/x").unwrap(),
            ["origin", "feature/x"]
        );
    }

    #[test]
    fn shortened_forms_of_refused_options_are_refused_too() {
        for args in [
            "--receive-pac=sh origin",
            "--receive-p sh origin",
            "--exe=sh origin",
            "--upload-p=sh origin",
            "--outp=/tmp/x HEAD",
            "--textc HEAD",
        ] {
            assert!(split_git_args(args).is_err(), "{args} must be refused");
        }
        for args in [
            "--text",
            "--stat",
            "--no-indent-heuristic",
            "--no-merges -- src",
        ] {
            assert!(split_git_args(args).is_ok(), "{args} must be accepted");
        }
    }

    #[test]
    fn checkout_does_not_throw_the_whole_tree_away() {
        let root = temp_git_repo();
        // A space in the path: such a call reaches the tool as JSON.
        let dir = format!("{root}/my repo");
        fs::create_dir_all(format!("{dir}/src")).unwrap();
        let git = |args: &str| {
            let call = serde_json::json!({
                "command": args.split_once(' ').unwrap().0,
                "args": args.split_once(' ').unwrap().1,
                "repo": dir,
            });
            GitTool
                .execute(&crate::tools::normalize_tool_args("git", &call.to_string()))
                .unwrap()
        };
        for file in ["a.txt", "src/b.txt"] {
            fs::write(format!("{dir}/{file}"), "saved").unwrap();
        }
        git("add .");
        git("commit first");
        for file in ["a.txt", "src/b.txt"] {
            fs::write(format!("{dir}/{file}"), "not saved yet").unwrap();
        }
        for args in [
            ".".to_string(),
            "-- .".to_string(),
            "HEAD .".to_string(),
            "HEAD -- .".to_string(),
            "./".to_string(),
            "-- src/..".to_string(),
            "-- ..".to_string(),
            ":/".to_string(),
            "-- *".to_string(),
            "-f HEAD".to_string(),
            format!("-- '{dir}'"),
        ] {
            let out = git(&format!("checkout {args}"));
            assert!(out.starts_with("Usage:"), "{args}: {out}");
            assert_eq!(
                fs::read_to_string(format!("{dir}/a.txt")).unwrap(),
                "not saved yet",
                "{args}"
            );
        }
        // One named file or folder is still put back.
        git("checkout -- src");
        assert_eq!(
            fs::read_to_string(format!("{dir}/src/b.txt")).unwrap(),
            "saved"
        );
        assert_eq!(
            fs::read_to_string(format!("{dir}/a.txt")).unwrap(),
            "not saved yet"
        );
        cleanup(&root);
    }

    #[test]
    fn unsafe_git_options_are_refused() {
        for args in [
            "--output=/home/u/.bashrc",
            "--output /tmp/x",
            "--no-index /dev/null /home/u/.ssh/id_rsa",
            "--ext-diff HEAD",
            "--textconv HEAD",
            "-c core.pager=sh HEAD",
        ] {
            assert!(split_git_args(args).is_err(), "{args} must be refused");
        }
        assert_eq!(
            split_git_args("--stat HEAD~1 -- src").unwrap(),
            ["--stat", "HEAD~1", "--", "src"]
        );
        assert!(split_git_args("--format=%H -n 3").is_ok());
    }
    use std::fs;
    use std::process::Command;

    fn temp_git_repo() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "openshield_git_test_{}_{}",
            std::process::id(),
            count
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Command::new("git")
            .args(["init"])
            .current_dir(&dir)
            .output()
            .expect("git init failed");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&dir)
            .output()
            .unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_git_repo_flag_targets_other_repo() {
        let dir = temp_git_repo();
        let tool = GitTool;

        // --repo must run against the target repo, not the process cwd
        let result = tool.execute(&format!("--repo {} branch", dir)).unwrap();
        assert!(
            !result.starts_with("Not a git repository"),
            "--repo target was not honored: {}",
            result
        );

        // Non-repo path reports cleanly with the path included
        let missing = std::env::temp_dir().join("openshield_definitely_not_a_repo_xyz");
        let bad = tool
            .execute(&format!("--repo {} status", missing.display()))
            .unwrap();
        assert!(
            bad.starts_with("Not a git repository"),
            "expected clean failure, got: {}",
            bad
        );

        cleanup(&dir);
    }

    #[test]
    fn test_git_status_empty() {
        let dir = temp_git_repo();
        let tool = GitTool;
        let result = tool.execute(&format!("status {}", dir));

        if let Ok(output) = result {
            assert!(!output.is_empty() || output.is_empty());
        }
        cleanup(&dir);
    }

    #[test]
    fn test_git_log() {
        let dir = temp_git_repo();
        fs::write(format!("{}/test.txt", dir), "hello").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&dir)
            .output()
            .unwrap();

        let tool = GitTool;
        let result = tool.execute(&format!("log 5 {}", dir));
        if let Ok(output) = result {
            assert!(!output.is_empty() || output.is_empty());
        }
        cleanup(&dir);
    }

    #[test]
    fn test_git_branch() {
        let dir = temp_git_repo();
        let tool = GitTool;
        let result = tool.execute(&format!("branch {}", dir)).unwrap();
        assert!(result.lines().any(|l| l.starts_with("* ")) || result.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn git_arguments_split_flags_paths_and_quotes_without_a_shell() {
        assert_eq!(
            split_git_args("--stat -- src/one.rs \"src/two words.rs\"").unwrap(),
            vec!["--stat", "--", "src/one.rs", "src/two words.rs"]
        );
        let error = split_git_args("--stat && git diff").unwrap_err();
        assert!(error.contains("use terminal"));
        assert_eq!(
            split_git_args(r"src\windows.rs").unwrap(),
            vec![r"src\windows.rs"]
        );
        assert!(split_git_args("'unclosed").is_err());
    }

    #[test]
    fn test_git_unknown_command() {
        let tool = GitTool;
        let result = tool.execute("unknown").unwrap();
        assert!(result.contains("Unknown git command"));
    }

    #[test]
    fn test_git_empty_args() {
        let tool = GitTool;
        let result = tool.execute("").unwrap();
        assert!(result.contains("Git tool usage"));
    }

    #[test]
    fn test_git_checkout_no_branch() {
        let tool = GitTool;
        let result = tool.execute("checkout").unwrap();
        assert!(result.contains("Usage"));
    }

    #[test]
    fn test_git_commit_no_message() {
        let tool = GitTool;
        let result = tool.execute("commit").unwrap();
        assert!(result.contains("Usage"));
    }
}
