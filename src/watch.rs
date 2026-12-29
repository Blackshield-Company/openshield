//! Watch Mode — Auto-run commands on file changes.
//!
//! Polls the project directory and runs a command (test, lint, build or
//! one of your own) once the files have stopped changing.

use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Watch configuration.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub path: String,
    pub debounce_ms: u64,
    pub command: WatchCommand,
}

#[derive(Debug, Clone)]
pub enum WatchCommand {
    Test,
    Lint,
    Build,
    Custom(String),
}

impl std::fmt::Display for WatchCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WatchCommand::Test => write!(f, "test"),
            WatchCommand::Lint => write!(f, "lint"),
            WatchCommand::Build => write!(f, "build"),
            WatchCommand::Custom(c) => write!(f, "{}", c),
        }
    }
}

/// How often the directory is looked at.
const POLL: Duration = Duration::from_millis(250);

/// Directories that hold build output, dependencies or tool state, not
/// sources. Watching them makes a command's own output start it again.
const SKIPPED_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "venv",
    "__pycache__",
    "vendor",
];

/// Deepest directory level looked into.
const MAX_DEPTH: usize = 64;

/// Size and modification time of every watched file.
type Snapshot = HashMap<PathBuf, (SystemTime, u64)>;

/// Run watch mode until interrupted.
pub fn run_watch(config: WatchConfig) -> Result<()> {
    let root = Path::new(&config.path);
    if !root.is_dir() {
        anyhow::bail!("{} is not a directory", config.path);
    }
    // Known before the first change, not after it.
    let line = command_line(&config.command, root)?;

    println!(
        "👁️  Watching {} for changes... (Ctrl+C to stop)",
        config.path
    );
    println!("   Runs: {line}");

    let mut snapshot = scan(root);
    let mut settle = Settle::new(Duration::from_millis(config.debounce_ms));

    loop {
        std::thread::sleep(POLL);

        let now = scan(root);
        settle.note(changes(&snapshot, &now), Instant::now());
        snapshot = now;

        let Some(changed) = settle.due(Instant::now()) else {
            continue;
        };
        println!();
        println!("🔄 Changed: {}", describe(&changed, root));
        match run_command(&line, root) {
            Ok(true) => println!("✅ {line}: ok"),
            Ok(false) => println!("❌ {line}: failed"),
            Err(e) => eprintln!("❌ Could not run `{line}`: {e:#}"),
        }
        // What the command wrote itself (a lock file, generated code) is
        // not a reason to run it again. An edit made while it ran is taken
        // up with it; save again to run once more.
        snapshot = scan(root);
        println!();
        println!("👁️  Watching...");
    }
}

/// Collects changes and gives them out once the files have been quiet for
/// the debounce time. A change is never dropped: one that arrives while
/// the time has not passed waits and restarts the wait. (Changes seen less
/// than the debounce time after the last run, or after the start, were
/// once forgotten for good.)
struct Settle {
    quiet: Duration,
    pending: BTreeSet<PathBuf>,
    last_change: Option<Instant>,
}

impl Settle {
    fn new(quiet: Duration) -> Self {
        Self {
            quiet,
            pending: BTreeSet::new(),
            last_change: None,
        }
    }

    fn note(&mut self, changed: Vec<PathBuf>, now: Instant) {
        if changed.is_empty() {
            return;
        }
        self.pending.extend(changed);
        self.last_change = Some(now);
    }

    fn due(&mut self, now: Instant) -> Option<Vec<PathBuf>> {
        let last = self.last_change?;
        if now.duration_since(last) < self.quiet {
            return None;
        }
        self.last_change = None;
        Some(std::mem::take(&mut self.pending).into_iter().collect())
    }
}

/// The files under `root`. Whatever cannot be read (a directory removed
/// while it is listed, no permission) is left out instead of ending the
/// watch. Links are not followed, so a link to a parent cannot loop.
fn scan(root: &Path) -> Snapshot {
    let mut files = Snapshot::new();
    scan_dir(root, 0, &mut files);
    files
}

fn scan_dir(dir: &Path, depth: usize, out: &mut Snapshot) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            // Hidden directories are tool state (.git, .venv, .next, .idea).
            if name.starts_with('.') || SKIPPED_DIRS.contains(&name.as_ref()) {
                continue;
            }
            scan_dir(&entry.path(), depth + 1, out);
        } else if kind.is_file()
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
        {
            out.insert(entry.path(), (modified, meta.len()));
        }
    }
}

/// Files that are new, gone, or different in time or size.
fn changes(before: &Snapshot, after: &Snapshot) -> Vec<PathBuf> {
    let mut changed: Vec<PathBuf> = after
        .iter()
        .filter(|(path, state)| before.get(*path) != Some(state))
        .map(|(path, _)| path.clone())
        .chain(
            before
                .keys()
                .filter(|path| !after.contains_key(*path))
                .cloned(),
        )
        .collect();
    changed.sort();
    changed
}

/// A short list of what changed, with forward slashes on every system.
fn describe(changed: &[PathBuf], root: &Path) -> String {
    const SHOWN: usize = 5;
    let mut names: Vec<String> = changed
        .iter()
        .take(SHOWN)
        .map(|path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .display()
                .to_string()
                .replace(std::path::MAIN_SEPARATOR, "/")
        })
        .collect();
    if changed.len() > SHOWN {
        names.push(format!("and {} more", changed.len() - SHOWN));
    }
    names.join(", ")
}

/// The shell command for `command` in the project at `root`. `test`,
/// `lint` and `build` depend on what kind of project it is; they were
/// cargo commands whatever was being watched.
fn command_line(command: &WatchCommand, root: &Path) -> Result<String> {
    let has = |name: &str| root.join(name).exists();
    let (test, lint, build) = if has("Cargo.toml") {
        (
            "cargo test",
            "cargo clippy -- -D warnings",
            Some("cargo build"),
        )
    } else if has("package.json") {
        ("npm test", "npm run lint", Some("npm run build"))
    } else if has("go.mod") {
        ("go test ./...", "go vet ./...", Some("go build ./..."))
    } else if has("pyproject.toml") || has("setup.py") || has("pytest.ini") {
        ("python -m pytest", "ruff check .", None)
    } else {
        ("", "", None)
    };
    let known = |line: &str| -> Result<String> {
        if line.is_empty() {
            anyhow::bail!(
                "No {command} command is known for {} (no Cargo.toml, package.json, go.mod or pyproject.toml there). Give one with --cmd '<command>'",
                root.display()
            );
        }
        Ok(line.to_string())
    };
    match command {
        WatchCommand::Test => known(test),
        WatchCommand::Lint => known(lint),
        WatchCommand::Build => known(build.unwrap_or("")),
        WatchCommand::Custom(line) if line.trim().is_empty() => {
            anyhow::bail!("Empty custom command")
        }
        WatchCommand::Custom(line) => Ok(line.trim().to_string()),
    }
}

/// Run `line` in `dir` through the shell, so quotes, `&&` and pipes work,
/// with its output shown as it comes. Returns whether it succeeded.
fn run_command(line: &str, dir: &Path) -> Result<bool> {
    let mut command = if cfg!(windows) {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", line]);
        command
    } else {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", line]);
        command
    };
    let status = command
        .current_dir(dir)
        .status()
        .with_context(|| format!("starting `{line}`"))?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn new_changed_and_deleted_files_are_seen_and_output_folders_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/a.rs"), "a");
        write(&root.join("src/b.rs"), "b");
        write(&root.join("target/debug/out"), "x");
        write(&root.join(".git/index"), "x");
        write(&root.join("web/node_modules/pkg/index.js"), "x");
        let before = scan(root);
        assert_eq!(before.len(), 2, "{before:?}");
        assert!(changes(&before, &scan(root)).is_empty());

        write(&root.join("src/a.rs"), "a longer text");
        std::fs::remove_file(root.join("src/b.rs")).unwrap();
        write(&root.join("src/deep/c.rs"), "c");
        // Output written by a build is not a change.
        write(&root.join("target/debug/out2"), "x");
        write(&root.join(".git/index"), "changed");

        let changed = changes(&before, &scan(root));
        assert_eq!(
            changed,
            vec![
                root.join("src/a.rs"),
                root.join("src/b.rs"),
                root.join("src/deep/c.rs")
            ]
        );
        assert_eq!(
            describe(&changed, root),
            "src/a.rs, src/b.rs, src/deep/c.rs"
        );
        let many: Vec<PathBuf> = (0..9).map(|n| root.join(format!("f{n}"))).collect();
        assert!(describe(&many, root).ends_with("and 4 more"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_parent_does_not_loop_and_a_vanished_folder_does_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("src/a.rs"), "a");
        std::os::unix::fs::symlink(root, root.join("src/up")).unwrap();
        assert_eq!(scan(root).len(), 1);
        assert!(scan(&root.join("not-there")).is_empty());
    }

    #[test]
    fn changes_wait_for_quiet_and_none_is_lost() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut settle = Settle::new(Duration::from_millis(1000));
        assert_eq!(settle.due(at(0)), None);

        // A change right after the start is kept.
        settle.note(vec![PathBuf::from("a")], at(10));
        assert_eq!(settle.due(at(500)), None);
        // Another one restarts the wait.
        settle.note(vec![PathBuf::from("b"), PathBuf::from("a")], at(600));
        settle.note(vec![], at(900));
        assert_eq!(settle.due(at(1500)), None);
        assert_eq!(
            settle.due(at(1600)),
            Some(vec![PathBuf::from("a"), PathBuf::from("b")])
        );
        // Given out once.
        assert_eq!(settle.due(at(5000)), None);

        // One just after a run is kept too.
        settle.note(vec![PathBuf::from("c")], at(5001));
        assert_eq!(settle.due(at(6001)), Some(vec![PathBuf::from("c")]));
    }

    #[test]
    fn the_command_fits_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let error = command_line(&WatchCommand::Test, root)
            .unwrap_err()
            .to_string();
        assert!(error.contains("--cmd"), "{error}");
        // A command of your own needs no project.
        assert_eq!(
            command_line(&WatchCommand::Custom(" make check ".into()), root).unwrap(),
            "make check"
        );
        assert!(command_line(&WatchCommand::Custom("  ".into()), root).is_err());

        write(&root.join("pyproject.toml"), "");
        assert_eq!(
            command_line(&WatchCommand::Test, root).unwrap(),
            "python -m pytest"
        );
        assert!(command_line(&WatchCommand::Build, root).is_err());
        write(&root.join("package.json"), "{}");
        assert_eq!(
            command_line(&WatchCommand::Lint, root).unwrap(),
            "npm run lint"
        );
        write(&root.join("Cargo.toml"), "");
        assert_eq!(
            command_line(&WatchCommand::Build, root).unwrap(),
            "cargo build"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_command_runs_in_the_watched_folder_through_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(run_command("echo 'two words' > made.txt && test -f made.txt", root).unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join("made.txt")).unwrap(),
            "two words\n"
        );
        assert!(!run_command("exit 3", root).unwrap());
    }
}
