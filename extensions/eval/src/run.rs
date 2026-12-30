use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::harness::{Limits, build_harness};
use crate::record::{RunRecord, broke_tests, derive_status, load_results, write_results_bundle};
use crate::scope::{collateral_files, is_state_path, stray_files, walk_files};
use crate::suite::{Task, load_suite};

const TEST_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub suite: PathBuf,
    pub tasks: Vec<String>,
    pub harnesses: Vec<String>,
    pub jobs: usize,
    pub timeout_secs: u64,
    pub max_turns: u64,
    pub out: PathBuf,
    pub keep_workdirs: bool,
    pub openshield_bin: PathBuf,
    pub opencode_bin: PathBuf,
    pub config_home: Option<PathBuf>,
    pub resume: bool,
    pub cache: Option<PathBuf>,
    pub openshield_model: String,
    pub opencode_model: String,
}

struct Job {
    task: Task,
    harness: String,
    model: String,
}

struct Store {
    out: PathBuf,
    records: Mutex<Vec<RunRecord>>,
}

impl Store {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<RunRecord>> {
        self.records.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn contains(&self, task: &str, harness: &str) -> bool {
        self.lock()
            .iter()
            .any(|record| record.task_id == task && record.harness == harness)
    }

    fn upsert(&self, record: RunRecord) -> anyhow::Result<()> {
        let mut records = self.lock();
        if let Some(slot) = records
            .iter_mut()
            .find(|item| item.task_id == record.task_id && item.harness == record.harness)
        {
            *slot = record;
        } else {
            records.push(record);
        }
        records.sort_by(|a, b| (&a.task_id, &a.harness).cmp(&(&b.task_id, &b.harness)));
        write_results_bundle(&self.out, &records)
    }
}

pub fn run_arena(opts: &RunOptions) -> anyhow::Result<Vec<RunRecord>> {
    let tasks = select_tasks(load_suite(&opts.suite)?, &opts.tasks)?;
    let harnesses = normalize_harnesses(&opts.harnesses)?;
    std::fs::create_dir_all(&opts.out)?;
    let opts = &with_absolute_paths(opts)?;
    let results_path = opts.out.join("results.json");
    let existing = load_results(&results_path)?;
    let store = Arc::new(Store {
        out: opts.out.clone(),
        records: Mutex::new(existing),
    });

    let mut jobs = Vec::new();
    for task in tasks {
        for harness in &harnesses {
            if opts.resume && store.contains(&task.id, harness) {
                eprintln!("heatrun: skip {}/{} (resume)", task.id, harness);
                continue;
            }
            let model = if harness == "openshield" {
                opts.openshield_model.clone()
            } else {
                opts.opencode_model.clone()
            };
            jobs.push(Job {
                task: task.clone(),
                harness: harness.clone(),
                model,
            });
        }
    }

    if jobs.is_empty() {
        let records = store.lock().clone();
        write_results_bundle(&opts.out, &records)?;
        return Ok(records);
    }

    let (tx, rx) = std::sync::mpsc::channel::<Job>();
    for job in jobs {
        tx.send(job)?;
    }
    drop(tx);
    let rx = Arc::new(Mutex::new(rx));
    let workers = opts.jobs.max(1);
    let mut handles = Vec::new();
    for _ in 0..workers {
        let rx = Arc::clone(&rx);
        let store = Arc::clone(&store);
        let opts = opts.clone();
        handles.push(thread::spawn(move || worker(rx, store, opts)));
    }
    for handle in handles {
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("heatrun worker panicked"))??;
    }
    let records = store.lock().clone();
    write_results_bundle(&opts.out, &records)?;
    Ok(records)
}

/// Setup, tests and harnesses all run inside the checkout, where a relative
/// path given to `heatrun run` means another place.
fn with_absolute_paths(opts: &RunOptions) -> anyhow::Result<RunOptions> {
    let mut opts = opts.clone();
    opts.out = std::path::absolute(&opts.out)?;
    if let Some(cache) = &mut opts.cache {
        *cache = std::path::absolute(&*cache)?;
    }
    if let Some(home) = &mut opts.config_home {
        *home = std::path::absolute(&*home)?;
    }
    for bin in [&mut opts.openshield_bin, &mut opts.opencode_bin] {
        // A bare name is looked up in PATH.
        if bin.components().count() > 1 || bin.starts_with(".") {
            *bin = std::path::absolute(&*bin)?;
        }
    }
    Ok(opts)
}

fn worker(
    rx: Arc<Mutex<std::sync::mpsc::Receiver<Job>>>,
    store: Arc<Store>,
    opts: RunOptions,
) -> anyhow::Result<()> {
    loop {
        let job = {
            let guard = rx.lock().unwrap_or_else(|err| err.into_inner());
            guard.recv()
        };
        let Ok(job) = job else {
            return Ok(());
        };
        let record =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_pair(&job, &opts)));
        let record = match record {
            Ok(record) => record,
            Err(_) => {
                let mut record = RunRecord::blank(
                    &job.task.id,
                    &job.task.source,
                    &job.task.origin,
                    &job.harness,
                    &job.model,
                );
                record.status = "harness_error".to_string();
                record.error = Some("worker panicked".to_string());
                record
            }
        };
        eprintln!(
            "heatrun: done {}/{} status={}",
            record.task_id, record.harness, record.status
        );
        store.upsert(record)?;
    }
}

fn execute_pair(job: &Job, opts: &RunOptions) -> RunRecord {
    let task = &job.task;
    let mut record = RunRecord::blank(
        &task.id,
        &task.source,
        &task.origin,
        &job.harness,
        &job.model,
    );
    let work = opts
        .out
        .join("work")
        .join(sanitize(&task.id))
        .join(sanitize(&job.harness));
    let repo = work.join("repo");
    let env_dir = work.join("env");
    let runs = opts
        .out
        .join("runs")
        .join(sanitize(&task.id))
        .join(sanitize(&job.harness));
    let cleanup = || {
        if !opts.keep_workdirs {
            let _ = std::fs::remove_dir_all(&work);
            if let Some(parent) = work.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    };
    if let Err(err) = std::fs::create_dir_all(&env_dir) {
        record.error = Some(err.to_string());
        cleanup();
        return record;
    }
    if let Err(err) = std::fs::create_dir_all(&runs) {
        record.error = Some(err.to_string());
        cleanup();
        return record;
    }

    let cache = cache_dir(&opts.out, opts.cache.as_deref());
    let repo_spec = resolve_repo(&task.repo, &opts.suite);
    let base = match checkout_task(&repo_spec, &task.base_commit, &cache, &repo) {
        Ok(base) => base,
        Err(err) => {
            record.error = Some(err.to_string());
            cleanup();
            return record;
        }
    };
    if let Err(err) = assert_hidden_absent(&repo, &task.hidden_dir) {
        record.error = Some(err.to_string());
        cleanup();
        return record;
    }

    if let Some(setup) = task.setup.as_deref().filter(|s| !s.trim().is_empty()) {
        let step = run_shell(setup, &repo, &env_dir, None, &runs.join("setup.log"));
        if step.timed_out || step.exit_code != Some(0) {
            record.error = Some(
                step.error
                    .unwrap_or_else(|| format!("setup failed ({})", step.exit_code.unwrap_or(-1))),
            );
            cleanup();
            return record;
        }
    }

    record.regression_before = run_regression(
        task.regression_cmd.as_deref(),
        &repo,
        &env_dir,
        &runs.join("regression_before.log"),
    );
    let _ = record_git_status(&repo, &runs.join("git_status_before.log"));
    if let Err(err) = assert_hidden_absent(&repo, &task.hidden_dir) {
        record.error = Some(err.to_string());
        cleanup();
        return record;
    }

    let timeout = task.timeout_secs.unwrap_or(opts.timeout_secs);
    let limits = Limits {
        timeout_secs: timeout,
        max_turns: opts.max_turns,
        model: job.model.clone(),
        env_dir: env_dir.clone(),
        config_home: opts.config_home.clone(),
    };
    let harness = match build_harness(&job.harness, &opts.openshield_bin, &opts.opencode_bin) {
        Ok(harness) => harness,
        Err(err) => {
            record.status = "harness_error".to_string();
            record.error = Some(err.to_string());
            cleanup();
            return record;
        }
    };
    let transcript = runs.join("transcript.jsonl");
    let stderr_log = runs.join("stderr.log");
    let started = Instant::now();
    let step = spawn_harness(
        harness.as_ref(),
        &task.agent_prompt(),
        &repo,
        &limits,
        &transcript,
        &stderr_log,
        Duration::from_secs(timeout),
    );
    record.wall_secs = started.elapsed().as_secs();
    let mut metrics = harness.parse(&transcript);
    metrics.exit_code = step.exit_code;
    metrics.timed_out = step.timed_out;
    if metrics.error.is_none() {
        metrics.error = step.error.clone();
    }
    record.apply_metrics(&metrics);
    if step.spawn_failed {
        record.status = "harness_error".to_string();
        record.error = step.error;
        let _ = std::fs::write(runs.join("agent.diff"), b"");
        let _ = std::fs::write(runs.join("hidden_test.log"), b"");
        let _ = std::fs::write(runs.join("regression_after.log"), b"");
        cleanup();
        return record;
    }

    // The list of files first: it says what the agent touched even when the
    // text of the diff cannot be had.
    let diff = changed_files(&repo, &base).and_then(|(files, untracked)| {
        record.collateral_files = collateral_files(&files, &task.scope, &task.hidden_paths());
        record.stray_files = stray_files(&files, &untracked);
        record.changed_files = files;
        write_diff(&repo, &base, &runs.join("agent.diff"))
    });
    match diff {
        Ok((added, removed)) => {
            record.diff_lines_added = added;
            record.diff_lines_removed = removed;
        }
        Err(err) => {
            record.error = Some(err.to_string());
        }
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["reset", "-q"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status();

    record.regression_after = run_regression(
        task.regression_cmd.as_deref(),
        &repo,
        &env_dir,
        &runs.join("regression_after.log"),
    );
    record.broke_tests = broke_tests(record.regression_before, record.regression_after);

    if let Err(err) = copy_hidden(&task.hidden_dir, &repo) {
        record.error = Some(format!("copy hidden files: {err}"));
    }
    let test = run_shell(
        &task.test_cmd,
        &repo,
        &env_dir,
        Some(Duration::from_secs(TEST_TIMEOUT_SECS)),
        &runs.join("hidden_test.log"),
    );
    record.hidden_test_pass = test.exit_code == Some(0) && !test.timed_out;
    if test.timed_out {
        record.error = Some(
            record
                .error
                .unwrap_or_else(|| "hidden test timed out".to_string()),
        );
    }
    let harness_failed = !step.timed_out && step.exit_code.is_some_and(|code| code != 0);
    record.status = derive_status(
        false,
        step.timed_out,
        harness_failed,
        record.hidden_test_pass,
    )
    .to_string();
    cleanup();
    record
}

/// The paths in a NUL-separated list, without harness state. A name that is
/// not UTF-8 is still a file the agent left, so it is listed as well as it can
/// be written.
fn parse_git_paths(bytes: &[u8]) -> Vec<String> {
    let mut files = Vec::new();
    for raw in bytes.split(|byte| *byte == 0).filter(|raw| !raw.is_empty()) {
        let path = String::from_utf8_lossy(raw);
        if !is_state_path(&path) {
            files.push(path.into_owned());
        }
    }
    files.sort();
    files.dedup();
    files
}

fn list_untracked(repo: &Path) -> anyhow::Result<Vec<String>> {
    let output = git(repo)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()?;
    if !output.status.success() {
        anyhow::bail!("git ls-files failed: {}", tail(&output.stderr));
    }
    Ok(parse_git_paths(&output.stdout))
}

/// Every file that differs from `base`, and those git does not track.
fn changed_files(repo: &Path, base: &str) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let untracked = list_untracked(repo)?;
    let add = git(repo).args(["add", "-A", "-N"]).output()?;
    if !add.status.success() {
        anyhow::bail!("git add -A -N failed: {}", tail(&add.stderr));
    }
    let names = git(repo)
        .args(["diff", "--name-only", "-z", "--no-renames", base])
        .output()?;
    if !names.status.success() {
        anyhow::bail!("git diff --name-only failed: {}", tail(&names.stderr));
    }
    Ok((parse_git_paths(&names.stdout), untracked))
}

/// Write the diff against `base` to `dest`; lines added and removed. Harness
/// state is left out by pattern: naming the changed files would exceed the
/// length of a command line when there are very many.
fn write_diff(repo: &Path, base: &str, dest: &Path) -> anyhow::Result<(u64, u64)> {
    let output = git(repo)
        .args(["diff", "--no-renames"])
        // Not the user's own diff program, converters or colours.
        .args(["--no-ext-diff", "--no-textconv", "--no-color"])
        .args([base, "--", "."])
        .args(
            [".opencode", ".openshield", ".heatrun*"]
                .iter()
                .flat_map(|name| {
                    [
                        format!(":(exclude,glob)**/{name}"),
                        format!(":(exclude,glob)**/{name}/**"),
                    ]
                }),
        )
        .output()?;
    if !output.status.success() {
        anyhow::bail!("git diff failed: {}", tail(&output.stderr));
    }
    let diff = output.stdout;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dest, &diff)?;
    Ok(count_diff_lines(&String::from_utf8_lossy(&diff)))
}

pub fn count_diff_lines(diff: &str) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn record_git_status(repo: &Path, dest: &Path) -> anyhow::Result<()> {
    let output = git(repo).args(["status", "--porcelain"]).output()?;
    std::fs::write(dest, &output.stdout)?;
    Ok(())
}

fn run_regression(cmd: Option<&str>, repo: &Path, env_dir: &Path, log: &Path) -> Option<bool> {
    let Some(cmd) = cmd.filter(|s| !s.trim().is_empty()) else {
        let _ = std::fs::write(log, b"");
        return None;
    };
    let step = run_shell(
        cmd,
        repo,
        env_dir,
        Some(Duration::from_secs(TEST_TIMEOUT_SECS)),
        log,
    );
    Some(step.exit_code == Some(0) && !step.timed_out)
}

struct ShellStep {
    exit_code: Option<i32>,
    timed_out: bool,
    spawn_failed: bool,
    error: Option<String>,
}

fn run_shell(
    script: &str,
    cwd: &Path,
    env_dir: &Path,
    timeout: Option<Duration>,
    log: &Path,
) -> ShellStep {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc").arg(script);
    cmd.current_dir(cwd);
    cmd.env("HEATRUN_ENV", env_dir);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    spawn_logged(&mut cmd, log, log, timeout)
}

fn spawn_harness(
    harness: &dyn crate::harness::Harness,
    prompt: &str,
    repo: &Path,
    limits: &Limits,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> ShellStep {
    let mut cmd = harness.command(prompt, repo, limits);
    spawn_logged(&mut cmd, stdout_path, stderr_path, Some(timeout))
}

fn spawn_logged(
    cmd: &mut Command,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Option<Duration>,
) -> ShellStep {
    if let Some(parent) = stdout_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stdout = match std::fs::File::create(stdout_path) {
        Ok(file) => file,
        Err(err) => {
            return ShellStep {
                exit_code: None,
                timed_out: false,
                spawn_failed: true,
                error: Some(err.to_string()),
            };
        }
    };
    let stderr = if stdout_path == stderr_path {
        match stdout.try_clone() {
            Ok(file) => file,
            Err(err) => {
                return ShellStep {
                    exit_code: None,
                    timed_out: false,
                    spawn_failed: true,
                    error: Some(err.to_string()),
                };
            }
        }
    } else {
        match std::fs::File::create(stderr_path) {
            Ok(file) => file,
            Err(err) => {
                return ShellStep {
                    exit_code: None,
                    timed_out: false,
                    spawn_failed: true,
                    error: Some(err.to_string()),
                };
            }
        }
    };
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(stdout));
    cmd.stderr(Stdio::from(stderr));
    prepare_group(cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ShellStep {
                exit_code: None,
                timed_out: false,
                spawn_failed: true,
                error: Some(err.to_string()),
            };
        }
    };
    let pgid = child.id();
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return ShellStep {
                    exit_code: status.code(),
                    timed_out: false,
                    spawn_failed: false,
                    error: None,
                };
            }
            Ok(None) => {
                if let Some(limit) = timeout
                    && start.elapsed() > limit
                {
                    kill_group(pgid);
                    let _ = child.wait();
                    return ShellStep {
                        exit_code: None,
                        timed_out: true,
                        spawn_failed: false,
                        error: Some(format!("timed out after {}s", limit.as_secs())),
                    };
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                kill_group(pgid);
                return ShellStep {
                    exit_code: None,
                    timed_out: false,
                    spawn_failed: true,
                    error: Some(err.to_string()),
                };
            }
        }
    }
}

#[cfg(unix)]
fn prepare_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn prepare_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn kill_group(pgid: u32) {
    let Ok(pid) = i32::try_from(pgid) else {
        return;
    };
    if pid <= 0 {
        return;
    }
    let group = -pid;
    // SAFETY: `group` is a negative process-group id, not a raw pointer.
    unsafe {
        libc::kill(group, libc::SIGTERM);
    }
    thread::sleep(Duration::from_millis(200));
    unsafe {
        libc::kill(group, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_group(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .status();
}

/// A checkout of `commit` in `dest`, with the history up to it and nothing
/// later: the fix and its tests are often the very next commits, and the
/// agent can read all that is in the repository. The full commit id.
fn checkout_task(repo: &str, commit: &str, cache: &Path, dest: &Path) -> anyhow::Result<String> {
    let mirror = ensure_mirror(repo, cache)?;
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = |cmd: &mut Command, what: &str| -> anyhow::Result<String> {
        let output = cmd.output()?;
        if !output.status.success() {
            anyhow::bail!("{what} failed: {}", tail(&output.stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let base = text(
        git(&mirror)
            .args(["rev-parse", "--verify", "--end-of-options"])
            .arg(format!("{commit}^{{commit}}")),
        &format!("looking up commit {commit}"),
    )?;
    // Builds that take their version from the last tag need the older ones.
    let tags = text(
        git(&mirror).args([
            "for-each-ref",
            "--format=+%(refname):%(refname)",
            "--merged",
            &base,
            "refs/tags",
        ]),
        "listing tags",
    )?;
    text(git_raw().args(["init", "-q"]).arg(dest), "git init")?;
    let mut fetch = git(dest)
        // Protocol 2 hands out a commit that no branch points at.
        .args([
            "-c",
            "protocol.version=2",
            "fetch",
            "-q",
            "--no-tags",
            "--stdin",
        ])
        .arg(&mirror)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = fetch.stdin.take() {
        use std::io::Write;
        // A fetch that has already failed says why below.
        let _ = write!(stdin, "{base}\n{tags}\n");
    }
    let fetched = fetch.wait_with_output()?;
    if !fetched.status.success() {
        anyhow::bail!("git fetch of {base} failed: {}", tail(&fetched.stderr));
    }
    text(
        git(dest).args(["checkout", "-q", "--detach", &base]),
        "git checkout",
    )?;
    // It names the mirror, which has the later commits.
    std::fs::remove_file(dest.join(".git").join("FETCH_HEAD"))?;
    Ok(base)
}

fn ensure_mirror(repo: &str, cache: &Path) -> anyhow::Result<PathBuf> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|err| err.into_inner());
    std::fs::create_dir_all(cache)?;
    let dest = cache.join(format!("{}.git", cache_key(repo)));
    if dest.join("HEAD").is_file() {
        return Ok(dest);
    }
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    let output = git_raw()
        .args(["clone", "--bare", repo])
        .arg(&dest)
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "git clone --bare failed for {}: {}",
            redact_repo(repo),
            tail(&output.stderr)
        );
    }
    Ok(dest)
}

fn assert_hidden_absent(repo: &Path, hidden: &Path) -> anyhow::Result<()> {
    if !hidden.is_dir() {
        return Ok(());
    }
    for rel in walk_files(hidden)? {
        let src = hidden.join(&rel);
        let dst = repo.join(&rel);
        if dst.is_file() {
            let existing = std::fs::read(&dst)?;
            let secret = std::fs::read(&src)?;
            if existing == secret {
                anyhow::bail!(
                    "hidden content already present at {} (refusing to run the agent)",
                    rel.display()
                );
            }
        }
    }
    Ok(())
}

fn copy_hidden(hidden: &Path, repo: &Path) -> anyhow::Result<()> {
    if !hidden.is_dir() {
        return Ok(());
    }
    for rel in walk_files(hidden)? {
        let src = hidden.join(&rel);
        let dst = repo.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, &dst)?;
    }
    Ok(())
}

fn git(repo: &Path) -> Command {
    let mut cmd = git_raw();
    cmd.arg("-C").arg(repo);
    cmd
}

fn git_raw() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn cache_dir(out: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    out.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".heatrun-cache")
}

fn cache_key(repo: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    repo.hash(&mut hasher);
    let mut sanitized: String = repo
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() > 80 {
        sanitized.truncate(80);
    }
    format!("{sanitized}-{:x}", hasher.finish())
}

fn sanitize(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.chars().all(|ch| ch == '.') {
        out = "task".to_string();
    }
    out
}

fn resolve_repo(repo: &str, suite: &Path) -> String {
    if repo.contains("://") || Path::new(repo).is_absolute() {
        return repo.to_string();
    }
    if Path::new(repo).exists() {
        return repo.to_string();
    }
    let from_suite = suite.join(repo);
    if from_suite.exists() {
        return from_suite.to_string_lossy().into_owned();
    }
    repo.to_string()
}

fn redact_repo(repo: &str) -> String {
    if let Some(scheme) = repo.find("://")
        && let Some(at) = repo[scheme + 3..].find('@')
    {
        let start = scheme + 3;
        return format!("{}***{}", &repo[..start], &repo[start + at..]);
    }
    repo.to_string()
}

fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    let count = text.chars().count();
    if count <= 400 {
        text.to_string()
    } else {
        text.chars().skip(count - 400).collect()
    }
}

fn select_tasks(all: Vec<Task>, ids: &[String]) -> anyhow::Result<Vec<Task>> {
    if ids.is_empty() {
        return Ok(all);
    }
    let mut out = Vec::new();
    for id in ids {
        if out.iter().any(|task: &Task| &task.id == id) {
            continue;
        }
        match all.iter().find(|task| &task.id == id) {
            Some(task) => out.push(task.clone()),
            None => anyhow::bail!("unknown task id {id}"),
        }
    }
    Ok(out)
}

fn normalize_harnesses(names: &[String]) -> anyhow::Result<Vec<String>> {
    if names.is_empty() {
        anyhow::bail!("no harness selected");
    }
    let mut out = Vec::new();
    for name in names {
        for part in name.split(',') {
            let part = part.trim();
            if part.is_empty() || out.iter().any(|item| item == part) {
                continue;
            }
            if part != "openshield" && part != "opencode" {
                anyhow::bail!("unknown harness {part}");
            }
            out.push(part.to_string());
        }
    }
    if out.is_empty() {
        anyhow::bail!("no harness selected");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "heatrun-it-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn dot_only_names_stay_inside_output_directories() {
        let root = temp_root();
        for kind in ["work", "runs"] {
            let case_root = root.join(kind);
            let base = case_root.join("out").join(kind);
            std::fs::create_dir_all(&base).unwrap();
            let sentinel = case_root.join("keep");
            std::fs::write(&sentinel, "keep").unwrap();
            let path = base.join(sanitize("..")).join(sanitize(".."));
            let _ = std::fs::remove_dir_all(path);
            assert!(
                sentinel.is_file(),
                "{kind} path escaped its output directory"
            );
        }
        for value in [".", "..", "...", "....."] {
            let sanitized = sanitize(value);
            assert!(
                sanitized.chars().any(|ch| ch != '.'),
                "{value:?} sanitized to unsafe component {sanitized:?}"
            );
        }
        for value in ["a.b", ".hidden", "v1.2", "plain-task", "under_score"] {
            assert_eq!(sanitize(value), value);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::write(path.join("src").join("app.txt"), "base\n").unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(path)
                .env("GIT_AUTHOR_NAME", "heatrun")
                .env("GIT_AUTHOR_EMAIL", "heatrun@example.com")
                .env("GIT_COMMITTER_NAME", "heatrun")
                .env("GIT_COMMITTER_EMAIL", "heatrun@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "heatrun@example.com"]);
        run(&["config", "user.name", "heatrun"]);
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
    }

    fn rev(path: &Path) -> String {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn diff_capture_preserves_git_filenames_and_literal_pathspecs() {
        let root = temp_root();
        let repo = root.join("repo");
        init_repo(&repo);
        let base = rev(&repo);
        #[cfg(unix)]
        let cases = [
            (":(glob)ordinary.txt", "literal-content"),
            ("line\nbreak.txt", "newline-content"),
            ("ordinary.txt", "ordinary-content"),
        ];
        #[cfg(windows)]
        let cases = [
            ("[glob]ordinary.txt", "literal-content"),
            ("line break.txt", "space-content"),
            ("ordinary.txt", "ordinary-content"),
            ("unicodé.txt", "unicode-content"),
        ];
        for (path, contents) in cases {
            std::fs::write(repo.join(path), format!("{contents}\n")).unwrap();
        }

        let dest = root.join("agent.diff");
        let (files, untracked) = changed_files(&repo, &base).unwrap();
        let counted = write_diff(&repo, &base, &dest).unwrap();
        let expected = cases
            .iter()
            .map(|(path, _)| path.to_string())
            .collect::<Vec<_>>();
        assert_eq!(files, expected);
        assert_eq!(untracked, expected);
        let diff = std::fs::read_to_string(dest).unwrap();
        for (_, contents) in cases {
            assert!(diff.contains(&format!("+{contents}")));
        }
        assert_eq!(counted, (cases.len() as u64, 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_path_parser_preserves_newlines() {
        assert_eq!(
            parse_git_paths(b"line\nbreak.txt\0"),
            vec!["line\nbreak.txt".to_string()]
        );
        assert_eq!(parse_git_paths(b"caf\xe9.txt\0a\0").len(), 2);
    }

    /// Thousands of new files, harness state and a user's own diff program.
    /// Not on Windows, where git by default refuses paths as long as these.
    #[cfg(unix)]
    #[test]
    fn diff_of_very_many_files_leaves_out_harness_state() {
        let root = temp_root();
        let repo = root.join("repo");
        init_repo(&repo);
        let base = rev(&repo);
        git(&repo)
            .args(["config", "diff.external", "false"])
            .status()
            .unwrap();
        // Longer together than a command line may be on any system.
        let long = "n".repeat(100);
        let folder = repo.join(&long).join(&long);
        std::fs::create_dir_all(&folder).unwrap();
        for n in 0..9000 {
            std::fs::write(folder.join(format!("{long}{n}")), "x\n").unwrap();
        }
        for state in [".opencode", "src/.openshield", ".heatrun-x"] {
            std::fs::create_dir_all(repo.join(state)).unwrap();
            std::fs::write(repo.join(state).join("s"), "state\n").unwrap();
        }
        std::fs::write(repo.join(".heatrun-note"), "state\n").unwrap();
        let (files, untracked) = changed_files(&repo, &base).unwrap();
        assert_eq!((files.len(), untracked.len()), (9000, 9000));
        let dest = root.join("agent.diff");
        assert_eq!(write_diff(&repo, &base, &dest).unwrap(), (9000, 0));
        assert!(!std::fs::read_to_string(dest).unwrap().contains("+state"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_checkout_holds_nothing_later_than_its_commit() {
        let root = temp_root();
        let src = root.join("src-repo");
        init_repo(&src);
        let identity = ["-c", "user.name=h", "-c", "user.email=h@example.com"];
        let run = |args: &[&str]| {
            assert!(
                git(&src)
                    .args(identity)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        run(&["tag", "v1"]);
        run(&["commit", "-q", "--allow-empty", "-m", "base"]);
        let base = rev(&src);
        std::fs::write(src.join("fix.txt"), "the answer\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "fix"]);
        run(&["tag", "v2"]);
        let fix = rev(&src);

        let dest = root.join("checkout");
        let source = src.to_string_lossy();
        // A short id will do in a task file.
        let got = checkout_task(&source, &base[..10], &root.join("cache"), &dest).unwrap();
        assert_eq!(got, base);
        assert_eq!(rev(&dest), base);
        let has = |id: &str| {
            git(&dest)
                .args(["cat-file", "-e", id])
                .status()
                .unwrap()
                .success()
        };
        assert!(has("v1"));
        assert!(!has("v2") && !has(&fix));
        let log = git(&dest)
            .args(["log", "--all", "--format=%s"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&log.stdout);
        let mut log: Vec<&str> = log.lines().collect();
        log.sort();
        assert_eq!(log, ["base", "init"]);
        assert!(!dest.join(".git").join("FETCH_HEAD").exists());
        assert!(
            !dest
                .join(".git")
                .join("objects")
                .join("info")
                .join("alternates")
                .exists()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The default `--out` is relative, and children start in the checkout.
    #[cfg(unix)]
    #[test]
    fn relative_paths_reach_the_children_as_absolute_ones() {
        let root = temp_root();
        let src = root.join("src-repo");
        init_repo(&src);
        let task_dir = root.join("suite").join("tasks").join("t");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(
            task_dir.join("task.toml"),
            format!(
                "id = \"t\"\nsource = \"s\"\norigin = \"o\"\nrepo = \"{}\"\nbase_commit = \"{}\"\nprompt = \"p\"\nsetup = \"test -d \\\"$HEATRUN_ENV\\\"\"\ntest_cmd = \"test -f seen\"\n",
                src.display(),
                rev(&src)
            ),
        )
        .unwrap();
        write_script(
            &root.join("fake-harness"),
            "#!/bin/sh\nwhile [ \"$1\" != --dir ]; do shift; done\n[ -d \"$HEATRUN_ENV\" ] && [ -d \"$2/src\" ] && [ -d \"$XDG_CONFIG_HOME\" ] && touch seen\n",
        );
        // The same folder, written relative to the current directory.
        let cwd = std::env::current_dir().unwrap();
        let mut relative: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        relative.push(root.strip_prefix("/").unwrap());
        let records = run_arena(&RunOptions {
            suite: relative.join("suite"),
            tasks: vec![],
            harnesses: vec!["opencode".into()],
            jobs: 1,
            timeout_secs: 30,
            max_turns: 2,
            out: relative.join("out"),
            keep_workdirs: false,
            openshield_bin: "openshield".into(),
            opencode_bin: relative.join("fake-harness"),
            config_home: Some(relative.join("cfg")),
            resume: false,
            cache: Some(relative.join("cache")),
            openshield_model: "m".into(),
            opencode_model: "m".into(),
        })
        .unwrap();
        assert_eq!(records[0].status, "pass", "{:?}", records[0]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn diff_line_counts_ignore_only_file_headers() {
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n---old\n+++new\n";
        assert_eq!(count_diff_lines(diff), (1, 1));
        let headers_only = "--- a/f\n+++ b/f\n";
        assert_eq!(count_diff_lines(headers_only), (0, 0));
    }

    #[test]
    fn hidden_content_already_present_is_rejected() {
        let root = temp_root();
        let repo = root.join("repo");
        let hidden = root.join("hidden");
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::create_dir_all(hidden.join("tests")).unwrap();
        std::fs::write(hidden.join("tests").join("secret.txt"), "hidden-ok\n").unwrap();
        std::fs::write(repo.join("tests").join("secret.txt"), "hidden-ok\n").unwrap();
        let err = assert_hidden_absent(&repo, &hidden).unwrap_err();
        assert!(err.to_string().contains("hidden content already present"));
        std::fs::write(repo.join("tests").join("secret.txt"), "other\n").unwrap();
        assert!(assert_hidden_absent(&repo, &hidden).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn full_flow_fake_harness_no_network() {
        let root = temp_root();
        let src = root.join("src-repo");
        init_repo(&src);
        let commit = rev(&src);
        let suite = root.join("suite");
        let task_dir = suite.join("tasks").join("fix-app");
        std::fs::create_dir_all(task_dir.join("hidden").join("tests")).unwrap();
        std::fs::write(
            task_dir.join("hidden").join("tests").join("secret.txt"),
            "hidden-ok\n",
        )
        .unwrap();
        let marker = root.join("marker");
        let args_log = root.join("args");
        let marker_s = marker.display().to_string();
        let args_s = args_log.display().to_string();
        let script = format!(
            "#!/bin/sh\nprintf 'fixed\\n' > src/app.txt\nprintf 'noise\\n' > extra.txt\nprintf 'old\\n' > src/app.openshield_backup\nprintf '%s\\n' '{{\"type\":\"tool_call\",\"name\":\"edit\",\"args\":\"src/app.txt\",\"turn\":1,\"timestamp\":\"t\"}}'\nprintf '%s\\n' '{{\"type\":\"approval_request\",\"tool\":\"edit\",\"turn\":1,\"timestamp\":\"t\"}}'\nprintf '%s\\n' '{{\"type\":\"complete\",\"summary\":\"done\",\"total_turns\":1,\"duration_secs\":1,\"timestamp\":\"t\",\"input_tokens\":12,\"output_tokens\":3,\"reasoning_tokens\":1,\"cache_read_tokens\":4,\"cost_usd\":0.02}}'\nprintf '%s\\n' \"$*\" > \"{args_s}\"\necho ran >> \"{marker_s}\"\n",
        );
        let bin = root.join("fake-harness");
        write_script(&bin, &script);
        let toml = format!(
            "id = \"fix-app\"\nsource = \"repo-history\"\norigin = \"test-origin\"\nrepo = \"{}\"\nbase_commit = \"{commit}\"\nprompt = \"make it fixed\"\nscope = [\"src/app.txt\"]\nsetup = \"test -n \\\"$HEATRUN_ENV\\\" && echo ready > \\\"$HEATRUN_ENV/marker\\\"\"\ntest_cmd = \"grep -qx fixed src/app.txt && grep -qx hidden-ok tests/secret.txt\"\nregression_cmd = \"test -f src/app.txt\"\nagent_env_note = \"use HEATRUN_ENV\"\n",
            src.display()
        );
        std::fs::write(task_dir.join("task.toml"), toml).unwrap();
        let out = root.join("out");
        let opts = RunOptions {
            suite: suite.clone(),
            tasks: vec!["fix-app".into()],
            harnesses: vec!["openshield".into()],
            jobs: 2,
            timeout_secs: 30,
            max_turns: 4,
            out: out.clone(),
            keep_workdirs: false,
            openshield_bin: bin.clone(),
            opencode_bin: bin.clone(),
            config_home: Some(root.join("cfg")),
            resume: false,
            cache: Some(root.join("cache")),
            openshield_model: "grok-4.7".into(),
            opencode_model: "xai/grok-4.7".into(),
        };
        let records = run_arena(&opts).unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.status, "pass", "{record:?}");
        assert!(record.hidden_test_pass);
        assert_eq!(record.tool_calls, 1);
        assert_eq!(record.approvals_requested, 1);
        assert_eq!(record.input_tokens, 8);
        assert_eq!(record.output_tokens, 3);
        assert_eq!(
            record.collateral_files,
            vec![
                "extra.txt".to_string(),
                "src/app.openshield_backup".to_string(),
            ]
        );
        assert_eq!(
            record.stray_files,
            vec!["src/app.openshield_backup".to_string()]
        );
        let summary = std::fs::read_to_string(out.join("summary.md")).unwrap();
        assert!(summary.contains("runs with stray files"));
        assert!(record.changed_files.iter().any(|f| f == "src/app.txt"));
        assert!(record.diff_lines_added > 0);
        assert_eq!(record.regression_before, Some(true));
        assert_eq!(record.regression_after, Some(true));
        assert!(!record.broke_tests);
        let runs = out.join("runs").join("fix-app").join("openshield");
        assert!(runs.join("transcript.jsonl").is_file());
        assert!(runs.join("stderr.log").is_file());
        assert!(runs.join("agent.diff").is_file());
        assert!(runs.join("hidden_test.log").is_file());
        assert!(runs.join("regression_before.log").is_file());
        assert!(runs.join("regression_after.log").is_file());
        assert!(out.join("results.json").is_file());
        assert!(out.join("results.csv").is_file());
        assert!(out.join("summary.md").is_file());
        assert!(!out.join("work").join("fix-app").exists());
        let args_text = std::fs::read_to_string(&args_log).unwrap();
        assert!(args_text.contains("use HEATRUN_ENV"));
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        let again = RunOptions {
            resume: true,
            ..opts.clone()
        };
        let records = run_arena(&again).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_and_still_scores() {
        let root = temp_root();
        let src = root.join("src-repo");
        init_repo(&src);
        let commit = rev(&src);
        let suite = root.join("suite");
        let task_dir = suite.join("tasks").join("slow");
        std::fs::create_dir_all(&task_dir).unwrap();
        let bin = root.join("sleeper");
        write_script(&bin, "#!/bin/sh\nsleep 30\n");
        let toml = format!(
            "id = \"slow\"\nsource = \"repo-history\"\norigin = \"slow-origin\"\nrepo = \"{}\"\nbase_commit = \"{commit}\"\nprompt = \"wait\"\nscope = [\"src/app.txt\"]\ntest_cmd = \"test -f src/app.txt\"\n",
            src.display()
        );
        std::fs::write(task_dir.join("task.toml"), toml).unwrap();
        let opts = RunOptions {
            suite,
            tasks: vec![],
            harnesses: vec!["openshield".into()],
            jobs: 1,
            timeout_secs: 1,
            max_turns: 2,
            out: root.join("out"),
            keep_workdirs: false,
            openshield_bin: bin.clone(),
            opencode_bin: bin,
            config_home: None,
            resume: false,
            cache: Some(root.join("cache")),
            openshield_model: "grok-4.7".into(),
            opencode_model: "xai/grok-4.7".into(),
        };
        let started = Instant::now();
        let records = run_arena(&opts).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "process group was not killed"
        );
        assert_eq!(records[0].status, "timeout");
        assert!(records[0].timed_out);
        assert!(records[0].hidden_test_pass);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn setup_failure_is_setup_error() {
        let root = temp_root();
        let src = root.join("src-repo");
        init_repo(&src);
        let commit = rev(&src);
        let suite = root.join("suite");
        let task_dir = suite.join("tasks").join("bad-setup");
        std::fs::create_dir_all(&task_dir).unwrap();
        let bin = root.join("should-not-run");
        write_script(&bin, "#!/bin/sh\necho ran > /tmp/heatrun-should-not-run\n");
        let toml = format!(
            "id = \"bad-setup\"\nsource = \"repo-history\"\norigin = \"o\"\nrepo = \"{}\"\nbase_commit = \"{commit}\"\nprompt = \"x\"\nscope = [\"src/app.txt\"]\nsetup = \"exit 7\"\ntest_cmd = \"false\"\n",
            src.display()
        );
        std::fs::write(task_dir.join("task.toml"), toml).unwrap();
        let opts = RunOptions {
            suite,
            tasks: vec![],
            harnesses: vec!["opencode".into()],
            jobs: 1,
            timeout_secs: 30,
            max_turns: 2,
            out: root.join("out"),
            keep_workdirs: false,
            openshield_bin: bin.clone(),
            opencode_bin: bin,
            config_home: None,
            resume: false,
            cache: Some(root.join("cache")),
            openshield_model: "grok-4.7".into(),
            opencode_model: "xai/grok-4.7".into(),
        };
        let records = run_arena(&opts).unwrap();
        assert_eq!(records[0].status, "setup_error");
        assert!(!records[0].hidden_test_pass);
        assert!(
            !root
                .join("out")
                .join("runs")
                .join("bad-setup")
                .join("opencode")
                .join("transcript.jsonl")
                .exists()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn harness_selection_splits_trims_dedups_and_validates() {
        let selected = normalize_harnesses(&[
            " openshield, opencode,openshield ".into(),
            ",opencode,".into(),
        ])
        .unwrap();
        assert_eq!(selected, vec!["openshield", "opencode"]);
        assert!(
            normalize_harnesses(&["openshield,unknown".into()])
                .unwrap_err()
                .to_string()
                .contains("unknown harness unknown")
        );
        for names in [vec![], vec![", ,".into()], vec![" , ".into()]] {
            assert_eq!(
                normalize_harnesses(&names).unwrap_err().to_string(),
                "no harness selected"
            );
        }
    }

    fn selected_task(id: &str) -> Task {
        toml::from_str(&format!(
            "id = \"{id}\"\nsource = \"source\"\norigin = \"origin\"\nrepo = \"repo\"\nbase_commit = \"base\"\nprompt = \"prompt\"\ntest_cmd = \"test\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn task_selection_preserves_requested_order_and_rejects_unknown_ids() {
        let all = vec![selected_task("alpha"), selected_task("beta")];
        let selected = select_tasks(all.clone(), &[]).unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        let selected =
            select_tasks(all.clone(), &["beta".into(), "alpha".into(), "beta".into()]).unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["beta", "alpha"]
        );
        assert_eq!(
            select_tasks(all, &["missing".into()])
                .unwrap_err()
                .to_string(),
            "unknown task id missing"
        );
    }

    #[test]
    fn repository_errors_hide_url_credentials() {
        assert_eq!(
            redact_repo("https://user:secret@example.test/org/repo.git"),
            "https://***@example.test/org/repo.git"
        );
        assert_eq!(
            redact_repo("https://example.test/org/repo.git"),
            "https://example.test/org/repo.git"
        );
        assert_eq!(redact_repo("local@repo"), "local@repo");
    }
}
