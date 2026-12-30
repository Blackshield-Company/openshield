//! One live MCP pool per process, shared by every front end.
//!
//! `openshield serve`, the TUI, `openshield headless` and the one-shot `chat` and
//! `agent` commands all run MCP servers through [shared]. Each of them takes a
//! [Lease]: the first lease starts the pool, the last one to be released
//! stops it. A headless run started from inside `serve` (or the TUI) therefore
//! reuses the connections that are already up instead of spawning a second
//! copy of every server, and does not stop them when it ends.

use super::pool::McpPool;
use crate::config::Config;
use std::sync::{Mutex, OnceLock};

static SHARED: OnceLock<McpPool> = OnceLock::new();
/// Number of live leases. Held across `await` points so start and stop never
/// interleave.
/// Serializes the config watcher of the process (one is enough).
static WATCHER: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// The process-wide pool.
pub fn shared() -> McpPool {
    SHARED.get_or_init(McpPool::default).clone()
}

/// A claim on the shared pool. Release it with [Lease::release].
#[derive(Debug)]
pub struct Lease {
    _private: (),
}

/// Start the shared pool if needed and count one more user.
pub async fn acquire(config: &Config) -> Lease {
    shared().acquire(config).await;
    Lease { _private: () }
}

/// Wait until no server is still on its first connection attempt, or `limit`.
pub async fn wait_until_settled(limit: std::time::Duration) {
    let _ = tokio::time::timeout(limit, async {
        while shared().statuses().iter().any(|(_, status)| {
            status.state == super::pool::ServerState::Connecting && status.attempts == 0
        }) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
}

impl Lease {
    /// Give the claim back. The pool stops when the last lease is released.
    pub async fn release(self) {
        shared().release().await;
        if !shared().is_active() {
            stop_config_watcher();
        }
    }
}

fn stop_config_watcher() {
    if let Ok(mut w) = WATCHER.lock()
        && let Some(task) = w.take()
    {
        task.abort();
    }
}

/// Follow edits to `config.toml` for the shared pool: servers added, removed or
/// edited, the `[gateway.mcp] enabled` master switch and the tool switches
/// (`tools_disabled`) apply without a restart. One watcher per process; a second
/// call replaces nothing.
pub fn watch_config(dir: std::path::PathBuf) {
    let Ok(mut slot) = WATCHER.lock() else {
        return;
    };
    if slot.as_ref().is_some_and(|t| !t.is_finished()) {
        return;
    }
    *slot = Some(tokio::spawn(async move {
        let mut watch = super::view::ConfigWatch::new(dir);
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(1000));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Some(fresh) = watch.poll() {
                crate::tools::apply_tool_policy(&fresh);
                shared().sync(&fresh).await;
            }
        }
    }));
}

static SIGNAL_GUARD: std::sync::Once = std::sync::Once::new();

/// Stop every MCP server when the process is asked to quit (Ctrl+C, SIGTERM,
/// SIGHUP), then exit with 128 + signal. For one-shot commands (`chat`,
/// `agent`) that have no other cleanup path. Installed once per process.
pub fn exit_on_termination_signal() {
    SIGNAL_GUARD.call_once(|| {
        tokio::spawn(async {
            let signal = termination_signal().await;
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(5), shared().shutdown()).await;
            std::process::exit(128 + signal);
        });
    });
}

/// Resolves when the process is asked to stop and returns the signal number.
pub async fn termination_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        let wait = |s: &mut Option<tokio::signal::unix::Signal>| {
            let mut s = s.take();
            async move {
                match s.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => 2,
            _ = wait(&mut term) => 15,
            _ = wait(&mut hup) => 1,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{McpGatewayConfig, McpServerConfig, McpTransport};
    use std::collections::HashMap;
    use std::path::PathBuf;

    struct Fixture {
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("openshield-session-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("fake.py"), crate::mcp::FAKE_SERVER_SCRIPT).unwrap();
            Self { dir }
        }
        fn config(&self) -> Config {
            let mut env = HashMap::new();
            env.insert(
                "FAKE_LOG".to_string(),
                self.dir.join("log").display().to_string(),
            );
            let mut c = Config::default();
            c.gateway.mcp = McpGatewayConfig {
                enabled: true,
                servers: vec![McpServerConfig {
                    name: "fake".into(),
                    enabled: true,
                    transport: McpTransport::Stdio {
                        command: "python3".into(),
                        args: vec![self.dir.join("fake.py").display().to_string()],
                        env,
                    },
                }],
            };
            c
        }
        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("log"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn wait_for(mut ok: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("timed out");
    }

    #[tokio::test]
    async fn nested_leases_share_one_pool_and_last_release_stops_it() {
        let fx = Fixture::new();
        let cfg = fx.config();
        let pool = McpPool::new(crate::mcp::pool::PoolOptions {
            register_global: false,
            ..Default::default()
        });
        pool.acquire(&cfg).await; // serve
        pool.acquire(&cfg).await; // headless inside serve
        wait_for(|| fx.starts() == 1).await;
        assert!(pool.is_active());

        pool.release().await; // headless ends
        assert!(pool.is_active(), "outer owner still holds the pool");
        assert!(pool.status("fake").is_some());

        pool.release().await; // serve ends
        assert!(!pool.is_active());
        assert!(pool.statuses().is_empty());
        // extra release is harmless
        pool.release().await;
        assert!(!pool.is_active());
    }
}
