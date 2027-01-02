//! Tool use on the Anthropic Messages API.
//!
//! The rest of the harness speaks the OpenAI shape: `tool_calls` on assistant
//! messages, one `tool` message per result. The Messages API wants content
//! blocks instead: `tool_use` blocks in the assistant turn and every
//! `tool_result` of that turn together in the next user message. This module
//! converts both ways, for whole replies and for the event stream.
//!
//! Thinking blocks: models that think return `thinking` blocks that have to
//! come back unchanged while the same tool loop is running. `Message` has no
//! place for them, so the blocks of each tool-using turn are kept here, keyed
//! by the turn's first tool call id, and replayed for the tool loop still in
//! progress (the turns after the last user message). Earlier turns are sent
//! without thinking blocks, which the API accepts; replaying those would not
//! be safe, since the system prompt is rebuilt between user turns.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use super::{Message, StreamChunk, ToolCallFunction, ToolCallRequest, ToolDefinition};

/// Most tool-using turns whose blocks are kept.
const MAX_REMEMBERED_TURNS: usize = 512;

static TURN_BLOCKS: LazyLock<Mutex<HashMap<String, Vec<Value>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn remember_turn(blocks: &[Value]) {
    let Some(first_id) = blocks
        .iter()
        .find(|b| b["type"] == "tool_use")
        .and_then(|b| b["id"].as_str())
    else {
        return;
    };
    let mut turns = TURN_BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    // Dropping everything is safe: turns then go out without thinking.
    if turns.len() >= MAX_REMEMBERED_TURNS {
        turns.clear();
    }
    turns.insert(first_id.to_string(), blocks.to_vec());
}

fn recall_turn(first_id: &str) -> Option<Vec<Value>> {
    TURN_BLOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(first_id)
        .cloned()
}

/// Forget every remembered turn. Used when the API rejects replayed thinking
/// blocks: the retry then goes out without any.
pub(super) fn forget_turns() {
    TURN_BLOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// True for the 400 the API answers when a replayed thinking block no longer
/// belongs to the conversation it is sent in.
pub(super) fn is_thinking_replay_error(status: u16, body: &str) -> bool {
    status == 400 && body.contains("signature") && body.contains("thinking")
}

/// Whether the endpoint is Anthropic's own API (not a proxy or a compatible
/// server, which may not know newer request fields).
pub(super) fn is_first_party(base_url: &str) -> bool {
    base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest)
        .split(['/', ':'])
        .next()
        .is_some_and(|host| host.eq_ignore_ascii_case("api.anthropic.com"))
}

/// `max_tokens` when the caller set none. Thinking and tool arguments count
/// against it, so a small value cuts turns off mid tool call.
pub(super) fn default_max_tokens(model: &str, stream: bool) -> u32 {
    if model.contains("claude-3") {
        4096
    } else if stream {
        32_000
    } else {
        16_000
    }
}

/// Tool definitions in the Messages API shape.
pub(super) fn tools(definitions: &[ToolDefinition], eager_input_streaming: bool) -> Vec<Value> {
    definitions
        .iter()
        .map(|tool| {
            let mut schema = tool.function.parameters.clone();
            if !schema.is_object() || schema.get("type").is_none() {
                schema = json!({"type": "object", "properties": {}});
            }
            let mut out = json!({
                "name": tool.function.name,
                "description": tool.function.description,
                "input_schema": schema,
            });
            // Large inputs (a file body) then stream as they are written
            // instead of arriving in one piece after a long silence.
            if eager_input_streaming {
                out["eager_input_streaming"] = json!(true);
            }
            out
        })
        .collect()
}

fn image_block(image: &str) -> Value {
    if let Some(rest) = image.strip_prefix("data:")
        && let Some((meta, data)) = rest.split_once(',')
    {
        let media_type = meta.split(';').next().unwrap_or("image/png");
        return json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        });
    }
    if image.starts_with("http://") || image.starts_with("https://") {
        return json!({"type": "image", "source": {"type": "url", "url": image}});
    }
    json!({
        "type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": image}
    })
}

fn user_content(message: &Message) -> Option<Value> {
    match &message.images {
        Some(images) if !images.is_empty() => {
            let mut blocks: Vec<Value> = images.iter().map(|i| image_block(i)).collect();
            if !message.content.trim().is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            Some(json!(blocks))
        }
        _ if message.content.trim().is_empty() => None,
        _ => Some(json!(message.content)),
    }
}

fn tool_input(arguments: &str) -> Value {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) if value.is_object() => value,
        _ => json!({}),
    }
}

fn has_tool_calls(message: &Message) -> bool {
    message.role == "assistant" && message.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
}

/// The conversation (system messages left out) in the Messages API shape.
pub(super) fn messages(history: &[Message]) -> Vec<Value> {
    // Thinking blocks are replayed for the tool loop in progress only, and
    // only for an unbroken run of turns up to the newest: a gap in the middle
    // is what the API rejects.
    let loop_start = history
        .iter()
        .rposition(|m| m.role == "user")
        .map_or(0, |i| i + 1);
    let mut replay: HashMap<usize, Vec<Value>> = HashMap::new();
    for index in (loop_start..history.len()).rev() {
        let message = &history[index];
        if !has_tool_calls(message) {
            continue;
        }
        let first_id = &message.tool_calls.as_ref().expect("checked")[0].id;
        match recall_turn(first_id) {
            Some(blocks) => {
                replay.insert(index, blocks);
            }
            None => break,
        }
    }

    let mut out: Vec<Value> = Vec::new();
    // The API refuses a conversation in which an id is used twice, and other
    // providers start counting again (`call_0`) in every turn.
    let mut used: HashSet<String> = HashSet::new();
    let mut index = 0;
    while index < history.len() {
        let message = &history[index];
        match message.role.as_str() {
            "system" => {}
            "user" => {
                if let Some(content) = user_content(message) {
                    out.push(json!({"role": "user", "content": content}));
                }
            }
            "assistant" if has_tool_calls(message) => {
                let mut blocks = replay.remove(&index).unwrap_or_else(|| {
                    let mut blocks = Vec::new();
                    if !message.content.trim().is_empty() {
                        blocks.push(json!({"type": "text", "text": message.content}));
                    }
                    for call in message.tool_calls.iter().flatten() {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": wire_id(&call.id),
                            "name": call.function.name,
                            "input": tool_input(&call.function.arguments),
                        }));
                    }
                    blocks
                });
                // The id its result asks for, and the one sent.
                let mut open: Vec<(String, String)> = Vec::new();
                for block in blocks.iter_mut().filter(|b| b["type"] == "tool_use") {
                    let id = block["id"].as_str().unwrap_or_default().to_string();
                    let mut sent = id.clone();
                    let mut number = 2;
                    while !used.insert(sent.clone()) {
                        sent = format!("{id}_{number}");
                        number += 1;
                    }
                    block["id"] = json!(sent);
                    open.push((id, sent));
                }
                out.push(json!({"role": "assistant", "content": blocks}));

                // Every result of this turn goes into one user message, and
                // every call must have one, or the request is rejected.
                let mut results: Vec<Value> = Vec::new();
                let mut loose: Vec<Value> = Vec::new();
                let mut next = index + 1;
                while next < history.len() && history[next].role == "tool" {
                    let result = &history[next];
                    let text = if result.content.trim().is_empty() {
                        "(no output)".to_string()
                    } else {
                        result.content.clone()
                    };
                    let position = result.tool_call_id.as_ref().and_then(|id| {
                        open.iter().position(|(open_id, _)| *open_id == wire_id(id))
                    });
                    match position {
                        Some(position) => {
                            let (_, id) = open.remove(position);
                            results.push(json!({
                                "type": "tool_result",
                                "tool_use_id": id,
                                "content": text,
                            }));
                        }
                        None => loose.push(json!({
                            "type": "text",
                            "text": format!("Tool output:\n{text}"),
                        })),
                    }
                    next += 1;
                }
                for (_, id) in open {
                    results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": "No result was recorded for this call.",
                        "is_error": true,
                    }));
                }
                results.extend(loose);
                out.push(json!({"role": "user", "content": results}));
                index = next;
                continue;
            }
            "assistant" => {
                if !message.content.trim().is_empty() {
                    out.push(json!({"role": "assistant", "content": message.content}));
                }
            }
            // A tool result whose call is no longer in the history (it was
            // trimmed away): keep the text, as plain user content.
            _ => {
                if !message.content.trim().is_empty() {
                    out.push(json!({
                        "role": "user",
                        "content": format!("Tool output:\n{}", message.content),
                    }));
                }
            }
        }
        index += 1;
    }
    // The API wants a user message first; recalled context or a trimmed
    // history can start with a reply.
    if out.first().is_some_and(|m| m["role"] == "assistant") {
        out.insert(
            0,
            json!({"role": "user", "content": "(Earlier conversation, for context.)"}),
        );
    }
    out
}

/// Ids the API takes hold only letters, digits, `_` and `-`; other providers
/// hand out ids such as `functions.fs:0`.
fn wire_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The finish reason the harness knows for a Messages API `stop_reason`.
fn finish_reason(stop_reason: &str) -> &'static str {
    match stop_reason {
        "tool_use" => "tool_calls",
        "max_tokens" | "model_context_window_exceeded" => "length",
        _ => "stop",
    }
}

const REFUSAL_NOTE: &str = "[The model declined this request.]";

/// What a whole (non-streamed) reply holds.
pub(super) struct Reply {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Option<Vec<ToolCallRequest>>,
    pub finish_reason: Option<String>,
}

pub(super) fn parse_reply(raw: &Value) -> Reply {
    let empty = Vec::new();
    let blocks = raw["content"].as_array().unwrap_or(&empty);
    let stop_reason = raw["stop_reason"].as_str();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => content.push_str(block["text"].as_str().unwrap_or("")),
            Some("thinking") => reasoning.push_str(block["thinking"].as_str().unwrap_or("")),
            Some("tool_use") => calls.push(ToolCallRequest {
                id: block["id"].as_str().unwrap_or("").to_string(),
                r#type: "function".to_string(),
                function: ToolCallFunction {
                    name: block["name"].as_str().unwrap_or("").to_string(),
                    arguments: block["input"].to_string(),
                },
            }),
            _ => {}
        }
    }
    // Tool calls count only when the model stopped to make them: a reply cut
    // off by the token limit can hold a half-written one.
    let tool_calls = if stop_reason == Some("tool_use") && !calls.is_empty() {
        remember_turn(blocks);
        Some(calls)
    } else {
        None
    };
    if stop_reason == Some("refusal") && content.trim().is_empty() {
        content.push_str(REFUSAL_NOTE);
    }
    Reply {
        content,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        tool_calls,
        finish_reason: stop_reason.map(|reason| finish_reason(reason).to_string()),
    }
}

/// Assembles one streamed reply from its events.
#[derive(Default)]
pub(super) struct StreamState {
    blocks: Vec<Value>,
    /// Tool input as it has arrived so far, by block index.
    partial_input: Vec<String>,
    saw_text: bool,
    finished: bool,
}

impl StreamState {
    /// Whether the reply came to its end (a stop reason, or an error).
    pub(super) fn is_finished(&self) -> bool {
        self.finished
    }

    fn slot(&mut self, index: usize) -> &mut Value {
        while self.blocks.len() <= index {
            self.blocks.push(Value::Null);
            self.partial_input.push(String::new());
        }
        &mut self.blocks[index]
    }

    fn append(&mut self, index: usize, field: &str, text: &str) {
        let block = self.slot(index);
        let mut joined = block[field].as_str().unwrap_or("").to_string();
        joined.push_str(text);
        block[field] = json!(joined);
    }

    /// Feed one SSE `data:` payload; returns what the harness should see.
    pub(super) fn on_event(&mut self, event: &Value) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let index = event["index"].as_u64().unwrap_or(0) as usize;
        match event["type"].as_str() {
            Some("content_block_start") => {
                let block = event["content_block"].clone();
                let text = block["text"].as_str().unwrap_or("").to_string();
                *self.slot(index) = block;
                self.partial_input[index].clear();
                if !text.is_empty() {
                    self.saw_text = true;
                    out.push(StreamChunk::Content(text));
                }
            }
            Some("content_block_delta") => {
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or("");
                        if !text.is_empty() {
                            self.append(index, "text", text);
                            self.saw_text = true;
                            out.push(StreamChunk::Content(text.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str().unwrap_or("");
                        if !text.is_empty() {
                            self.append(index, "thinking", text);
                            out.push(StreamChunk::Reasoning(text.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        let signature = delta["signature"].as_str().unwrap_or("");
                        self.append(index, "signature", signature);
                    }
                    Some("input_json_delta") => {
                        let part = delta["partial_json"].as_str().unwrap_or("");
                        self.slot(index);
                        self.partial_input[index].push_str(part);
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(stop_reason) = event["delta"]["stop_reason"].as_str() {
                    out.extend(self.finish(stop_reason));
                }
            }
            Some("error") => {
                self.finished = true;
                let message = event["error"]["message"]
                    .as_str()
                    .unwrap_or("the provider reported an error");
                out.push(StreamChunk::Content(format!("[Provider error: {message}]")));
                out.push(StreamChunk::Finish("error".to_string()));
            }
            _ => {}
        }
        out
    }

    fn finish(&mut self, stop_reason: &str) -> Vec<StreamChunk> {
        self.finished = true;
        let mut out = Vec::new();
        if stop_reason == "tool_use" {
            let mut complete = true;
            for (index, block) in self.blocks.iter_mut().enumerate() {
                if block["type"] != "tool_use" {
                    continue;
                }
                let raw = self.partial_input[index].trim();
                let arguments = if raw.is_empty() { "{}" } else { raw };
                match serde_json::from_str::<Value>(arguments) {
                    Ok(input) if input.is_object() => block["input"] = input,
                    // Passed on as it came: the harness refuses arguments
                    // that are not whole JSON and tells the model so.
                    _ => complete = false,
                }
                out.push(StreamChunk::ToolCall {
                    id: block["id"].as_str().unwrap_or("").to_string(),
                    name: block["name"].as_str().unwrap_or("").to_string(),
                    arguments: arguments.to_string(),
                });
            }
            if complete {
                let blocks: Vec<Value> = self
                    .blocks
                    .iter()
                    .filter(|b| !b.is_null())
                    .filter(|b| {
                        !(b["type"] == "text" && b["text"].as_str().unwrap_or("").is_empty())
                    })
                    .cloned()
                    .collect();
                remember_turn(&blocks);
            }
        }
        if stop_reason == "refusal" && !self.saw_text {
            out.push(StreamChunk::Content(REFUSAL_NOTE.to_string()));
        }
        out.push(StreamChunk::Finish(finish_reason(stop_reason).to_string()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, content: &str) -> Message {
        Message {
            role: role.to_string(),
            content: content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    fn call(id: &str, name: &str, arguments: &str) -> ToolCallRequest {
        ToolCallRequest {
            id: id.to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }

    fn tool_result(id: &str, content: &str) -> Message {
        Message {
            tool_call_id: Some(id.to_string()),
            ..message("tool", content)
        }
    }

    #[test]
    fn tool_turns_become_tool_use_and_one_message_of_results() {
        let history = vec![
            message("system", "be brief"),
            message("user", "list and read"),
            Message {
                tool_calls: Some(vec![
                    call("conv_a", "fs", r#"{"operation":"list","path":"."}"#),
                    call("conv_b", "fs", "not json"),
                ]),
                ..message("assistant", "Looking.")
            },
            tool_result("conv_a", "a.rs"),
            tool_result("conv_b", ""),
            message("assistant", "Done."),
        ];
        let out = messages(&history);
        assert_eq!(out.len(), 4, "system is not a message: {out:?}");
        assert_eq!(out[1]["role"], "assistant");
        assert_eq!(out[1]["content"][0]["text"], "Looking.");
        assert_eq!(out[1]["content"][1]["type"], "tool_use");
        assert_eq!(out[1]["content"][1]["input"]["path"], ".");
        assert_eq!(
            out[1]["content"][2]["input"],
            json!({}),
            "bad arguments become {{}}"
        );
        // Both results in one user message, in the blocks' own shape.
        assert_eq!(out[2]["role"], "user");
        let results = out[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_use_id"], "conv_a");
        assert_eq!(results[1]["content"], "(no output)");
        assert_eq!(out[3]["content"], "Done.");
    }

    #[test]
    fn a_call_without_a_result_and_a_result_without_a_call_stay_valid() {
        let history = vec![
            tool_result("gone", "left over from a trimmed turn"),
            message("user", "go"),
            Message {
                tool_calls: Some(vec![call("orphan_a", "git", "{}")]),
                ..message("assistant", "")
            },
            message("user", "never mind"),
        ];
        let out = messages(&history);
        assert_eq!(out[0]["role"], "user");
        assert!(out[0]["content"].as_str().unwrap().contains("left over"));
        let filled = &out[3]["content"][0];
        assert_eq!(filled["type"], "tool_result");
        assert_eq!(filled["tool_use_id"], "orphan_a");
        assert_eq!(filled["is_error"], true);
        assert_eq!(out[4]["content"], "never mind");
    }

    /// A session that started with another provider: its ids hold characters
    /// this API refuses, and start over in every turn.
    #[test]
    fn ids_from_other_providers_are_made_valid_and_unique() {
        let turn = |text: &str| {
            [
                Message {
                    tool_calls: Some(vec![call("functions.fs:0", "fs", "{}")]),
                    ..message("assistant", "")
                },
                tool_result("functions.fs:0", text),
            ]
        };
        let mut history = vec![message("user", "go")];
        history.extend(turn("first"));
        history.extend(turn("second"));
        let out = messages(&history);
        let mut seen = HashSet::new();
        for (call, result, text) in [(1, 2, "first"), (3, 4, "second")] {
            let id = out[call]["content"][0]["id"].as_str().unwrap();
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{id}"
            );
            assert!(seen.insert(id.to_string()), "{id} is used twice");
            assert_eq!(out[result]["content"][0]["tool_use_id"], id);
            assert_eq!(out[result]["content"][0]["content"], text);
        }
    }

    #[test]
    fn a_history_that_starts_with_a_reply_gets_a_user_message_first() {
        let out = messages(&[message("assistant", "recalled"), message("user", "hi")]);
        let roles: Vec<&str> = out.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
    }

    #[test]
    fn images_use_the_messages_api_source_shape() {
        let history = vec![Message {
            images: Some(vec!["data:image/jpeg;base64,QUJD".to_string()]),
            ..message("user", "what is this?")
        }];
        let out = messages(&history);
        let image = &out[0]["content"][0];
        assert_eq!(image["type"], "image");
        assert_eq!(image["source"]["media_type"], "image/jpeg");
        assert_eq!(image["source"]["data"], "QUJD");
    }

    fn feed(state: &mut StreamState, events: &[Value]) -> Vec<StreamChunk> {
        events.iter().flat_map(|e| state.on_event(e)).collect()
    }

    #[test]
    fn a_streamed_tool_call_is_assembled_and_its_thinking_replayed() {
        let mut state = StreamState::default();
        let chunks = feed(
            &mut state,
            &[
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "thinking_delta", "thinking": "need the file"}}),
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "signature_delta", "signature": "sig123"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "content_block_start", "index": 1,
                       "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 1,
                       "delta": {"type": "text_delta", "text": "Reading."}}),
                json!({"type": "content_block_start", "index": 2,
                       "content_block": {"type": "tool_use", "id": "stream_a", "name": "fs", "input": {}}}),
                json!({"type": "content_block_delta", "index": 2,
                       "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
                json!({"type": "content_block_delta", "index": 2,
                       "delta": {"type": "input_json_delta", "partial_json": "\"a b.rs\"}"}}),
                json!({"type": "content_block_stop", "index": 2}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
                json!({"type": "message_stop"}),
            ],
        );
        assert!(matches!(&chunks[0], StreamChunk::Reasoning(t) if t == "need the file"));
        assert!(matches!(&chunks[1], StreamChunk::Content(t) if t == "Reading."));
        assert!(matches!(
            &chunks[2],
            StreamChunk::ToolCall { id, name, arguments }
                if id == "stream_a" && name == "fs" && arguments == "{\"path\":\"a b.rs\"}"
        ));
        assert!(matches!(&chunks[3], StreamChunk::Finish(r) if r == "tool_calls"));
        assert_eq!(chunks.len(), 4);

        // The next request of the same tool loop sends the turn back whole,
        // thinking block and signature included.
        let history = vec![
            message("user", "read it"),
            Message {
                tool_calls: Some(vec![call("stream_a", "fs", "{\"path\":\"a b.rs\"}")]),
                ..message("assistant", "Reading.")
            },
            tool_result("stream_a", "contents"),
        ];
        let out = messages(&history);
        assert_eq!(out[1]["content"][0]["type"], "thinking");
        assert_eq!(out[1]["content"][0]["signature"], "sig123");
        assert_eq!(out[1]["content"][2]["input"]["path"], "a b.rs");

        // Once the user has spoken again, earlier turns go without thinking.
        let mut later = history.clone();
        later.push(message("assistant", "It says hello."));
        later.push(message("user", "thanks"));
        let out = messages(&later);
        assert_eq!(out[1]["content"][0]["type"], "text");
        assert_eq!(out[1]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn a_reply_cut_off_mid_call_runs_nothing() {
        let mut state = StreamState::default();
        let chunks = feed(
            &mut state,
            &[
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "tool_use", "id": "cut_a", "name": "fs", "input": {}}}),
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a"}}),
                json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}}),
            ],
        );
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert!(matches!(&chunks[0], StreamChunk::Finish(r) if r == "length"));
    }

    #[test]
    fn refusals_and_errors_are_said_out_loud() {
        let mut state = StreamState::default();
        let chunks = feed(
            &mut state,
            &[json!({"type": "message_delta", "delta": {"stop_reason": "refusal"}})],
        );
        assert!(matches!(&chunks[0], StreamChunk::Content(t) if t == REFUSAL_NOTE));
        assert!(matches!(&chunks[1], StreamChunk::Finish(r) if r == "stop"));

        let mut state = StreamState::default();
        let chunks = feed(
            &mut state,
            &[
                json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
            ],
        );
        assert!(matches!(&chunks[0], StreamChunk::Content(t) if t.contains("Overloaded")));
        assert!(matches!(&chunks[1], StreamChunk::Finish(r) if r == "error"));
    }

    #[test]
    fn whole_replies_carry_tool_calls_only_when_the_model_stopped_for_them() {
        let reply = parse_reply(&json!({
            "content": [
                {"type": "text", "text": "Checking."},
                {"type": "tool_use", "id": "whole_a", "name": "git", "input": {"args": "status"}}
            ],
            "stop_reason": "tool_use"
        }));
        assert_eq!(reply.content, "Checking.");
        assert_eq!(reply.finish_reason.as_deref(), Some("tool_calls"));
        let calls = reply.tool_calls.unwrap();
        assert_eq!(calls[0].function.name, "git");
        assert_eq!(calls[0].function.arguments, r#"{"args":"status"}"#);

        let cut = parse_reply(&json!({
            "content": [{"type": "tool_use", "id": "whole_b", "name": "git", "input": {}}],
            "stop_reason": "max_tokens"
        }));
        assert!(cut.tool_calls.is_none());
        assert_eq!(cut.finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn tools_and_endpoint_checks() {
        let defs = vec![ToolDefinition {
            r#type: "function".to_string(),
            function: super::super::ToolFunction {
                name: "fs".to_string(),
                description: "files".to_string(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            },
        }];
        let out = tools(&defs, true);
        assert_eq!(out[0]["name"], "fs");
        assert_eq!(
            out[0]["input_schema"]["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(out[0]["eager_input_streaming"], true);
        assert!(
            tools(&defs, false)[0]
                .get("eager_input_streaming")
                .is_none()
        );

        assert!(is_first_party("https://api.anthropic.com/v1"));
        assert!(!is_first_party("https://proxy.example/anthropic.com/v1"));
        assert!(!is_first_party("http://127.0.0.1:8080/v1"));
        assert!(is_thinking_replay_error(
            400,
            "messages.5.content.0: Invalid `signature` in `thinking` block."
        ));
        assert!(!is_thinking_replay_error(400, "max_tokens: too large"));
    }
}
