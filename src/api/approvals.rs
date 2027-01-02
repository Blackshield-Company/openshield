//! Human-in-the-loop approval bridge (M3, design doc §3.1 / §4).
//!
//! When the L4 security gate assesses a tool call High/Critical risk during a
//! WS chat turn AND at least one desktop/pocket client is connected to
//! `/ws/v1/chat`, the gate emits an `approval_req` event on the WS stream and
//! blocks the tool call until a human answers
//! `POST /api/v1/approvals/:id {decision}` — or the 120s timeout expires,
//! which defaults to DENY (design doc §6: "Approval timeout defaults to deny").
//!
//! When no WS client is connected, the gate is not installed by the WS layer
//! and the engine keeps its existing behavior — the serve path does not
//! weaken the gate relative to any other surface.
//!
//! Flow:
//!   engine RequireApproval(High/Critical) → ApprovalGate
//!     → ApprovalsState::request() → broadcast `approval_req` on /ws/v1/chat
//!     → blocks on a oneshot
//!   POST /api/v1/approvals/:id → ApprovalsState::resolve() → oneshot fired
//!     → broadcast `approval_res` → engine resumes (execute or deny)

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, oneshot};

use super::{ApiError, AppState};
use crate::harness::{ApprovalGate, ApprovalRequest};
use crate::memory::{ApprovalRecord, MemoryStore};

/// Default approval window: 120s, then the tool call is denied (doc §6).
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// Human decision on a pending approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Execute the tool call this once.
    Approve,
    /// Deny the tool call.
    Reject,
    /// Execute now and auto-approve future calls to the same tool.
    ApproveAlways,
}

impl ApprovalDecision {
    /// Wire string for the `approval_res` event (doc §4 envelope).
    fn as_str(&self) -> &'static str {
        match self {
            ApprovalDecision::Approve => "approved",
            ApprovalDecision::Reject => "rejected",
            ApprovalDecision::ApproveAlways => "approved_always",
        }
    }

    /// Whether the engine may execute the tool call.
    fn allows_execution(&self) -> bool {
        !matches!(self, ApprovalDecision::Reject)
    }
}

/// A pending approval request held by the state.
struct PendingApproval {
    id: String,
    session: String,
    risk: String,
    allow_always: bool,
    tool: String,
    args: serde_json::Value,
    reason: String,
    created_at: chrono::DateTime<chrono::Utc>,
    /// Fired by `resolve()` (or dropped on sender drop) with the decision.
    tx: oneshot::Sender<ApprovalDecision>,
}

/// Serializable view of a pending approval for the REST list endpoint.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingApprovalView {
    pub id: String,
    pub session: String,
    pub risk: String,
    /// Whether `approve_always` is more than a plain yes for this call.
    pub allow_always: bool,
    pub tool: String,
    pub args: serde_json::Value,
    pub reason: String,
    pub created_at: String,
}

/// Shared approval state hung off `AppState`.
pub struct ApprovalsState {
    pending: Mutex<HashMap<String, PendingApproval>>,
    /// Broadcast of ready-to-send WS envelopes (`approval_req` / `approval_res`),
    /// in the §4 shape `{type, session, data}`.
    events: broadcast::Sender<serde_json::Value>,
    /// Number of connected human surfaces (`/ws/v1/chat` clients and the
    /// channel supervisor). The human gate only engages when this is non-zero.
    ws_clients: AtomicUsize,
    /// `(session, tool)` pairs blessed by an `approve_always` decision. An
    /// "always" covers that tool in that session only, never every session
    /// on the server.
    approved_always: Mutex<HashSet<(String, String)>>,
    /// Approval window before the request defaults to deny.
    timeout: Duration,
    /// When set, every resolved decision (human or timeout) is written to
    /// this `memory.db` so replay can show it after the process exits.
    memory_db_path: Option<PathBuf>,
}

impl ApprovalsState {
    pub fn new() -> Self {
        Self::with_timeout(APPROVAL_TIMEOUT)
    }

    /// Test hook: build a state with a custom decision window.
    pub fn with_timeout(timeout: Duration) -> Self {
        // Capacity 64: approval traffic is tiny; lagged clients miss events.
        let (events, _) = broadcast::channel(64);
        Self {
            pending: Mutex::new(HashMap::new()),
            events,
            ws_clients: AtomicUsize::new(0),
            approved_always: Mutex::new(HashSet::new()),
            timeout,
            memory_db_path: None,
        }
    }

    /// Persist approval decisions to `memory.db`.
    pub fn with_memory_db(mut self, path: PathBuf) -> Self {
        self.memory_db_path = Some(path);
        self
    }

    fn persist_decision(&self, row: ApprovalRecord) {
        let Some(path) = &self.memory_db_path else {
            return;
        };
        match MemoryStore::new(path) {
            Ok(store) => {
                if let Err(e) = store.save_approval(&row) {
                    tracing::warn!("failed to persist approval {}: {e}", row.id);
                }
            }
            Err(e) => {
                tracing::warn!(
                    "failed to open memory db to persist approval {}: {e}",
                    row.id
                )
            }
        }
    }

    /// Subscribe to the approval event stream (WS clients forward these).
    pub fn subscribe(&self) -> broadcast::Receiver<serde_json::Value> {
        self.events.subscribe()
    }

    pub fn client_connected(&self) {
        self.ws_clients.fetch_add(1, Ordering::SeqCst);
    }

    pub fn client_disconnected(&self) {
        self.ws_clients.fetch_sub(1, Ordering::SeqCst);
    }

    fn connected_count(&self) -> usize {
        self.ws_clients.load(Ordering::SeqCst)
    }

    fn is_approved_always(&self, session: &str, tool: &str) -> bool {
        self.approved_always
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(session.to_string(), tool.to_string()))
    }

    /// Snapshot of all pending requests, newest first.
    pub fn pending_list(&self) -> Vec<PendingApprovalView> {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let mut views: Vec<PendingApprovalView> = pending
            .values()
            .map(|p| PendingApprovalView {
                id: p.id.clone(),
                session: p.session.clone(),
                risk: p.risk.clone(),
                allow_always: p.allow_always,
                tool: p.tool.clone(),
                args: p.args.clone(),
                reason: p.reason.clone(),
                created_at: p.created_at.to_rfc3339(),
            })
            .collect();
        views.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        views
    }

    /// Register a request, broadcast `approval_req`, and await the human
    /// decision. `true` = execute the tool call. Timeout (or abandoned
    /// receiver) resolves to `false` — deny by default.
    pub async fn request(&self, session: String, req: ApprovalRequest) -> bool {
        let id = uuid::Uuid::new_v4().to_string();
        let risk = format!("{:?}", req.risk).to_lowercase();
        let allow_always = req.risk.allows_always();
        let args = serde_json::from_str(&req.args)
            .unwrap_or_else(|_| serde_json::Value::String(req.args.clone()));
        let (tx, rx) = oneshot::channel();
        let created_at = chrono::Utc::now();
        let expires = created_at + chrono::Duration::from_std(self.timeout).unwrap();

        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(
                id.clone(),
                PendingApproval {
                    id: id.clone(),
                    session: session.clone(),
                    risk: risk.clone(),
                    allow_always,
                    tool: req.tool_name.clone(),
                    args: args.clone(),
                    reason: req.reason.clone(),
                    created_at,
                    tx,
                },
            );
        }

        tracing::info!(
            "approval requested: {} '{}' (risk {}) — awaiting human decision ({}s)",
            req.tool_name,
            log_safe_args(&req.args),
            risk,
            self.timeout.as_secs()
        );
        let _ = self.events.send(json!({
            "type": "approval_req",
            "session": session,
            "data": {
                "id": id,
                "risk": risk,
                "allow_always": allow_always,
                "tool": req.tool_name,
                "args": args,
                "reason": req.reason,
                "expires": expires.to_rfc3339(),
            }
        }));

        // The turn may be dropped while it waits here (its token was revoked).
        let mut abandoned = Abandoned {
            state: self,
            id: &id,
            session: &session,
            armed: true,
        };
        let (mut decision, timed_out) = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(d)) => (d, false),
            // Timeout or resolver task died — deny (design doc §6).
            _ => (ApprovalDecision::Reject, true),
        };
        abandoned.armed = false;
        drop(abandoned);
        // An "always" about a critical call is a yes to that call alone.
        if decision == ApprovalDecision::ApproveAlways && !allow_always {
            decision = ApprovalDecision::Approve;
        }

        // Whatever the outcome, the request is no longer pending.
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);

        // Persist here (not in resolve()) so timeouts are recorded too.
        // resolve() only fires the oneshot that this waiter observes.
        self.persist_decision(ApprovalRecord {
            id: id.clone(),
            session_id: session.clone(),
            tool: req.tool_name.clone(),
            args: args.to_string(),
            risk: risk.clone(),
            reason: if timed_out {
                format!("{} (timeout)", req.reason)
            } else {
                req.reason.clone()
            },
            decision: decision.as_str().to_string(),
            created_at,
            resolved_at: chrono::Utc::now(),
        });

        if matches!(decision, ApprovalDecision::ApproveAlways) {
            let mut always = self
                .approved_always
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Sessions come and go for as long as the server runs; standing
            // approvals of long-gone sessions must not pile up for ever.
            if always.len() >= MAX_STANDING_APPROVALS {
                always.clear();
            }
            always.insert((session.clone(), req.tool_name.clone()));
        }

        let decision_str = decision.as_str();
        tracing::info!("approval {} resolved: {}", id, decision_str);
        let _ = self.events.send(json!({
            "type": "approval_res",
            "session": session,
            "data": { "id": id, "decision": decision_str }
        }));

        decision.allows_execution()
    }

    /// Resolve a pending request by id. Returns false when the id is unknown
    /// or was already resolved/timed out.
    pub fn resolve(&self, id: &str, decision: ApprovalDecision) -> bool {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        match pending {
            Some(p) => {
                // Dropping the sender would deny — send explicitly instead.
                let _ = p.tx.send(decision);
                true
            }
            None => false,
        }
    }
}

/// Withdraws a request whose turn ended before anybody answered, so it is
/// not listed for ever and nobody is told that a dead call was approved.
struct Abandoned<'a> {
    state: &'a ApprovalsState,
    id: &'a str,
    session: &'a str,
    armed: bool,
}

impl Drop for Abandoned<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.id);
        let _ = self.state.events.send(json!({
            "type": "approval_res",
            "session": self.session,
            "data": { "id": self.id, "decision": ApprovalDecision::Reject.as_str() }
        }));
    }
}

/// Most (session, tool) standing approvals kept at once.
const MAX_STANDING_APPROVALS: usize = 4096;

impl Default for ApprovalsState {
    fn default() -> Self {
        Self::new()
    }
}

/// Build the async gate the harness engine awaits inside `execute_tool_call`.
///
/// Engagement rules (design doc §3.1/§4):
/// - Every call the security engine flags reaches the human, whatever its
///   risk: a write outside the workspace or a tool set to "ask" is flagged at
///   Medium, and approving those unseen would make the setting meaningless.
/// - The gate is only installed for turns started by a human surface. If no
///   surface (`/ws/v1/chat` client or channel supervisor) is connected when
///   a High/Critical call arrives — the user closed the app mid-turn — the
///   call is denied: nobody is there to approve it.
/// - `approve_always` decisions short-circuit per (session, tool), except
///   for Critical-risk calls (sudo and sensitive paths among them), which are
///   always shown (`allow_always` is false in their request).
pub fn make_gate(approvals: Arc<ApprovalsState>, session: String) -> ApprovalGate {
    Arc::new(move |req| {
        let approvals = approvals.clone();
        let session = session.clone();
        Box::pin(async move {
            if approvals.connected_count() == 0 {
                tracing::warn!(
                    "denied {} (risk {:?}): no approval client is connected",
                    req.tool_name,
                    req.risk
                );
                return false;
            }
            // "Always" was said about an ordinary call to this tool. It does
            // not carry over to a critical one (`rm -rf`, sudo, a sensitive
            // path): those are shown every time.
            if req.risk.allows_always() && approvals.is_approved_always(&session, &req.tool_name) {
                return true;
            }
            approvals.request(session, req).await
        })
    })
}

/// Tool arguments for a log line: secrets redacted, at most 200 characters.
fn log_safe_args(args: &str) -> String {
    let redacted = crate::security::redact_secrets(args);
    if redacted.chars().count() > 200 {
        let head: String = redacted.chars().take(200).collect();
        format!("{head}…")
    } else {
        redacted
    }
}

/// Request body for POST /api/v1/approvals/:id.
#[derive(Debug, Deserialize)]
pub struct ApprovalResolveBody {
    pub decision: String,
}

fn parse_decision(raw: &str) -> Option<ApprovalDecision> {
    match raw {
        "approve" => Some(ApprovalDecision::Approve),
        "reject" => Some(ApprovalDecision::Reject),
        "approve_always" => Some(ApprovalDecision::ApproveAlways),
        _ => None,
    }
}

/// GET /api/v1/approvals — pending security-gate approvals (doc §3.1).
pub async fn list_approvals(State(state): State<AppState>) -> impl IntoResponse {
    let views = state.approvals.pending_list();
    Json(json!({
        "approvals": views,
        "pending": views.len(),
        "ws_clients": state.approvals.connected_count(),
    }))
    .into_response()
}

/// POST /api/v1/approvals/:id — approve / reject / approve-always a pending
/// request. 404 for unknown or already-resolved ids.
pub async fn resolve_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Json<ApprovalResolveBody>,
) -> impl IntoResponse {
    let Some(decision) = parse_decision(&body.decision) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "decision must be approve | reject | approve_always".to_string(),
            }),
        )
            .into_response();
    };
    if state.approvals.resolve(&id, decision) {
        Json(json!({
            "ok": true,
            "id": id,
            "decision": decision.as_str(),
        }))
        .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: format!("No pending approval: {}", id),
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_decision() {
        assert_eq!(parse_decision("approve"), Some(ApprovalDecision::Approve));
        assert_eq!(parse_decision("reject"), Some(ApprovalDecision::Reject));
        assert_eq!(
            parse_decision("approve_always"),
            Some(ApprovalDecision::ApproveAlways)
        );
        assert_eq!(parse_decision("yolo"), None);
    }

    #[tokio::test]
    async fn test_request_blocks_until_resolved() {
        let state = Arc::new(ApprovalsState::with_timeout(Duration::from_secs(5)));
        state.client_connected();
        let mut events = state.subscribe();

        let gate = make_gate(state.clone(), "sess-1".to_string());
        let handle = tokio::spawn(async move {
            gate(ApprovalRequest {
                tool_name: "terminal".to_string(),
                args: "curl http://example.com".to_string(),
                risk: crate::security::RiskLevel::High,
                reason: "Risk level 'High' exceeds auto-approve threshold".to_string(),
            })
            .await
        });

        // The approval_req event hits the broadcast stream.
        let ev = events.recv().await.unwrap();
        assert_eq!(ev["type"], "approval_req");
        assert_eq!(ev["session"], "sess-1");
        assert_eq!(ev["data"]["tool"], "terminal");
        assert_eq!(ev["data"]["risk"], "high");
        let req_id = ev["data"]["id"].as_str().unwrap().to_string();

        // Pending list shows it.
        let pending = state.pending_list();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, req_id);

        // Approve via the resolver; the gate unblocks with `true`.
        assert!(state.resolve(&req_id, ApprovalDecision::Approve));
        assert!(handle.await.unwrap());

        // approval_res broadcast + pending drained.
        let ev = events.recv().await.unwrap();
        assert_eq!(ev["type"], "approval_res");
        assert_eq!(ev["data"]["id"], req_id);
        assert_eq!(ev["data"]["decision"], "approved");
        assert!(state.pending_list().is_empty());
    }

    #[tokio::test]
    async fn test_timeout_defaults_to_deny() {
        let state = ApprovalsState::with_timeout(Duration::from_millis(50));
        state.client_connected();
        let gate = make_gate(Arc::new(state), "sess-2".to_string());
        let allowed = gate(ApprovalRequest {
            tool_name: "terminal".to_string(),
            args: "rm -rf /".to_string(),
            risk: crate::security::RiskLevel::Critical,
            reason: "Critical".to_string(),
        })
        .await;
        assert!(!allowed, "timeout must deny");
    }

    #[tokio::test]
    async fn test_gate_denies_without_clients_and_asks_at_every_risk() {
        let state = Arc::new(ApprovalsState::with_timeout(Duration::from_secs(5)));
        // No approval client connected (closed mid-turn) → deny, never
        // auto-approve.
        let gate = make_gate(state.clone(), "sess-3".to_string());
        let allowed = gate(ApprovalRequest {
            tool_name: "terminal".to_string(),
            args: "rm -rf /".to_string(),
            risk: crate::security::RiskLevel::Critical,
            reason: "Critical".to_string(),
        })
        .await;
        assert!(!allowed, "no approval client must deny, not fail open");
        assert!(state.pending_list().is_empty());

        // Medium risk with a client connected: the human is asked, and
        // silence until the timeout is a denial.
        let state = Arc::new(ApprovalsState::with_timeout(Duration::from_millis(50)));
        state.client_connected();
        let gate = make_gate(state.clone(), "sess-3".to_string());
        let allowed = gate(ApprovalRequest {
            tool_name: "fs".to_string(),
            args: "write /home/u/.bashrc x".to_string(),
            risk: crate::security::RiskLevel::Medium,
            reason: "outside the working directory".to_string(),
        })
        .await;
        assert!(
            !allowed,
            "a flagged call is never approved without an answer"
        );
    }

    #[tokio::test]
    async fn test_approve_always_short_circuits() {
        let state = Arc::new(ApprovalsState::with_timeout(Duration::from_secs(5)));
        state.client_connected();
        let gate = make_gate(state.clone(), "sess-4".to_string());

        // First call blocks; bless the tool via approve_always.
        let gate2 = gate.clone();
        let handle = tokio::spawn(async move {
            gate2(ApprovalRequest {
                tool_name: "terminal".to_string(),
                args: "curl http://example.com".to_string(),
                risk: crate::security::RiskLevel::High,
                reason: "High".to_string(),
            })
            .await
        });
        // Wait for the pending entry to appear.
        for _ in 0..50 {
            if !state.pending_list().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = state.pending_list()[0].id.clone();
        assert!(state.resolve(&id, ApprovalDecision::ApproveAlways));
        assert!(handle.await.unwrap());

        // Second call to the same tool: no new pending entry, instant true.
        let allowed = gate(ApprovalRequest {
            tool_name: "terminal".to_string(),
            args: "curl http://example.com/2".to_string(),
            risk: crate::security::RiskLevel::High,
            reason: "High".to_string(),
        })
        .await;
        assert!(allowed);
        assert!(state.pending_list().is_empty());

        // Another session is NOT covered by sess-4's "always".
        let other = make_gate(state.clone(), "sess-5".to_string());
        let other_call = tokio::spawn(async move {
            other(ApprovalRequest {
                tool_name: "terminal".to_string(),
                args: "curl http://example.com/3".to_string(),
                risk: crate::security::RiskLevel::High,
                reason: "High".to_string(),
            })
            .await
        });
        for _ in 0..50 {
            if !state.pending_list().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pending = state.pending_list();
        assert_eq!(pending.len(), 1, "other session must ask again");
        assert_eq!(pending[0].session, "sess-5");
        assert!(state.resolve(&pending[0].id, ApprovalDecision::Reject));
        assert!(!other_call.await.unwrap());
    }

    /// Answer the one pending request once it shows up.
    async fn answer(state: &ApprovalsState, decision: ApprovalDecision) -> PendingApprovalView {
        for _ in 0..500 {
            if let Some(view) = state.pending_list().pop() {
                assert!(state.resolve(&view.id, decision));
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("nothing was asked");
    }

    #[tokio::test]
    async fn always_does_not_cover_sudo_or_sensitive_paths() {
        use crate::security::{SecurityConfig, SecurityDecision, SecurityEngine};
        let mut config = SecurityConfig::default();
        config
            .tool_permissions
            .insert("terminal".into(), crate::security::PermissionLevel::Ask);
        let engine = SecurityEngine::new(config).unwrap();
        let request = |args: &str| match engine.check_tool_call("terminal", args) {
            SecurityDecision::RequireApproval { reason, risk_level } => ApprovalRequest {
                tool_name: "terminal".to_string(),
                args: args.to_string(),
                risk: risk_level,
                reason,
            },
            other => panic!("{args}: {other:?}"),
        };
        let state = Arc::new(ApprovalsState::with_timeout(Duration::from_secs(10)));
        state.client_connected();
        let gate = make_gate(state.clone(), "sess".to_string());

        // "Always" on a sudo call allows that call and nothing after it.
        let (allowed, view) = tokio::join!(
            gate(request("sudo id")),
            answer(&state, ApprovalDecision::ApproveAlways)
        );
        assert!(allowed && !view.allow_always);
        let (allowed, view) = tokio::join!(
            gate(request("ls")),
            answer(&state, ApprovalDecision::ApproveAlways)
        );
        assert!(allowed && view.allow_always);
        assert!(gate(request("ls -a")).await, "covered by the always");
        for args in ["sudo id", "cat ~/.ssh/id_rsa"] {
            let (allowed, _) = tokio::join!(
                gate(request(args)),
                answer(&state, ApprovalDecision::Reject)
            );
            assert!(!allowed, "{args}");
        }
    }

    #[tokio::test]
    async fn a_request_whose_turn_ended_is_withdrawn() {
        let state = Arc::new(ApprovalsState::new());
        let mut events = state.subscribe();
        let waiting = tokio::spawn({
            let state = state.clone();
            async move {
                let req = ApprovalRequest {
                    tool_name: "terminal".into(),
                    args: "{}".into(),
                    risk: crate::security::RiskLevel::High,
                    reason: "test".into(),
                };
                state.request("s".into(), req).await
            }
        });
        let asked = events.recv().await.unwrap();
        let id = asked["data"]["id"].as_str().unwrap();
        waiting.abort();
        let withdrawn = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("told that the request is over")
            .unwrap();
        assert_eq!(withdrawn["type"], "approval_res");
        assert_eq!(withdrawn["data"]["id"], id);
        assert_eq!(withdrawn["data"]["decision"], "rejected");
        assert!(state.pending_list().is_empty());
        assert!(!state.resolve(id, ApprovalDecision::Approve));
    }

    #[test]
    fn test_log_safe_args_redacts_and_truncates() {
        let key = format!("sk-{}", "a".repeat(48));
        let line = log_safe_args(&format!("curl -H 'Authorization: {key}'"));
        assert!(!line.contains(&key), "{line}");
        assert!(log_safe_args(&"x".repeat(1000)).chars().count() <= 201);
    }

    #[tokio::test]
    async fn decisions_are_persisted_including_timeout() {
        let db = format!("/tmp/openshield_approval_persist_{}.db", std::process::id());
        let _ = std::fs::remove_file(&db);
        let path = PathBuf::from(&db);

        let timed =
            ApprovalsState::with_timeout(Duration::from_millis(50)).with_memory_db(path.clone());
        let allowed = timed
            .request(
                "sess-timeout".to_string(),
                ApprovalRequest {
                    tool_name: "terminal".to_string(),
                    args: r#"{"command":"rm -rf /tmp/x"}"#.to_string(),
                    risk: crate::security::RiskLevel::High,
                    reason: "destructive".to_string(),
                },
            )
            .await;
        assert!(!allowed);

        let store = MemoryStore::new(&path).unwrap();
        let rows = store.list_approvals("sess-timeout").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].decision, "rejected");
        assert!(
            rows[0].reason.contains("timeout"),
            "timeout should be recorded in the reason: {}",
            rows[0].reason
        );

        let state = Arc::new(
            ApprovalsState::with_timeout(Duration::from_secs(5)).with_memory_db(path.clone()),
        );
        let state_req = state.clone();
        let handle = tokio::spawn(async move {
            state_req
                .request(
                    "sess-human".to_string(),
                    ApprovalRequest {
                        tool_name: "fs".to_string(),
                        args: r#"{"path":"/etc/passwd"}"#.to_string(),
                        risk: crate::security::RiskLevel::High,
                        reason: "sensitive path".to_string(),
                    },
                )
                .await
        });
        for _ in 0..50 {
            if !state.pending_list().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = state.pending_list()[0].id.clone();
        assert!(state.resolve(&id, ApprovalDecision::Approve));
        assert!(handle.await.unwrap());

        let rows = MemoryStore::new(&path)
            .unwrap()
            .list_approvals("sess-human")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].decision, "approved");
        assert_eq!(rows[0].tool, "fs");
    }
}
