//! `openshield headless --json` must write only NDJSON to stdout, so a CI
//! script can parse every line. Unix only: HOME / XDG redirection does not
//! move the config dir on Windows.
#![cfg(unix)]

mod common;

use common::MockProvider;
use openshield::config::{Config, ModelConfig, ProviderConfig, ProviderKind};

fn config_dir(home: &std::path::Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/openshield")
    } else {
        home.join(".config").join("openshield")
    }
}

async fn run_headless(extra: &[&str]) -> (String, String) {
    run_headless_with_config(
        extra,
        vec![
            serde_json::json!({"role": "assistant", "content": "Done. TASK_COMPLETE"}),
            serde_json::json!({"role": "assistant", "content": "TASK_COMPLETE"}),
            serde_json::json!({"role": "assistant", "content": "TASK_COMPLETE"}),
        ],
        60,
    )
    .await
}

async fn run_headless_with_config(
    extra: &[&str],
    messages: Vec<serde_json::Value>,
    tool_timeout_secs: u64,
) -> (String, String) {
    let (stdout, stderr, _) = run_headless_capture(extra, messages, tool_timeout_secs).await;
    (stdout, stderr)
}

async fn run_headless_capture(
    extra: &[&str],
    messages: Vec<serde_json::Value>,
    tool_timeout_secs: u64,
) -> (String, String, Vec<String>) {
    let scripts = messages
        .into_iter()
        .map(common::MockScript::Message)
        .collect();
    let (status, stdout, stderr, requests) =
        run_headless_scripted_capture(extra, scripts, tool_timeout_secs).await;
    assert!(status.success(), "headless failed: {stderr}");
    (stdout, stderr, requests)
}

async fn run_headless_scripted_capture(
    extra: &[&str],
    scripts: Vec<common::MockScript>,
    tool_timeout_secs: u64,
) -> (std::process::ExitStatus, String, String, Vec<String>) {
    let mock = MockProvider::start_scripted(scripts).await;
    let home = common::scratch_dir("headless-json");
    let dir = config_dir(&home);
    std::fs::create_dir_all(&dir).unwrap();
    let work = home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut providers = std::collections::HashMap::new();
    providers.insert(
        "mock".to_string(),
        ProviderConfig {
            base_url: mock.base_url.clone(),
            api_key: "test-key".to_string(),
            models: vec![ModelConfig {
                name: "mock-model".to_string(),
                context_length: 8192,
                cost_per_1k_input: 0.0,
                cost_per_1k_output: 0.0,
                capabilities: vec!["code".to_string()],
            }],
            kind: ProviderKind::OpenAiCompatible,
            headers: std::collections::HashMap::new(),
            env_file: None,
        },
    );
    let mut config = Config {
        providers,
        memory_db_path: home.join("memory.db"),
        default_model: "mock-model".to_string(),
        ..Config::default()
    };
    config.autonomy.tool_timeout_secs = tool_timeout_secs;
    config.autonomy.headless_stream_stall_timeout_secs = 1;
    let config = toml::to_string_pretty(&config).unwrap();
    std::fs::write(dir.join("config.toml"), config).unwrap();

    // `-n` is the number of model requests for the whole run; a test that
    // is about the limit passes its own.
    let mut args = vec!["headless", "--json", "-t", "60"];
    if !extra.contains(&"-n") {
        args.extend_from_slice(&["-n", "6"]);
    }
    args.extend_from_slice(extra);
    args.push("say hello");
    let args: Vec<String> = args.into_iter().map(String::from).collect();
    let out = tokio::task::spawn_blocking(move || {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_openshield"));
        command
            .args(&args)
            .current_dir(&work)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env_remove("KIMI_API_KEY")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0);
        let child = command.spawn().expect("run openshield");
        wait_bounded(child, std::time::Duration::from_secs(15))
    })
    .await
    .unwrap();
    let requests = mock.requests.lock().unwrap().clone();
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        requests,
    )
}

fn wait_bounded(
    mut child: std::process::Child,
    limit: std::time::Duration,
) -> std::process::Output {
    let start = std::time::Instant::now();
    loop {
        if let Some(_status) = child.try_wait().expect("poll headless") {
            return child.wait_with_output().expect("collect headless output");
        }
        if start.elapsed() >= limit {
            let pid = child.id() as i32;
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let output = child.wait_with_output().expect("collect timed-out output");
            panic!(
                "headless did not exit within {limit:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn assert_ndjson(stdout: &str) {
    let mut events = 0;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
            panic!("non-JSON line on stdout ({e}): {line:?}\n--- stdout ---\n{stdout}")
        });
        assert!(v.get("type").is_some(), "event without type: {line}");
        if v["type"] == "complete" {
            assert!(v.get("uncached_input_tokens").is_some(), "{line}");
        }
        events += 1;
    }
    assert!(stdout.contains("\"type\":\"start\""), "{stdout}");
    assert_eq!(
        stdout.matches("\"type\":\"complete\"").count(),
        1,
        "{stdout}"
    );
    assert!(events >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_json_stdout_is_pure_ndjson() {
    let (stdout, stderr) = run_headless(&[]).await;
    assert_ndjson(&stdout);
    assert!(
        stderr.contains("Headless Mode"),
        "banner should move to stderr"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_json_yolo_stdout_is_pure_ndjson() {
    let (stdout, _) = run_headless(&["--yolo"]).await;
    assert_ndjson(&stdout);
    assert!(!stdout.contains("Self-Improvement"), "{stdout}");
    assert!(!stdout.contains("Auto-test result"), "{stdout}");
    assert!(!stdout.contains("Auto-commit result"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_out_tool_does_not_delay_headless_completion() {
    let messages = vec![
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call-sleep",
                "type": "function",
                "function": {
                    "name": "terminal",
                    "arguments": "{\"command\":\"sleep 30\"}"
                }
            }]
        }),
        serde_json::json!({"role": "assistant", "content": "Done. TASK_COMPLETE"}),
    ];
    let (stdout, _) = run_headless_with_config(&["--yolo"], messages, 1).await;
    assert_ndjson(&stdout);
    assert!(
        stdout.contains("Tool 'terminal' timed out after 1s"),
        "{stdout}"
    );
    assert!(stdout.contains("Done. TASK_COMPLETE"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_first_request_is_compact() {
    let messages = vec![serde_json::json!({
        "role": "assistant",
        "content": "Done. TASK_COMPLETE"
    })];
    let (stdout, _, requests) = run_headless_capture(&["--yolo"], messages, 60).await;
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
    let system_bytes = request["messages"][0]["content"].as_str().unwrap().len();
    let tool_schema_bytes = request["tools"].to_string().len();
    assert_eq!(request["tools"].as_array().unwrap().len(), 5);
    let system_prompt = request["messages"][0]["content"].as_str().unwrap();
    assert!(system_prompt.contains("non-interactively"));
    for guidance in [
        "smallest change",
        "Preserve existing public types",
        "Do not edit unrelated examples",
        "Do not commit unless the user explicitly asks",
        "Batch independent reads/searches",
        "reuse unchanged results",
        "targeted test once",
        "stop and finish with TASK_COMPLETE",
    ] {
        assert!(system_prompt.contains(guidance), "missing {guidance:?}");
    }
    assert!(requests[0].len() < 6_000, "{}", requests[0]);
    eprintln!(
        "first request bytes: {}; system bytes: {}; tool schema bytes: {}",
        requests[0].len(),
        system_bytes,
        tool_schema_bytes
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn final_stop_after_tools_does_not_start_an_extra_turn() {
    let messages = vec![
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call-echo",
                "type": "function",
                "function": {
                    "name": "terminal",
                    "arguments": "{\"command\":\"printf verified\"}"
                }
            }]
        }),
        serde_json::json!({"role": "assistant", "content": "Finished cleanly"}),
        serde_json::json!({"role": "assistant", "content": "TASK_COMPLETE"}),
    ];
    let (stdout, _, requests) = run_headless_capture(&["--yolo"], messages, 60).await;
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 2);
    let complete = stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["type"] == "complete")
        .unwrap();
    assert_eq!(complete["total_turns"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_tool_round_emits_call_arguments_before_results() {
    let call = |id: &str, command: &str| {
        serde_json::json!({
            "id": id,
            "type": "function",
            "function": {
                "name": "terminal",
                "arguments": serde_json::json!({"command": command}).to_string()
            }
        })
    };
    let messages = vec![
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [call("call-one", "printf one")]
        }),
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [call("call-two", "printf two")]
        }),
        serde_json::json!({"role": "assistant", "content": "Finished cleanly"}),
    ];
    let (stdout, _, requests) = run_headless_capture(&["--yolo"], messages, 60).await;
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 3);
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let calls: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "tool_call")
        .collect();
    assert_eq!(calls.len(), 2, "{stdout}");
    assert!(calls[0]["args"].as_str().unwrap().contains("printf one"));
    assert!(calls[1]["args"].as_str().unwrap().contains("printf two"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "tool_result")
            .count(),
        2
    );
}

fn stalled_partial(content: &str) -> common::MockScript {
    common::MockScript::Stall(format!(
        "data: {}\n\n",
        serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": content}}]
        })
    ))
}

/// `-n 2` once allowed two turns of two tool rounds each.
#[tokio::test(flavor = "multi_thread")]
async fn the_turn_limit_counts_every_model_request_of_the_run() {
    let tool_call = |n: usize| {
        common::MockScript::Message(serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": format!("call-{n}"),
                "type": "function",
                "function": {
                    "name": "terminal",
                    "arguments": serde_json::json!({"command": format!("printf {n}")}).to_string()
                }
            }]
        }))
    };
    // A model that asks for a tool every time, for longer than allowed.
    let scripts = (0..6).map(tool_call).collect();
    let (status, stdout, stderr, requests) =
        run_headless_scripted_capture(&["--yolo", "-n", "2"], scripts, 60).await;
    assert_eq!(requests.len(), 2, "two requests were asked for: {stdout}");
    assert!(
        !status.success(),
        "out of requests is not success: {stdout}\n{stderr}"
    );
    assert!(
        format!("{stdout}{stderr}").contains("limit of 2 model request"),
        "{stdout}\n{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_stream_retries_same_request_and_discards_partial_output() {
    let scripts = vec![
        stalled_partial("partial output that must be discarded"),
        common::MockScript::Message(
            serde_json::json!({"role": "assistant", "content": "Recovered. TASK_COMPLETE"}),
        ),
    ];
    let (status, stdout, stderr, requests) =
        run_headless_scripted_capture(&["--yolo"], scripts, 60).await;
    assert!(status.success(), "{stderr}");
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert!(!stdout.contains("partial output"), "{stdout}");
    assert!(!stdout.contains("Stream timed out"), "{stdout}");
    assert!(stdout.contains("Recovered. TASK_COMPLETE"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stall_after_tool_execution_does_not_execute_tool_twice() {
    let scripts = vec![
        common::MockScript::Message(serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call-write",
                "type": "function",
                "function": {
                    "name": "fs",
                    "arguments": "{\"operation\":\"write\",\"path\":\"retry-marker.txt\",\"content\":\"once\"}"
                }
            }]
        })),
        stalled_partial("discarded follow-up"),
        common::MockScript::Message(
            serde_json::json!({"role": "assistant", "content": "Finished after retry"}),
        ),
    ];
    let (status, stdout, stderr, requests) =
        run_headless_scripted_capture(&["--yolo"], scripts, 60).await;
    assert!(status.success(), "{stderr}");
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    assert_eq!(stdout.matches("\"type\":\"tool_result\"").count(), 1);
    assert_eq!(stdout.matches("\"name\":\"fs\"").count(), 2);
    assert!(!stdout.contains("discarded follow-up"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn exhausted_stall_retries_emit_error_complete_and_fail() {
    let scripts = vec![
        stalled_partial("first"),
        stalled_partial("second"),
        stalled_partial("third"),
    ];
    let (status, stdout, _, requests) =
        run_headless_scripted_capture(&["--yolo", "--stream-stall-retries", "2"], scripts, 60)
            .await;
    assert!(!status.success());
    assert_ndjson(&stdout);
    assert_eq!(requests.len(), 3);
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| {
        event["type"] == "error" && event["message"].as_str().unwrap().contains("stalled")
    }));
    let complete = events
        .iter()
        .find(|event| event["type"] == "complete")
        .unwrap();
    assert!(complete["summary"].as_str().unwrap().contains("stalled"));
    assert!(!stdout.contains("Stream timed out"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_says_nothing_is_a_failure() {
    let stop = serde_json::json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    let empty = || common::MockScript::Events(format!("data: {stop}\n\ndata: [DONE]\n\n"));
    let scripts = vec![empty(), empty(), empty()];
    let (status, stdout, _, requests) =
        run_headless_scripted_capture(&["--yolo"], scripts, 60).await;
    assert!(!status.success(), "{stdout}");
    assert!(stdout.contains("empty response"), "{stdout}");
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0], requests[1],
        "the task is asked again as it was"
    );
}
