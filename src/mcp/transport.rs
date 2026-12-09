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
}

/// Stdio transport — spawns a subprocess and communicates over stdin/stdout.
pub struct StdioTransport {
    child: Child,
    /// `None` once closed: dropping the pipe is what tells a stdio MCP
    /// server to exit (tokio's `shutdown()` only flushes it).
    stdin: Option<ChildStdin>,
    stdout_reader: BufReader<ChildStdout>,
    pid: u32,
    tracked: bool,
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
            .stderr(std::process::Stdio::inherit())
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

        Ok(Self {
            child,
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
        stdin
            .write_all(line.as_bytes())
            .await
            .context("Failed to write to stdin")?;
        stdin.flush().await.context("Failed to flush stdin")?;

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
                anyhow::bail!("MCP server closed the connection (the process exited)");
            }
            let text = response_line.trim();
            if text.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let is_response = value.get("method").is_none() && value.get("id").is_some();
            if is_response && value.get("id").and_then(Value::as_u64) == Some(request.id) {
                return Ok(text.to_string());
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

/// SSE transport — connects to an HTTP endpoint and receives server-sent events.
pub struct SseTransport {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
}

impl SseTransport {
    pub fn new(url: String, headers: HashMap<String, String>) -> Self {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(5)
            .pool_idle_timeout(std::time::Duration::from_secs(60))
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(60))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            url,
            headers,
        }
    }
}

#[async_trait]
impl Transport for SseTransport {
    async fn send_request(&mut self, request: &JsonRpcRequest) -> Result<String> {
        let mut builder = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .json(request);

        for (key, val) in &self.headers {
            builder = builder.header(key, val);
        }

        let response = builder
            .send()
            .await
            .with_context(|| format!("Failed to send request to {}", self.url))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .context("Failed to read response body")?;

        if !status.is_success() {
            anyhow::bail!("HTTP error {}: {}", status, body);
        }

        Ok(body)
    }

    async fn send_notification(&mut self, notification: &JsonRpcRequest) -> Result<()> {
        let mut builder = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .body(notification_json(notification)?);

        for (key, val) in &self.headers {
            builder = builder.header(key, val);
        }

        let response = builder
            .send()
            .await
            .with_context(|| format!("Failed to send notification to {}", self.url))?;

        if !response.status().is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("HTTP error: {}", body);
        }

        Ok(())
    }

    fn start_message_stream(&mut self, tx: mpsc::Sender<TransportMessage>) -> Result<()> {
        let client = self.client.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();

        tokio::spawn(async move {
            let mut builder = client.get(&url).header("Accept", "text/event-stream");
            for (key, val) in &headers {
                builder = builder.header(key, val);
            }

            match builder.send().await {
                Ok(response) => {
                    let mut stream = response.bytes_stream();
                    let mut buffer = String::new();

                    while let Some(chunk) = stream.next().await {
                        match chunk {
                            Ok(bytes) => {
                                let text = String::from_utf8_lossy(&bytes);
                                buffer.push_str(&text);

                                // Process SSE events
                                while let Some(pos) = buffer.find("\n\n") {
                                    let event = buffer[..pos].to_string();
                                    buffer = buffer[pos + 2..].to_string();

                                    if let Some(data_line) =
                                        event.lines().find(|l| l.starts_with("data:"))
                                    {
                                        let data = data_line["data:".len()..].trim_start();
                                        if data == "[DONE]" {
                                            continue;
                                        }
                                        let _ = tx
                                            .send(TransportMessage::Error(data.to_string()))
                                            .await;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(TransportMessage::Error(format!("stream error: {}", e)))
                                    .await;
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(TransportMessage::Error(format!("connection error: {}", e)))
                        .await;
                }
            }
        });

        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        // SSE connections close when the client drops
        Ok(())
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
