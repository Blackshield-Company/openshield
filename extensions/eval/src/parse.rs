use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Metrics {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub approvals_requested: u64,
    #[serde(default)]
    pub turns: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub event_type_counts: BTreeMap<String, u64>,
}

pub fn parse_openshield_transcript(path: &Path) -> Metrics {
    parse_openshield_str(&read_lossy(path))
}

pub fn parse_opencode_transcript(path: &Path) -> Metrics {
    parse_opencode_str(&read_lossy(path))
}

pub fn parse_openshield_str(text: &str) -> Metrics {
    let mut metrics = Metrics::default();
    let mut last_error = None;
    let mut saw_complete = false;
    let mut tool_call_events = 0u64;
    let mut tool_result_events = 0u64;
    for event in json_events(text) {
        ingest_openshield(
            &mut metrics,
            &event,
            &mut last_error,
            &mut saw_complete,
            &mut tool_call_events,
            &mut tool_result_events,
        );
    }
    metrics.tool_calls = tool_call_events.max(tool_result_events);
    if let Some(err) = last_error {
        metrics.error = Some(err);
    }
    metrics
}

pub fn parse_opencode_str(text: &str) -> Metrics {
    let mut metrics = Metrics::default();
    for event in json_events(text) {
        ingest_opencode(&mut metrics, &event);
    }
    metrics
}

fn read_lossy(path: &Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn json_events(text: &str) -> Vec<Value> {
    let mut events = Vec::new();
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        match value {
            Value::Array(items) => return items,
            Value::Object(_) => return vec![value],
            _ => return events,
        }
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            match value {
                Value::Array(items) => events.extend(items),
                Value::Object(_) => events.push(value),
                _ => {}
            }
        }
    }
    if !events.is_empty() {
        return events;
    }
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        match stream.next() {
            Some(Ok(value)) => {
                let consumed = stream.byte_offset();
                events.push(value);
                if consumed == 0 || consumed > rest.len() {
                    break;
                }
                rest = &rest[consumed..];
            }
            _ => break,
        }
    }
    events
}

fn event_type(value: &Value) -> Option<String> {
    value
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn bump(metrics: &mut Metrics, ty: &str) {
    if ty.is_empty() {
        return;
    }
    *metrics.event_type_counts.entry(ty.to_string()).or_default() += 1;
}

fn is_permission(ty: &str) -> bool {
    let lower = ty.to_ascii_lowercase();
    lower.contains("permission") || lower.contains("approval")
}

fn ingest_openshield(
    metrics: &mut Metrics,
    value: &Value,
    last_error: &mut Option<String>,
    saw_complete: &mut bool,
    tool_call_events: &mut u64,
    tool_result_events: &mut u64,
) {
    let ty = event_type(value).unwrap_or_default();
    bump(metrics, &ty);
    let lower = ty.to_ascii_lowercase();
    if lower == "tool_call" || lower == "tool_use" || lower.contains("tool_call") {
        *tool_call_events += 1;
    }
    if lower == "tool_result" || lower.contains("tool_result") {
        *tool_result_events += 1;
    }
    if is_permission(&lower) {
        metrics.approvals_requested += 1;
    }
    if lower == "error"
        && let Some(message) = value.get("message").and_then(Value::as_str)
    {
        *last_error = Some(message.to_string());
    }
    if lower == "complete" || lower == "summary" {
        *saw_complete = true;
        if let Some(turns) = value.get("total_turns").and_then(as_u64) {
            metrics.turns = Some(turns);
        }
        add_usage(metrics, value);
    } else if let Some(usage) = value.get("usage") {
        add_usage(metrics, usage);
    }
}

fn ingest_opencode(metrics: &mut Metrics, value: &Value) {
    let ty = event_type(value).unwrap_or_default();
    bump(metrics, &ty);
    let part = find_part(value);
    let part_ty = part
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_permission(&ty) || is_permission(part_ty) {
        metrics.approvals_requested += 1;
    }
    if part_ty == "tool" || (ty == "tool_use" && part.is_none()) {
        metrics.tool_calls += 1;
    }
    if ty == "step_finish" || part_ty == "step-finish" || part_ty == "step_finish" {
        add_step_tokens(metrics, value, part);
        metrics.turns = Some(metrics.turns.unwrap_or(0) + 1);
    }
}

fn find_part(value: &Value) -> Option<&Value> {
    value.get("part").or_else(|| {
        value
            .get("properties")
            .and_then(|p| p.get("part"))
            .or_else(|| value.get("data").and_then(|d| d.get("part")))
    })
}

fn add_step_tokens(metrics: &mut Metrics, value: &Value, part: Option<&Value>) {
    let tokens = part
        .and_then(|p| p.get("tokens"))
        .or_else(|| value.get("tokens"));
    if let Some(tokens) = tokens {
        metrics.input_tokens += first_u64(tokens, &["input", "input_tokens", "prompt_tokens"]);
        metrics.output_tokens +=
            first_u64(tokens, &["output", "output_tokens", "completion_tokens"]);
        metrics.reasoning_tokens += first_u64(tokens, &["reasoning", "reasoning_tokens"]);
        if let Some(cache) = tokens.get("cache") {
            metrics.cache_read_tokens += first_u64(cache, &["read", "cache_read"]);
            metrics.cache_write_tokens += first_u64(cache, &["write", "cache_write"]);
        } else {
            metrics.cache_read_tokens += first_u64(tokens, &["cache_read", "cache.read"]);
            metrics.cache_write_tokens += first_u64(tokens, &["cache_write", "cache.write"]);
        }
    }
    let cost = part
        .and_then(|p| p.get("cost"))
        .or_else(|| value.get("cost"))
        .and_then(as_f64);
    if let Some(cost) = cost {
        metrics.cost_usd = Some(metrics.cost_usd.unwrap_or(0.0) + cost);
    }
}

fn add_usage(metrics: &mut Metrics, value: &Value) {
    let nested = value.get("usage");
    let input = first_u64(value, &["input_tokens", "prompt_tokens"]).max(
        nested
            .map(|u| first_u64(u, &["input_tokens", "prompt_tokens", "input"]))
            .unwrap_or(0),
    );
    let output = first_u64(value, &["output_tokens", "completion_tokens"]).max(
        nested
            .map(|u| first_u64(u, &["output_tokens", "completion_tokens", "output"]))
            .unwrap_or(0),
    );
    let reasoning = first_u64(value, &["reasoning_tokens"]).max(
        nested
            .map(|u| first_u64(u, &["reasoning_tokens", "reasoning"]))
            .unwrap_or(0),
    );
    let cache_read = first_u64(value, &["cache_read_tokens", "cache_read"]).max(
        nested
            .map(|u| first_u64(u, &["cache_read_tokens", "cache_read"]))
            .unwrap_or(0),
    );
    let uncached_input = value
        .get("uncached_input_tokens")
        .and_then(as_u64)
        .or_else(|| nested.and_then(|usage| usage.get("uncached_input_tokens").and_then(as_u64)));
    let cost = first_f64(value, &["cost_usd", "cost"])
        .or_else(|| nested.and_then(|u| first_f64(u, &["cost_usd", "cost"])));
    metrics.input_tokens += uncached_input.unwrap_or_else(|| input.saturating_sub(cache_read));
    metrics.output_tokens += output;
    metrics.reasoning_tokens += reasoning;
    metrics.cache_read_tokens += cache_read;
    if let Some(cost) = cost {
        metrics.cost_usd = Some(metrics.cost_usd.unwrap_or(0.0) + cost);
    }
}

fn first_u64(value: &Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(as_u64))
        .unwrap_or(0)
}

fn first_f64(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| value.get(*key).and_then(as_f64))
}

fn as_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_f64().map(|n| n as u64))
}

fn as_f64(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_u64().map(|n| n as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openshield_ndjson() {
        let text = r#"
{"type":"start","task":"t","model":"grok-4.7","timestamp":"t"}
{"type":"tool_call","name":"edit","args":"a","turn":1,"timestamp":"t"}
{"type":"tool_call","name":"bash","args":"ls","turn":2,"timestamp":"t"}
{"type":"approval_request","name":"bash","reason":"yolo","turn":2,"timestamp":"t"}
{"type":"thought","content":"ok","turn":2,"timestamp":"t"}
{"type":"complete","summary":"done","total_turns":2,"duration_secs":3,"timestamp":"t","input_tokens":100,"uncached_input_tokens":90,"output_tokens":40,"reasoning_tokens":5,"cache_read_tokens":7,"cost_usd":0.5}
not json
"#;
        let metrics = parse_openshield_str(text);
        assert_eq!(metrics.tool_calls, 2);
        assert_eq!(metrics.approvals_requested, 1);
        assert_eq!(metrics.input_tokens, 90);
        assert_eq!(metrics.output_tokens, 40);
        assert_eq!(metrics.reasoning_tokens, 5);
        assert_eq!(metrics.cache_read_tokens, 7);
        assert_eq!(metrics.cost_usd, Some(0.5));
        assert_eq!(metrics.turns, Some(2));
        assert_eq!(metrics.event_type_counts.get("tool_call"), Some(&2));
        assert!(metrics.error.is_none());
    }

    #[test]
    fn openshield_error_survives_a_failure_complete_event() {
        let text = r#"
{"type":"error","message":"model stream stalled on all 3 attempt(s)","turn":1,"timestamp":"t"}
{"type":"complete","summary":"model stream stalled","total_turns":1,"duration_secs":1,"timestamp":"t"}
"#;
        let metrics = parse_openshield_str(text);
        assert_eq!(
            metrics.error.as_deref(),
            Some("model stream stalled on all 3 attempt(s)")
        );
    }

    #[test]
    fn openshield_tool_calls_are_max_of_calls_and_results() {
        let only_results = r#"
{"type":"tool_result","name":"edit","output":"ok","success":true,"turn":1,"timestamp":"t"}
{"type":"tool_result","name":"edit","output":"ok","success":true,"turn":1,"timestamp":"t"}
{"type":"complete","summary":"done","total_turns":1,"duration_secs":1,"timestamp":"t"}
"#;
        assert_eq!(parse_openshield_str(only_results).tool_calls, 2);

        let results_win = r#"
{"type":"tool_call","name":"bash","args":"ls","turn":1,"timestamp":"t"}
{"type":"tool_result","name":"edit","output":"ok","success":true,"turn":1,"timestamp":"t"}
{"type":"tool_result","name":"edit","output":"ok","success":true,"turn":2,"timestamp":"t"}
"#;
        assert_eq!(parse_openshield_str(results_win).tool_calls, 2);

        let calls_win = r#"
{"type":"tool_call","name":"edit","args":"a","turn":1,"timestamp":"t"}
{"type":"tool_call","name":"bash","args":"ls","turn":2,"timestamp":"t"}
{"type":"tool_result","name":"edit","output":"ok","success":true,"turn":1,"timestamp":"t"}
"#;
        assert_eq!(parse_openshield_str(calls_win).tool_calls, 2);
    }

    #[test]
    fn openshield_legacy_usage_subtracts_cache_reads() {
        let text = r#"{"type":"complete","summary":"done","total_turns":1,"duration_secs":1,"timestamp":"t","input_tokens":100,"cache_read_tokens":7}"#;
        let metrics = parse_openshield_str(text);
        assert_eq!(metrics.input_tokens, 93);
        assert_eq!(metrics.cache_read_tokens, 7);
    }

    #[test]
    fn openshield_missing_usage_is_zero() {
        let text = r#"{"type":"complete","summary":"done","total_turns":1,"duration_secs":1,"timestamp":"t"}"#;
        let metrics = parse_openshield_str(text);
        assert_eq!(metrics.input_tokens, 0);
        assert_eq!(metrics.output_tokens, 0);
        assert!(metrics.cost_usd.is_none());
        assert_eq!(metrics.turns, Some(1));
    }

    #[test]
    fn parses_opencode_events() {
        let text = r#"
{"type":"step_start"}
{"type":"tool_use","part":{"type":"tool","tool":"edit"}}
{"type":"tool_use","part":{"type":"tool","tool":"bash"}}
{"type":"permission.asked","part":{"type":"permission"}}
{"type":"step_finish","part":{"type":"step-finish","tokens":{"input":10,"output":4,"reasoning":2,"cache":{"read":3,"write":1}},"cost":0.02}}
{"type":"step_finish","part":{"type":"step-finish","tokens":{"input":5,"output":1,"reasoning":0,"cache":{"read":0,"write":2}},"cost":0.01}}
{"type":"unknown_thing","foo":1}
"#;
        let metrics = parse_opencode_str(text);
        assert_eq!(metrics.tool_calls, 2);
        assert_eq!(metrics.approvals_requested, 1);
        assert_eq!(metrics.input_tokens, 15);
        assert_eq!(metrics.output_tokens, 5);
        assert_eq!(metrics.reasoning_tokens, 2);
        assert_eq!(metrics.cache_read_tokens, 3);
        assert_eq!(metrics.cache_write_tokens, 3);
        assert_eq!(metrics.cost_usd, Some(0.03));
        assert_eq!(metrics.turns, Some(2));
        assert_eq!(metrics.event_type_counts.get("unknown_thing"), Some(&1));
        assert_eq!(metrics.event_type_counts.get("step_finish"), Some(&2));
    }

    #[test]
    fn parses_json_arrays_independent_of_formatting() {
        let compact =
            r#"[{"type":"tool_call"},{"type":"complete","total_turns":1,"output_tokens":4}]"#;
        let pretty = r#"[
  {"type":"tool_call"},
  {"type":"complete","total_turns":1,"output_tokens":4}
]"#;
        for text in [compact, pretty] {
            let metrics = parse_openshield_str(text);
            assert_eq!(metrics.tool_calls, 1);
            assert_eq!(metrics.turns, Some(1));
            assert_eq!(metrics.output_tokens, 4);
        }

        let compact = r#"[{"type":"tool_use","part":{"type":"tool"}},{"type":"step_finish","tokens":{"input":7}}]"#;
        let pretty = r#"[
  {"type":"tool_use","part":{"type":"tool"}},
  {"type":"step_finish","tokens":{"input":7}}
]"#;
        for text in [compact, pretty] {
            let metrics = parse_opencode_str(text);
            assert_eq!(metrics.tool_calls, 1);
            assert_eq!(metrics.turns, Some(1));
            assert_eq!(metrics.input_tokens, 7);
        }
    }

    #[test]
    fn opencode_ignores_unknown_and_nested_part() {
        let text = r#"{"type":"message.part.updated","properties":{"part":{"type":"tool","tool":"read"}}}"#;
        let metrics = parse_opencode_str(text);
        assert_eq!(metrics.tool_calls, 1);
        assert_eq!(
            metrics.event_type_counts.get("message.part.updated"),
            Some(&1)
        );
    }

    #[test]
    fn openshield_nested_usage_uses_maximums_and_saturates_cached_input() {
        let text = r#"[
{"type":"summary","total_turns":3,"input_tokens":5,"output_tokens":2,"cache_read_tokens":20,"usage":{"input":11,"output":7,"cache_read":20,"cost":0.25}},
{"type":"error","message":"first"},
{"type":"error","message":"final"}
]"#;
        let metrics = parse_openshield_str(text);
        assert_eq!(metrics.input_tokens, 0);
        assert_eq!(metrics.output_tokens, 7);
        assert_eq!(metrics.cache_read_tokens, 20);
        assert_eq!(metrics.cost_usd, Some(0.25));
        assert_eq!(metrics.turns, Some(3));
        assert_eq!(metrics.error.as_deref(), Some("final"));
    }

    #[test]
    fn recovers_concatenated_events_from_noisy_transcript() {
        let text = concat!(
            "launcher output {\"type\":\"tool_call\"}\n",
            "more output {\"type\":\"complete\",\"total_turns\":2,",
            "\"usage\":{\"output_tokens\":6}} trailing output"
        );
        let metrics = parse_openshield_str(text);
        assert_eq!(metrics.tool_calls, 1);
        assert_eq!(metrics.turns, Some(2));
        assert_eq!(metrics.output_tokens, 6);
        assert_eq!(metrics.event_type_counts.get("tool_call"), Some(&1));
        assert_eq!(metrics.event_type_counts.get("complete"), Some(&1));
    }

    #[test]
    fn opencode_reads_data_parts_aliases_and_bare_tool_events() {
        let text = r#"[
{"type":"message.part.updated","data":{"part":{"type":"step_finish","tokens":{"prompt_tokens":8,"completion_tokens":3,"reasoning_tokens":2,"cache.read":1,"cache_write":4},"cost":0.5}}},
{"type":"tool_use"},
{"type":"approval.requested","data":{"part":{"type":"tool"}}}
]"#;
        let metrics = parse_opencode_str(text);
        assert_eq!(metrics.tool_calls, 2);
        assert_eq!(metrics.approvals_requested, 1);
        assert_eq!(metrics.turns, Some(1));
        assert_eq!(metrics.input_tokens, 8);
        assert_eq!(metrics.output_tokens, 3);
        assert_eq!(metrics.reasoning_tokens, 2);
        assert_eq!(metrics.cache_read_tokens, 1);
        assert_eq!(metrics.cache_write_tokens, 4);
        assert_eq!(metrics.cost_usd, Some(0.5));
    }

    #[test]
    fn transcript_files_are_read_lossily_and_missing_files_are_empty() {
        let root = std::env::temp_dir().join(format!(
            "openshield-eval-parse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let missing = root.join("missing.jsonl");
        assert_eq!(parse_openshield_transcript(&missing), Metrics::default());
        assert_eq!(parse_opencode_transcript(&missing), Metrics::default());

        let openshield = root.join("openshield.jsonl");
        std::fs::write(
            &openshield,
            b"\xff{\"type\":\"complete\",\"total_turns\":1,\"output_tokens\":4}\n",
        )
        .unwrap();
        let metrics = parse_openshield_transcript(&openshield);
        assert_eq!(metrics.turns, Some(1));
        assert_eq!(metrics.output_tokens, 4);

        let opencode = root.join("opencode.jsonl");
        std::fs::write(
            &opencode,
            b"\xff{\"type\":\"step_finish\",\"tokens\":{\"input\":7,\"output\":2}}\n",
        )
        .unwrap();
        let metrics = parse_opencode_transcript(&opencode);
        assert_eq!(metrics.turns, Some(1));
        assert_eq!(metrics.input_tokens, 7);
        assert_eq!(metrics.output_tokens, 2);

        std::fs::remove_dir_all(root).unwrap();
    }
}
