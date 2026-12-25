use crate::tab_manager::{
    constant_time_eq, html_escape, parse_run_request, ActResponse, DaemonError, DaemonSharedState,
    TabEvent, TabEventKind, TabManager,
};
use action_policy::{ActionOp, SafetyPolicy};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, Request, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Form, Json, Router,
};
use backend_trait::TakeoverInputEvent;
use futures_util::{SinkExt, StreamExt};
use semantic_ir::{
    wire::{encode_frame, WireError, WireMessage},
    BatchSummary, LoadingMode, SemanticDiff,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, watch, Semaphore};

static NEXT_WS_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
static BLOCKING_SEMAPHORE: Semaphore = Semaphore::const_new(64);
const MAX_UNIX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_UNIX_CONNECTIONS: usize = 64;
const MAX_WS_MESSAGE_BYTES: usize = 512 * 1024;
const MAX_BATCH_OPS: usize = 128;
const TAKEOVER_WS_COOKIE: &str = "swe_tk_ws";
const TAKEOVER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

#[derive(Clone)]
pub struct DaemonState {
    pub tabs: Arc<Mutex<TabManager>>,
    pub base_url: String,
    pub events: broadcast::Sender<TabEvent>,
    pub auth_token: Option<String>,
    pub admin_token: Option<String>,
    allowed_hosts: Option<Arc<Vec<String>>>,
    shared: DaemonSharedState,
    shutdown_rx: watch::Receiver<bool>,
}

fn never_shutdown() -> watch::Receiver<bool> {
    static TX: std::sync::OnceLock<watch::Sender<bool>> = std::sync::OnceLock::new();
    TX.get_or_init(|| watch::channel(false).0).subscribe()
}

impl DaemonState {
    pub fn new(tabs: Arc<Mutex<TabManager>>, base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let (events, shared) = {
            let mgr = lock_tabs(&tabs);
            (mgr.event_sender(), mgr.shared_state())
        };
        let allowed_hosts = allowed_hosts_from_base_url(&base_url).map(Arc::new);
        let shutdown_rx = never_shutdown();
        Self {
            tabs,
            base_url,
            events,
            auth_token: None,
            admin_token: None,
            allowed_hosts,
            shared,
            shutdown_rx,
        }
    }

    pub fn with_auth_token(mut self, token: Option<String>) -> Self {
        self.auth_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self
    }

    pub fn with_admin_token(mut self, token: Option<String>) -> Self {
        self.admin_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self
    }

    pub fn with_shutdown(mut self, shutdown_rx: watch::Receiver<bool>) -> Self {
        self.shutdown_rx = shutdown_rx;
        self
    }

    pub fn with_allowed_hosts(mut self, allowed_hosts: Option<Vec<String>>) -> Self {
        self.allowed_hosts = allowed_hosts.map(Arc::new);
        self
    }
}

fn allowed_hosts_from_base_url(base_url: &str) -> Option<Vec<String>> {
    let parsed = url::Url::parse(base_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .map(|h| {
            h.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if host == "0.0.0.0" || host == "::" {
        return None;
    }
    let mut allowed = vec![
        "127.0.0.1".to_string(),
        "localhost".to_string(),
        "::1".to_string(),
    ];
    if !host.is_empty() && !allowed.iter().any(|h| h == &host) {
        allowed.push(host);
    }
    Some(allowed)
}

fn parse_host_and_port(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        let host = addr.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = if after.is_empty() {
            None
        } else {
            let p = after.strip_prefix(':')?;
            Some(p.parse::<u16>().ok()?)
        };
        return Some((host, port));
    }
    if trimmed.matches(':').count() == 1 {
        let (h, p) = trimmed.split_once(':')?;
        let host = h.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        return Some((host, Some(p.parse::<u16>().ok()?)));
    }
    let host = trimmed.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some((host, None))
}

fn origin_matches_host(origin_raw: &str, host_raw: Option<&str>) -> bool {
    let Ok(origin) = url::Url::parse(origin_raw.trim()) else {
        return false;
    };
    if !matches!(origin.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host_raw) = origin.host_str() else {
        return false;
    };
    let origin_host = origin_host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let Some(origin_port) = origin.port_or_known_default() else {
        return false;
    };
    let Some(host_raw) = host_raw else {
        return false;
    };
    let Some((req_host, req_port)) = parse_host_and_port(host_raw) else {
        return false;
    };
    if origin_host != req_host {
        return false;
    }
    match req_port {
        Some(p) => origin_port == p,
        None => origin_port == 80 || origin_port == 443,
    }
}

fn check_same_origin(headers: &HeaderMap) -> Result<(), Response> {
    if let Some(origin_val) = headers.get(header::ORIGIN) {
        let origin_str = origin_val.to_str().unwrap_or("");
        let host_str = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        if !origin_matches_host(origin_str, host_str) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "forbidden: cross-origin request rejected"
                })),
            )
                .into_response());
        }
    }
    Ok(())
}

fn check_same_origin_required(headers: &HeaderMap) -> Result<(), Response> {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "forbidden: Origin header required for takeover WebSocket"
            })),
        )
            .into_response());
    };
    let origin_str = origin_val.to_str().unwrap_or("");
    let host_str = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !origin_matches_host(origin_str, host_str) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "forbidden: cross-origin takeover WebSocket rejected"
            })),
        )
            .into_response());
    }
    Ok(())
}

fn check_same_origin_post(headers: &HeaderMap) -> Result<(), Response> {
    check_same_origin(headers)?;
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !matches!(sfs, "same-origin" | "none") {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "forbidden: cross-site form submission rejected"
                })),
            )
                .into_response());
        }
    }
    Ok(())
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

fn require_policy_admin(st: &DaemonState, headers: &HeaderMap) -> Result<(), Response> {
    let locked = st.shared.policy_locked.load(Ordering::SeqCst);
    let Some(ref expected) = st.admin_token else {
        if locked {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "forbidden: policy is locked by operator --policy; configure --admin-token (SWE_ADMIN_TOKEN) or approve actions via the /takeover/{token} UI"
                })),
            )
                .into_response());
        }
        return Ok(());
    };
    let header_tok = headers
        .get("x-swe-admin-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let bearer_tok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer_token);
    let matched = header_tok.is_some_and(|t| constant_time_eq(expected.as_bytes(), t.as_bytes()))
        || bearer_tok.is_some_and(|t| constant_time_eq(expected.as_bytes(), t.as_bytes()));
    if matched {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "forbidden: valid X-SWE-Admin-Token required to modify policy or approve tokens"
            })),
        )
            .into_response())
    }
}

fn apply_takeover_security_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(TAKEOVER_CSP),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

/// Spawns a background tokio task that periodically auto-throttles idle unsubscribed tabs
/// and sweeps expired takeover tokens.
pub fn spawn_idle_throttler(
    tabs: Arc<Mutex<TabManager>>,
    idle_threshold: Duration,
    sweep_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    spawn_idle_throttler_with_shutdown(tabs, idle_threshold, sweep_interval, never_shutdown())
}

pub fn spawn_idle_throttler_with_shutdown(
    tabs: Arc<Mutex<TabManager>>,
    idle_threshold: Duration,
    sweep_interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let threshold_ms = idle_threshold.as_millis() as u64;
    let interval_dur = sweep_interval.max(Duration::from_millis(10));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval_dur);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip the immediate t=0 tick.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let mut mgr = lock_tabs(&tabs);
                    let throttled = mgr.throttle_idle_tabs(threshold_ms, now);
                    let expired_tk = mgr.sweep_expired_takeovers();
                    if throttled > 0 || expired_tk > 0 {
                        tracing::debug!(throttled, expired_tk, "auto-throttled idle tabs / swept expired takeovers");
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

/// Closes the tabs of runs that nobody continues, dropping slow browser backends outside
/// `Mutex<TabManager>` on a blocking thread so the Tokio runtime never stalls.
pub fn spawn_run_sweeper(tabs: Arc<Mutex<TabManager>>) -> tokio::task::JoinHandle<()> {
    spawn_run_sweeper_with_shutdown(tabs, never_shutdown())
}

pub fn spawn_run_sweeper_with_shutdown(
    tabs: Arc<Mutex<TabManager>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    let removed = {
                        let mut mgr = lock_tabs(&tabs);
                        mgr.sweep_expired_takeovers();
                        mgr.take_idle_run_entries(now)
                    };
                    if !removed.is_empty() {
                        let _ = tokio::task::spawn_blocking(move || drop(removed)).await;
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

pub async fn serve_http(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app).await
}

pub async fn serve_http_with_shutdown<F>(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: F,
) -> std::io::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

pub fn build_router(state: DaemonState) -> Router {
    let public_routes = Router::new()
        .route("/health", get(health))
        .route("/takeover/{token}", get(render_takeover))
        .route("/takeover/{token}/ws", get(takeover_ws_upgrade))
        .route(
            "/takeover/{token}/approvals/{approval}",
            post(answer_approval),
        )
        .route("/takeover/{token}/run", post(answer_run))
        .route("/takeover/{token}/handback", post(handback_takeover));

    let protected_routes = Router::new()
        .route("/tabs", get(list_tabs).post(open_tab))
        .route("/run", post(run))
        .route("/tabs/{id}", delete(close_tab))
        .route("/tabs/{id}/hibernate", post(hibernate_tab))
        .route("/tabs/{id}/snapshot", get(get_snapshot))
        .route("/tabs/{id}/navigate", post(navigate_tab))
        .route("/tabs/{id}/act", post(act_tab))
        .route("/tabs/{id}/peek/{handle}", get(peek_tab))
        .route("/tabs/{id}/loading_mode", post(set_loading_mode))
        .route("/tabs/{id}/policy", post(configure_policy))
        .route("/tabs/{id}/policy/approve", post(approve_policy))
        .route("/tabs/{id}/takeover", post(start_takeover))
        .route("/ws/{id}", get(ws_upgrade))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ))
        .layer(middleware::from_fn(reject_cross_origin));

    public_routes
        .merge(protected_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            validate_host_header,
        ))
        .with_state(state)
}

async fn validate_host_header(
    State(state): State<DaemonState>,
    req: Request,
    next: Next,
) -> Response {
    let mut host_iter = req.headers().get_all(header::HOST).iter();
    let Some(host_hdr) = host_iter.next() else {
        if state.allowed_hosts.is_some() {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "forbidden: missing Host header" })),
            )
                .into_response();
        }
        return next.run(req).await;
    };
    if host_iter.next().is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "forbidden: duplicate Host header" })),
        )
            .into_response();
    }
    let Ok(host_str) = host_hdr.to_str() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "forbidden: malformed Host header" })),
        )
            .into_response();
    };
    let Some((host, _)) = parse_host_and_port(host_str) else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "forbidden: invalid Host header" })),
        )
            .into_response();
    };
    if let Some(ref allowed) = state.allowed_hosts {
        if !allowed.iter().any(|h| h == &host) {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "forbidden: Host header not allowed (DNS rebinding protection)"
                })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

async fn reject_cross_origin(req: Request, next: Next) -> Response {
    if let Err(resp) = check_same_origin(req.headers()) {
        return resp;
    }
    next.run(req).await
}

async fn require_bearer_auth(
    State(state): State<DaemonState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(ref expected) = state.auth_token else {
        return next.run(req).await;
    };

    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_bearer_token);

    match provided {
        Some(tok) if constant_time_eq(expected.as_bytes(), tok.as_bytes()) => next.run(req).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(serde_json::json!({
                "error": "unauthorized: valid Authorization: Bearer token required"
            })),
        )
            .into_response(),
    }
}

fn extract_bearer_token(auth_header: &str) -> Option<&str> {
    let (scheme, rest) = auth_header.trim().split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

fn lock_tabs(tabs: &Arc<Mutex<TabManager>>) -> std::sync::MutexGuard<'_, TabManager> {
    tabs.lock().unwrap_or_else(|e| e.into_inner())
}

async fn run_blocking<T, F>(f: F) -> Result<T, DaemonError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, DaemonError> + Send + 'static,
{
    let _permit = BLOCKING_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| DaemonError::InvalidArgument(format!("worker limiter closed: {e}")))?;
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| DaemonError::InvalidArgument(format!("worker task failed: {e}")))?
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    active_tabs: usize,
    hibernated_tabs: usize,
    max_tabs: usize,
}

async fn health(State(st): State<DaemonState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        active_tabs: st.shared.live_tabs.load(Ordering::SeqCst),
        hibernated_tabs: st.shared.hibernated_tabs.load(Ordering::SeqCst),
        max_tabs: st.shared.max_tabs,
    })
}

async fn list_tabs(State(st): State<DaemonState>) -> impl IntoResponse {
    let mgr = lock_tabs(&st.tabs);
    Json(mgr.list_tabs())
}

#[derive(Deserialize)]
struct OpenTabReq {
    url: Option<String>,
    html: Option<String>,
    profile: Option<String>,
    loading_mode: Option<LoadingMode>,
    #[serde(default)]
    alerts_subscribed: bool,
}

async fn open_tab(
    State(st): State<DaemonState>,
    Json(req): Json<OpenTabReq>,
) -> Result<impl IntoResponse, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    let snap = run_blocking(move || {
        TabManager::open_tab_concurrent(
            &tabs,
            req.url.as_deref(),
            req.html.as_deref(),
            req.profile.as_deref(),
            req.loading_mode,
            req.alerts_subscribed,
        )
    })
    .await?;
    Ok((StatusCode::CREATED, Json(snap)))
}

async fn close_tab(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    run_blocking(move || TabManager::close_tab_concurrent(&tabs, &id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn hibernate_tab(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    let summary = run_blocking(move || TabManager::hibernate_tab_concurrent(&tabs, &id)).await?;
    Ok(Json(summary))
}

#[derive(Deserialize)]
struct SnapshotQuery {
    format: Option<String>,
}

async fn get_snapshot(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
    Query(q): Query<SnapshotQuery>,
) -> Result<Response, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    if q.format.as_deref() == Some("binary") {
        let bytes =
            run_blocking(move || TabManager::snapshot_binary_concurrent(&tabs, &id)).await?;
        return Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response());
    }
    if q.format.as_deref() == Some("text") {
        let snap = run_blocking(move || TabManager::snapshot_concurrent(&tabs, &id)).await?;
        return Ok((
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            snap.shorthand,
        )
            .into_response());
    }
    let snap = run_blocking(move || TabManager::snapshot_concurrent(&tabs, &id)).await?;
    Ok(Json(snap).into_response())
}

#[derive(Deserialize)]
struct NavigateReq {
    url: String,
}

async fn navigate_tab(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
    Json(req): Json<NavigateReq>,
) -> Result<impl IntoResponse, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    let snap =
        run_blocking(move || TabManager::navigate_concurrent(&tabs, &id, &req.url, None)).await?;
    Ok(Json(snap))
}

#[derive(Deserialize)]
struct ActReq {
    #[serde(default)]
    batch: Vec<ActionOp>,
    op: Option<ActionOp>,
    approval_token: Option<String>,
}

async fn act_tab(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
    Json(req): Json<ActReq>,
) -> Result<impl IntoResponse, ApiError> {
    let mut ops = req.batch;
    if let Some(single) = req.op {
        ops.push(single);
    }
    if ops.len() > MAX_BATCH_OPS {
        return Err(ApiError(DaemonError::InvalidArgument(format!(
            "batch exceeds maximum of {MAX_BATCH_OPS} operations"
        ))));
    }
    let approval = req.approval_token;
    let tabs = Arc::clone(&st.tabs);
    let res = run_blocking(move || {
        TabManager::act_concurrent(&tabs, &id, &ops, approval.as_deref(), None)
    })
    .await?;
    Ok(Json(res))
}

async fn run(
    State(st): State<DaemonState>,
    Json(raw): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let req = parse_run_request(raw).map_err(|e| ApiError(DaemonError::InvalidArgument(e)))?;
    let reply = run_blocking(move || TabManager::run_concurrent(&st.tabs, req)).await?;
    Ok(Json(reply))
}

#[derive(Deserialize)]
struct PeekQuery {
    max_dim: Option<u32>,
}

async fn peek_tab(
    State(st): State<DaemonState>,
    Path((id, handle)): Path<(String, u32)>,
    Query(q): Query<PeekQuery>,
) -> Result<Response, ApiError> {
    let max_dim = q.max_dim.unwrap_or(192);
    let tabs = Arc::clone(&st.tabs);
    let peek =
        run_blocking(move || TabManager::peek_concurrent(&tabs, &id, handle, max_dim)).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        peek.image_bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct LoadingModeReq {
    host_or_url: String,
    mode: LoadingMode,
}

async fn set_loading_mode(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
    Json(req): Json<LoadingModeReq>,
) -> Result<StatusCode, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    run_blocking(move || {
        TabManager::set_site_loading_mode_concurrent(&tabs, Some(&id), &req.host_or_url, req.mode)
    })
    .await?;
    Ok(StatusCode::OK)
}

async fn configure_policy(
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(policy): Json<SafetyPolicy>,
) -> Result<Response, ApiError> {
    if let Err(resp) = require_policy_admin(&st, &headers) {
        return Ok(resp);
    }
    let tabs = Arc::clone(&st.tabs);
    run_blocking(move || TabManager::configure_policy_concurrent(&tabs, &id, policy)).await?;
    Ok(StatusCode::OK.into_response())
}

#[derive(Deserialize)]
struct ApproveReq {
    token: String,
}

async fn approve_policy(
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ApproveReq>,
) -> Result<Response, ApiError> {
    if let Err(resp) = require_policy_admin(&st, &headers) {
        return Ok(resp);
    }
    let tabs = Arc::clone(&st.tabs);
    let approved =
        run_blocking(move || TabManager::approve_policy_token_concurrent(&tabs, &id, &req.token))
            .await?;
    Ok(Json(serde_json::json!({ "approved": approved })).into_response())
}

async fn start_takeover(
    State(st): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let base_url = st.base_url.clone();
    let tabs = Arc::clone(&st.tabs);
    let tk =
        run_blocking(move || TabManager::start_takeover_concurrent(&tabs, &id, &base_url)).await?;
    Ok(Json(tk))
}

async fn render_takeover(
    State(st): State<DaemonState>,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    let tabs = Arc::clone(&st.tabs);
    let tok_for_cookie = token.clone();
    let (html, ws_key) =
        run_blocking(move || TabManager::render_takeover_view_concurrent(&tabs, &token)).await?;
    let mut resp = Html(html).into_response();
    apply_takeover_security_headers(&mut resp);
    let secure_attr = if st.base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{TAKEOVER_WS_COOKIE}={ws_key}; HttpOnly; SameSite=Strict; Path=/takeover/{tok_for_cookie}{secure_attr}"
    );
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    Ok(resp)
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    key: String,
    answer: String,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    step: Option<usize>,
}

#[derive(Deserialize)]
struct HandbackForm {
    #[serde(default)]
    key: String,
}

async fn answer_approval(
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path((token, approval)): Path<(String, String)>,
    Form(form): Form<Answer>,
) -> Result<Response, ApiError> {
    if let Err(resp) = check_same_origin_post(&headers) {
        return Ok(resp);
    }
    let page = format!("/takeover/{token}");
    let approve = form.answer == "approve";
    if !approve && form.answer != "deny" {
        return Err(ApiError(DaemonError::InvalidArgument("bad answer".into())));
    }
    if let Err(err) = st.shared.check_form_key(&token, &form.key) {
        return match err {
            DaemonError::Refused(msg) => Ok((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response()),
            other => Err(ApiError(other)),
        };
    }
    run_blocking(move || {
        TabManager::answer_approval_concurrent(&st.tabs, &token, &approval, approve)
    })
    .await?;
    let mut resp = Redirect::to(&page).into_response();
    resp.headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

/// The answer of a person to whether a step of a run has happened.
async fn answer_run(
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Form(form): Form<Answer>,
) -> Result<Response, ApiError> {
    if let Err(resp) = check_same_origin_post(&headers) {
        return Ok(resp);
    }
    let page = format!("/takeover/{token}");
    let happened = form.answer == "happened";
    if !happened && form.answer != "again" {
        return Err(ApiError(DaemonError::InvalidArgument("bad answer".into())));
    }
    if let Err(err) = st.shared.check_form_key(&token, &form.key) {
        return match err {
            DaemonError::Refused(msg) => Ok((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response()),
            other => Err(ApiError(other)),
        };
    }
    let expected_run_id = form
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let expected_step = form.step;
    if expected_run_id.is_none() || expected_step.is_none() {
        return Err(ApiError(DaemonError::Refused(
            "stale or incomplete takeover form (missing run_id/step); reload the takeover page"
                .into(),
        )));
    }
    run_blocking(move || {
        TabManager::answer_run_checked_concurrent(
            &st.tabs,
            &token,
            happened,
            expected_run_id.as_deref(),
            expected_step,
        )
    })
    .await?;
    let mut resp = Redirect::to(&page).into_response();
    resp.headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn handback_takeover(
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Form(form): Form<HandbackForm>,
) -> Result<Response, ApiError> {
    if let Err(resp) = check_same_origin_post(&headers) {
        return Ok(resp);
    }
    if let Err(err) = st.shared.check_form_key(&token, &form.key) {
        return match err {
            DaemonError::Refused(msg) => Ok((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response()),
            other => Err(ApiError(other)),
        };
    }
    let tabs = Arc::clone(&st.tabs);
    let tab_id =
        run_blocking(move || TabManager::end_takeover_by_token_concurrent(&tabs, &token)).await?;
    let safe_id = html_escape(&tab_id);
    let mut resp = Html(format!(
        "<!DOCTYPE html><html><body style='font-family:system-ui;padding:32px;'><h2>Handed back tab <code>{safe_id}</code> to agent</h2><p>Zero-paint lean mode restored. You may close this window.</p></body></html>"
    ))
    .into_response();
    apply_takeover_security_headers(&mut resp);
    Ok(resp)
}

/// Interactive WebSocket endpoint at `/takeover/{token}/ws` streaming live CDP screencast frames
/// and forwarding mouse/keyboard/wheel/navigation events into that single browser tab.
async fn takeover_ws_upgrade(
    ws: WebSocketUpgrade,
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    if let Err(resp) = check_same_origin_required(&headers) {
        return Ok(resp);
    }
    let ws_cookie = extract_cookie(&headers, TAKEOVER_WS_COOKIE).unwrap_or("");
    if let Err(err) = st.shared.check_ws_key(&token, ws_cookie) {
        return match err {
            DaemonError::Refused(msg) => Ok((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response()),
            other => Err(ApiError(other)),
        };
    }
    let (tab_id, bridge) = st.shared.takeover_bridge_for_token(&token)?;
    Ok(ws
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_takeover_ws(socket, st, token, tab_id, bridge)))
}

async fn handle_takeover_ws(
    socket: WebSocket,
    state: DaemonState,
    token: String,
    tab_id: String,
    bridge: Option<Arc<dyn backend_trait::TakeoverBridge>>,
) {
    let (mut sender, mut receiver) = socket.split();

    let Some(bridge) = bridge else {
        let _ = sender
            .send(Message::Text(
                serde_json::json!({
                    "type": "error",
                    "message": "active backend does not support interactive screencast streaming"
                })
                .to_string()
                .into(),
            ))
            .await;
        return;
    };

    struct ScreencastViewerGuard {
        bridge: Arc<dyn backend_trait::TakeoverBridge>,
    }
    impl Drop for ScreencastViewerGuard {
        fn drop(&mut self) {
            self.bridge.release_screencast_viewer();
        }
    }
    bridge.acquire_screencast_viewer();
    let _viewer_guard = ScreencastViewerGuard {
        bridge: Arc::clone(&bridge),
    };

    let (vw, vh) = bridge.viewport_size();
    let tok_init = token.clone();
    let tabs_init = Arc::clone(&state.tabs);
    if let Ok(snap) = run_blocking(move || {
        TabManager::snapshot_by_takeover_token_concurrent(&tabs_init, &tok_init)
    })
    .await
    {
        let _ = sender
            .send(Message::Text(
                serde_json::json!({
                    "type": "init",
                    "tab_id": tab_id,
                    "url": snap.url,
                    "version": snap.version,
                    "width_px": vw,
                    "height_px": vh,
                    "shorthand": snap.shorthand,
                })
                .to_string()
                .into(),
            ))
            .await;
    }

    if let Some(frame) = bridge.latest_frame() {
        if sender
            .send(Message::Text(
                serde_json::json!({
                    "type": "frame",
                    "data_base64": frame.data_base64,
                    "mime_type": frame.mime_type,
                    "width_px": frame.width_px,
                    "height_px": frame.height_px,
                    "timestamp_ms": frame.timestamp_ms,
                })
                .to_string()
                .into(),
            ))
            .await
            .is_err()
        {
            return;
        }
    }

    let mut frame_rx = bridge.subscribe_frames();
    let mut token_check = tokio::time::interval(Duration::from_millis(750));
    token_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut shutdown_rx = state.shutdown_rx.clone();

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
            _ = token_check.tick() => {
                if !state.shared.is_takeover_token_valid(&token) {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
            frame_res = frame_rx.recv() => {
                match frame_res {
                    Ok(frame) => {
                        if !state.shared.is_takeover_token_valid(&token) {
                            let _ = sender.send(Message::Close(None)).await;
                            break;
                        }
                        if sender
                            .send(Message::Text(
                                serde_json::json!({
                                    "type": "frame",
                                    "data_base64": frame.data_base64,
                                    "mime_type": frame.mime_type,
                                    "width_px": frame.width_px,
                                    "height_px": frame.height_px,
                                    "timestamp_ms": frame.timestamp_ms,
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            maybe_msg = receiver.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                match msg {
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if sender.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(text) => {
                        if !state.shared.is_takeover_token_valid(&token) {
                            let _ = sender.send(Message::Close(None)).await;
                            break;
                        }
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        if val.get("type").and_then(|v| v.as_str()) == Some("refresh_semantic") {
                            let tok_ref = token.clone();
                            let tabs_ref = Arc::clone(&state.tabs);
                            if let Ok(snap) = run_blocking(move || {
                                TabManager::snapshot_by_takeover_token_concurrent(&tabs_ref, &tok_ref)
                            })
                            .await
                            {
                                let _ = sender
                                    .send(Message::Text(
                                        serde_json::json!({
                                            "type": "semantic",
                                            "url": snap.url,
                                            "version": snap.version,
                                            "shorthand": snap.shorthand,
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            continue;
                        }
                        if let Ok(input_ev) = serde_json::from_value::<TakeoverInputEvent>(val) {
                            if let TakeoverInputEvent::Navigate { ref url } = input_ev {
                                let nav_url = url.clone();
                                let tok_nav = token.clone();
                                let tabs_nav = Arc::clone(&state.tabs);
                                if let Err(err) = run_blocking(move || {
                                    TabManager::check_takeover_navigate_url_concurrent(
                                        &tabs_nav, &tok_nav, &nav_url,
                                    )
                                })
                                .await
                                {
                                    let _ = sender
                                        .send(Message::Text(
                                            serde_json::json!({
                                                "type": "error",
                                                "message": err.to_string()
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                    continue;
                                }
                            }
                            let is_go_back = matches!(input_ev, TakeoverInputEvent::GoBack);
                            let send_res = if is_go_back {
                                let b = Arc::clone(&bridge);
                                tokio::task::spawn_blocking(move || b.send_input(input_ev))
                                    .await
                                    .unwrap_or_else(|e| {
                                        Err(backend_trait::BackendError::Unavailable(e.to_string()))
                                    })
                            } else {
                                bridge.send_input(input_ev)
                            };
                            if let Err(err) = send_res {
                                let _ = sender
                                    .send(Message::Text(
                                        serde_json::json!({
                                            "type": "error",
                                            "message": err.to_string()
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            } else if is_go_back {
                                let tok_back = token.clone();
                                let tabs_back = Arc::clone(&state.tabs);
                                if let Err(err) = run_blocking(move || {
                                    TabManager::check_takeover_current_url_concurrent(
                                        &tabs_back, &tok_back,
                                    )
                                })
                                .await
                                {
                                    let _ = sender
                                        .send(Message::Text(
                                            serde_json::json!({
                                                "type": "error",
                                                "message": err.to_string()
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
struct WsQuery {
    binary: Option<bool>,
    subscribe: Option<bool>,
    alerts: Option<bool>,
}

/// WebSocket stream supporting BOTH Layer 1 binary `SWE1` frames and Layer 2 compact text shorthand,
/// plus live push fan-out for `diff` and `alert` events across concurrent HTTP/MCP/WS clients.
async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(st): State<DaemonState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<WsQuery>,
) -> Response {
    if let Err(resp) = check_same_origin(&headers) {
        return resp;
    }
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_ws(socket, st, id, query))
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsClientMsg {
    Snapshot {
        #[serde(default)]
        binary: bool,
    },
    Act {
        batch: Vec<ActionOp>,
        approval_token: Option<String>,
        #[serde(default)]
        binary: bool,
    },
    Navigate {
        url: String,
        #[serde(default)]
        binary: bool,
    },
    Peek {
        handle: u32,
        max_dim: Option<u32>,
    },
    Subscribe {
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default)]
        binary: Option<bool>,
    },
    Unsubscribe,
}

/// Encodes an `ActResponse` into a guaranteed valid `SWE1` binary frame so binary clients
/// can never hang even when `act_res.diff` is `None`.
pub(crate) fn encode_act_binary_response(act_res: &ActResponse) -> Result<Vec<u8>, WireError> {
    if let Some(ref diff) = act_res.diff {
        encode_frame(&WireMessage::Diff(diff.clone()))
    } else if act_res.halt.is_some() || act_res.latest_frame.is_none() {
        encode_frame(&WireMessage::Diff(SemanticDiff {
            from_version: act_res.version,
            to_version: act_res.version,
            settled_ms: 0,
            viewport: act_res
                .latest_frame
                .as_ref()
                .map(|f| f.viewport)
                .unwrap_or_default(),
            batch: Some(BatchSummary {
                completed: act_res.completed,
                total: act_res.total,
                halted_reason: act_res.halt.as_ref().map(|h| h.short_description()),
            }),
            ops: Vec::new(),
            alerts: Vec::new(),
            suppressed_noise_events: 0,
        }))
    } else if let Some(ref frame) = act_res.latest_frame {
        encode_frame(&WireMessage::Snapshot(frame.clone()))
    } else {
        encode_frame(&WireMessage::Diff(SemanticDiff {
            from_version: act_res.version,
            to_version: act_res.version,
            settled_ms: 0,
            viewport: Default::default(),
            batch: Some(BatchSummary {
                completed: act_res.completed,
                total: act_res.total,
                halted_reason: act_res.halt.as_ref().map(|h| h.short_description()),
            }),
            ops: Vec::new(),
            alerts: Vec::new(),
            suppressed_noise_events: 0,
        }))
    }
}

async fn send_tab_event(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    ev: &TabEvent,
    stream_binary: bool,
) -> bool {
    let msg = match &ev.kind {
        TabEventKind::Diff {
            diff,
            diff_shorthand,
            completed,
            total,
            halt,
            version,
        } => {
            if stream_binary {
                match encode_frame(&WireMessage::Diff(diff.clone())) {
                    Ok(bin) => Message::Binary(bin.into()),
                    Err(e) => Message::Text(
                        serde_json::json!({ "type": "error", "message": e.to_string() })
                            .to_string()
                            .into(),
                    ),
                }
            } else {
                Message::Text(
                    serde_json::json!({
                        "type": "diff",
                        "tab_id": ev.tab_id,
                        "completed": completed,
                        "total": total,
                        "halt": halt,
                        "diff_shorthand": diff_shorthand,
                        "version": version,
                    })
                    .to_string()
                    .into(),
                )
            }
        }
        TabEventKind::Alert {
            alert,
            shorthand,
            version,
        } => {
            if stream_binary {
                match encode_frame(&WireMessage::Alert(alert.clone())) {
                    Ok(bin) => Message::Binary(bin.into()),
                    Err(e) => Message::Text(
                        serde_json::json!({ "type": "error", "message": e.to_string() })
                            .to_string()
                            .into(),
                    ),
                }
            } else {
                Message::Text(
                    serde_json::json!({
                        "type": "alert",
                        "tab_id": ev.tab_id,
                        "version": version,
                        "alert": alert,
                        "shorthand": shorthand,
                    })
                    .to_string()
                    .into(),
                )
            }
        }
    };
    sender.send(msg).await.is_ok()
}

async fn handle_ws(socket: WebSocket, state: DaemonState, tab_id: String, query: WsQuery) {
    let (mut sender, mut receiver) = socket.split();
    let client_id = NEXT_WS_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    let mut stream_binary = query.binary.unwrap_or(false);

    // Atomically snapshot the tab, subscribe to the event broadcast channel, and register
    // active WS subscriber status under THIS tab's per-tab lock on `spawn_blocking` so no
    // pre-snapshot stale events race in AND sibling tabs / Tokio worker threads never block!
    let initial = {
        let tabs_init = Arc::clone(&state.tabs);
        let tid = tab_id.clone();
        let events_init = state.events.clone();
        let sub_override = query.subscribe.or(query.alerts);
        run_blocking(move || {
            TabManager::ws_connect_snapshot_concurrent(&tabs_init, &tid, sub_override, &events_init)
        })
        .await
    };

    let (mut subscribed, mut event_rx, mut sub_guard) = match initial {
        Ok((snap, subscribed_init, rx, guard)) => {
            let send_res =
                if stream_binary {
                    match encode_frame(&WireMessage::Snapshot(snap.frame)) {
                        Ok(bin) => sender.send(Message::Binary(bin.into())).await,
                        Err(err) => sender
                            .send(Message::Text(
                                serde_json::json!({ "type": "error", "message": err.to_string() })
                                    .to_string()
                                    .into(),
                            ))
                            .await,
                    }
                } else {
                    sender
                        .send(Message::Text(
                            serde_json::json!({
                                "type": "snapshot",
                                "tab_id": snap.tab_id,
                                "version": snap.version,
                                "shorthand": snap.shorthand,
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                };
            if send_res.is_err() {
                return;
            }
            (subscribed_init, rx, guard)
        }
        Err(err) => {
            let _ = sender
                .send(Message::Text(
                    serde_json::json!({ "type": "error", "message": err.to_string() })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
    };

    let mut shutdown_rx = state.shutdown_rx.clone();
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                }
            }
            maybe_msg = receiver.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                match msg {
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if sender.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(text) => {
                        let parsed: Result<WsClientMsg, _> = serde_json::from_str(&text);
                        let Ok(cmd) = parsed else {
                            let _ = sender
                                .send(Message::Text(
                                    serde_json::json!({ "type": "error", "message": "invalid JSON command" })
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                            continue;
                        };

                        match cmd {
                            WsClientMsg::Subscribe { enabled, binary } => {
                                subscribed = enabled;
                                if let Some(b) = binary {
                                    stream_binary = b;
                                }
                                sub_guard.set_active(subscribed);
                                let _ = sender
                                    .send(Message::Text(
                                        serde_json::json!({
                                            "type": "subscribed",
                                            "tab_id": tab_id,
                                            "enabled": subscribed,
                                            "binary": stream_binary,
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            WsClientMsg::Unsubscribe => {
                                subscribed = false;
                                sub_guard.set_active(false);
                                let _ = sender
                                    .send(Message::Text(
                                        serde_json::json!({
                                            "type": "subscribed",
                                            "tab_id": tab_id,
                                            "enabled": false,
                                            "binary": stream_binary,
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            WsClientMsg::Snapshot { binary } => {
                                let tabs_c = Arc::clone(&state.tabs);
                                let tid = tab_id.clone();
                                let res = run_blocking(move || {
                                    if binary {
                                        TabManager::snapshot_binary_concurrent(&tabs_c, &tid)
                                            .map(|b| (Some(b), None))
                                    } else {
                                        TabManager::snapshot_concurrent(&tabs_c, &tid)
                                            .map(|s| (None, Some(s)))
                                    }
                                })
                                .await;
                                match res {
                                    Ok((Some(bin), _)) => {
                                        let _ = sender.send(Message::Binary(bin.into())).await;
                                    }
                                    Ok((_, Some(snap))) => {
                                        let _ = sender
                                            .send(Message::Text(
                                                serde_json::json!({
                                                    "type": "snapshot",
                                                    "tab_id": snap.tab_id,
                                                    "version": snap.version,
                                                    "shorthand": snap.shorthand,
                                                })
                                                .to_string()
                                                .into(),
                                            ))
                                            .await;
                                    }
                                    Err(err) => {
                                        let _ = sender
                                            .send(Message::Text(
                                                serde_json::json!({ "type": "error", "message": err.to_string() })
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                            WsClientMsg::Navigate { url, binary } => {
                                let tabs_c = Arc::clone(&state.tabs);
                                let tid = tab_id.clone();
                                let res = run_blocking(move || {
                                    TabManager::navigate_concurrent(
                                        &tabs_c,
                                        &tid,
                                        &url,
                                        Some(client_id),
                                    )
                                })
                                .await;
                                match res {
                                    Ok(snap) => {
                                        if binary {
                                            match encode_frame(&WireMessage::Snapshot(snap.frame)) {
                                                Ok(bin) => {
                                                    let _ = sender.send(Message::Binary(bin.into())).await;
                                                }
                                                Err(err) => {
                                                    let _ = sender
                                                        .send(Message::Text(
                                                            serde_json::json!({ "type": "error", "message": err.to_string() })
                                                                .to_string()
                                                                .into(),
                                                        ))
                                                        .await;
                                                }
                                            }
                                        } else {
                                            let _ = sender
                                                .send(Message::Text(
                                                    serde_json::json!({
                                                        "type": "snapshot",
                                                        "tab_id": snap.tab_id,
                                                        "version": snap.version,
                                                        "shorthand": snap.shorthand,
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await;
                                        }
                                    }
                                    Err(err) => {
                                        let _ = sender
                                            .send(Message::Text(
                                                serde_json::json!({ "type": "error", "message": err.to_string() })
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await;
                                    }
                                }
                            }
                            WsClientMsg::Act {
                                batch,
                                approval_token,
                                binary,
                            } => {
                                if batch.len() > MAX_BATCH_OPS {
                                    let _ = sender
                                        .send(Message::Text(
                                            serde_json::json!({
                                                "type": "error",
                                                "message": format!("batch exceeds maximum of {MAX_BATCH_OPS} operations")
                                            })
                                            .to_string()
                                            .into(),
                                        ))
                                        .await;
                                    continue;
                                }
                                let tabs_c = Arc::clone(&state.tabs);
                                let tid = tab_id.clone();
                                let res = run_blocking(move || {
                                    TabManager::act_concurrent(
                                        &tabs_c,
                                        &tid,
                                        &batch,
                                        approval_token.as_deref(),
                                        Some(client_id),
                                    )
                                })
                                .await;
                                match res {
                                    Ok(act_res) => {
                                        if binary {
                                            match encode_act_binary_response(&act_res) {
                                                Ok(bin) => {
                                                    let _ = sender.send(Message::Binary(bin.into())).await;
                                                }
                                                Err(err) => {
                                                    let _ = sender
                                                        .send(Message::Text(
                                                            serde_json::json!({ "type": "error", "message": err.to_string() })
                                                                .to_string()
                                                                .into(),
                                                        ))
                                                        .await;
                                                }
                                            }
                                        } else {
                                            let _ = sender
                                                .send(Message::Text(
                                                    serde_json::json!({
                                                        "type": "diff",
                                                        "completed": act_res.completed,
                                                        "total": act_res.total,
                                                        "halt": act_res.halt,
                                                        "diff_shorthand": act_res.diff_shorthand,
                                                        "version": act_res.version,
                                                    })
                                                    .to_string()
                                                    .into(),
                                                ))
                                                .await;
                                        }
                                    }
                                    Err(err) => {
                                        let _ = sender
                                            .send(Message::Text(
                                                serde_json::json!({ "type": "error", "message": err.to_string() })
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await;
                                    }
                                }
                            }
                            WsClientMsg::Peek { handle, max_dim } => {
                                let tabs_c = Arc::clone(&state.tabs);
                                let tid = tab_id.clone();
                                let dim = max_dim.unwrap_or(192);
                                let res = run_blocking(move || {
                                    TabManager::peek_concurrent(&tabs_c, &tid, handle, dim)
                                })
                                .await;
                                match res {
                                    Ok(peek) => match encode_frame(&WireMessage::Peek(peek)) {
                                        Ok(bin) => {
                                            let _ = sender.send(Message::Binary(bin.into())).await;
                                        }
                                        Err(err) => {
                                            let _ = sender
                                                .send(Message::Text(
                                                    serde_json::json!({ "type": "error", "message": err.to_string() })
                                                        .to_string()
                                                        .into(),
                                                ))
                                                .await;
                                        }
                                    },
                                    Err(err) => {
                                        let _ = sender
                                            .send(Message::Text(
                                                serde_json::json!({ "type": "error", "message": err.to_string() })
                                                    .to_string()
                                                    .into(),
                                            ))
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            recv_res = event_rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if !subscribed || ev.tab_id != tab_id || ev.source_client == Some(client_id) {
                            continue;
                        }
                        if !send_tab_event(&mut sender, &ev, stream_binary).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if subscribed {
                            if stream_binary {
                                // Emit an authoritative lossless SWE1 Snapshot resync frame so
                                // lagged binary subscribers never remain silently out of sync.
                                let resync = lock_tabs(&state.tabs).latest_live_frame(&tab_id);
                                if let Some(frame) = resync {
                                    if let Ok(bin) = encode_frame(&WireMessage::Snapshot(frame)) {
                                        if sender.send(Message::Binary(bin.into())).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            } else if sender
                                .send(Message::Text(
                                    serde_json::json!({
                                        "type": "warning",
                                        "message": format!("dropped {skipped} lagged events; request snapshot to resync")
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Safely binds a Unix domain socket at `socket_path`, verifying any existing path is actually
/// a socket before unlinking it and setting owner-only `0600` permissions on the bound socket.
pub fn bind_unix_socket(socket_path: &std::path::Path) -> std::io::Result<UnixListener> {
    match std::fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if !meta.file_type().is_socket() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!(
                            "refusing to unlink non-socket path `{}`",
                            socket_path.display()
                        ),
                    ));
                }
            }
            std::fs::remove_file(socket_path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let listener = UnixListener::bind(socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_until(b'\n', buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Ok(Some(true));
    }
    Ok(Some(false))
}

/// Local Unix domain socket IPC server for ultra-low-latency binary (`SWE1`) & text streaming.
pub async fn serve_unix_socket(
    socket_path: &std::path::Path,
    tabs: Arc<Mutex<TabManager>>,
) -> std::io::Result<()> {
    let listener = bind_unix_socket(socket_path)?;
    serve_unix_listener(listener, tabs, None).await
}

/// Serves an already-bound `UnixListener`, enforcing optional `auth_token`, a connection cap,
/// and a 2 MiB line cap.
pub async fn serve_unix_listener(
    listener: UnixListener,
    tabs: Arc<Mutex<TabManager>>,
    auth_token: Option<String>,
) -> std::io::Result<()> {
    serve_unix_listener_with_shutdown(listener, tabs, auth_token, never_shutdown()).await
}

pub async fn serve_unix_listener_with_shutdown(
    listener: UnixListener,
    tabs: Arc<Mutex<TabManager>>,
    auth_token: Option<String>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let expected_token: Option<Arc<String>> = auth_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(Arc::new);
    let conn_limit = Arc::new(Semaphore::new(MAX_UNIX_CONNECTIONS));
    loop {
        let permit = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return Ok(());
                }
                continue;
            }
            p = Arc::clone(&conn_limit).acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return Ok(()),
            }
        };
        let (stream, _) = tokio::select! {
            changed = shutdown_rx.changed() => {
                drop(permit);
                if changed.is_err() || *shutdown_rx.borrow() {
                    return Ok(());
                }
                continue;
            }
            conn = listener.accept() => match conn {
                Ok(conn) => conn,
                Err(err) => {
                    drop(permit);
                    tracing::warn!("unix socket accept error (retrying): {err}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }
        };
        let tabs_clone = Arc::clone(&tabs);
        let token_clone = expected_token.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            while let Ok(Some(oversized)) =
                read_bounded_line(&mut reader, &mut buf, MAX_UNIX_LINE_BYTES).await
            {
                if oversized {
                    let _ = writer
                        .write_all(b"{\"error\":\"request line exceeds 2 MiB limit\"}\n")
                        .await;
                    break;
                }
                let Ok(line) = std::str::from_utf8(&buf) else {
                    let _ = writer.write_all(b"{\"error\":\"invalid utf-8\"}\n").await;
                    continue;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                    let _ = writer.write_all(b"{\"error\":\"invalid json\"}\n").await;
                    continue;
                };
                if let Some(ref expected) = token_clone {
                    let provided = v
                        .get("auth_token")
                        .and_then(|s| s.as_str())
                        .or_else(|| v.get("token").and_then(|s| s.as_str()));
                    let ok = provided
                        .is_some_and(|p| constant_time_eq(expected.as_bytes(), p.as_bytes()));
                    if !ok {
                        let _ = writer
                            .write_all(b"{\"error\":\"unauthorized: valid auth_token required\"}\n")
                            .await;
                        continue;
                    }
                }
                let cmd = v.get("cmd").and_then(|s| s.as_str()).unwrap_or("");
                let binary = v.get("binary").and_then(|b| b.as_bool()).unwrap_or(false);
                let tab_id = v.get("tab_id").and_then(|s| s.as_str()).unwrap_or("");

                match cmd {
                    "snapshot" => {
                        let tabs_c = Arc::clone(&tabs_clone);
                        let tid = tab_id.to_string();
                        let res = run_blocking(move || {
                            if binary {
                                TabManager::snapshot_binary_concurrent(&tabs_c, &tid)
                                    .map(|b| (Some(b), None))
                            } else {
                                TabManager::snapshot_concurrent(&tabs_c, &tid)
                                    .map(|s| (None, Some(s)))
                            }
                        })
                        .await;
                        match res {
                            Ok((Some(bin), _)) => {
                                let _ = writer.write_all(&bin).await;
                            }
                            Ok((_, Some(snap))) => {
                                let mut out = serde_json::to_string(&snap).unwrap_or_default();
                                out.push('\n');
                                let _ = writer.write_all(out.as_bytes()).await;
                            }
                            Err(e) => {
                                let msg =
                                    format!("{{\"error\":{}}}\n", serde_json::json!(e.to_string()));
                                let _ = writer.write_all(msg.as_bytes()).await;
                            }
                            _ => {}
                        }
                    }
                    "act" => {
                        let ops: Result<Vec<ActionOp>, _> = v
                            .get("batch")
                            .cloned()
                            .map(serde_json::from_value)
                            .unwrap_or_else(|| Ok(Vec::new()));
                        let approval = v
                            .get("approval_token")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string());
                        match ops {
                            Ok(batch_ops) if batch_ops.len() > MAX_BATCH_OPS => {
                                let msg = format!(
                                    "{{\"error\":\"batch exceeds maximum of {MAX_BATCH_OPS} operations\"}}\n"
                                );
                                let _ = writer.write_all(msg.as_bytes()).await;
                            }
                            Ok(batch_ops) => {
                                let tabs_c = Arc::clone(&tabs_clone);
                                let tid = tab_id.to_string();
                                let res = run_blocking(move || {
                                    TabManager::act_concurrent(
                                        &tabs_c,
                                        &tid,
                                        &batch_ops,
                                        approval.as_deref(),
                                        None,
                                    )
                                })
                                .await;
                                match res {
                                    Ok(act_res) if binary => {
                                        match encode_act_binary_response(&act_res) {
                                            Ok(bin) => {
                                                let _ = writer.write_all(&bin).await;
                                            }
                                            Err(e) => {
                                                let msg = format!(
                                                    "{{\"error\":{}}}\n",
                                                    serde_json::json!(e.to_string())
                                                );
                                                let _ = writer.write_all(msg.as_bytes()).await;
                                            }
                                        }
                                    }
                                    Ok(act_res) => {
                                        let mut out =
                                            serde_json::to_string(&act_res).unwrap_or_default();
                                        out.push('\n');
                                        let _ = writer.write_all(out.as_bytes()).await;
                                    }
                                    Err(e) => {
                                        let msg = format!(
                                            "{{\"error\":{}}}\n",
                                            serde_json::json!(e.to_string())
                                        );
                                        let _ = writer.write_all(msg.as_bytes()).await;
                                    }
                                }
                            }
                            Err(e) => {
                                let msg =
                                    format!("{{\"error\":{}}}\n", serde_json::json!(e.to_string()));
                                let _ = writer.write_all(msg.as_bytes()).await;
                            }
                        }
                    }
                    "peek" => {
                        let handle_raw = v.get("handle").and_then(|n| n.as_u64());
                        let Some(handle) = handle_raw.and_then(|n| u32::try_from(n).ok()) else {
                            let _ = writer
                                .write_all(b"{\"error\":\"invalid u32 handle\"}\n")
                                .await;
                            continue;
                        };
                        let max_dim = match v.get("max_dim") {
                            Some(val) => match val.as_u64().and_then(|n| u32::try_from(n).ok()) {
                                Some(d) => d,
                                None => {
                                    let _ = writer
                                        .write_all(b"{\"error\":\"invalid u32 max_dim\"}\n")
                                        .await;
                                    continue;
                                }
                            },
                            None => 192,
                        };
                        let tabs_c = Arc::clone(&tabs_clone);
                        let tid = tab_id.to_string();
                        let res = run_blocking(move || {
                            TabManager::peek_concurrent(&tabs_c, &tid, handle, max_dim)
                        })
                        .await;
                        match res {
                            Ok(peek) => match encode_frame(&WireMessage::Peek(peek)) {
                                Ok(bin) => {
                                    let _ = writer.write_all(&bin).await;
                                }
                                Err(e) => {
                                    let msg = format!(
                                        "{{\"error\":{}}}\n",
                                        serde_json::json!(e.to_string())
                                    );
                                    let _ = writer.write_all(msg.as_bytes()).await;
                                }
                            },
                            Err(e) => {
                                let msg =
                                    format!("{{\"error\":{}}}\n", serde_json::json!(e.to_string()));
                                let _ = writer.write_all(msg.as_bytes()).await;
                            }
                        }
                    }
                    "hibernate" => {
                        let tabs_c = Arc::clone(&tabs_clone);
                        let tid = tab_id.to_string();
                        let res = run_blocking(move || {
                            TabManager::hibernate_tab_concurrent(&tabs_c, &tid)
                        })
                        .await;
                        match res {
                            Ok(summary) => {
                                let mut out = serde_json::to_string(&summary).unwrap_or_default();
                                out.push('\n');
                                let _ = writer.write_all(out.as_bytes()).await;
                            }
                            Err(e) => {
                                let msg =
                                    format!("{{\"error\":{}}}\n", serde_json::json!(e.to_string()));
                                let _ = writer.write_all(msg.as_bytes()).await;
                            }
                        }
                    }
                    "list_tabs" => {
                        let list = lock_tabs(&tabs_clone).list_tabs();
                        let mut out = serde_json::to_string(&list).unwrap_or_default();
                        out.push('\n');
                        let _ = writer.write_all(out.as_bytes()).await;
                    }
                    _ => {
                        let _ = writer
                            .write_all(b"{\"error\":\"unknown unix ipc cmd\"}\n")
                            .await;
                    }
                }
            }
        });
    }
}

struct ApiError(DaemonError);

impl From<DaemonError> for ApiError {
    fn from(e: DaemonError) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = match &self.0 {
            DaemonError::TabNotFound(_) | DaemonError::HandleNotFound(_, _) => {
                StatusCode::NOT_FOUND
            }
            DaemonError::TabLimitReached(_) => StatusCode::TOO_MANY_REQUESTS,
            DaemonError::InvalidTakeoverToken(_)
            | DaemonError::InvalidArgument(_)
            | DaemonError::Profile(_) => StatusCode::BAD_REQUEST,
            DaemonError::Refused(_) => StatusCode::CONFLICT,
            DaemonError::Backend(_) | DaemonError::Action(_) => StatusCode::BAD_REQUEST,
        };
        (
            code,
            Json(serde_json::json!({ "error": self.0.to_string() })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use action_policy::BatchHalt;
    use semantic_ir::wire::decode_frame;
    use semantic_ir::{HygieneReport, OffscreenSummary, SemanticFrame, ViewportMetrics};

    #[test]
    fn binary_act_response_always_emits_valid_swe1_frame_when_diff_is_none() {
        let frame = SemanticFrame {
            version: 3,
            timestamp_ms: 1000,
            url: "https://shop.example/cart".into(),
            title: "Cart".into(),
            origin: "https://shop.example".into(),
            viewport: ViewportMetrics::default(),
            loading_mode: LoadingMode::Lean,
            nodes: vec![],
            roots: vec![],
            occluded_regions: vec![],
            offscreen: OffscreenSummary::default(),
            hygiene: HygieneReport::default(),
        };

        let with_frame = ActResponse {
            tab_id: "t1".into(),
            completed: 0,
            total: 0,
            halt: None,
            diff: None,
            diff_shorthand: String::new(),
            snapshot_shorthand: "@page \"Cart\" https://shop.example/cart [v3]".into(),
            version: 3,
            sent: false,
            latest_frame: Some(frame.clone()),
        };
        let bytes = encode_act_binary_response(&with_frame).unwrap();
        let (msg, consumed) = decode_frame(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(msg, WireMessage::Snapshot(frame));

        let without_frame = ActResponse {
            latest_frame: None,
            ..with_frame.clone()
        };
        let bytes2 = encode_act_binary_response(&without_frame).unwrap();
        let (msg2, consumed2) = decode_frame(&bytes2).unwrap();
        assert_eq!(consumed2, bytes2.len());
        assert!(matches!(msg2, WireMessage::Diff(d) if d.to_version == 3));

        // When `diff` is None AND `halt` is Some, halt context MUST NOT be dropped into a Snapshot!
        let halted_with_frame = ActResponse {
            completed: 1,
            total: 3,
            halt: Some(BatchHalt::OccludedBy {
                id: 9,
                occluder: "dialog".into(),
            }),
            ..with_frame
        };
        let bytes3 = encode_act_binary_response(&halted_with_frame).unwrap();
        let (msg3, consumed3) = decode_frame(&bytes3).unwrap();
        assert_eq!(consumed3, bytes3.len());
        match msg3 {
            WireMessage::Diff(d) => {
                let b = d.batch.expect("batch summary preserved");
                assert_eq!(b.completed, 1);
                assert_eq!(b.total, 3);
                assert!(b
                    .halted_reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("#9 occluded by dialog"));
            }
            other => panic!("expected Diff preserving halt context, got {other:?}"),
        }
    }

    #[test]
    fn bearer_token_parser_handles_unicode_and_case_insensitive_scheme() {
        assert_eq!(
            extract_bearer_token("Bearer secret-123"),
            Some("secret-123")
        );
        assert_eq!(extract_bearer_token("bearer   my-tok "), Some("my-tok"));
        assert_eq!(extract_bearer_token("Basic abc"), None);
        assert_eq!(extract_bearer_token("Bearer   "), None);
        assert_eq!(extract_bearer_token("ééééééé"), None);

        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"secret", b"sec"));

        let tmp = tempfile::tempdir().unwrap();
        let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 5)));
        let st_ws = DaemonState::new(Arc::clone(&tabs), "http://127.0.0.1:7331")
            .with_auth_token(Some("   \n\t ".into()));
        assert_eq!(st_ws.auth_token, None);
        let st_trim = DaemonState::new(tabs, "http://127.0.0.1:7331")
            .with_auth_token(Some("  tok-trimmed \n".into()));
        assert_eq!(st_trim.auth_token.as_deref(), Some("tok-trimmed"));
    }
}
