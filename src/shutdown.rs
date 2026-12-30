//! Ending `openshield serve` in order.
//!
//! After Ctrl-C or SIGTERM the running turns stop first, so that no new
//! command is started. Then replies that are ready go out, child processes
//! end, and the process exits. A hard limit cuts all of this short.

use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

use tokio::sync::watch;

/// Set once this process runs `openshield serve`; true after the signal.
static STOPPING: OnceLock<watch::Sender<bool>> = OnceLock::new();

/// Turns and runs in progress ([`Work`]).
static WORK: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::channel(0).0);

/// The process is gone this long after the signal, whatever is still busy.
const HARD_LIMIT: Duration = Duration::from_secs(5);

/// Take the termination signals over for the whole process. Agent runs exit
/// the process on a signal when they are the whole program; inside `serve`
/// they must only end themselves.
pub fn handle_signals() {
    let stopping = STOPPING.get_or_init(|| watch::channel(false).0);
    tokio::spawn(async move {
        crate::mcp::session::termination_signal().await;
        // A thread, so that a blocked runtime cannot hold it up.
        std::thread::spawn(|| {
            std::thread::sleep(HARD_LIMIT);
            eprintln!(
                "openshield: still busy after {}s, stopping anyway",
                HARD_LIMIT.as_secs()
            );
            crate::process::kill_all();
            std::process::exit(0);
        });
        stopping.send_replace(true);
    });
}

/// Whether [`handle_signals`] was called: `serve` ends the process itself.
pub fn signals_handled() -> bool {
    STOPPING.get().is_some()
}

/// Resolves when `serve` was told to stop. Never resolves in a process that
/// is not `openshield serve`.
pub async fn requested() {
    match STOPPING.get() {
        Some(stopping) => {
            let _ = stopping.subscribe().wait_for(|stop| *stop).await;
        }
        None => std::future::pending().await,
    }
}

/// Held by a turn or an agent run until it has let go of its database and
/// tools, so that [`finish`] does not exit in the middle of a write.
pub struct Work(());

impl Work {
    pub fn start() -> Self {
        WORK.send_modify(|n| *n += 1);
        Self(())
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        WORK.send_modify(|n| *n -= 1);
    }
}

/// Wait for the running work, then end every child process that is left. The
/// caller exits right after; [`HARD_LIMIT`] applies if this takes too long.
pub async fn finish() {
    let _ = tokio::time::timeout(HARD_LIMIT, WORK.subscribe().wait_for(|n| *n == 0)).await;
    crate::process::kill_all();
}
