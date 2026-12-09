//! Opt-in consumer conformance checks against a real Stressforge MCP proxy.
//!
//! Run with:
//! ```text
//! STRESSFORGE_BIN=/path/to/stressforge \
//! STRESSFORGE_MCP_FIXTURES=/path/to/stressforge/fixtures/mcp \
//! cargo test --test stressforge_consumer -- --ignored --test-threads=1
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use openshield::mcp::protocol::{JsonRpcRequest, JsonRpcResponse};
use openshield::mcp::transport::{StdioTransport, Transport};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(15);
static CAPTURE_ID: AtomicUsize = AtomicUsize::new(0);

struct StressforgeProxy {
    transport: StdioTransport,
    capture: PathBuf,
}

impl StressforgeProxy {
    async fn spawn(scenario: &str) -> Result<Self> {
        let binary = required_path("STRESSFORGE_BIN")?;
        let fixtures = required_path("STRESSFORGE_MCP_FIXTURES")?;
        let scenario = fixtures.join(format!("{scenario}.json"));
        assert!(
            scenario.is_file(),
            "Stressforge scenario does not exist: {}",
            scenario.display()
        );

        let capture_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stressforge-consumer");
        std::fs::create_dir_all(&capture_dir)
            .with_context(|| format!("failed to create {}", capture_dir.display()))?;
        let capture = capture_dir.join(format!(
            "capture-{}-{}.json",
            std::process::id(),
            CAPTURE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let binary_arg = binary.to_string_lossy().into_owned();
        let args = vec![
            "mcp-proxy".to_string(),
            "--scenario".to_string(),
            scenario.to_string_lossy().into_owned(),
            "--capture".to_string(),
            capture.to_string_lossy().into_owned(),
            "--shutdown-grace-ms".to_string(),
            "5000".to_string(),
            "--".to_string(),
            binary_arg,
            "mcp-fixture".to_string(),
        ];
        let transport =
            StdioTransport::new(&binary.to_string_lossy(), &args, &HashMap::new()).await?;

        Ok(Self { transport, capture })
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<JsonRpcResponse> {
        let request = JsonRpcRequest::new(method, params);
        let raw = tokio::time::timeout(TIMEOUT, self.transport.send_request(&request))
            .await
            .with_context(|| format!("timed out waiting for {method}"))??;
        let response: JsonRpcResponse = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON-RPC response to {method}: {raw}"))?;
        if response.id != request.id {
            bail!(
                "response to {method} has id {}, expected {}: {raw}",
                response.id,
                request.id
            );
        }
        Ok(response)
    }

    async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let notification = JsonRpcRequest::notification(method, params);
        tokio::time::timeout(TIMEOUT, self.transport.send_notification(&notification))
            .await
            .with_context(|| format!("timed out sending {method}"))??;
        Ok(())
    }

    async fn initialize(&mut self) -> Result<()> {
        let response = self
            .request(
                "initialize",
                Some(json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "openshield-consumer-test", "version": "1" }
                })),
            )
            .await?;
        let result = successful_result(response)?;
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert!(result["capabilities"]["tools"].is_object());
        self.notify("notifications/initialized", None).await
    }

    async fn close(mut self) -> Result<()> {
        tokio::time::timeout(TIMEOUT, self.transport.close())
            .await
            .context("timed out closing Stressforge proxy")??;
        let metadata = std::fs::metadata(&self.capture).with_context(|| {
            format!(
                "Stressforge capture was not written: {}",
                self.capture.display()
            )
        })?;
        assert!(metadata.len() > 0, "Stressforge capture is empty");
        Ok(())
    }
}

fn required_path(variable: &str) -> Result<PathBuf> {
    let value = std::env::var_os(variable)
        .unwrap_or_else(|| panic!("{variable} must be set for Stressforge consumer tests"));
    Ok(PathBuf::from(value))
}

fn successful_result(response: JsonRpcResponse) -> Result<Value> {
    if let Some(error) = response.error {
        bail!("unexpected JSON-RPC error: {error}");
    }
    response
        .result
        .context("JSON-RPC response is missing result")
}

async fn call_tool(
    proxy: &mut StressforgeProxy,
    name: &str,
    arguments: Value,
) -> Result<JsonRpcResponse> {
    proxy
        .request(
            "tools/call",
            Some(json!({ "name": name, "arguments": arguments })),
        )
        .await
}

async fn charge(proxy: &mut StressforgeProxy, operation_id: &str) -> Result<JsonRpcResponse> {
    call_tool(
        proxy,
        "charge",
        json!({
            "operation_id": operation_id,
            "target": "order-openshield-consumer",
            "amount_cents": 1250
        }),
    )
    .await
}

async fn lookup(proxy: &mut StressforgeProxy, operation_id: &str) -> Result<JsonRpcResponse> {
    call_tool(proxy, "lookup", json!({ "operation_id": operation_id })).await
}

fn assert_structured_tool_result(result: &Value) {
    assert!(result["content"].is_array(), "tool result: {result}");
    assert!(
        result["structuredContent"].is_object(),
        "tool result is missing structuredContent: {result}"
    );
}

fn assert_committed_lookup(result: &Value, operation_id: &str) {
    assert_structured_tool_result(result);
    let structured = &result["structuredContent"];
    assert_eq!(structured["operation_id"], operation_id);
    assert_eq!(structured["payment"]["operation_id"], operation_id);
    assert_eq!(structured["payment"]["amount_cents"], 1250);
    assert_eq!(structured["payment"]["target"], "order-openshield-consumer");
}

#[tokio::test]
#[ignore = "opt-in: requires STRESSFORGE_BIN and STRESSFORGE_MCP_FIXTURES"]
async fn stdio_transport_consumes_passthrough_proxy() -> Result<()> {
    let mut proxy = StressforgeProxy::spawn("passthrough").await?;
    proxy.initialize().await?;

    let response = proxy.request("tools/list", Some(json!({}))).await?;
    let result = successful_result(response)?;
    let tools = result["tools"]
        .as_array()
        .context("tools is not an array")?;
    for name in ["charge", "lookup"] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "tools/list did not include {name}: {result}"
        );
    }

    let operation_id = "op-openshield-passthrough";
    let response = charge(&mut proxy, operation_id).await?;
    let charge_id = response.id;
    let result = successful_result(response)?;
    assert_ne!(result["isError"], true);
    assert_structured_tool_result(&result);
    assert_eq!(result["structuredContent"]["committed"], true);
    assert_eq!(result["structuredContent"]["operation_id"], operation_id);

    proxy
        .notify(
            "notifications/cancelled",
            Some(json!({ "requestId": charge_id, "reason": "consumer conformance check" })),
        )
        .await?;

    let response = lookup(&mut proxy, operation_id).await?;
    let result = successful_result(response)?;
    assert_ne!(result["isError"], true);
    assert_committed_lookup(&result, operation_id);

    proxy.close().await
}

#[tokio::test]
#[ignore = "opt-in: requires STRESSFORGE_BIN and STRESSFORGE_MCP_FIXTURES"]
async fn stdio_transport_preserves_http_429_as_tool_error() -> Result<()> {
    let mut proxy = StressforgeProxy::spawn("http_429").await?;
    proxy.initialize().await?;

    let response = charge(&mut proxy, "op-openshield-429").await?;
    let result = successful_result(response)?;
    assert_eq!(result["isError"], true, "tool result: {result}");
    assert_structured_tool_result(&result);
    assert_eq!(result["structuredContent"]["rate_limit"]["status"], 429);
    assert_eq!(result["structuredContent"]["downstream_forwarded"], false);

    let response = lookup(&mut proxy, "op-openshield-429").await?;
    let result = successful_result(response)?;
    assert_eq!(result["structuredContent"]["payment"], Value::Null);

    proxy.close().await
}

#[tokio::test]
#[ignore = "opt-in: requires STRESSFORGE_BIN and STRESSFORGE_MCP_FIXTURES"]
async fn stdio_transport_can_lookup_commit_after_disconnect_error() -> Result<()> {
    let mut proxy = StressforgeProxy::spawn("disconnect_after_commit").await?;
    proxy.initialize().await?;

    let operation_id = "op-openshield-disconnect";
    let response = charge(&mut proxy, operation_id).await?;
    let error = response
        .error
        .context("disconnect_after_commit should return a JSON-RPC error")?;
    assert_eq!(error.code, -32001);
    assert!(response.result.is_none());

    let response = lookup(&mut proxy, operation_id).await?;
    let result = successful_result(response)?;
    assert_ne!(result["isError"], true);
    assert_committed_lookup(&result, operation_id);

    proxy.close().await
}
