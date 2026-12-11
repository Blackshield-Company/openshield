//! Router-level tests for the tool manager API. Each test gets its own
//! config dir, so config.toml writes never touch the real user config.

use super::*;
use crate::api::auth::AuthState;
use axum::body::Body;
use axum::http::{Request, header};
use std::sync::Arc;
use tower::ServiceExt;

pub(super) const MASTER: &str = "master-test-token";
pub(super) const PAIRED: &str = "paired-test-token";

pub(super) fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "openshield-toolbox-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub(super) fn app(dir: &std::path::Path) -> axum::Router {
    crate::api::build_router(state_for(dir))
}

pub(super) fn state_for(dir: &std::path::Path) -> AppState {
    let auth = AuthState::new(MASTER.to_string(), true);
    auth.store_pair_token(
        PAIRED.to_string(),
        chrono::Utc::now() + chrono::Duration::minutes(5),
    );
    AppState {
        config: Arc::new(Config::default()),
        running_tasks: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        config_dir: Some(dir.to_path_buf()),
        auth: Some(auth),
        approvals: Arc::new(crate::api::approvals::ApprovalsState::new()),
        swarm: Arc::new(crate::api::swarm::SwarmState::new()),
        started: Instant::now(),
        mcp: Default::default(),
    }
}

pub(super) async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:9310")
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

pub(super) fn on_disk(dir: &std::path::Path) -> Config {
    Config::load_from_dir(dir).unwrap()
}

#[tokio::test]
async fn tool_catalog_lists_and_toggles_real_config() {
    let dir = temp_dir("tools");
    let app = app(&dir);

    let (code, body) = call(&app, "GET", "/api/v1/tools/catalog", PAIRED, None).await;
    assert_eq!(code, StatusCode::OK);
    let terminal = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "terminal")
        .cloned()
        .expect("terminal listed");
    assert_eq!(terminal["source"], "native");
    assert_eq!(terminal["enabled"], true);
    assert_eq!(body["count"], body["tools"].as_array().unwrap().len());

    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/tools/terminal",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(on_disk(&dir).tools_disabled, vec!["terminal".to_string()]);

    let (_, body) = call(&app, "GET", "/api/v1/tools/catalog", MASTER, None).await;
    let terminal = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "terminal")
        .cloned()
        .unwrap();
    assert_eq!(terminal["enabled"], false);

    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/tools/terminal",
        MASTER,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(on_disk(&dir).tools_disabled.is_empty());

    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/tools/no-such-tool",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn mutations_require_master_token() {
    let dir = temp_dir("master");
    let app = app(&dir);
    let cases = [
        (
            "PUT",
            "/api/v1/tools/terminal",
            Some(json!({ "enabled": false })),
        ),
        (
            "PUT",
            "/api/v1/plugins/x",
            Some(json!({ "enabled": false })),
        ),
        ("GET", "/api/v1/mcp", None),
        ("PUT", "/api/v1/mcp", Some(json!({ "enabled": true }))),
        (
            "POST",
            "/api/v1/mcp/servers",
            Some(json!({ "name": "a", "transport": "stdio", "command": "x" })),
        ),
        (
            "PUT",
            "/api/v1/mcp/servers/a",
            Some(json!({ "name": "a", "transport": "stdio", "command": "x" })),
        ),
        ("DELETE", "/api/v1/mcp/servers/a", None),
        ("POST", "/api/v1/mcp/servers/a/test", None),
        (
            "PUT",
            "/api/v1/agents/active",
            Some(json!({ "id": "debugger" })),
        ),
    ];
    for (method, uri, body) in cases {
        let (code, _) = call(&app, method, uri, PAIRED, body.clone()).await;
        assert_eq!(
            code,
            StatusCode::FORBIDDEN,
            "{method} {uri} with a pairing token"
        );
        let (code, _) = call(&app, method, uri, "wrong", body).await;
        assert_eq!(
            code,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} with a bad token"
        );
    }
    assert!(on_disk(&dir).tools_disabled.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn mcp_server_crud_round_trips_and_redacts_secrets() {
    let dir = temp_dir("mcp");
    let app = app(&dir);

    let (code, body) = call(&app, "GET", "/api/v1/mcp", MASTER, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["servers"].as_array().unwrap().len(), 0);

    let (code, body) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({
            "name": "files",
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
            "env": { "API_KEY": "s3cret-value" }
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    assert_eq!(body["env_keys"], json!(["API_KEY"]));
    assert!(!body.to_string().contains("s3cret-value"));

    let (code, body) = call(&app, "GET", "/api/v1/mcp", MASTER, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(!body.to_string().contains("s3cret-value"));
    assert_eq!(body["servers"][0]["name"], "files");
    assert_eq!(body["servers"][0]["enabled"], true);

    // Duplicate name.
    let (code, _) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({ "name": "files", "transport": "stdio", "command": "x" })),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);

    // Edit: keep the saved secret (null), change args, disable.
    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/files",
        MASTER,
        Some(json!({
            "name": "files",
            "enabled": false,
            "transport": "stdio",
            "command": "npx",
            "args": ["-y", "server", "/srv"],
            "env": { "API_KEY": null }
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let saved = on_disk(&dir);
    let server = &saved.gateway.mcp.servers[0];
    assert!(!server.enabled);
    match &server.transport {
        McpTransport::Stdio { args, env, .. } => {
            assert_eq!(
                args,
                &vec!["-y".to_string(), "server".into(), "/srv".into()]
            );
            assert_eq!(env.get("API_KEY").map(String::as_str), Some("s3cret-value"));
        }
        other => panic!("unexpected transport {other:?}"),
    }

    // Switch it to SSE under a new name; a null header with no saved value fails.
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/files",
        MASTER,
        Some(json!({
            "name": "remote",
            "transport": "sse",
            "url": "https://mcp.example.com/sse",
            "headers": { "Authorization": null }
        })),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/mcp/servers/files",
        MASTER,
        Some(json!({
            "name": "remote",
            "transport": "sse",
            "url": "https://mcp.example.com/sse",
            "headers": { "Authorization": "Bearer abc" }
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["header_keys"], json!(["Authorization"]));
    assert!(!body.to_string().contains("Bearer abc"));
    assert_eq!(on_disk(&dir).gateway.mcp.servers[0].name, "remote");

    // Master switch.
    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/mcp",
        MASTER,
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert!(on_disk(&dir).gateway.mcp.enabled);

    // Delete.
    let (code, _) = call(&app, "DELETE", "/api/v1/mcp/servers/remote", MASTER, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(on_disk(&dir).gateway.mcp.servers.is_empty());
    let (code, _) = call(&app, "DELETE", "/api/v1/mcp/servers/remote", MASTER, None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn mcp_server_validation_rejects_bad_input() {
    let dir = temp_dir("mcp-bad");
    let app = app(&dir);
    let bad = [
        json!({ "name": "", "transport": "stdio", "command": "x" }),
        json!({ "name": "has space", "transport": "stdio", "command": "x" }),
        json!({ "name": "ok", "transport": "stdio", "command": "  " }),
        json!({ "name": "ok", "transport": "carrier-pigeon" }),
        json!({ "name": "ok", "transport": "sse", "url": "ftp://example.com" }),
        json!({ "name": "ok", "transport": "sse", "url": "not a url" }),
        json!({ "name": "ok", "transport": "stdio", "command": "x", "env": { "1BAD": "v" } }),
        json!({ "name": "ok", "transport": "stdio", "command": "x", "env": { "K": null } }),
        json!({ "name": "ok", "transport": "stdio", "command": "x", "env": { "K": "a\nb" } }),
    ];
    for body in bad {
        let (code, resp) = call(
            &app,
            "POST",
            "/api/v1/mcp/servers",
            MASTER,
            Some(body.clone()),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {resp}");
        assert!(resp["error"].is_string());
    }
    assert!(on_disk(&dir).gateway.mcp.servers.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
fn python3() -> Option<String> {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| "python3".to_string())
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_test_probe_reports_live_tools_and_failures() {
    let Some(python) = python3() else {
        eprintln!("python3 not found; skipping live MCP probe test");
        return;
    };
    let dir = temp_dir("mcp-probe");
    let script = dir.join("fake_mcp.py");
    std::fs::write(
        &script,
        r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "1.0"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo text",
                             "inputSchema": {"type": "object"}}]}
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#,
    )
    .unwrap();
    let app = app(&dir);
    let (code, _) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({
            "name": "fake",
            "transport": "stdio",
            "command": python,
            "args": [script.display().to_string()]
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    let (code, body) = call(&app, "POST", "/api/v1/mcp/servers/fake/test", MASTER, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["tool_count"], 1);
    assert_eq!(body["tools"][0]["name"], "echo");
    assert_eq!(body["tools"][0]["description"], "Echo text");

    let (code, _) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        MASTER,
        Some(json!({
            "name": "broken",
            "transport": "stdio",
            "command": "/nonexistent/openshield-mcp-test-binary"
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    let (code, body) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers/broken/test",
        MASTER,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert!(body["error"].as_str().unwrap().contains("spawn"), "{body}");

    let (code, _) = call(
        &app,
        "POST",
        "/api/v1/mcp/servers/missing/test",
        MASTER,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn agents_list_and_select_persist() {
    let dir = temp_dir("agents");
    let app = app(&dir);

    let (code, body) = call(&app, "GET", "/api/v1/agents", PAIRED, None).await;
    assert_eq!(code, StatusCode::OK);
    let default_id = body["default"].as_str().unwrap().to_string();
    assert_eq!(body["active"], default_id);
    let personas = body["personas"].as_array().unwrap();
    assert!(personas.iter().any(|p| p["id"] == "debugger"));
    assert_eq!(personas.iter().filter(|p| p["active"] == true).count(), 1);

    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/agents/active",
        MASTER,
        Some(json!({ "id": "Debugger" })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["active"], "debugger");
    assert_eq!(on_disk(&dir).agent_persona.as_deref(), Some("debugger"));

    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/agents/active",
        MASTER,
        Some(json!({ "id": "nobody" })),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert_eq!(on_disk(&dir).agent_persona.as_deref(), Some("debugger"));

    // Selecting the default persona clears the override.
    let (code, body) = call(
        &app,
        "PUT",
        "/api/v1/agents/active",
        MASTER,
        Some(json!({ "id": default_id })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["active"], default_id);
    assert!(on_disk(&dir).agent_persona.is_none());

    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/agents/active",
        MASTER,
        Some(json!({ "id": "architect" })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/agents/active",
        MASTER,
        Some(json!({ "id": null })),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(on_disk(&dir).agent_persona.is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn plugins_list_and_unknown_toggle() {
    let dir = temp_dir("plugins");
    let app = app(&dir);
    let (code, body) = call(&app, "GET", "/api/v1/plugins", PAIRED, None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(body["plugins"].is_array());
    assert!(!body["dirs"].as_array().unwrap().is_empty());
    let (code, _) = call(
        &app,
        "PUT",
        "/api/v1/plugins/__no_such_plugin__",
        MASTER,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn build_server_keeps_enabled_flag_and_secrets_on_edit() {
    let existing = McpServerConfig {
        name: "gh".to_string(),
        enabled: false,
        transport: McpTransport::Sse {
            url: "https://x.example/sse".to_string(),
            headers: HashMap::from([("Authorization".to_string(), "Bearer t".to_string())]),
        },
    };
    let body: McpServerBody = serde_json::from_value(json!({
        "name": "gh",
        "transport": "sse",
        "url": "https://y.example/sse",
        "headers": { "Authorization": null, "X-Extra": "1" }
    }))
    .unwrap();
    let built = build_server(&body, Some(&existing)).unwrap();
    assert!(
        !built.enabled,
        "enabled flag is kept when the body omits it"
    );
    match built.transport {
        McpTransport::Sse { url, headers } => {
            assert_eq!(url, "https://y.example/sse");
            assert_eq!(
                headers.get("Authorization").map(String::as_str),
                Some("Bearer t")
            );
            assert_eq!(headers.get("X-Extra").map(String::as_str), Some("1"));
        }
        other => panic!("unexpected transport {other:?}"),
    }
}

#[test]
fn mcp_config_toml_defaults_keep_old_configs_loading() {
    // Pre-0.4 configs have no per-server enabled flag and may omit args/env.
    let raw = r#"
enabled = true
[[servers]]
name = "legacy"
[servers.transport.stdio]
command = "mcp-server"
"#;
    let parsed: crate::gateway::McpGatewayConfig = toml::from_str(raw).unwrap();
    assert!(parsed.servers[0].enabled);
    match &parsed.servers[0].transport {
        McpTransport::Stdio { args, env, .. } => {
            assert!(args.is_empty());
            assert!(env.is_empty());
        }
        other => panic!("unexpected transport {other:?}"),
    }
}

#[tokio::test]
async fn models_and_health_follow_config_edits_without_restart() {
    let dir = temp_dir("models");
    let app = app(&dir);
    let mut cfg = Config {
        default_model: "first-model".to_string(),
        ..Default::default()
    };
    cfg.providers.insert(
        "local".to_string(),
        crate::config::ProviderConfig {
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            api_key: String::new(),
            models: vec![crate::config::ModelConfig {
                name: "first-model".to_string(),
                context_length: 8192,
                cost_per_1k_input: 0.0,
                cost_per_1k_output: 0.0,
                capabilities: vec![],
            }],
            kind: Default::default(),
            headers: Default::default(),
            env_file: None,
        },
    );
    cfg.save_to_dir(&dir).unwrap();

    let (code, body) = call(&app, "GET", "/api/v1/models", PAIRED, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["default_model"], "first-model");
    assert!(
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["provider"] == "local" && m["name"] == "first-model")
    );

    // Edited on disk while serve keeps running (CLI or another client).
    cfg.default_model = "second-model".to_string();
    cfg.save_to_dir(&dir).unwrap();
    let (_, body) = call(&app, "GET", "/api/v1/models", PAIRED, None).await;
    assert_eq!(body["default_model"], "second-model");
    let (_, body) = call(&app, "GET", "/api/v1/health", PAIRED, None).await;
    assert_eq!(body["active_model"], "second-model");
}
