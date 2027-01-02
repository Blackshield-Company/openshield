//! API tests for the live MCP pool: status in GET /api/v1/mcp, per-tool
//! switches, config-change sync, and comment-preserving config writes.

use super::tests::{MASTER, app, call, on_disk, state_for, temp_dir};
use super::*;
use crate::mcp::pool::{McpPool, PoolOptions};
use axum::http::StatusCode;

fn python3_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Write a complete config.toml with the MCP master switch on.
fn mcp_on(dir: &std::path::Path) {
    let mut config = Config::default();
    config.gateway.mcp.enabled = true;
    config.user_name = "synth".to_string();
    config.save_to_dir(dir).unwrap();
}

fn fast_pool() -> McpPool {
    McpPool::new(PoolOptions {
        connect_timeout: Duration::from_secs(10),
        request_timeout: Duration::from_secs(10),
        call_timeout: Duration::from_secs(10),
        health_interval: Duration::from_millis(100),
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        stable_after: Duration::from_secs(30),
        register_global: false,
    })
}

/// A state backed by a live pool, plus a fake MCP server config body.
async fn live_app(name: &str) -> (std::path::PathBuf, AppState, axum::Router, Value) {
    let dir = temp_dir(name);
    let script = dir.join("fake.py");
    std::fs::write(&script, crate::mcp::FAKE_SERVER_SCRIPT).unwrap();
    mcp_on(&dir);
    let mut state = state_for(&dir);
    state.mcp = fast_pool();
    let router = crate::api::build_router(state.clone());
    state.mcp.start(&state.reload_config().unwrap()).await;
    let body = json!({
        "name": "fake",
        "transport": "stdio",
        "command": "python3",
        "args": [script.display().to_string()],
        "env": {},
    });
    (dir, state, router, body)
}

async fn wait_mcp(app: &axum::Router, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (code, body) = call(app, "GET", "/api/v1/mcp", MASTER, None).await;
        assert_eq!(code, StatusCode::OK);
        if ok(&body) {
            return body;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for: {what}; last body: {body}");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn server<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no server {name} in {body}"))
}

#[tokio::test]
async fn get_mcp_reports_live_status_and_tools() {
    if !python3_available() {
        return;
    }
    let (_dir, state, app, body) = live_app("live-status").await;

    // Before anything is configured the pool is live but empty.
    let (_, mcp) = call(&app, "GET", "/api/v1/mcp", MASTER, None).await;
    assert_eq!(mcp["live"], true);
    assert_eq!(mcp["servers"].as_array().unwrap().len(), 0);

    let (code, created) = call(&app, "POST", "/api/v1/mcp/servers", MASTER, Some(body)).await;
    assert_eq!(code, StatusCode::CREATED);
    // The response already carries a status (connecting or, if fast, connected).
    assert!(["connecting", "connected"].contains(&created["status"]["state"].as_str().unwrap()));

    let mcp = wait_mcp(&app, "connected", |b| {
        server(b, "fake")["status"]["state"] == "connected"
    })
    .await;
    let fake = server(&mcp, "fake");
    assert_eq!(fake["status"]["tool_count"], 2);
    assert_eq!(fake["status"]["error"], Value::Null);
    let tools = fake["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "echo");
    assert_eq!(tools[0]["key"], "mcp:fake:echo");
    assert_eq!(tools[0]["enabled"], true);

    // The catalog lists the live MCP tools with their namespaced key.
    let (_, catalog) = call(&app, "GET", "/api/v1/tools/catalog", MASTER, None).await;
    let echo = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "echo")
        .cloned()
        .expect("echo in catalog");
    assert_eq!(echo["source"], "mcp");
    assert_eq!(echo["key"], "mcp:fake:echo");
    state.mcp.shutdown().await;
}

#[tokio::test]
async fn failing_server_shows_error_state_then_recovers_after_edit() {
    if !python3_available() {
        return;
    }
    let (_dir, state, app, mut body) = live_app("live-error").await;
    let good = body.clone();
    body["command"] = json!("/nonexistent/openshield-mcp");
    body["args"] = json!([]);
    let (code, _) = call(&app, "POST", "/api/v1/mcp/servers", MASTER, Some(body)).await;
    assert_eq!(code, StatusCode::CREATED);

    let mcp = wait_mcp(&app, "error state", |b| {
        server(b, "fake")["status"]["attempts"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    })
    .await;
    let status = &server(&mcp, "fake")["status"];
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("Failed to spawn"),
        "{status}"
    );
    assert_eq!(server(&mcp, "fake")["tools"].as_array().unwrap().len(), 0);

    // Fix the command: the pool restarts the server and it connects.
    let (code, _) = call(&app, "PUT", "/api/v1/mcp/servers/fake", MASTER, Some(good)).await;
    assert_eq!(code, StatusCode::OK);
    wait_mcp(&app, "connected after edit", |b| {
        server(b, "fake")["status"]["state"] == "connected"
    })
    .await;
    state.mcp.shutdown().await;
}

#[tokio::test]
async fn per_tool_switch_persists_and_survives_rename_and_delete() {
    if !python3_available() {
        return;
    }
    let (dir, state, app, body) = live_app("live-tools").await;
    call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(body.clone()),
    )
    .await;
    wait_mcp(&app, "connected", |b| {
        server(b, "fake")["status"]["state"] == "connected"
    })
    .await;

    // Switch "other" off.
    let (code, view) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/fake/tools/other",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let flags: Vec<(String, bool)> = view["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                t["enabled"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(flags, vec![("echo".into(), true), ("other".into(), false)]);
    assert_eq!(
        on_disk(&dir).tools_disabled,
        vec!["mcp:fake:other".to_string()]
    );
    // The server stays connected.
    assert_eq!(view["status"]["state"], "connected");

    // Same switch through the generic tool route (catalog name).
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/tools/echo",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        on_disk(&dir).tools_disabled,
        vec!["mcp:fake:echo".to_string(), "mcp:fake:other".to_string()]
    );

    // Unknown tools can't be switched off; unknown servers 404.
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/fake/tools/ghost",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/nope/tools/echo",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    // Master token only.
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/fake/tools/echo",
        super::tests::PAIRED,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Rename carries the switches over.
    let mut renamed = body.clone();
    renamed["name"] = json!("renamed");
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/fake",
        MASTER,
        Some(renamed),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        on_disk(&dir).tools_disabled,
        vec![
            "mcp:renamed:echo".to_string(),
            "mcp:renamed:other".to_string()
        ]
    );

    // Switch one back on, then delete the server: its switches go with it.
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/renamed/tools/echo",
        MASTER,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        on_disk(&dir).tools_disabled,
        vec!["mcp:renamed:other".to_string()]
    );
    let (code, _) = call(&app, "DELETE", "/api/v1/mcp/servers/renamed", MASTER, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(on_disk(&dir).tools_disabled.is_empty());
    state.mcp.shutdown().await;
}

#[tokio::test]
async fn master_switch_and_server_switch_stop_connections() {
    if !python3_available() {
        return;
    }
    let (_dir, state, app, body) = live_app("live-master").await;
    call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(body.clone()),
    )
    .await;
    wait_mcp(&app, "connected", |b| {
        server(b, "fake")["status"]["state"] == "connected"
    })
    .await;

    let (_, mcp) = call(
        &app,
        "PUT",
        "/api/v1/mcp",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    let fake = server(&mcp, "fake");
    assert_eq!(fake["status"]["state"], "disabled");
    assert_eq!(fake["tools"].as_array().unwrap().len(), 0);
    assert!(state.mcp.status("fake").is_none());

    call(
        &app,
        "PUT",
        "/api/v1/mcp",
        MASTER,
        Some(json!({ "enabled": true })),
    )
    .await;
    wait_mcp(&app, "reconnected", |b| {
        server(b, "fake")["status"]["state"] == "connected"
    })
    .await;

    let mut off = body.clone();
    off["enabled"] = json!(false);
    let (_, view) = call(&app, "PUT", "/api/v1/mcp/servers/fake", MASTER, Some(off)).await;
    assert_eq!(view["status"]["state"], "disabled");
    assert!(state.mcp.status("fake").is_none());
    state.mcp.shutdown().await;
}

#[tokio::test]
async fn unmanaged_host_reports_stopped_not_connected() {
    // No pool started (embedded hosts, older flows): statuses say so.
    let dir = temp_dir("live-unmanaged");
    mcp_on(&dir);
    let app = app(&dir);
    call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({ "name": "s", "transport": "sse", "url": "https://mcp.example.com/sse" })),
    )
    .await;
    let (_, mcp) = call(&app, "GET", "/api/v1/mcp", MASTER, None).await;
    assert_eq!(mcp["live"], false);
    assert_eq!(server(&mcp, "s")["status"]["state"], "stopped");
    assert_eq!(server(&mcp, "s")["status"]["tool_count"], 0);
}

#[tokio::test]
async fn api_writes_keep_the_users_comments() {
    let dir = temp_dir("live-comments");
    mcp_on(&dir);
    let path = dir.join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("user_name = \"synth\"\n"), "{text}");
    assert!(text.contains("[gateway.mcp]\n"), "{text}");
    let commented = format!("# my OpenShield config\n{text}")
        .replace(
            "user_name = \"synth\"\n",
            "user_name = \"synth\"   # daily driver\n",
        )
        .replace(
            "[gateway.mcp]\n",
            "# hand-written note about MCP\n[gateway.mcp]\n",
        );
    std::fs::write(&path, commented).unwrap();
    let app = app(&dir);

    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/tools/terminal",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({ "name": "s", "transport": "sse", "url": "https://mcp.example.com/sse" })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);

    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(text.contains("# my OpenShield config"), "{text}");
    assert!(
        text.contains("user_name = \"synth\"   # daily driver"),
        "{text}"
    );
    assert!(
        text.contains("# hand-written note about MCP\n[gateway.mcp]"),
        "{text}"
    );
    // ...and the changes really landed.
    let cfg = on_disk(&dir);
    assert_eq!(cfg.tools_disabled, vec!["terminal".to_string()]);
    assert_eq!(cfg.gateway.mcp.servers.len(), 1);

    // Switching the tool back on drops the key but keeps the comments.
    call(
        &app,
        "PUT",
        "/api/v1/tools/terminal",
        MASTER,
        Some(json!({ "enabled": true })),
    )
    .await;
    let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
    assert!(!text.contains("tools_disabled"), "{text}");
    assert!(text.contains("# daily driver"), "{text}");
    assert!(on_disk(&dir).tools_disabled.is_empty());
}
