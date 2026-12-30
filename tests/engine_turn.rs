//! One non-streaming turn of the harness engine against a mocked provider.

mod common;

use std::collections::HashMap;

use common::{MockProvider, isolate_home, scratch_dir};
use openshield::config::{Config, ModelConfig, ProviderConfig, ProviderKind};
use openshield::harness::{HarnessConfig, HarnessEngine};
use openshield::memory::MemoryStore;
use openshield::security::{SecurityConfig, SecurityEngine};

const MODEL: &str = "mock-model";

fn engine_for(mock: &MockProvider, max_tool_loops: usize) -> (HarnessEngine, std::path::PathBuf) {
    isolate_home();
    let dir = scratch_dir("engine-turn");
    let mut providers = HashMap::new();
    providers.insert(
        "mock".to_string(),
        ProviderConfig {
            base_url: mock.base_url.clone(),
            api_key: "test-key".to_string(),
            models: vec![ModelConfig {
                name: MODEL.to_string(),
                context_length: 8192,
                cost_per_1k_input: 0.0,
                cost_per_1k_output: 0.0,
                capabilities: vec!["agentic".to_string()],
            }],
            kind: ProviderKind::OpenAiCompatible,
            headers: HashMap::new(),
            env_file: None,
        },
    );
    let config = Config {
        providers,
        memory_db_path: dir.join("mem.db"),
        default_model: MODEL.to_string(),
        ..Config::default()
    };
    let harness = HarnessConfig {
        primary_model: MODEL.to_string(),
        max_tool_loops,
        multi_model_enabled: false,
        skills_enabled: false,
        ..HarnessConfig::default()
    };
    let security = SecurityEngine::new(SecurityConfig {
        working_directory: Some(dir.clone()),
        ..SecurityConfig::default()
    })
    .unwrap();
    let memory = MemoryStore::new(&dir.join("mem.db")).unwrap();
    let engine = HarnessEngine::new_with_security(harness, config, memory, security).unwrap();
    (engine, dir)
}

/// The model asking to list a directory inside the sandbox.
fn asks_to_list(id: &str, dir: &std::path::Path) -> serde_json::Value {
    let arguments = serde_json::json!({"operation": "list", "path": dir}).to_string();
    serde_json::json!({
        "role": "assistant",
        "content": "Let me check.",
        "tool_calls": [{
            "id": id,
            "type": "function",
            "function": {"name": "fs", "arguments": arguments}
        }]
    })
}

#[tokio::test]
async fn the_answer_of_a_turn_is_what_the_model_said_after_its_tools() {
    let here = scratch_dir("engine-turn-listed");
    let mock = MockProvider::start_messages(vec![
        asks_to_list("call-1", &here),
        serde_json::json!({"role": "assistant", "content": "It is empty."}),
    ])
    .await;
    let (mut engine, _dir) = engine_for(&mock, 5);

    let response = engine.run_turn("what is in there?").await.unwrap();

    assert_eq!(mock.request_count(), 2);
    assert!(response.had_tool_calls);
    assert_eq!(response.tool_results.len(), 1);
    assert_eq!(response.primary.content, "It is empty.");
    assert_eq!(response.primary.finish_reason.as_deref(), Some("stop"));
}

#[tokio::test]
async fn a_turn_cut_off_at_the_tool_limit_says_so() {
    let here = scratch_dir("engine-turn-listed");
    let mock = MockProvider::start_messages(vec![
        asks_to_list("call-1", &here),
        asks_to_list("call-2", &here),
        asks_to_list("call-3", &here),
    ])
    .await;
    let (mut engine, _dir) = engine_for(&mock, 1);

    let response = engine.run_turn("what is in there?").await.unwrap();

    // One round of tools, then the model asked again and was not served.
    assert_eq!(mock.request_count(), 2);
    assert_eq!(response.tool_results.len(), 1);
    assert_eq!(
        response.primary.finish_reason.as_deref(),
        Some("tool_calls")
    );
}

/// Some providers number their calls from 0 in every conversation.
#[tokio::test]
async fn a_repeated_tool_call_id_does_not_fail_the_turn() {
    let here = scratch_dir("engine-turn-listed");
    let answer = serde_json::json!({"role": "assistant", "content": "It is empty."});
    let mock = MockProvider::start_messages(vec![
        asks_to_list("fs:0", &here),
        answer.clone(),
        asks_to_list("fs:0", &here),
        answer,
    ])
    .await;
    let (mut engine, _dir) = engine_for(&mock, 5);
    for _ in 0..2 {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        engine
            .run_turn_streaming("what is in there?", tx, true)
            .await
            .unwrap();
        let mut ran = 0;
        while let Ok(event) = rx.try_recv() {
            ran += matches!(event, openshield::harness::HarnessEvent::ToolResult { .. }) as usize;
        }
        assert_eq!(ran, 1);
    }
    assert_eq!(mock.request_count(), 4);
}
