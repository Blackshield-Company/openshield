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
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let stdout_reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(ref mut pipe) = stdout {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        });
        let stderr_reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(ref mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        });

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

        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let status = status?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub fn spawn(command: &mut Command) -> std::io::Result<ManagedChild> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.stdin(Stdio::null());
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
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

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
