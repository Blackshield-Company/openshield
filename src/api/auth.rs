//! Bearer-token auth for `openshield serve`.
//!
//! Every request must present the master token or an unexpired pairing token.
//! Loopback binds are not exempt, and requests fail closed when `AppState::auth`
//! is `None`.
//!
//! ## Embedders
//!
//! Hosts that build `AppState` themselves must set `auth`:
//!
//! * `Some(AuthState::new(token, true))` — the default and the only mode
//!   `openshield serve` uses. Load the token with [`ensure_token_file`] (or
//!   `openshield::embedded_token`) and send it from the client.
//! * `Some(AuthState::insecure_disabled(reason))` — an explicit opt-out for
//!   hosts that already isolate the listener (tests, a sandboxed loopback
//!   bridge). [`crate::api::serve`] refuses it on a non-loopback bind, and it
//!   is reported loudly: a warning at startup, `"auth": "disabled"` in
//!   `/api/v1/health`, and an `x-openshield-auth: disabled` header on every
//!   response. Pairing is unavailable in this mode. Host and CORS checks
//!   still apply.
//! * `None` — a misconfiguration. `api::serve` refuses to start and
//!   `build_router` answers every request with 401 and a pointer to the
//!   migration notes (`docs/MIGRATION.md`).
//!
//! Tokens come from `Authorization: Bearer <token>`. WebSocket upgrade paths
//! (`/ws/…`) may also pass `?token=` because browsers cannot set headers on
//! the handshake. Comparison is constant-time (`subtle`): the master token
//! and every unexpired pairing token are compared, with no hash-map lookup
//! and no early exit.
//!
//! `Host` must be loopback (`localhost`, `127.0.0.1`, `::1`), the specific
//! bind address, the machine LAN address when bound to a wildcard, or a name
//! in `[desktop] allowed_hosts`. This blocks DNS rebinding. CORS is an
//! origin allowlist (`allowed_origin`), not `CorsLayer::permissive()`.
//!
//! `POST /api/v1/pair` and `POST /api/v1/doctor/fix` require the master
//! token (pairing tokens cannot mint new ones or rewrite config). Pair
//! allows at most 5 requests per 60s, and stores at most 32 pairing tokens.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use subtle::ConstantTimeEq;

const PAIR_RATE_LIMIT: usize = 5;
const PAIR_RATE_WINDOW: Duration = Duration::from_secs(60);
const PAIR_TOKEN_CAP: usize = 32;
/// Hand-written tokens shorter than this get a startup warning.
const MIN_RECOMMENDED_TOKEN_LEN: usize = 32;

/// Auth material attached to `AppState` by the `serve` command.
pub struct AuthState {
    /// Master desktop token (contents of the token file).
    pub token: String,
    /// Informational only, kept for source compatibility. A state built with
    /// [`AuthState::new`] is always enforced, whatever this says; the only
    /// way to turn enforcement off is [`AuthState::insecure_disabled`].
    pub enforce: bool,
    /// Short-lived pairing tokens in insertion order (oldest first) → expiry.
    /// Issued by `POST /api/v1/pair`, accepted alongside the master token
    /// until expiry. Capped at 32.
    pub pair_tokens: Mutex<VecDeque<(String, chrono::DateTime<chrono::Utc>)>>,
    /// Sliding window of accepted `POST /api/v1/pair` instants.
    pub pair_hits: Mutex<VecDeque<Instant>>,
    /// `Some(reason)` only for [`AuthState::insecure_disabled`].
    insecure_disabled: Option<String>,
}

impl AuthState {
    /// Enforced bearer auth with `token` as the master token. `enforce` is
    /// informational (see the field); an empty token never matches anything.
    pub fn new(token: String, enforce: bool) -> Arc<Self> {
        Arc::new(Self {
            token,
            enforce,
            pair_tokens: Mutex::new(VecDeque::new()),
            pair_hits: Mutex::new(VecDeque::new()),
            insecure_disabled: None,
        })
    }

    /// Explicitly turn bearer auth OFF for an embedded API server.
    ///
    /// Every request on `openshield serve`'s router is then accepted without
    /// a token. Only use this when the listener is already unreachable to
    /// anything but the host app (loopback inside a sandboxed process, or
    /// tests). `reason` is logged at startup and kept for diagnostics.
    /// [`crate::api::serve`] refuses to bind a non-loopback address with this
    /// state, master-only routes accept any caller, pairing is refused, and
    /// the legacy HTTP gateway (which has no opt-out) still rejects every
    /// request.
    pub fn insecure_disabled(reason: impl Into<String>) -> Arc<Self> {
        let reason = reason.into();
        let reason = if reason.trim().is_empty() {
            "no reason given".to_string()
        } else {
            reason
        };
        Arc::new(Self {
            token: String::new(),
            enforce: false,
            pair_tokens: Mutex::new(VecDeque::new()),
            pair_hits: Mutex::new(VecDeque::new()),
            insecure_disabled: Some(reason),
        })
    }

    /// True when built with [`AuthState::insecure_disabled`].
    pub fn is_disabled(&self) -> bool {
        self.insecure_disabled.is_some()
    }

    /// The reason given to [`AuthState::insecure_disabled`], if any.
    pub fn disabled_reason(&self) -> Option<&str> {
        self.insecure_disabled.as_deref()
    }

    /// Constant-time check of `presented` against the master token and every
    /// unexpired pairing token. Expired pairing tokens are pruned lazily.
    /// Never returns early on a match, and never looks the token up by hash.
    /// An empty presented token or an empty master token never matches, and
    /// a disabled state accepts nothing here (callers check
    /// [`AuthState::is_disabled`] first where an opt-out is allowed).
    pub fn accepts(&self, presented: &str) -> bool {
        if presented.is_empty() || self.is_disabled() {
            return false;
        }
        let master_set = subtle::Choice::from(u8::from(!self.token.is_empty()));
        let mut ok = presented.as_bytes().ct_eq(self.token.as_bytes()) & master_set;
        let mut pairs = self.pair_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = chrono::Utc::now();
        pairs.retain(|(_, expiry)| *expiry > now);
        for (token, _) in pairs.iter() {
            ok |= token.as_bytes().ct_eq(presented.as_bytes());
        }
        bool::from(ok)
    }

    /// Constant-time master-token check. Pairing tokens do not match, and
    /// an empty token (presented or configured) never matches.
    pub fn is_master(&self, presented: &str) -> bool {
        !presented.is_empty()
            && !self.token.is_empty()
            && bool::from(presented.as_bytes().ct_eq(self.token.as_bytes()))
    }

    /// Record a pairing attempt. `false` when 5 requests already landed in
    /// the last 60 seconds (the rejected attempt is not recorded).
    pub fn allow_pair(&self) -> bool {
        let mut hits = self.pair_hits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        while hits
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= PAIR_RATE_WINDOW)
        {
            hits.pop_front();
        }
        if hits.len() >= PAIR_RATE_LIMIT {
            return false;
        }
        hits.push_back(now);
        true
    }

    /// Remove `presented` if it is an unexpired pairing token, returning
    /// whether it was. The master token never matches. Constant-time over
    /// the stored tokens. Used where a pairing code must work exactly once
    /// (chat `/pair`) or be revoked (posted in a shared channel).
    pub fn consume_pair_token(&self, presented: &str) -> bool {
        if presented.is_empty() || self.is_disabled() {
            return false;
        }
        let mut pairs = self.pair_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = chrono::Utc::now();
        pairs.retain(|(_, expiry)| *expiry > now);
        let mut hit: Option<usize> = None;
        for (i, (token, _)) in pairs.iter().enumerate() {
            if bool::from(token.as_bytes().ct_eq(presented.as_bytes())) {
                hit = Some(i);
            }
        }
        match hit {
            Some(i) => {
                pairs.remove(i);
                true
            }
            None => false,
        }
    }

    /// Store a pairing token, dropping expired entries and the oldest live
    /// entries until at most 32 remain.
    pub fn store_pair_token(&self, token: String, expires: chrono::DateTime<chrono::Utc>) {
        let mut pairs = self.pair_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = chrono::Utc::now();
        pairs.retain(|(_, expiry)| *expiry > now);
        while pairs.len() >= PAIR_TOKEN_CAP {
            pairs.pop_front();
        }
        pairs.push_back((token, expires));
    }
}

/// `Authorization: Bearer <token>`, or `None` when the header is absent or
/// not a bearer credential.
pub(crate) fn bearer_from_headers(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ")?.trim();
    if token.is_empty() { None } else { Some(token) }
}

fn query_token(query: &str) -> Option<&str> {
    for part in query.split('&') {
        if let Some(value) = part.strip_prefix("token=")
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

fn presented_token(req: &Request) -> Option<String> {
    presented_token_parts(req.headers(), req.uri())
}

/// The bearer token a request presents: the `Authorization` header, or
/// `?token=` on `/ws/…` paths only.
pub(crate) fn presented_token_parts(headers: &HeaderMap, uri: &axum::http::Uri) -> Option<String> {
    if let Some(token) = bearer_from_headers(headers) {
        return Some(token.to_string());
    }
    if uri.path().starts_with("/ws/") {
        uri.query().and_then(query_token).map(str::to_string)
    } else {
        None
    }
}

/// What a WebSocket connection was authorised with at upgrade time.
/// Long-lived sockets re-check it before each inbound frame and before each
/// message they push, so a socket opened with a short-lived pairing token
/// stops working, and stops listening, when it expires.
#[derive(Clone, Debug)]
pub struct SocketAuth {
    token: Option<String>,
    /// Upgrade presented the master token (or auth is explicitly disabled).
    pub master: bool,
}

impl SocketAuth {
    pub fn from_parts(
        auth: Option<&Arc<AuthState>>,
        headers: &HeaderMap,
        uri: &axum::http::Uri,
    ) -> Self {
        let token = presented_token_parts(headers, uri);
        let master = match auth {
            Some(a) if a.is_disabled() => true,
            Some(a) => token.as_deref().is_some_and(|t| a.is_master(t)),
            None => false,
        };
        Self { token, master }
    }

    /// Whether the credential is still accepted right now.
    pub fn still_valid(&self, auth: Option<&Arc<AuthState>>) -> bool {
        match auth {
            Some(a) if a.is_disabled() => true,
            Some(a) => self.token.as_deref().is_some_and(|t| a.accepts(t)),
            None => false,
        }
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized: Bearer token required" })),
    )
        .into_response()
}

/// Error body for a router built with `AppState::auth = None`.
pub const MISSING_AUTH_STATE_ERROR: &str = "unauthorized: this server has no auth state configured. \
     Embedders must set AppState::auth to AuthState::new(token, true) \
     (or, explicitly, AuthState::insecure_disabled(reason)); see docs/MIGRATION.md";

/// Response header set on every response while auth is disabled.
pub const AUTH_DISABLED_HEADER: &str = "x-openshield-auth";

static MISSING_AUTH_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Why a master-only operation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterDenied {
    /// No auth state at all (fail closed).
    NoAuthState,
    /// A token was missing, wrong, or a pairing token.
    NotMaster,
}

/// Master-token check for privileged routes (pair, doctor/fix, config
/// writes). Fails closed when `auth` is `None`; an explicitly disabled
/// state lets every caller through.
pub fn check_master(
    auth: Option<&Arc<AuthState>>,
    headers: &HeaderMap,
) -> Result<(), MasterDenied> {
    let Some(auth) = auth else {
        return Err(MasterDenied::NoAuthState);
    };
    if auth.is_disabled() {
        return Ok(());
    }
    let presented = bearer_from_headers(headers).unwrap_or("");
    if auth.is_master(presented) {
        Ok(())
    } else {
        Err(MasterDenied::NotMaster)
    }
}

/// Axum middleware: require a bearer token on every request, including
/// loopback binds. Missing auth state fails closed; an explicitly disabled
/// state passes every request and tags the response.
pub async fn require_bearer(
    State(state): State<crate::api::AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(auth) = &state.auth else {
        if !MISSING_AUTH_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::error!(
                "API request rejected: AppState::auth is None. Set AuthState::new(token, true) \
                 (see docs/MIGRATION.md)"
            );
        }
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": MISSING_AUTH_STATE_ERROR })),
        )
            .into_response();
    };
    if auth.is_disabled() {
        let mut response = next.run(req).await;
        response
            .headers_mut()
            .insert(AUTH_DISABLED_HEADER, HeaderValue::from_static("disabled"));
        return response;
    }
    match presented_token(&req) {
        Some(token) if auth.accepts(&token) => next.run(req).await,
        _ => unauthorized(),
    }
}

/// Strip a port and IPv6 brackets. IPs are canonicalized; names are lowercased.
pub fn normalize_host(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let host = if let Some(rest) = raw.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => rest[..end].to_string(),
            None => raw.to_string(),
        }
    } else if let Some((name, port)) = raw.rsplit_once(':') {
        if !name.is_empty()
            && !name.contains(':')
            && !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
        {
            name.to_string()
        } else {
            raw.to_string()
        }
    } else {
        raw.to_string()
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        ip.to_string()
    } else {
        host.to_ascii_lowercase()
    }
}

fn push_unique(names: &mut Vec<String>, name: String) {
    if !name.is_empty() && !names.iter().any(|n| n == &name) {
        names.push(name);
    }
}

fn bind_ip(bind: &str) -> Option<std::net::IpAddr> {
    let trimmed = bind.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    bare.parse().ok()
}

fn allowed_host_names(desktop: &crate::config::DesktopConfig) -> Vec<String> {
    let mut names = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    match bind_ip(&desktop.bind) {
        Some(ip) if ip.is_unspecified() => {
            push_unique(
                &mut names,
                normalize_host(&crate::api::handlers::pair_host(&desktop.bind)),
            );
            if let Some(lan) = crate::api::handlers::lan_ip() {
                push_unique(&mut names, normalize_host(&lan));
            }
        }
        Some(ip) => push_unique(&mut names, ip.to_string()),
        None if !desktop.bind.trim().is_empty() => {
            push_unique(&mut names, normalize_host(&desktop.bind));
        }
        None => {}
    }
    for extra in &desktop.allowed_hosts {
        push_unique(&mut names, normalize_host(extra));
    }
    names
}

/// Whether `raw` (a Host header or host:port) is on the serve allowlist.
pub fn host_allowed(raw: &str, desktop: &crate::config::DesktopConfig) -> bool {
    let presented = normalize_host(raw);
    if presented.is_empty() {
        return false;
    }
    allowed_host_names(desktop)
        .iter()
        .any(|name| name == &presented)
}

fn request_host(req: &Request) -> Option<String> {
    if req.headers().contains_key(header::HOST) {
        let raw = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        return Some(raw.to_string());
    }
    req.uri().host().map(str::to_string)
}

/// Reject requests whose `Host` (or URI host, if `Host` is absent) is not on
/// the allowlist. A missing host is allowed: DNS rebinding always sends one.
pub async fn require_allowed_host(
    State(state): State<crate::api::AppState>,
    req: Request,
    next: Next,
) -> Response {
    if request_host(&req).is_some_and(|raw| !host_allowed(&raw, &state.config.desktop)) {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            Json(json!({ "error": "misdirected request: Host not allowed" })),
        )
            .into_response();
    }
    next.run(req).await
}

/// Reject any request whose `Origin` header is present but not on the CORS
/// allowlist (403). Requests without `Origin` (CLI clients, native apps)
/// pass. CORS only stops a browser from *reading* a response; this stops
/// cross-site form posts and WebSocket upgrades from *acting*, which matters
/// most when bearer auth is explicitly disabled.
pub async fn require_allowed_origin(
    State(state): State<crate::api::AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let allowed = origin
            .to_str()
            .ok()
            .is_some_and(|o| allowed_origin(o, &state.config.desktop.allowed_origins));
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "forbidden: Origin not allowed" })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// CORS allowlist: Tauri origins, loopback HTTP with any port, and `extra`.
pub fn allowed_origin(origin: &str, extra: &[String]) -> bool {
    if extra.iter().any(|item| item == origin) {
        return true;
    }
    matches!(
        origin,
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) || loopback_http_origin(origin)
}

fn loopback_http_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let port = if let Some(after) = rest.strip_prefix("[::1]") {
        after
    } else if let Some(after) = rest.strip_prefix("127.0.0.1") {
        after
    } else if let Some(after) = rest.strip_prefix("localhost") {
        after
    } else {
        return false;
    };
    port.is_empty()
        || (port.starts_with(':')
            && port.len() > 1
            && port[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// Origin-restricted CORS. Registered outermost so preflight is answered
/// before auth or `Host` checks.
pub fn cors_layer(extra: Vec<String>) -> tower_http::cors::CorsLayer {
    tower_http::cors::CorsLayer::new()
        .allow_origin(tower_http::cors::AllowOrigin::predicate(
            move |origin: &HeaderValue, _parts: &axum::http::request::Parts| {
                origin
                    .to_str()
                    .ok()
                    .is_some_and(|origin| allowed_origin(origin, &extra))
            },
        ))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
}

/// Read (generating if missing) the desktop bearer token file.
///
/// The token is 64 hex chars (two UUIDv4s, no hyphens). The file is created
/// with mode 0600 on unix so only the owner can read it.
pub fn ensure_token_file(path: &str) -> anyhow::Result<String> {
    let path = crate::paths::resolve_user_path(path);

    match std::fs::read_to_string(&path) {
        Ok(existing) => {
            let token = existing.trim().to_string();
            if !token.is_empty() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                }
                if token.len() < MIN_RECOMMENDED_TOKEN_LEN {
                    tracing::warn!(
                        "Auth token in {} is only {} characters; delete the file to \
                         generate a 64-character token",
                        path.display(),
                        token.len()
                    );
                }
                return Ok(token);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    // Two processes may start for the first time together: the first file in
    // place wins and both use what it says.
    let fresh = path.with_extension(format!("new-{}", uuid::Uuid::new_v4().simple()));
    crate::config::write_private(&fresh, format!("{token}\n"))?;
    let placed = std::fs::hard_link(&fresh, &path);
    let _ = std::fs::remove_file(&fresh);
    match placed {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let theirs = std::fs::read_to_string(&path)?.trim().to_string();
            if !theirs.is_empty() {
                return Ok(theirs);
            }
            // An empty file was there before us: replace it.
            crate::config::write_private(&path, format!("{token}\n"))?;
        }
        // No hard links on this file system (Android, some mounts).
        Err(_) => crate::config::write_private(&path, format!("{token}\n"))?,
    }
    tracing::info!("Generated desktop auth token at {}", path.display());
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    fn app_state(token: &str, enforce: bool) -> crate::api::AppState {
        state_with(AuthState::new(token.to_string(), enforce))
    }

    fn state_with(auth: Arc<AuthState>) -> crate::api::AppState {
        crate::api::AppState {
            config: Arc::new(crate::config::Config::default()),
            running_tasks: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            config_dir: None,
            auth: Some(auth),
            approvals: Arc::new(crate::api::approvals::ApprovalsState::new()),
            swarm: Arc::new(crate::api::swarm::SwarmState::new()),
            started: std::time::Instant::now(),
            mcp: Default::default(),
        }
    }

    async fn status(
        app: &axum::Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        host: Option<&str>,
    ) -> StatusCode {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(host) = host {
            builder = builder.header(header::HOST, host);
        }
        let req = builder.body(Body::empty()).unwrap();
        app.clone().oneshot(req).await.unwrap().status()
    }

    fn token_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openshield-auth-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn token_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn existing_token_file_is_reused_and_chmodded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = token_test_dir("existing");
        let path = dir.join("desktop.token");
        let contents = "existing-test-token\n";
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let token = ensure_token_file(path.to_str().unwrap()).unwrap();

        assert!(token == "existing-test-token");
        assert!(std::fs::read_to_string(&path).unwrap() == contents);
        assert_eq!(token_mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn new_token_file_is_owner_only() {
        let dir = token_test_dir("new");
        let path = dir.join("nested").join("desktop.token");

        let token = ensure_token_file(path.to_str().unwrap()).unwrap();

        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(std::fs::read_to_string(&path).unwrap().trim() == token);
        assert_eq!(token_mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn empty_token_file_is_replaced_with_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = token_test_dir("empty");
        let path = dir.join("desktop.token");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let token = ensure_token_file(path.to_str().unwrap()).unwrap();

        assert!(!token.is_empty());
        assert!(std::fs::read_to_string(&path).unwrap().trim() == token);
        assert_eq!(token_mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_first_starts_at_once_agree_on_the_token() {
        let dir = token_test_dir("race");
        for round in 0..50 {
            let path = dir.join(format!("{round}.token"));
            let path = path.to_str().unwrap();
            let go = std::sync::Barrier::new(2);
            let start = || {
                go.wait();
                ensure_token_file(path).unwrap()
            };
            let (a, b) = std::thread::scope(|s| {
                let (a, b) = (s.spawn(start), s.spawn(start));
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_eq!(a, b, "round {round}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_accepts_constant_time() {
        let auth = AuthState::new("master".to_string(), true);
        let future = chrono::Utc::now() + chrono::Duration::seconds(60);
        auth.store_pair_token("pair-token".to_string(), future);
        auth.store_pair_token("other-pair".to_string(), future);

        assert!(auth.accepts("master"));
        assert!(auth.accepts("pair-token"));
        assert!(auth.accepts("other-pair"));
        assert!(!auth.accepts("wrong"));
        assert!(!auth.accepts("pair"));
        assert!(!auth.accepts("pair-token-extra"));
        assert!(!auth.accepts("pair-toke"));

        auth.pair_tokens.lock().unwrap().push_back((
            "expired".to_string(),
            chrono::Utc::now() - chrono::Duration::seconds(1),
        ));
        assert!(!auth.accepts("expired"));
        assert!(
            auth.pair_tokens
                .lock()
                .unwrap()
                .iter()
                .all(|(token, _)| token != "expired")
        );
    }

    #[test]
    fn test_pair_token_cap() {
        let auth = AuthState::new("master".to_string(), true);
        let future = chrono::Utc::now() + chrono::Duration::seconds(60);
        for i in 0..40 {
            auth.store_pair_token(format!("t{i}"), future);
        }
        let pairs = auth.pair_tokens.lock().unwrap();
        assert_eq!(pairs.len(), PAIR_TOKEN_CAP);
        assert!(pairs.iter().all(|(token, _)| token != "t0"));
        assert!(pairs.iter().any(|(token, _)| token == "t39"));
    }

    #[test]
    fn test_allowed_origin() {
        assert!(allowed_origin("tauri://localhost", &[]));
        assert!(allowed_origin("http://tauri.localhost", &[]));
        assert!(allowed_origin("https://tauri.localhost", &[]));
        assert!(allowed_origin("http://localhost:1420", &[]));
        assert!(allowed_origin("http://127.0.0.1:9310", &[]));
        assert!(allowed_origin("http://[::1]:8080", &[]));
        assert!(allowed_origin("http://localhost", &[]));
        assert!(!allowed_origin("https://evil.example", &[]));
        assert!(!allowed_origin("http://evil.example", &[]));
        assert!(!allowed_origin("http://localhost.evil.com:80", &[]));
        assert!(!allowed_origin("https://localhost:1420", &[]));
        let extra = vec!["https://app.example".to_string()];
        assert!(allowed_origin("https://app.example", &extra));
        assert!(!allowed_origin("https://other.example", &extra));
    }

    #[test]
    fn test_host_allowed() {
        let desktop = crate::config::DesktopConfig::default();
        assert!(host_allowed("localhost:9310", &desktop));
        assert!(host_allowed("127.0.0.1:9310", &desktop));
        assert!(host_allowed("[::1]:9310", &desktop));
        assert!(!host_allowed("evil.example", &desktop));
        assert!(!host_allowed("evil.example:9310", &desktop));

        let mut named = desktop.clone();
        named.allowed_hosts = vec!["desktop.local".to_string()];
        assert!(host_allowed("desktop.local:9310", &named));

        let mut specific = desktop.clone();
        specific.bind = "192.168.1.9".to_string();
        assert!(host_allowed("192.168.1.9", &specific));
        assert!(!host_allowed("192.168.1.10", &specific));
    }

    #[tokio::test]
    async fn test_loopback_requires_token() {
        let app = crate::api::build_router(app_state("master", false));
        let host = Some("127.0.0.1:9310");
        assert_eq!(
            status(&app, "GET", "/api/v1/health", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "GET", "/api/v1/health", Some("master"), host).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&app, "GET", "/api/v1/health", Some("wrong"), host).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn test_missing_auth_state_fails_closed() {
        let mut state = app_state("master", true);
        state.auth = None;
        let app = crate::api::build_router(state);
        let host = Some("127.0.0.1:9310");

        assert_eq!(
            status(&app, "GET", "/api/v1/health", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "GET", "/api/v1/health", Some("master"), host).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn test_mutating_routes_require_bearer_token() {
        let app = crate::api::build_router(app_state("master", true));
        let host = Some("localhost:9310");
        #[allow(unused_mut)]
        let mut routes = vec![
            ("POST", "/api/v1/tools/test"),
            ("POST", "/api/v1/doctor/fix"),
            ("POST", "/api/v1/pair"),
            ("POST", "/api/v1/chat"),
            ("POST", "/api/v1/sessions"),
            ("DELETE", "/api/v1/sessions/test"),
            ("POST", "/api/v1/approvals/test"),
            ("POST", "/api/v1/swarm/start"),
            ("POST", "/api/v1/swarm/stop"),
            ("POST", "/api/v1/agent"),
            ("PUT", "/api/v1/tools/test"),
            ("PUT", "/api/v1/plugins/test"),
            ("PUT", "/api/v1/mcp"),
            ("POST", "/api/v1/mcp/servers"),
            ("PUT", "/api/v1/mcp/servers/test"),
            ("DELETE", "/api/v1/mcp/servers/test"),
            ("POST", "/api/v1/mcp/servers/test/test"),
            ("PUT", "/api/v1/agents/active"),
        ];
        #[cfg(feature = "replay")]
        routes.push(("POST", "/api/v1/replay/sessions/test/export"));

        for (method, uri) in routes {
            assert_eq!(
                status(&app, method, uri, None, host).await,
                StatusCode::UNAUTHORIZED,
                "missing token: {method} {uri}"
            );
            assert_eq!(
                status(&app, method, uri, Some("wrong"), host).await,
                StatusCode::UNAUTHORIZED,
                "wrong token: {method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn test_doctor_fix_requires_token() {
        let app = crate::api::build_router(app_state("master", true));
        let host = Some("127.0.0.1:9310");
        assert_eq!(
            status(&app, "POST", "/api/v1/doctor/fix", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "POST", "/api/v1/doctor/fix", Some("wrong"), host).await,
            StatusCode::UNAUTHORIZED
        );
        // A valid master token is accepted; the handler may still 500 if
        // doctor cannot run in the test environment, but it must not be 401
        // or 403.
        let code = status(&app, "POST", "/api/v1/doctor/fix", Some("master"), host).await;
        assert_ne!(code, StatusCode::UNAUTHORIZED);
        assert_ne!(code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_doctor_fix_rejects_pairing_token() {
        let auth = AuthState::new("master".to_string(), true);
        auth.store_pair_token(
            "pairing".to_string(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let app = crate::api::build_router(state_with(auth));
        let host = Some("localhost:9310");
        assert_eq!(
            status(&app, "POST", "/api/v1/doctor/fix", Some("pairing"), host).await,
            StatusCode::FORBIDDEN
        );
        // Pairing tokens still work on ordinary routes.
        assert_eq!(
            status(&app, "GET", "/api/v1/health", Some("pairing"), host).await,
            StatusCode::OK
        );
        let code = status(&app, "POST", "/api/v1/doctor/fix", Some("master"), host).await;
        assert_ne!(code, StatusCode::UNAUTHORIZED);
        assert_ne!(code, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_ws_query_token_ignored_off_ws() {
        let app = crate::api::build_router(app_state("master", true));
        let host = Some("localhost:9310");
        assert_ne!(
            status(&app, "GET", "/ws/v1/chat?token=master", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "GET", "/ws/v1/chat?token=wrong", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "GET", "/api/v1/health?token=master", None, host).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn test_host_header() {
        let app = crate::api::build_router(app_state("master", true));
        assert_eq!(
            status(
                &app,
                "GET",
                "/api/v1/health",
                Some("master"),
                Some("localhost:9310")
            )
            .await,
            StatusCode::OK
        );
        let evil = status(
            &app,
            "GET",
            "/api/v1/health",
            Some("master"),
            Some("evil.example"),
        )
        .await;
        assert!(evil.is_client_error());
        assert_ne!(evil, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_preflight_evil_origin() {
        let app = crate::api::build_router(app_state("master", true));
        let req = Request::builder()
            .method("OPTIONS")
            .uri("/api/v1/health")
            .header(header::HOST, "localhost:9310")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        let ok = Request::builder()
            .method("GET")
            .uri("/api/v1/health")
            .header(header::HOST, "localhost:9310")
            .header(header::AUTHORIZATION, "Bearer master")
            .header(header::ORIGIN, "http://localhost:1420")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(ok).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:1420")
        );
    }

    #[tokio::test]
    async fn test_pair_requires_master_and_rate_limits() {
        let auth = AuthState::new("master".to_string(), true);
        auth.store_pair_token(
            "pairing".to_string(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let app = crate::api::build_router(state_with(auth));
        let host = Some("localhost:9310");
        assert_eq!(
            status(&app, "POST", "/api/v1/pair", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&app, "POST", "/api/v1/pair", Some("pairing"), host).await,
            StatusCode::UNAUTHORIZED
        );

        let limited = crate::api::build_router(app_state("master", true));
        for i in 0..PAIR_RATE_LIMIT {
            assert_eq!(
                status(&limited, "POST", "/api/v1/pair", Some("master"), host).await,
                StatusCode::OK,
                "pair {i}"
            );
        }
        assert_eq!(
            status(&limited, "POST", "/api/v1/pair", Some("master"), host).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    async fn body_json(res: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn test_preflight_allows_put_from_tauri_origins() {
        // The desktop toolbox switches use PUT from the Tauri webview origin.
        let app = crate::api::build_router(app_state("master", true));
        for origin in ["tauri://localhost", "http://tauri.localhost"] {
            let req = Request::builder()
                .method("OPTIONS")
                .uri("/api/v1/tools/bash")
                .header(header::HOST, "127.0.0.1:9310")
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PUT")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization,content-type",
                )
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert!(res.status().is_success(), "{origin}: {}", res.status());
            let methods = res
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(methods.contains("PUT"), "{origin}: {methods}");
            assert_eq!(
                res.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(origin)
            );
        }
    }

    #[test]
    fn test_empty_master_token_never_matches() {
        let auth = AuthState::new(String::new(), true);
        assert!(!auth.accepts(""));
        assert!(!auth.is_master(""));
        assert!(!auth.accepts("anything"));
        assert!(!auth.is_master("anything"));
    }

    #[tokio::test]
    async fn test_missing_auth_state_master_routes_fail_closed_with_migration_hint() {
        let mut state = app_state("master", true);
        state.auth = None;
        // Handlers on their own (not only the middleware) must fail closed.
        let headers = HeaderMap::new();
        assert_eq!(check_master(None, &headers), Err(MasterDenied::NoAuthState));
        let app = crate::api::build_router(state);
        for (method, uri) in [
            ("GET", "/api/v1/health"),
            ("POST", "/api/v1/pair"),
            ("POST", "/api/v1/doctor/fix"),
            ("PUT", "/api/v1/tools/bash"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "127.0.0.1:9310")
                .header(header::AUTHORIZATION, "Bearer master")
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
            let body = body_json(res).await;
            assert!(
                body["error"].as_str().unwrap().contains("MIGRATION"),
                "{method} {uri}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn test_insecure_disabled_is_explicit_loud_and_limited() {
        let auth = AuthState::insecure_disabled("unit test");
        assert!(auth.is_disabled());
        assert_eq!(auth.disabled_reason(), Some("unit test"));
        // The legacy gateway and any token comparison still reject.
        assert!(!auth.accepts(""));
        assert!(!auth.accepts("anything"));
        assert!(!auth.is_master(""));
        assert_eq!(check_master(Some(&auth), &HeaderMap::new()), Ok(()));

        let app = crate::api::build_router(state_with(auth));
        let req = Request::builder()
            .uri("/api/v1/health")
            .header(header::HOST, "127.0.0.1:9310")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(AUTH_DISABLED_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );
        let body = body_json(res).await;
        assert_eq!(body["auth"], "disabled");
        assert_eq!(body["auth_required"], false);

        // Pairing is refused: a token would imply protection that is absent.
        assert_eq!(
            status(&app, "POST", "/api/v1/pair", None, Some("127.0.0.1:9310")).await,
            StatusCode::CONFLICT
        );
        // Host (DNS rebinding) checks still apply with auth off.
        assert_eq!(
            status(&app, "GET", "/api/v1/health", None, Some("evil.example")).await,
            StatusCode::MISDIRECTED_REQUEST
        );
        // An empty reason is replaced, never silently blank.
        assert_eq!(
            AuthState::insecure_disabled("  ").disabled_reason(),
            Some("no reason given")
        );
    }

    #[tokio::test]
    async fn test_enforced_health_reports_bearer() {
        // `enforce: false` is informational; the state is still enforced.
        let app = crate::api::build_router(app_state("master", false));
        let host = Some("127.0.0.1:9310");
        assert_eq!(
            status(&app, "GET", "/api/v1/health", None, host).await,
            StatusCode::UNAUTHORIZED
        );
        let req = Request::builder()
            .uri("/api/v1/health")
            .header(header::HOST, "127.0.0.1:9310")
            .header(header::AUTHORIZATION, "Bearer master")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert!(res.headers().get(AUTH_DISABLED_HEADER).is_none());
        let body = body_json(res).await;
        assert_eq!(body["auth"], "bearer");
        assert_eq!(body["auth_required"], true);
    }

    #[test]
    fn test_check_auth_for_bind() {
        let mut state = app_state("master", true);
        assert!(
            crate::api::check_auth_for_bind(&state, "0.0.0.0:9310")
                .unwrap()
                .is_none()
        );
        state.auth = None;
        let err = crate::api::check_auth_for_bind(&state, "127.0.0.1:9310").unwrap_err();
        assert!(err.to_string().contains("MIGRATION"), "{err}");

        state.auth = Some(AuthState::insecure_disabled("test"));
        let warning = crate::api::check_auth_for_bind(&state, "127.0.0.1:9310")
            .unwrap()
            .unwrap();
        assert!(warning.contains("DISABLED"));
        assert!(crate::api::check_auth_for_bind(&state, "[::1]:9310").is_ok());
        for addr in ["0.0.0.0:9310", "192.168.1.5:9310", "localhost:9310", "junk"] {
            assert!(
                crate::api::check_auth_for_bind(&state, addr).is_err(),
                "{addr} must be refused with auth disabled"
            );
        }
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        origin: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Response {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:9310");
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        app.clone().oneshot(b.body(body).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn test_foreign_origin_is_refused_even_with_auth_disabled() {
        for auth in [
            AuthState::new("master".into(), true),
            AuthState::insecure_disabled("test"),
        ] {
            let app = crate::api::build_router(state_with(auth));
            // Cross-site form post / fetch from a web page.
            let res = send(
                &app,
                "POST",
                "/api/v1/sessions",
                Some("master"),
                Some("https://evil.example"),
                None,
            )
            .await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            // WebSocket upgrade from a web page (CORS does not cover WS).
            let ws = Request::builder()
                .uri("/ws/v1/agent?token=master")
                .header(header::HOST, "127.0.0.1:9310")
                .header(header::ORIGIN, "http://attacker.test")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                app.clone().oneshot(ws).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
            // `Origin: null` (sandboxed iframe, file://) is foreign too.
            let res = send(
                &app,
                "GET",
                "/api/v1/health",
                Some("master"),
                Some("null"),
                None,
            )
            .await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            // The desktop app's own origin and origin-less clients pass.
            let res = send(
                &app,
                "GET",
                "/api/v1/health",
                Some("master"),
                Some("tauri://localhost"),
                None,
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK);
            let res = send(&app, "GET", "/api/v1/health", Some("master"), None, None).await;
            assert_eq!(res.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn test_agent_yolo_needs_master_token() {
        let auth = AuthState::new("master".into(), true);
        auth.store_pair_token(
            "pairing".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let app = crate::api::build_router(state_with(auth));
        let body = serde_json::json!({ "task": "do it", "yolo": true });
        let res = send(
            &app,
            "POST",
            "/api/v1/agent",
            Some("pairing"),
            None,
            Some(body),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(
            body_json(res).await["error"]
                .as_str()
                .unwrap()
                .contains("master")
        );
    }

    #[tokio::test]
    async fn test_own_settings_need_the_master_token_to_read_and_to_change() {
        let auth = AuthState::new("master".into(), true);
        auth.store_pair_token(
            "pairing".into(),
            chrono::Utc::now() + chrono::Duration::seconds(120),
        );
        let app = crate::api::build_router(state_with(auth));
        let file = crate::paths::config_dir().unwrap().join("config.toml");
        for (tool, args) in [
            ("fs", serde_json::json!({"operation": "cat", "path": file})),
            (
                "edit",
                serde_json::json!({
                    "operation": "replace", "file": file,
                    "old_string": "no such text", "new_string": "x"
                }),
            ),
            (
                "edit",
                serde_json::json!({
                    "path": file, "old_string": "no such text", "new_string": "x"
                }),
            ),
        ] {
            let call = |token| {
                let body = serde_json::json!({ "args": args.to_string() });
                let uri = format!("/api/v1/tools/{tool}");
                let app = app.clone();
                async move { send(&app, "POST", &uri, Some(token), None, Some(body)).await }
            };
            let res = call("pairing").await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            let error = body_json(res).await["error"].to_string();
            assert!(error.contains("master token"), "{error}");
            // With it, a change still needs an approval nobody can give here.
            if tool == "edit" {
                let error = body_json(call("master").await).await["error"].to_string();
                assert!(error.contains("requires approval"), "{error}");
            }
        }
    }

    // Decoded once, as the policy sees it, and not run as JSON text.
    #[tokio::test]
    async fn test_tool_arguments_may_be_json() {
        let app = crate::api::build_router(app_state("master", true));
        let args = serde_json::json!({ "command": "echo from-json" }).to_string();
        let res = send(
            &app,
            "POST",
            "/api/v1/tools/terminal",
            Some("master"),
            None,
            Some(serde_json::json!({ "args": args })),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await.to_string();
        assert!(
            body.contains("from-json") && !body.contains("command"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn test_agent_task_input_is_validated() {
        let app = crate::api::build_router(app_state("master", true));
        let res = send(
            &app,
            "POST",
            "/api/v1/agent",
            Some("master"),
            None,
            Some(serde_json::json!({ "task": "   " })),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let huge = "x".repeat(crate::api::MAX_AGENT_TASK_BYTES + 1);
        let res = send(
            &app,
            "POST",
            "/api/v1/agent",
            Some("master"),
            None,
            Some(serde_json::json!({ "task": huge })),
        )
        .await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn test_agent_concurrency_cap_and_list() {
        let state = app_state("master", true);
        {
            let mut tasks = state.running_tasks.write().await;
            for i in 0..crate::api::MAX_CONCURRENT_AGENT_TASKS {
                tasks.push(crate::api::AgentTask {
                    id: format!("t{i}"),
                    task: "busy".into(),
                    status: crate::api::AgentTaskStatus::Running,
                    result: None,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    updated_at: chrono::Utc::now().to_rfc3339(),
                });
            }
        }
        let app = crate::api::build_router(state);
        let res = send(
            &app,
            "POST",
            "/api/v1/agent",
            Some("master"),
            None,
            Some(serde_json::json!({ "task": "one more" })),
        )
        .await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);

        let res = send(&app, "GET", "/api/v1/agent", Some("master"), None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        assert_eq!(body["running"], crate::api::MAX_CONCURRENT_AGENT_TASKS);
        let tasks = body["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), crate::api::MAX_CONCURRENT_AGENT_TASKS);
        // Newest first.
        assert_eq!(
            tasks[0]["id"],
            format!("t{}", crate::api::MAX_CONCURRENT_AGENT_TASKS - 1)
        );
        assert_eq!(
            body["limits"]["max_concurrent"],
            crate::api::MAX_CONCURRENT_AGENT_TASKS
        );
        // Listing needs a token like everything else.
        let res = send(&app, "GET", "/api/v1/agent", None, None, None).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn test_evict_finished_tasks_keeps_running() {
        use crate::api::{AgentTask, AgentTaskStatus};
        let mk = |id: &str, status: AgentTaskStatus| AgentTask {
            id: id.into(),
            task: String::new(),
            status,
            result: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let mut tasks = vec![
            mk("run-old", AgentTaskStatus::Running),
            mk("done-1", AgentTaskStatus::Completed),
            mk("fail-2", AgentTaskStatus::Failed),
            mk("done-3", AgentTaskStatus::Completed),
        ];
        crate::api::handlers::evict_finished_tasks(&mut tasks, 2);
        let ids: Vec<_> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["run-old", "done-3"]);
    }

    #[tokio::test]
    async fn test_chat_rejects_traversal_session_ids() {
        let app = crate::api::build_router(app_state("master", true));
        for id in ["x/../../tmp/pwn", "..", "a/b", "a\\b", ""] {
            let res = send(
                &app,
                "POST",
                "/api/v1/chat",
                Some("master"),
                None,
                Some(serde_json::json!({ "message": "hi", "session_id": id })),
            )
            .await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{id:?}");
        }
        assert!(crate::api::valid_session_id("3f2a-uuid_1.2:tg"));
        assert!(!crate::api::valid_session_id(&"a".repeat(129)));
    }

    #[test]
    fn test_socket_auth_expires_with_pairing_token() {
        let auth = AuthState::new("master".into(), true);
        auth.store_pair_token(
            "pairing".into(),
            chrono::Utc::now() + chrono::Duration::milliseconds(30),
        );
        let uri: axum::http::Uri = "/ws/v1/chat?token=pairing".parse().unwrap();
        let sock = SocketAuth::from_parts(Some(&auth), &HeaderMap::new(), &uri);
        assert!(!sock.master);
        assert!(sock.still_valid(Some(&auth)));
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(
            !sock.still_valid(Some(&auth)),
            "expired pairing token must stop the socket"
        );

        let uri: axum::http::Uri = "/ws/v1/chat?token=master".parse().unwrap();
        let sock = SocketAuth::from_parts(Some(&auth), &HeaderMap::new(), &uri);
        assert!(sock.master && sock.still_valid(Some(&auth)));
        assert!(!sock.still_valid(None));
        let off = AuthState::insecure_disabled("t");
        let sock = SocketAuth::from_parts(Some(&off), &HeaderMap::new(), &uri);
        assert!(sock.master && sock.still_valid(Some(&off)));
    }
}
