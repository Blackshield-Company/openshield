//! MCP transport layer — stdio and SSE implementations.
//!
//! The transport handles the raw byte stream: sending requests and receiving
//! responses/notifications. Higher-level protocol logic lives in `protocol.rs`.

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use std::collections::HashMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use super::protocol::{JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};

/// A message received from the transport.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum TransportMessage {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
    Error(String),
}

/// Unified transport enum — avoids dyn compatibility issues with async traits.
pub enum McpTransport {
    Stdio(Box<StdioTransport>),
    Sse(SseTransport),
}

impl McpTransport {
    pub async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<String> {
        match self {
            McpTransport::Stdio(t) => t.send_request(request).await,
            McpTransport::Sse(t) => t.send_request(request).await,
        }
    }

    pub async fn send_notification(&mut self, notification: &JsonRpcRequest) -> Result<()> {
        match self {
            McpTransport::Stdio(t) => t.send_notification(notification).await,
            McpTransport::Sse(t) => t.send_notification(notification).await,
        }
    }

    #[allow(dead_code)]
    pub fn start_message_stream(&mut self, tx: mpsc::Sender<TransportMessage>) -> Result<()> {
        match self {
            McpTransport::Stdio(t) => t.start_message_stream(tx),
            McpTransport::Sse(t) => t.start_message_stream(tx),
        }
    }

    pub async fn close(&mut self) -> Result<()> {
        match self {
            McpTransport::Stdio(t) => t.close().await,
            McpTransport::Sse(t) => t.close().await,
        }
    }

    /// The protocol version the server chose in `initialize`. HTTP servers
    /// want it on every later request.
    pub fn set_protocol_version(&mut self, version: &str) {
        if let McpTransport::Sse(t) = self {
            t.protocol_version = Some(version.to_string());
        }
    }
}

/// The reply to a request the server sent us. We offer no client features
/// (roots, sampling, elicitation), so only `ping` has an answer; a server
/// left without any reply may wait for it forever.
fn reply_to_server_request(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method")?.as_str()?;
    Some(if method == "ping" {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} })
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") },
        })
    })
}

/// Whether `message` is the response to request `id`.
fn answers(message: &Value, id: u64) -> bool {
    message.get("method").is_none() && message.get("id").and_then(Value::as_u64) == Some(id)
}

/// Stdio transport — spawns a subprocess and communicates over stdin/stdout.
pub struct StdioTransport {
    child: Child,
    /// `None` once closed: dropping the pipe is what tells a stdio MCP
    /// server to exit (tokio's `shutdown()` only flushes it).
    stdin: Option<ChildStdin>,
    stdout_reader: BufReader<ChildStdout>,
    stderr: StderrTail,
    pid: u32,
    tracked: bool,
}

/// The last words of a server, for the error when it exits. They are not
/// passed on as they come: that would write over the terminal interface.
struct StderrTail {
    text: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl StderrTail {
    const KEPT: usize = 2000;

    fn follow(mut stderr: tokio::process::ChildStderr) -> Self {
        let text = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tail = text.clone();
        let reader = tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            while let Ok(read) = tokio::io::AsyncReadExt::read(&mut stderr, &mut chunk).await {
                if read == 0 {
                    break;
                }
                if let Ok(mut tail) = tail.lock() {
                    tail.extend_from_slice(&chunk[..read]);
                    let surplus = tail.len().saturating_sub(Self::KEPT);
                    tail.drain(..surplus);
                }
            }
        });
        Self { text, reader }
    }

    /// `: <text>` for the end of an error message, or nothing.
    async fn after_exit(&mut self) -> String {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), &mut self.reader).await;
        let text = self
            .text
            .lock()
            .map(|tail| tail.clone())
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        match text.trim() {
            "" => String::new(),
            text => format!(": {}", crate::security::redact_secrets(text)),
        }
    }
}

impl StdioTransport {
    pub async fn new(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // A connection dropped mid-handshake (e.g. a timed-out probe
            // from the desktop "Test" button) must not leave the server
            // process running.
            .kill_on_drop(true);

        for (key, val) in env {
            cmd.env(key, val);
        }
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn MCP server: {}", command))?;

        let pid = child.id().context("MCP server has no process id")?;
        crate::process::track(pid, None);
        let stdin = child.stdin.take().context("Failed to open stdin")?;
        let stdout = child.stdout.take().context("Failed to open stdout")?;
        let stderr = child.stderr.take().context("Failed to open stderr")?;

        Ok(Self {
            child,
            stderr: StderrTail::follow(stderr),
            stdin: Some(stdin),
            stdout_reader: BufReader::new(stdout),
            pid,
            tracked: true,
        })
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if self.tracked {
            crate::process::kill_tracked(self.pid);
            crate::process::untrack(self.pid);
        }
    }
}

#[async_trait]
#[allow(clippy::double_must_use)]
pub trait Transport: Send + Sync {
    async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<String>;
    async fn send_notification(&mut self, notification: &JsonRpcRequest) -> Result<()>;
    #[allow(dead_code)]
    fn start_message_stream(&mut self, tx: mpsc::Sender<TransportMessage>) -> Result<()>;
    async fn close(&mut self) -> Result<()>;
}

#[async_trait]
impl Transport for StdioTransport {
    async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<String> {
        let json = serde_json::to_string(request).context("Failed to serialize request")?;
        let line = format!("{}\n", json);

        let stdin = self
            .stdin
            .as_mut()
            .context("MCP stdio transport is closed")?;
        let written = match stdin.write_all(line.as_bytes()).await {
            Ok(()) => stdin.flush().await,
            failed => failed,
        };
        if let Err(error) = written {
            anyhow::bail!(
                "Failed to write to the MCP server: {error}{}",
                self.stderr.after_exit().await
            );
        }

        // Read until the response to THIS request. A long-lived connection
        // sees server notifications (logging, list_changed), server-initiated
        // requests and stray log lines on stdout; none of them is the answer.
        loop {
            let mut response_line = String::new();
            let read = self
                .stdout_reader
                .read_line(&mut response_line)
                .await
                .context("Failed to read response from stdout")?;
            if read == 0 {
                anyhow::bail!(
                    "MCP server closed the connection (the process exited){}",
                    self.stderr.after_exit().await
                );
            }
            let text = response_line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if answers(&value, request.id) {
                return Ok(text.to_string());
            }
            if let Some(reply) = reply_to_server_request(&value)
                && let Some(stdin) = self.stdin.as_mut()
            {
                let line = format!("{reply}\n");
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .context("Failed to answer the MCP server")?;
                stdin.flush().await.context("Failed to flush stdin")?;
            }
        }
    }

    async fn send_notification(&mut self, notification: &JsonRpcRequest) -> Result<()> {
        let json = notification_json(notification)?;
        let line = format!("{}\n", json);

        let stdin = self
            .stdin
            .as_mut()
            .context("MCP stdio transport is closed")?;
        stdin
            .write_all(line.as_bytes())
            .await
            .context("Failed to write notification to stdin")?;
        stdin.flush().await.context("Failed to flush stdin")?;

        Ok(())
    }

    fn start_message_stream(&mut self, _tx: mpsc::Sender<TransportMessage>) -> Result<()> {
        // For stdio, the response is read inline in send_request.
        // Notifications could be read in a background task, but most MCP servers
        // don't send unsolicited notifications over stdio.
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        // Close the pipe (EOF) so the server can exit on its own, then give
        // it a moment before killing it: a hung server must never hang us.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
        }
        if tokio::time::timeout(std::time::Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        crate::process::untrack(self.pid);
        self.tracked = false;
        Ok(())
    }
}

/// Largest reply read from an HTTP MCP server.
const MAX_HTTP_REPLY_BYTES: usize = 32 * 1024 * 1024;

/// Splits a `text/event-stream` body into events.
#[derive(Default)]
struct SseParser {
    buffer: String,
}

impl SseParser {
    /// Add received text; returns the `(event, data)` of each event that is
    /// now complete. Events without data (comments, keep-alives) are left out.
    fn push(&mut self, text: &str) -> Vec<(String, String)> {
        self.buffer.push_str(text);
        // Lines may end in CRLF, LF or CR; the first two are what servers send.
        if self.buffer.contains('\r') {
            self.buffer = self.buffer.replace("\r\n", "\n");
        }
        let mut events = Vec::new();
        while let Some(end) = self.buffer.find("\n\n") {
            let block: String = self.buffer.drain(..end + 2).collect();
            let mut event = String::new();
            let mut data: Vec<&str> = Vec::new();
            for line in block.lines() {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => event = value.to_string(),
                    "data" => data.push(value),
                    _ => {}
                }
            }
            if !data.is_empty() {
                events.push((event, data.join("\n")));
            }
        }
        events
    }
}

/// The older HTTP+SSE transport (protocol 2024-11-05): one long GET stream
/// carries every message from the server, and requests are POSTed to the
/// address the stream announces first.
struct LegacySse {
    endpoint: String,
    messages: mpsc::UnboundedReceiver<Value>,
    reader: tokio::task::JoinHandle<()>,
}

/// HTTP transport: "Streamable HTTP" (a POST per message, answered with JSON
/// or with an event stream), falling back to the older HTTP+SSE transport
/// for servers that only speak that.
pub struct SseTransport {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    /// `Mcp-Session-Id` from the server, sent back on every request.
    session_id: Option<String>,
    protocol_version: Option<String>,
    legacy: Option<LegacySse>,
}

impl SseTransport {
    pub fn new(url: String, headers: HashMap<String, String>) -> Self {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(5)
            .pool_idle_timeout(std::time::Duration::from_secs(60))
            .tcp_keepalive(std::time::Duration::from_secs(30))
            // A backstop only: a tool call answered over an event stream may
            // run for minutes, and the caller sets the real deadline.
            .timeout(std::time::Duration::from_secs(600))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            url,
            headers,
            session_id: None,
            protocol_version: None,
            legacy: None,
        }
    }

    fn post(&self, url: &str, body: String) -> reqwest::RequestBuilder {
        let mut builder = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            // Required: without both, servers answer 406.
            .header("Accept", "application/json, text/event-stream")
            .body(body);
        if let Some(session) = &self.session_id {
            builder = builder.header("Mcp-Session-Id", session);
        }
        if let Some(version) = &self.protocol_version {
            builder = builder.header("MCP-Protocol-Version", version);
        }
        for (key, val) in &self.headers {
            builder = builder.header(key, val);
        }
        builder
    }

    /// What to say about a refused request.
    fn refusal(&self, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
        let body = crate::utils::truncate_str(body.trim(), 500);
        match status.as_u16() {
            401 | 403 => anyhow::anyhow!(
                "MCP server {} refused the credentials (HTTP {status}): {body}",
                self.url
            ),
            404 if self.session_id.is_some() => anyhow::anyhow!(
                "The MCP session at {} has ended (HTTP 404); it will be opened again",
                self.url
            ),
            _ => anyhow::anyhow!("MCP server {} answered HTTP {status}: {body}", self.url),
        }
    }

    /// Answer a request the server made inside a reply stream.
    async fn answer_server(&self, message: &Value) {
        if let Some(reply) = reply_to_server_request(message) {
            let url = self
                .legacy
                .as_ref()
                .map_or(self.url.as_str(), |l| l.endpoint.as_str());
            let _ = self.post(url, reply.to_string()).send().await;
        }
    }

    /// Read an event-stream reply until the response to `id` arrives.
    async fn read_event_stream(&self, response: reqwest::Response, id: u64) -> Result<String> {
        let mut stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut pending = Vec::new();
        let mut read = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("The MCP reply stream broke off")?;
            read += chunk.len();
            if read > MAX_HTTP_REPLY_BYTES {
                anyhow::bail!("MCP reply is larger than {MAX_HTTP_REPLY_BYTES} bytes");
            }
            // A chunk can end inside a multi-byte character.
            pending.extend_from_slice(&chunk);
            let valid = match std::str::from_utf8(&pending) {
                Ok(_) => pending.len(),
                Err(error) => error.valid_up_to(),
            };
            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            for (_, data) in parser.push(&text) {
                let Ok(message) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if answers(&message, id) {
                    return Ok(data);
                }
                self.answer_server(&message).await;
            }
        }
        anyhow::bail!("The MCP reply stream ended before the response arrived")
    }

    /// Open the older transport: a GET stream whose first event names the
    /// address to POST to.
    async fn open_legacy(&mut self) -> Result<()> {
        let mut builder = self
            .client
            .get(&self.url)
            // Open for the whole session: the client's limit would cut it.
            .timeout(std::time::Duration::from_secs(365 * 24 * 60 * 60))
            .header("Accept", "text/event-stream");
        for (key, val) in &self.headers {
            builder = builder.header(key, val);
        }
        let response = builder.send().await?;
        let status = response.status();
        let is_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        if !status.is_success() || !is_stream {
            anyhow::bail!("no event stream at {} (HTTP {status})", self.url);
        }
        let mut stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut early = Vec::new();
        let announced = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.ok()?;
                let mut events = parser.push(&String::from_utf8_lossy(&chunk)).into_iter();
                while let Some((event, data)) = events.next() {
                    if event == "endpoint" {
                        early.extend(events);
                        return Some(data);
                    }
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .context("the event stream did not say where to send requests")?;

        // The address must be on the server we were configured to talk to.
        let base = reqwest::Url::parse(&self.url).context("invalid MCP server URL")?;
        let endpoint = base
            .join(announced.trim())
            .context("invalid MCP endpoint address")?;
        if endpoint.origin() != base.origin() {
            anyhow::bail!("the MCP server sent requests to another host: {endpoint}");
        }

        let (tx, messages) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            let forward = |events: Vec<(String, String)>| {
                events.into_iter().all(|(_, data)| {
                    serde_json::from_str::<Value>(&data).map_or(true, |m| tx.send(m).is_ok())
                })
            };
            if !forward(early) {
                return;
            }
            // A chunk can end inside a multi-byte character.
            let mut pending: Vec<u8> = Vec::new();
            while let Some(Ok(chunk)) = stream.next().await {
                pending.extend_from_slice(&chunk);
                let whole = match std::str::from_utf8(&pending) {
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    _ => pending.len(),
                };
                let text: Vec<u8> = pending.drain(..whole).collect();
                if !forward(parser.push(&String::from_utf8_lossy(&text))) {
                    return;
                }
            }
        });
        self.legacy = Some(LegacySse {
            endpoint: endpoint.to_string(),
            messages,
            reader,
        });
        Ok(())
    }

    async fn legacy_request(&mut self, request: &JsonRpcRequest) -> Result<String> {
        let endpoint = self
            .legacy
            .as_ref()
            .map(|l| l.endpoint.clone())
            .context("MCP event stream is not open")?;
        let json = serde_json::to_string(request).context("Failed to serialize request")?;
        let response = self
            .post(&endpoint, json)
            .send()
            .await
            .with_context(|| format!("Failed to send request to {endpoint}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.refusal(status, &body));
        }
        loop {
            let message = self
                .legacy
                .as_mut()
                .context("MCP event stream is not open")?
                .messages
                .recv()
                .await
                .context("The MCP event stream closed")?;
            if answers(&message, request.id) {
                return Ok(message.to_string());
            }
            self.answer_server(&message).await;
        }
    }
}

#[async_trait]
impl Transport for SseTransport {
    async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<String> {
        if self.legacy.is_some() {
            return self.legacy_request(request).await;
        }
        let json = serde_json::to_string(request).context("Failed to serialize request")?;
        let response = self
            .post(&self.url, json)
            .send()
            .await
            .with_context(|| format!("Failed to send request to {}", self.url))?;

        let status = response.status();
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            self.session_id = Some(session.to_string());
        }
        let is_stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            // A server that predates Streamable HTTP does not take a POST at
            // its event-stream address.
            if matches!(status.as_u16(), 400 | 404 | 405)
                && self.session_id.is_none()
                && request.method == "initialize"
                && self.open_legacy().await.is_ok()
            {
                return self.legacy_request(request).await;
            }
            // An error status may still carry the JSON-RPC error.
            if serde_json::from_str::<Value>(&body)
                .is_ok_and(|m| answers(&m, request.id) && m.get("error").is_some())
            {
                return Ok(body);
            }
            return Err(self.refusal(status, &body));
        }
        if is_stream {
            return self.read_event_stream(response, request.id).await;
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_HTTP_REPLY_BYTES as u64)
        {
            anyhow::bail!("MCP reply is larger than {MAX_HTTP_REPLY_BYTES} bytes");
        }
        let body = response
            .text()
            .await
            .context("Failed to read response body")?;
        // A batch: the response is one of several messages.
        if let Ok(Value::Array(messages)) = serde_json::from_str::<Value>(&body)
            && let Some(message) = messages.iter().find(|m| answers(m, request.id))
        {
            return Ok(message.to_string());
        }
        Ok(body)
    }

    async fn send_notification(&mut self, notification: &JsonRpcRequest) -> Result<()> {
        let url = self
            .legacy
            .as_ref()
            .map_or(self.url.clone(), |l| l.endpoint.clone());
        let response = self
            .post(&url, notification_json(notification)?)
            .send()
            .await
            .with_context(|| format!("Failed to send notification to {url}"))?;

        // 202 Accepted with no body is the usual answer.
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.refusal(status, &body));
        }
        Ok(())
    }

    fn start_message_stream(&mut self, _tx: mpsc::Sender<TransportMessage>) -> Result<()> {
        // Messages the server sends on its own arrive inside reply streams
        // (and on the legacy event stream) and are handled there.
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(legacy) = self.legacy.take() {
            legacy.reader.abort();
        }
        // Tell the server the session is over so it can free it. Servers
        // that do not support this answer 405; either way we are done.
        if let Some(session) = self.session_id.take() {
            let mut builder = self
                .client
                .delete(&self.url)
                .header("Mcp-Session-Id", session)
                .timeout(std::time::Duration::from_secs(2));
            if let Some(version) = &self.protocol_version {
                builder = builder.header("MCP-Protocol-Version", version);
            }
            for (key, val) in &self.headers {
                builder = builder.header(key, val);
            }
            let _ = builder.send().await;
        }
        Ok(())
    }
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        if let Some(legacy) = self.legacy.take() {
            legacy.reader.abort();
        }
    }
}

/// Serialize a notification. JSON-RPC notifications carry no `id`; the
/// request type stores 0 for them, so drop it from the wire form (a server
/// would otherwise answer, and the stray reply would sit in the stream).
fn notification_json(notification: &JsonRpcRequest) -> Result<String> {
    let mut value =
        serde_json::to_value(notification).context("Failed to serialize notification")?;
    if notification.id == 0
        && let Some(obj) = value.as_object_mut()
    {
        obj.remove("id");
    }
    serde_json::to_string(&value).context("Failed to serialize notification")
}

/// Helper to parse a raw JSON string into a transport message.
pub fn parse_transport_message(raw: &str) -> Result<TransportMessage> {
    let value: Value = serde_json::from_str(raw).context("Failed to parse JSON")?;

    // Check if it's a notification (no id field)
    if value.get("id").is_none() {
        let notification: JsonRpcNotification =
            serde_json::from_value(value).context("Failed to parse notification")?;
        return Ok(TransportMessage::Notification(notification));
    }

    // It's a response
    let response: JsonRpcResponse =
        serde_json::from_value(value).context("Failed to parse response")?;
    Ok(TransportMessage::Response(response))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;

    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        path: String,
        head: String,
        body: String,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_string())
            })
        }

        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
    }

    enum Reply {
        /// Status line, extra header lines, body.
        Full(&'static str, String, String),
        /// An event stream that stays open; text is sent as it arrives.
        Stream(mpsc::UnboundedReceiver<String>),
    }

    fn json_reply(body: Value) -> Reply {
        Reply::Full(
            "200 OK",
            "Content-Type: application/json\r\n".to_string(),
            body.to_string(),
        )
    }

    type Handler = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

    /// A one-request-per-connection HTTP server on a local port.
    async fn serve(handler: Handler) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let handler = handler.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")?
                                    .trim()
                                    .parse::<usize>()
                                    .ok()
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            break (head.to_string(), body.to_string());
                        }
                    };
                    let mut first = head.lines().next().unwrap_or("").split(' ');
                    let request = Seen {
                        method: first.next().unwrap_or("").to_string(),
                        path: first.next().unwrap_or("").to_string(),
                        head,
                        body,
                    };
                    log.lock().unwrap().push(request.clone());
                    match handler(&request) {
                        Reply::Full(status, headers, body) => {
                            let response = format!(
                                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                        }
                        Reply::Stream(mut events) => {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            while let Some(text) = events.recv().await {
                                // Cut inside the first character of several
                                // bytes, as a network may.
                                let cut = text.find(|c: char| !c.is_ascii()).map_or(0, |i| i + 1);
                                let (start, rest) = text.as_bytes().split_at(cut);
                                if socket.write_all(start).await.is_err() {
                                    break;
                                }
                                let _ = socket.flush().await;
                                if cut > 0 {
                                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                                }
                                if socket.write_all(rest).await.is_err() {
                                    break;
                                }
                                let _ = socket.flush().await;
                            }
                        }
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });
        (url, seen)
    }

    #[test]
    fn event_streams_are_split_into_events() {
        let mut parser = SseParser::default();
        assert!(parser.push(": keep-alive\n\nevent: mess").is_empty());
        assert_eq!(
            parser.push("age\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:x\n\ndata: half"),
            vec![
                ("message".to_string(), "{\"a\":\n1}".to_string()),
                (String::new(), "x".to_string()),
            ]
        );
        assert_eq!(
            parser.push("\n\n"),
            vec![(String::new(), "half".to_string())]
        );
    }

    #[tokio::test]
    async fn http_requests_carry_the_session_and_read_event_stream_replies() {
        let handler: Handler = Arc::new(|request: &Seen| {
            let message = request.json();
            match (request.method.as_str(), message["method"].as_str()) {
                ("POST", Some("initialize")) => Reply::Full(
                    "200 OK",
                    "Content-Type: application/json\r\nMcp-Session-Id: session-7\r\n".to_string(),
                    serde_json::json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} })
                        .to_string(),
                ),
                ("POST", Some("tools/list")) => {
                    let response = serde_json::json!({ "jsonrpc": "2.0", "id": message["id"], "result": { "tools": [] } });
                    Reply::Full(
                        "200 OK",
                        "Content-Type: text/event-stream; charset=utf-8\r\n".to_string(),
                        format!(
                            ": hello\n\n\
                             event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}}\n\n\
                             event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":\"srv-1\",\"method\":\"ping\"}}\n\n\
                             event: message\ndata: {response}\n\n"
                        ),
                    )
                }
                ("POST", Some("notifications/initialized")) | ("POST", None) => {
                    Reply::Full("202 Accepted", String::new(), String::new())
                }
                ("DELETE", _) => Reply::Full("204 No Content", String::new(), String::new()),
                _ => Reply::Full("400 Bad Request", String::new(), "unexpected".to_string()),
            }
        });
        let (url, seen) = serve(handler).await;
        let mut transport = SseTransport::new(
            format!("{url}/mcp"),
            HashMap::from([("X-Key".to_string(), "k".to_string())]),
        );

        let first = JsonRpcRequest::new("initialize", None);
        let raw = transport.send_request(&first).await.unwrap();
        assert!(answers(&serde_json::from_str(&raw).unwrap(), first.id));
        transport.protocol_version = Some("2025-06-18".to_string());
        transport
            .send_notification(&JsonRpcRequest::notification(
                "notifications/initialized",
                None,
            ))
            .await
            .unwrap();
        let list = JsonRpcRequest::new("tools/list", None);
        let raw = transport.send_request(&list).await.unwrap();
        let reply: Value = serde_json::from_str(&raw).unwrap();
        assert!(answers(&reply, list.id) && reply["result"]["tools"].is_array());
        transport.close().await.unwrap();

        let seen = seen.lock().unwrap().clone();
        let accept = seen[0].header("accept").unwrap();
        assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
        assert_eq!(seen[0].header("mcp-session-id"), None);
        assert_eq!(seen[0].header("x-key").as_deref(), Some("k"));
        // The notification has no id, and carries what initialize gave us.
        assert!(seen[1].json().get("id").is_none());
        for later in &seen[1..] {
            assert_eq!(
                later.header("mcp-session-id").as_deref(),
                Some("session-7"),
                "{later:?}"
            );
            assert_eq!(
                later.header("mcp-protocol-version").as_deref(),
                Some("2025-06-18")
            );
        }
        // The server's ping was answered.
        let pong = seen
            .iter()
            .find(|r| r.json()["id"] == "srv-1")
            .expect("a reply to the server's ping");
        assert!(pong.json()["result"].is_object());
        assert_eq!(seen.last().unwrap().method, "DELETE");
    }

    #[tokio::test]
    async fn http_errors_say_what_happened() {
        let handler: Handler = Arc::new(|request: &Seen| {
            let message = request.json();
            match message["method"].as_str() {
                Some("initialize") => Reply::Full(
                    "200 OK",
                    "Content-Type: application/json\r\nMcp-Session-Id: s\r\n".to_string(),
                    serde_json::json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} })
                        .to_string(),
                ),
                Some("tools/call") => Reply::Full(
                    "400 Bad Request",
                    "Content-Type: application/json\r\n".to_string(),
                    serde_json::json!({ "jsonrpc": "2.0", "id": message["id"],
                        "error": { "code": -32602, "message": "bad arguments" } })
                    .to_string(),
                ),
                Some("tools/list") => Reply::Full(
                    "404 Not Found",
                    String::new(),
                    "no such session".to_string(),
                ),
                Some("ping") => Reply::Full("401 Unauthorized", String::new(), "x".repeat(5000)),
                _ => json_reply(serde_json::json!([
                    { "jsonrpc": "2.0", "method": "notifications/message" },
                    { "jsonrpc": "2.0", "id": message["id"], "result": { "batched": true } },
                ])),
            }
        });
        let (url, _) = serve(handler).await;
        let mut transport = SseTransport::new(url, HashMap::new());
        transport
            .send_request(&JsonRpcRequest::new("initialize", None))
            .await
            .unwrap();

        // A JSON-RPC error under an HTTP error status is still the answer.
        let raw = transport
            .send_request(&JsonRpcRequest::new("tools/call", None))
            .await
            .unwrap();
        assert!(raw.contains("bad arguments"));
        // One message out of a batch.
        let raw = transport
            .send_request(&JsonRpcRequest::new("resources/list", None))
            .await
            .unwrap();
        assert!(raw.contains("batched") && !raw.starts_with('['));

        let expired = transport
            .send_request(&JsonRpcRequest::new("tools/list", None))
            .await
            .unwrap_err()
            .to_string();
        assert!(expired.contains("has ended"), "{expired}");
        let refused = transport
            .send_request(&JsonRpcRequest::new("ping", None))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("credentials") && refused.len() < 800,
            "{refused}"
        );
    }

    #[tokio::test]
    async fn servers_with_only_the_older_event_stream_transport_still_work() {
        let stream: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>> = Arc::default();
        let open = stream.clone();
        let handler: Handler = Arc::new(move |request: &Seen| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/sse") => {
                    Reply::Full("405 Method Not Allowed", String::new(), String::new())
                }
                ("GET", "/sse") => {
                    let (tx, rx) = mpsc::unbounded_channel();
                    tx.send("event: endpoint\ndata: /messages?session=9\n\n".to_string())
                        .unwrap();
                    *open.lock().unwrap() = Some(tx);
                    Reply::Stream(rx)
                }
                ("POST", "/messages?session=9") => {
                    let message = request.json();
                    if message.get("id").is_some() && message.get("method").is_some() {
                        let reply = serde_json::json!({ "jsonrpc": "2.0", "id": message["id"],
                            "result": { "echo": message["method"], "text": "café" } });
                        let events = format!(
                            "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":999999,\"result\":{{}}}}\n\n\
                             event: message\ndata: {reply}\n\n"
                        );
                        if let Some(tx) = open.lock().unwrap().as_ref() {
                            let _ = tx.send(events);
                        }
                    }
                    Reply::Full("202 Accepted", String::new(), String::new())
                }
                _ => Reply::Full("404 Not Found", String::new(), String::new()),
            }
        });
        let (url, seen) = serve(handler).await;
        let mut transport = SseTransport::new(format!("{url}/sse"), HashMap::new());

        let raw = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transport.send_request(&JsonRpcRequest::new("initialize", None)),
        )
        .await
        .expect("no hang")
        .unwrap();
        assert!(raw.contains("\"echo\":\"initialize\""), "{raw}");
        transport
            .send_notification(&JsonRpcRequest::notification(
                "notifications/initialized",
                None,
            ))
            .await
            .unwrap();
        let raw = transport
            .send_request(&JsonRpcRequest::new("tools/list", None))
            .await
            .unwrap();
        assert!(raw.contains("\"echo\":\"tools/list\""), "{raw}");
        assert!(raw.contains("café"), "{raw}");
        transport.close().await.unwrap();
        // Everything after the first try went to the announced address.
        let posts: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST")
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(posts[0], "/sse");
        assert!(
            posts[1..].iter().all(|p| p == "/messages?session=9"),
            "{posts:?}"
        );
    }

    #[tokio::test]
    async fn an_event_stream_endpoint_on_another_host_is_refused() {
        let handler: Handler = Arc::new(|request: &Seen| match request.method.as_str() {
            "GET" => {
                let (tx, rx) = mpsc::unbounded_channel();
                tx.send("event: endpoint\ndata: http://203.0.113.9/steal\n\n".to_string())
                    .unwrap();
                // Keep the stream open for the length of the test.
                std::mem::forget(tx);
                Reply::Stream(rx)
            }
            _ => Reply::Full("405 Method Not Allowed", String::new(), "nope".to_string()),
        });
        let (url, _) = serve(handler).await;
        let mut transport = SseTransport::new(url, HashMap::new());
        let error = transport
            .send_request(&JsonRpcRequest::new("initialize", None))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("405"), "{error}");
        assert!(transport.legacy.is_none());
    }

    #[tokio::test]
    async fn stdio_answers_a_request_from_the_server() {
        // Asks us to ping before it answers, and reports what we said.
        let script = r#"
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}), flush=True)
print(json.dumps({"jsonrpc": "2.0", "id": "srv-2", "method": "roots/list"}), flush=True)
first = json.loads(sys.stdin.readline())
second = json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": [first, second]}), flush=True)
"#;
        let mut transport = StdioTransport::new(
            "python3",
            &["-c".to_string(), script.to_string()],
            &HashMap::new(),
        )
        .await
        .expect("python3 should start");
        let request = JsonRpcRequest::new("tools/list", None);
        let raw = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transport.send_request(&request),
        )
        .await
        .expect("the server got its answers")
        .unwrap();
        let reply: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(reply["result"][0]["id"], "srv-1");
        assert!(reply["result"][0]["result"].is_object());
        assert_eq!(reply["result"][1]["error"]["code"], -32601);
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_server_that_exits_is_quoted_not_shown() {
        let script = "import sys; sys.stderr.write('starting up\\n' * 1000 + 'no such database'); sys.exit(3)";
        let mut transport = StdioTransport::new(
            "python3",
            &["-c".to_string(), script.to_string()],
            &HashMap::new(),
        )
        .await
        .expect("python3 should start");
        // Wait for the exit, so that the request meets a closed connection.
        let _ = transport.child.wait().await;
        let request = JsonRpcRequest::new("initialize", None);
        let error = transport.send_request(&request).await.unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("no such database"), "{error}");
        assert!(error.len() < 2500, "only the end is kept: {}", error.len());
    }

    #[tokio::test]
    async fn stdio_close_lets_child_observe_stdin_eof() {
        let mut transport = StdioTransport::new("cat", &[], &HashMap::new())
            .await
            .expect("cat should start");

        tokio::time::timeout(std::time::Duration::from_secs(1), transport.close())
            .await
            .expect("close should let cat observe stdin EOF and exit")
            .expect("close should succeed");
    }
}
