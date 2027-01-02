use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Read};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub type ProcessOwner = u64;

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
static CHILDREN: OnceLock<Mutex<BTreeMap<u32, Option<ProcessOwner>>>> = OnceLock::new();

thread_local! {
    static CURRENT_OWNER: Cell<Option<ProcessOwner>> = const { Cell::new(None) };
}

fn children() -> &'static Mutex<BTreeMap<u32, Option<ProcessOwner>>> {
    CHILDREN.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn new_owner() -> ProcessOwner {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

pub fn with_owner<T>(owner: ProcessOwner, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<ProcessOwner>);

    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT_OWNER.with(|current| current.set(self.0));
        }
    }

    let previous = CURRENT_OWNER.with(|current| current.replace(Some(owner)));
    let _reset = Reset(previous);
    f()
}

fn current_owner() -> Option<ProcessOwner> {
    CURRENT_OWNER.with(Cell::get)
}

pub fn track(pid: u32, owner: Option<ProcessOwner>) {
    children()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(pid, owner);
}

pub fn untrack(pid: u32) {
    children()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remove(&pid);
}

pub struct ManagedChild {
    child: Option<Child>,
    pid: u32,
}

impl ManagedChild {
    fn terminate(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        terminate_tree(self.pid);
        let _ = child.wait();
        untrack(self.pid);
    }

    fn wait_with_output(mut self, timeout: Option<Duration>) -> std::io::Result<Output> {
        let child = self.child.as_mut().expect("managed child is present");
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let stdout = collect_pipe(child.stdout.take(), done_tx.clone());
        let stderr = collect_pipe(child.stderr.take(), done_tx);

        let start = Instant::now();
        let status = loop {
            let result = self
                .child
                .as_mut()
                .expect("managed child is present")
                .try_wait();
            match result {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                        break Err(Error::new(
                            ErrorKind::TimedOut,
                            format!("process {} timed out", self.pid),
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => break Err(err),
            }
        };

        if status.is_err() {
            self.terminate();
        } else {
            untrack(self.pid);
            self.child.take();
        }

        // The pipes close when the last process holding them exits. A job
        // the command left in the background (`server &`) keeps them open
        // long after the command itself has returned, so wait only briefly
        // and hand back what has arrived.
        let grace = Instant::now() + PIPE_GRACE;
        for _ in 0..2 {
            let left = grace.saturating_duration_since(Instant::now());
            if done_rx.recv_timeout(left).is_err() {
                break;
            }
        }
        let take = |buffer: &Mutex<Vec<u8>>| {
            std::mem::take(&mut *buffer.lock().unwrap_or_else(|err| err.into_inner()))
        };
        let stdout = take(&stdout);
        let stderr = take(&stderr);
        let status = status?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

/// How long to wait for output after the command itself has exited.
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Most output kept from one stream. The rest is read and thrown away so the
/// child never blocks on a full pipe and a runaway command cannot exhaust
/// memory; callers cut what they show far below this.
const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Read a pipe to its end on a thread, keeping at most `MAX_CAPTURE_BYTES`.
fn collect_pipe<R: Read + Send + 'static>(
    pipe: Option<R>,
    done: std::sync::mpsc::Sender<()>,
) -> std::sync::Arc<Mutex<Vec<u8>>> {
    let buffer = std::sync::Arc::new(Mutex::new(Vec::new()));
    let shared = buffer.clone();
    thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut kept = shared.lock().unwrap_or_else(|err| err.into_inner());
                        let room = MAX_CAPTURE_BYTES.saturating_sub(kept.len());
                        kept.extend_from_slice(&chunk[..n.min(room)]);
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = done.send(());
    });
    buffer
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub fn spawn(command: &mut Command) -> std::io::Result<ManagedChild> {
    spawn_with_stdin(command, Stdio::null())
}

fn spawn_with_stdin(command: &mut Command, stdin: Stdio) -> std::io::Result<ManagedChild> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.stdin(stdin);
    let child = command.spawn()?;
    let pid = child.id();
    track(pid, current_owner());
    Ok(ManagedChild {
        child: Some(child),
        pid,
    })
}

pub fn output(command: &mut Command, timeout: Option<Duration>) -> std::io::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    spawn(command)?.wait_with_output(timeout)
}

/// Like [`output`], with `input` fed to the child's stdin from another
/// thread, so a child that fills its output pipe before reading cannot
/// deadlock against the write.
pub fn output_with_input(
    command: &mut Command,
    input: Vec<u8>,
    timeout: Option<Duration>,
) -> std::io::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut managed = spawn_with_stdin(command, Stdio::piped())?;
    if let Some(mut stdin) = managed.child.as_mut().and_then(|child| child.stdin.take()) {
        thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        });
    }
    managed.wait_with_output(timeout)
}

pub fn kill_owner(owner: ProcessOwner) {
    let pids = matching_pids(|candidate| candidate == Some(owner));
    kill_pids(&pids);
}

pub fn kill_all() {
    let pids = matching_pids(|_| true);
    kill_pids(&pids);
}

pub fn kill_tracked(pid: u32) {
    let tracked = children()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .contains_key(&pid);
    if tracked {
        kill_pids(&[pid]);
    }
}

fn matching_pids(predicate: impl Fn(Option<ProcessOwner>) -> bool) -> Vec<u32> {
    children()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .iter()
        .filter_map(|(pid, owner)| predicate(*owner).then_some(*pid))
        .collect()
}

fn kill_pids(pids: &[u32]) {
    for pid in pids {
        signal_tree(*pid, Signal::Term);
    }
    if !pids.is_empty() {
        thread::sleep(Duration::from_millis(100));
    }
    for pid in pids {
        signal_tree(*pid, Signal::Kill);
        untrack(*pid);
    }
}

fn terminate_tree(pid: u32) {
    signal_tree(pid, Signal::Term);
    thread::sleep(Duration::from_millis(100));
    signal_tree(pid, Signal::Kill);
}

enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal_tree(pid: u32, signal: Signal) {
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    if pid <= 0 {
        return;
    }
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    unsafe {
        if libc::kill(-pid, signal) != 0 {
            libc::kill(pid, signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_tree(pid: u32, _signal: Signal) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        // It reports every process it ends, which would land on the screen of
        // the TUI and in the output of a JSON run.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_child_holding_the_pipe_does_not_hang_the_caller() {
        // The shell exits at once; its child keeps stdout open a while longer.
        let mut command = Command::new("sh");
        command.args(["-c", "(sleep 20 &) ; echo started"]);
        let began = std::time::Instant::now();
        let out = output(&mut command, Some(Duration::from_secs(30))).unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(12),
            "returned after {:?}",
            began.elapsed()
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("started"));
    }

    #[test]
    fn input_reaches_the_child() {
        let mut cat = Command::new("cat");
        let out =
            output_with_input(&mut cat, b"hello".to_vec(), Some(Duration::from_secs(10))).unwrap();
        assert_eq!(out.stdout, b"hello");
    }

    #[test]
    fn output_captures_stdout_and_stderr() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf out; printf err >&2"]);
        let output = output(&mut command, Some(Duration::from_secs(2))).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"out");
        assert_eq!(output.stderr, b"err");
    }

    #[cfg(unix)]
    #[test]
    fn output_timeout_terminates_process_group() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        let start = Instant::now();
        let error = output(&mut command, Some(Duration::from_millis(100))).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn owner_cleanup_does_not_kill_other_owners() {
        let first = new_owner();
        let second = new_owner();
        assert_ne!(first, second);
        with_owner(first, || {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 30"]);
            let child = spawn(&mut command).unwrap();
            let pid = child.pid;
            kill_owner(second);
            assert!(children().lock().unwrap().contains_key(&pid));
            kill_owner(first);
            assert!(!children().lock().unwrap().contains_key(&pid));
        });
    }
}
