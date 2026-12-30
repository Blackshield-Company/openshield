//! Agent runs through the library: cancelling, provider failures, counters.
//! Unix only: the model's commands need `sh`.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::{MockProvider, MockScript, isolate_home, scratch_dir, tool_call};
use openshield::config::{Config, ProviderConfig, ProviderKind};
use openshield::headless::{HeadlessConfig, HeadlessEvent, run_headless_until};
use openshield::security::{SecurityConfig, SecurityEngine};
use tokio::sync::mpsc;

/// The token counters belong to the process, so runs take turns.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn run(
    dir: &std::path::Path,
    base_url: &str,
    kind: ProviderKind,
    cancel: impl std::future::Future<Output = ()>,
) -> (anyhow::Result<String>, Vec<HeadlessEvent>) {
    isolate_home();
    let provider = ProviderConfig {
        base_url: base_url.to_string(),
        api_key: "test-key".to_string(),
        models: vec![],
        kind,
        headers: Default::default(),
        env_file: None,
    };
    let config = Config {
        providers: [("mock".to_string(), provider.clone())].into(),
        memory_db_path: dir.join("mem.db"),
        default_model: "mock-model".to_string(),
        ..Config::default()
    };
    config.save_to_dir(dir).unwrap();
    let headless = HeadlessConfig {
        config_dir: Some(dir.to_path_buf()),
        task: "do the task".to_string(),
        yolo: true,
        timeout_secs: 60,
        stream_stall_retries: Some(0),
        stream_retry_base_delay: Some(Duration::ZERO),
        ..HeadlessConfig::default()
    };
    let provider = openshield::providers::Provider::new(
        "mock".to_string(),
        provider.base_url,
        provider.api_key,
        provider.kind,
        provider.headers,
    );
    let security = SecurityEngine::new(SecurityConfig::default()).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let model = "mock-model".to_string();
    let result = run_headless_until(headless, provider, model, security, Some(tx), cancel).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (result, events)
}

fn shell(command: String) -> MockScript {
    MockScript::Message(tool_call(
        "terminal:0",
        "terminal",
        serde_json::json!({"command": command}),
    ))
}

fn says(text: &str) -> MockScript {
    MockScript::Message(serde_json::json!({"role": "assistant", "content": text}))
}

fn lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_run_asks_nothing_more_and_runs_nothing_more() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = scratch_dir("cancelled-run");
    let ticks = dir.join("ticks");
    let tick = || shell(format!("echo tick >> {}; sleep 0.1", ticks.display()));
    let mock = MockProvider::start_scripted((0..200).map(|_| tick()).collect()).await;
    let started = async {
        while lines(&ticks) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let (result, _) = run(
        &dir,
        &mock.base_url,
        ProviderKind::OpenAiCompatible,
        started,
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    let after = (mock.request_count(), lines(&ticks));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((mock.request_count(), lines(&ticks)), after);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_failure_after_a_tool_does_not_run_the_tool_again() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = scratch_dir("failure-after-tool");
    let ticks = dir.join("ticks");
    let failure = "data: {\"error\":{\"message\":\"overloaded\"}}\n\n";
    let mock = MockProvider::start_scripted(vec![
        shell(format!("echo tick >> {}", ticks.display())),
        MockScript::Events(failure.to_string()),
        says("Done. TASK_COMPLETE"),
    ])
    .await;
    let never = std::future::pending();
    let (result, _) = run(&dir, &mock.base_url, ProviderKind::OpenAiCompatible, never).await;
    assert!(result.unwrap().contains("Done."));
    assert_eq!(lines(&ticks), 1);
    let requests = mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let last: serde_json::Value = serde_json::from_str(&requests[2]).unwrap();
    let roles: Vec<_> = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
    assert_eq!(last["messages"][1]["content"], "do the task");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_cut_off_inside_a_tool_call_is_a_failure() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = scratch_dir("cut-off");
    let events = [
        serde_json::json!({"type": "message_start", "message": {"id": "m", "usage": {"input_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "t", "name": "terminal", "input": {}}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"comm"}}),
    ];
    let cut: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    let mock = MockProvider::start_scripted(vec![MockScript::Events(cut)]).await;
    let never = std::future::pending();
    let (result, _) = run(&dir, &mock.base_url, ProviderKind::Anthropic, never).await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn each_run_reports_its_own_tokens() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = scratch_dir("own-tokens");
    let answer = serde_json::json!({
        "choices": [{"index": 0, "delta": {"content": "TASK_COMPLETE"}, "finish_reason": "stop"}]
    });
    // As OpenAI sends it: the count comes a moment after the last word.
    let usage = serde_json::json!({
        "choices": [],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
    });
    let events = format!("data: {answer}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let answers = (0..2).map(|_| MockScript::Events(events.clone()));
    let mock = MockProvider::start_scripted(answers.collect()).await;
    for _ in 0..2 {
        let never = std::future::pending();
        let (result, events) =
            run(&dir, &mock.base_url, ProviderKind::OpenAiCompatible, never).await;
        result.unwrap();
        let used = events.iter().find_map(|event| match event {
            HeadlessEvent::Complete {
                input_tokens,
                output_tokens,
                ..
            } => Some((*input_tokens, *output_tokens)),
            _ => None,
        });
        assert_eq!(used, Some((100, 10)));
    }
}
