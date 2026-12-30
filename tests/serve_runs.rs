//! `openshield serve`: runs end with their token, and the process ends when
//! it is told to. Unix only: signals, and commands that need `sh`.
#![cfg(all(unix, feature = "web-api"))]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockProvider, MockScript, isolate_home, scratch_dir, tool_call};
use openshield::api::{self, AppState, auth::AuthState};
use openshield::config::{Config, ProviderConfig, ProviderKind};
use serde_json::{Value, json};

const MASTER: &str = "master-token-master-token-master-token";

fn config_for(mock: &MockProvider, dir: &Path) -> Config {
    let provider = ProviderConfig {
        base_url: mock.base_url.clone(),
        api_key: "test-key".to_string(),
        models: vec![],
        kind: ProviderKind::OpenAiCompatible,
        headers: Default::default(),
        env_file: None,
    };
    Config {
        providers: [("mock".to_string(), provider)].into(),
        memory_db_path: dir.join("mem.db"),
        default_model: "mock-model".to_string(),
        ..Config::default()
    }
}

/// The API on loopback with a pairing token "pairing", reading `config_dir`.
async fn serve(config: Config, config_dir: &Path) -> (Arc<AuthState>, String) {
    let auth = AuthState::new(MASTER.into(), true);
    auth.store_pair_token(
        "pairing".into(),
        chrono::Utc::now() + chrono::Duration::seconds(600),
    );
    let state = AppState {
        config: Arc::new(config),
        running_tasks: Default::default(),
        config_dir: Some(config_dir.to_path_buf()),
        auth: Some(auth.clone()),
        approvals: Arc::new(api::approvals::ApprovalsState::new()),
        swarm: Arc::new(api::swarm::SwarmState::new()),
        started: Instant::now(),
        mcp: openshield::mcp::session::shared(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app = api::build_router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (auth, addr)
}

type Socket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// Open a socket and send one message on it.
async fn open(addr: &str, path: &str, token: &str, message: Value) -> Socket {
    let url = format!("ws://{addr}{path}?token={token}");
    tokio::task::spawn_blocking(move || {
        let (mut socket, _) = tungstenite::connect(url).unwrap();
        socket
            .send(tungstenite::Message::text(message.to_string()))
            .unwrap();
        socket
    })
    .await
    .unwrap()
}

async fn request(method: &str, url: String, token: &str, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut request = client
        .request(method.parse().unwrap(), url)
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let reply = request.send().await.unwrap();
    let status = reply.status().as_u16();
    (status, reply.json().await.unwrap_or_default())
}

async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let began = Instant::now();
    while !ready() {
        assert!(began.elapsed() < Duration::from_secs(30), "no {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn shell(command: String) -> MockScript {
    MockScript::Message(tool_call(
        "terminal:0",
        "terminal",
        json!({"command": command}),
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_token_ends_a_running_agent_run() {
    isolate_home();
    let dir = scratch_dir("revoked-run");
    let ticks = dir.join("ticks");
    let count = || std::fs::read_to_string(&ticks).map_or(0, |s| s.lines().count());
    let tick = || shell(format!("echo tick >> {}; sleep 0.1", ticks.display()));
    let mock = MockProvider::start_scripted((0..300).map(|_| tick()).collect()).await;
    let config = config_for(&mock, &dir);
    config.save_to_dir(&dir).unwrap();
    let (auth, addr) = serve(config, &dir).await;

    let task = json!({"type": "agent", "task": "go", "max_turns": 200});
    let _socket = open(&addr, "/ws/v1/agent", "pairing", task).await;
    wait_for("tool run", || count() >= 2).await;
    assert!(auth.consume_pair_token("pairing"));

    let list = format!("http://{addr}/api/v1/agent");
    let began = Instant::now();
    loop {
        let (_, body) = request("GET", list.clone(), MASTER, None).await;
        if body["tasks"][0]["status"] == "failed" {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(20), "{body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after = (mock.request_count(), count());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((mock.request_count(), count()), after);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_token_cannot_reach_the_settings_through_a_tool() {
    let home = isolate_home();
    let dir = scratch_dir("settings-edit");
    let mock = MockProvider::start(vec![]).await;
    let config = config_for(&mock, &dir);
    config.save_to_dir(&dir).unwrap();
    let (_, addr) = serve(config, &dir).await;

    let settings = openshield::paths::config_dir().unwrap().join("config.toml");
    assert!(settings.starts_with(&home));
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "default_model = \"a\"\n").unwrap();
    let args = json!({
        "operation": "replace",
        "file": settings,
        "old_string": "\"a\"",
        "new_string": "\"b\""
    });
    let body = json!({"args": args.to_string()});
    let edit = format!("http://{addr}/api/v1/tools/edit");
    let read = format!("http://{addr}/api/v1/tools/fs");
    let read_body = json!({"args": json!({"operation": "read", "path": settings}).to_string()});
    for (url, body) in [(&edit, &body), (&read, &read_body)] {
        let (status, _) = request("POST", url.clone(), "pairing", Some(body.clone())).await;
        assert_eq!(status, 403, "{url}");
    }
    // The master token may read them; a change needs somebody to approve it.
    let (status, reply) = request("POST", read, MASTER, Some(read_body)).await;
    assert_eq!(status, 200, "{reply}");
    let (status, _) = request("POST", edit, MASTER, Some(body)).await;
    assert_eq!(status, 403);
    assert!(
        std::fs::read_to_string(&settings)
            .unwrap()
            .contains("\"a\"")
    );
    std::fs::remove_file(&settings).unwrap();
}

fn alive(pid_file: &Path) -> bool {
    let pid = std::fs::read_to_string(pid_file).unwrap();
    // SAFETY: signal 0 only asks whether the process exists.
    unsafe { libc::kill(pid.trim().parse().unwrap(), 0) == 0 }
}

/// A chat turn in the middle of a command, an agent run, and an MCP server
/// that ignores the end of its input: SIGTERM ends all of them.
#[tokio::test(flavor = "multi_thread")]
async fn serve_ends_on_a_signal_whatever_is_running() {
    let home = scratch_dir("serve-signal");
    let (mcp_pid, tool_pid) = (home.join("mcp.pid"), home.join("tool.pid"));
    let stay = |pid: &Path| format!("echo $$ > {}; exec sleep 300", pid.display());
    let mock = MockProvider::start_scripted(vec![
        shell(stay(&tool_pid)),
        MockScript::Stall(String::new()),
    ])
    .await;
    let mut config = config_for(&mock, &home);
    config.gateway.mcp.enabled = true;
    config.gateway.mcp.servers = vec![openshield::gateway::McpServerConfig {
        name: "stubborn".into(),
        enabled: true,
        transport: openshield::gateway::McpTransport::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), stay(&mcp_pid)],
            env: Default::default(),
        },
    }];
    let config_dir = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/openshield")
    } else {
        home.join(".config/openshield")
    };
    config.save_to_dir(&config_dir).unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let mut serve = std::process::Command::new(env!("CARGO_BIN_EXE_openshield"))
        .args(["serve", "--addr", &addr])
        .current_dir(&home)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for("server", || std::net::TcpStream::connect(&addr).is_ok()).await;
    let token = std::fs::read_to_string(config_dir.join("desktop.token")).unwrap();
    let token = token.trim();

    let chat = json!({"type": "chat", "session": "s", "message": "go"});
    let _chat = open(&addr, "/ws/v1/chat", token, chat).await;
    wait_for("command", || tool_pid.exists()).await;
    wait_for("MCP server", || mcp_pid.exists()).await;
    let agent = json!({"type": "agent", "task": "go"});
    let _agent = open(&addr, "/ws/v1/agent", token, agent).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(alive(&tool_pid) && alive(&mcp_pid));

    // SAFETY: a signal to our own child.
    unsafe { libc::kill(serve.id() as i32, libc::SIGTERM) };
    let told = Instant::now();
    let status = loop {
        if let Some(status) = serve.try_wait().unwrap() {
            break status;
        }
        if told.elapsed() > Duration::from_secs(10) {
            let _ = serve.kill();
            panic!("serve is still running");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status.code(), Some(0), "an orderly end");
    assert!(
        told.elapsed() < Duration::from_secs(5),
        "took {:?}, up to the hard limit",
        told.elapsed()
    );
    // A killed process stays listed until init has collected it.
    wait_for("end of the command", || !alive(&tool_pid)).await;
    wait_for("end of the MCP server", || !alive(&mcp_pid)).await;
}
