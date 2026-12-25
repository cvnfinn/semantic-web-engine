use crate::lean_fetch::{build_fetch_patterns, LeanFetchState};
use backend_trait::{BackendError, PageDialog, TakeoverFrame};
use futures_util::{SinkExt, StreamExt};
use semantic_ir::LoadingMode;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc as tokio_mpsc};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

/// Attached cross-site out-of-process iframe (OOPIF) CDP child target session.
#[derive(Debug, Clone)]
pub struct ChildTargetSession {
    pub session_id: String,
    pub target_id: String,
    pub target_type: String,
    pub url: String,
}

/// Shared per-tab CDP event state updated immediately by the dedicated CDP I/O thread.
pub struct SessionEventState {
    pub fetch: Mutex<LeanFetchState>,
    pub in_flight_requests: AtomicU32,
    pub is_loading: AtomicBool,
    pub nav_started_seq: AtomicU64,
    pub load_seq: AtomicU64,
    pub dom_mutation_seq: AtomicU64,
    pub last_activity_ms: AtomicU64,
    pub last_mutation_ms: AtomicU64,
    pub last_dialog: Mutex<Option<PageDialog>>,
    /// The loader id of the page.
    pub document: Mutex<Option<String>>,
    pub expected_dialog: Mutex<Option<String>>,
    pub loaded_urls: Mutex<HashSet<String>>,
    /// Address and document of each request that is under way, keyed by `(session_id, req_id)`
    /// so OOPIF sessions cannot collide and detached child sessions are cleanly pruned.
    pub request_urls: Mutex<HashMap<(String, String), (String, String)>>,
    pub screencast_tx: broadcast::Sender<TakeoverFrame>,
    pub screencast_viewers: AtomicUsize,
    pub latest_frame: Mutex<Option<TakeoverFrame>>,
    pub viewport: Mutex<(u32, u32)>,
    pub main_frame_id: Mutex<String>,
    pub current_url: Mutex<String>,
    pub child_sessions: Mutex<HashMap<String, ChildTargetSession>>,
    pub takeover_active: AtomicBool,
    pub fetch_enabled: AtomicBool,
    pub nav_gen: AtomicU64,
}

impl SessionEventState {
    pub fn new(fetch_state: LeanFetchState, viewport_w: u32, viewport_h: u32) -> Self {
        let (screencast_tx, _) = broadcast::channel(32);
        Self {
            fetch: Mutex::new(fetch_state),
            in_flight_requests: AtomicU32::new(0),
            is_loading: AtomicBool::new(false),
            nav_started_seq: AtomicU64::new(0),
            load_seq: AtomicU64::new(0),
            dom_mutation_seq: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(now_ms()),
            last_mutation_ms: AtomicU64::new(now_ms()),
            last_dialog: Mutex::new(None),
            document: Mutex::new(None),
            expected_dialog: Mutex::new(None),
            loaded_urls: Mutex::new(HashSet::new()),
            request_urls: Mutex::new(HashMap::new()),
            screencast_tx,
            screencast_viewers: AtomicUsize::new(0),
            latest_frame: Mutex::new(None),
            viewport: Mutex::new((viewport_w, viewport_h)),
            main_frame_id: Mutex::new(String::new()),
            current_url: Mutex::new("about:blank".to_string()),
            child_sessions: Mutex::new(HashMap::new()),
            takeover_active: AtomicBool::new(false),
            fetch_enabled: AtomicBool::new(false),
            nav_gen: AtomicU64::new(1),
        }
    }

    pub fn set_main_frame_id(&self, fid: &str) {
        if !fid.is_empty() {
            if let Ok(mut g) = self.main_frame_id.lock() {
                *g = fid.to_string();
            }
        }
    }

    pub fn set_current_url(&self, url: &str) {
        if !url.is_empty() {
            if let Ok(mut g) = self.current_url.lock() {
                *g = url.to_string();
            }
        }
    }

    pub fn current_url(&self) -> String {
        self.current_url
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn child_sessions_snapshot(&self) -> Vec<ChildTargetSession> {
        self.child_sessions
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn reset_network_tracking(&self) {
        if let Ok(mut m) = self.request_urls.lock() {
            m.clear();
            self.in_flight_requests.store(0, Ordering::SeqCst);
        }
        if let Ok(mut s) = self.loaded_urls.lock() {
            s.clear();
        }
        self.last_activity_ms.store(now_ms(), Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct SessionEntry {
    state: Arc<SessionEventState>,
    is_child: bool,
}

enum OutboundCmd {
    Request {
        id: u64,
        payload: String,
        reply: std_mpsc::SyncSender<Result<Value, BackendError>>,
    },
    Cancel(u64),
    FireAndForget {
        payload: String,
    },
    Shutdown,
}

/// Multiplexed browser-level Chrome DevTools Protocol connection running on a dedicated OS thread
/// with its own single-threaded Tokio runtime. Sync callers can safely invoke `send()` from
/// anywhere (sync tests, Tokio worker threads, Axum handlers, or MCP stdio) without deadlocks.
pub struct CdpConnection {
    cmd_tx: tokio_mpsc::UnboundedSender<OutboundCmd>,
    next_id: AtomicU64,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    thread_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    is_macos_browser_cache: std::sync::OnceLock<bool>,
}

impl CdpConnection {
    pub fn connect(ws_url: &str) -> Result<Arc<Self>, BackendError> {
        let ws_url_owned = ws_url.to_string();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<OutboundCmd>();
        let sessions: Arc<Mutex<HashMap<String, SessionEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let sessions_bg = Arc::clone(&sessions);
        // Use a weak sender inside `cdp_io_loop` so dropping `CdpConnection` (or timing out
        // during connect) closes `cmd_rx` immediately without leaking `swe-cdp-io`.
        let cmd_tx_weak = cmd_tx.downgrade();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<(), String>>(1);

        let handle = std::thread::Builder::new()
            .name("swe-cdp-io".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("tokio runtime error: {e}")));
                        return;
                    }
                };
                rt.block_on(cdp_io_loop(
                    ws_url_owned,
                    cmd_rx,
                    cmd_tx_weak,
                    sessions_bg,
                    ready_tx,
                ));
            })
            .map_err(|e| BackendError::Unavailable(format!("failed to spawn CDP thread: {e}")))?;

        match ready_rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(())) => Ok(Arc::new(Self {
                cmd_tx,
                next_id: AtomicU64::new(1),
                sessions,
                thread_handle: Mutex::new(Some(handle)),
                is_macos_browser_cache: std::sync::OnceLock::new(),
            })),
            Ok(Err(err)) => Err(BackendError::Unavailable(format!(
                "CDP WebSocket connect failed ({ws_url}): {err}"
            ))),
            Err(_) => Err(BackendError::Unavailable(format!(
                "timed out connecting to CDP WebSocket ({ws_url})"
            ))),
        }
    }

    /// Detects whether the target browser runs on macOS (e.g. for `SelectAll` Cmd vs Ctrl),
    /// rather than assuming host OS when attached to remote Linux Chromium via `--cdp-url`.
    pub fn is_macos_browser(&self) -> bool {
        *self.is_macos_browser_cache.get_or_init(|| {
            self.send(
                None,
                "Browser.getVersion",
                json!({}),
                Duration::from_secs(2),
            )
            .ok()
            .and_then(|v| {
                v.get("userAgent")
                    .and_then(|u| u.as_str())
                    .map(|ua| ua.contains("Macintosh") || ua.contains("Mac OS X"))
            })
            .unwrap_or(cfg!(target_os = "macos"))
        })
    }

    pub fn register_session(&self, session_id: String, state: Arc<SessionEventState>) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            session_id,
            SessionEntry {
                state,
                is_child: false,
            },
        );
    }

    pub fn unregister_session(&self, session_id: &str) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(session_id);
    }

    pub fn send(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, BackendError> {
        self.start(session_id, method, params)?.wait(timeout)
    }

    /// Sends a command without waiting for its reply, so that several can be under way at once.
    pub fn start(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<PendingReply, BackendError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert("method".into(), json!(method));
        obj.insert("params".into(), params);
        if let Some(sid) = session_id {
            obj.insert("sessionId".into(), json!(sid));
        }
        let payload = Value::Object(obj).to_string();
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);

        self.cmd_tx
            .send(OutboundCmd::Request {
                id,
                payload,
                reply: reply_tx,
            })
            .map_err(|_| BackendError::Unavailable("CDP connection closed".into()))?;
        Ok(PendingReply {
            id,
            method: method.to_string(),
            reply: reply_rx,
            cmd_tx: self.cmd_tx.clone(),
            completed: false,
        })
    }

    /// The id that commands changing a node need instead of its backend id.
    pub fn node_id(&self, session_id: &str, backend_node_id: i64) -> Result<i64, BackendError> {
        let ask = |method: &str, params: Value| {
            self.send(Some(session_id), method, params, Duration::from_secs(3))
        };
        // Without it, Chrome does not know any such id yet.
        let _ = ask("DOM.getDocument", json!({ "depth": 0 }));
        let nodes = json!({ "backendNodeIds": [backend_node_id] });
        let pushed = ask("DOM.pushNodesByBackendIdsToFrontend", nodes)?;
        Ok(pushed["nodeIds"][0].as_i64().unwrap_or(0))
    }

    pub fn send_fire_and_forget(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(), BackendError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert("method".into(), json!(method));
        obj.insert("params".into(), params);
        if let Some(sid) = session_id {
            obj.insert("sessionId".into(), json!(sid));
        }
        self.cmd_tx
            .send(OutboundCmd::FireAndForget {
                payload: Value::Object(obj).to_string(),
            })
            .map_err(|_| BackendError::Unavailable("CDP connection closed".into()))
    }
}

pub struct PendingReply {
    id: u64,
    method: String,
    reply: std_mpsc::Receiver<Result<Value, BackendError>>,
    cmd_tx: tokio_mpsc::UnboundedSender<OutboundCmd>,
    completed: bool,
}

impl PendingReply {
    pub fn wait(mut self, timeout: Duration) -> Result<Value, BackendError> {
        let method = self.method.clone();
        match self.reply.recv_timeout(timeout) {
            Ok(res) => {
                self.completed = true;
                res
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => Err(BackendError::Unavailable(format!(
                "CDP command `{method}` timed out after {}ms",
                timeout.as_millis()
            ))),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                self.completed = true;
                Err(BackendError::Unavailable(format!(
                    "CDP connection dropped while waiting for `{method}`"
                )))
            }
        }
    }
}

impl Drop for PendingReply {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.cmd_tx.send(OutboundCmd::Cancel(self.id));
        }
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(OutboundCmd::Shutdown);
        if let Ok(mut guard) = self.thread_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

fn send_internal(tx: &tokio_mpsc::WeakUnboundedSender<OutboundCmd>, payload: String) {
    if let Some(strong) = tx.upgrade() {
        let _ = strong.send(OutboundCmd::FireAndForget { payload });
    }
}

async fn cdp_io_loop(
    ws_url: String,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<OutboundCmd>,
    internal_tx: tokio_mpsc::WeakUnboundedSender<OutboundCmd>,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    ready_tx: std_mpsc::SyncSender<Result<(), String>>,
) {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(128 * 1024 * 1024);
    cfg.max_frame_size = Some(64 * 1024 * 1024);

    let ws_stream = match tokio::time::timeout(
        Duration::from_secs(12),
        tokio_tungstenite::connect_async_with_config(&ws_url, Some(cfg), false),
    )
    .await
    {
        Ok(Ok((stream, _))) => {
            let _ = ready_tx.send(Ok(()));
            stream
        }
        Ok(Err(e)) => {
            let _ = ready_tx.send(Err(e.to_string()));
            return;
        }
        Err(_) => {
            let _ = ready_tx.send(Err("CDP WebSocket handshake timed out".into()));
            return;
        }
    };

    let (mut ws_sink, mut ws_source) = ws_stream.split();
    // Split WebSocket writes onto a dedicated task so `ws_sink.send(...)` (including `Pong`)
    // never blocks incoming CDP reads or deadlocks under backpressure.
    let (ws_out_tx, mut ws_out_rx) = tokio_mpsc::unbounded_channel::<Option<Message>>();
    let writer_handle = tokio::spawn(async move {
        while let Some(item) = ws_out_rx.recv().await {
            match item {
                Some(msg) => {
                    if !matches!(
                        tokio::time::timeout(Duration::from_secs(5), ws_sink.send(msg)).await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                }
                None => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), ws_sink.close()).await;
                    break;
                }
            }
        }
    });

    let mut pending: HashMap<u64, std_mpsc::SyncSender<Result<Value, BackendError>>> =
        HashMap::new();
    let mut internal_id: u64 = 1_000_000_000;

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    let _ = ws_out_tx.send(None);
                    break;
                };
                match cmd {
                    OutboundCmd::Shutdown => {
                        let _ = ws_out_tx.send(None);
                        break;
                    }
                    OutboundCmd::Cancel(id) => {
                        pending.remove(&id);
                    }
                    OutboundCmd::FireAndForget { payload } => {
                        if ws_out_tx.send(Some(Message::Text(payload.into()))).is_err() {
                            break;
                        }
                    }
                    OutboundCmd::Request { id, payload, reply } => {
                        pending.insert(id, reply);
                        if ws_out_tx.send(Some(Message::Text(payload.into()))).is_err() {
                            if let Some(tx) = pending.remove(&id) {
                                let _ = tx.send(Err(BackendError::Unavailable("CDP WebSocket write failed".into())));
                            }
                            break;
                        }
                    }
                }
            }
            maybe_msg = ws_source.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Ping(p) => {
                        if ws_out_tx.send(Some(Message::Pong(p))).is_err() {
                            break;
                        }
                        continue;
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(mut val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(tx) = pending.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                            let msg = err
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown CDP error");
                            let _ = tx.send(Err(BackendError::Unavailable(format!(
                                "CDP error {code}: {msg}"
                            ))));
                        } else {
                            let result = val["result"].take();
                            let _ = tx.send(Ok(result));
                        }
                    }
                    continue;
                }

                // Event dispatch
                let Some(method) = val.get("method").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(session_id) = val.get("sessionId").and_then(|v| v.as_str()) else {
                    continue;
                };
                let entry = {
                    let map = sessions.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(session_id).cloned()
                };
                let Some(entry) = entry else {
                    continue;
                };
                let params = val.get("params").unwrap_or(&Value::Null);
                handle_cdp_event(
                    session_id,
                    method,
                    params,
                    &entry.state,
                    entry.is_child,
                    &sessions,
                    &internal_tx,
                    &mut internal_id,
                );
            }
        }
    }

    drop(ws_out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_handle).await;

    // Wake any remaining callers on disconnect.
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(BackendError::Unavailable(
            "CDP WebSocket disconnected".into(),
        )));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_cdp_event(
    session_id: &str,
    method: &str,
    params: &Value,
    state: &Arc<SessionEventState>,
    is_child: bool,
    sessions: &Arc<Mutex<HashMap<String, SessionEntry>>>,
    internal_tx: &tokio_mpsc::WeakUnboundedSender<OutboundCmd>,
    internal_id: &mut u64,
) {
    let ts = now_ms();
    match method {
        "Target.attachedToTarget" => {
            let Some(child_sid) = params.get("sessionId").and_then(|v| v.as_str()) else {
                return;
            };
            let target_info = params.get("targetInfo").unwrap_or(&Value::Null);
            let target_type = target_info
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target_id = target_info
                .get("targetId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let url = target_info
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if target_type == "iframe" && !child_sid.is_empty() {
                {
                    let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        child_sid.to_string(),
                        SessionEntry {
                            state: Arc::clone(state),
                            is_child: true,
                        },
                    );
                }
                if let Ok(mut children) = state.child_sessions.lock() {
                    children.insert(
                        child_sid.to_string(),
                        ChildTargetSession {
                            session_id: child_sid.to_string(),
                            target_id,
                            target_type: target_type.to_string(),
                            url,
                        },
                    );
                }

                // Enable native zero-JS snapshot/AX/DOM domains + recursive auto-attach on OOPIF.
                for (m, p) in [
                    ("DOM.enable", json!({})),
                    ("DOMSnapshot.enable", json!({})),
                    ("Accessibility.enable", json!({})),
                    ("Network.enable", json!({})),
                    (
                        "Target.setAutoAttach",
                        json!({
                            "autoAttach": true,
                            "waitForDebuggerOnStart": false,
                            "flatten": true
                        }),
                    ),
                ] {
                    *internal_id += 1;
                    let cmd = json!({
                        "id": *internal_id,
                        "sessionId": child_sid,
                        "method": m,
                        "params": p
                    });
                    send_internal(internal_tx, cmd.to_string());
                }

                let fetch_patterns = {
                    let f = state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                    let lean_on = f.page_mode == LoadingMode::Lean;
                    let guard_on = f.url_guard.is_some();
                    if lean_on || guard_on {
                        Some(build_fetch_patterns(&f.policy, lean_on, guard_on))
                    } else {
                        None
                    }
                };
                if let Some(patterns) = fetch_patterns {
                    *internal_id += 1;
                    let cmd = json!({
                        "id": *internal_id,
                        "sessionId": child_sid,
                        "method": "Fetch.enable",
                        "params": { "patterns": patterns }
                    });
                    send_internal(internal_tx, cmd.to_string());
                }
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(child_sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                if let Ok(mut children) = state.child_sessions.lock() {
                    children.remove(child_sid);
                }
                {
                    let mut reqs = state.request_urls.lock().unwrap_or_else(|e| e.into_inner());
                    reqs.retain(|(sid, _), _| sid != child_sid);
                    state
                        .in_flight_requests
                        .store(reqs.len() as u32, Ordering::SeqCst);
                }
                let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(child_sid);
            }
        }
        "Page.frameNavigated" => {
            if !is_child {
                if let Some(frame) = params.get("frame") {
                    let is_top = frame
                        .get("parentId")
                        .and_then(|v| v.as_str())
                        .is_none_or(|s| s.is_empty());
                    if is_top {
                        // Never allow an expected dialog phrase from a previous page to carry across navigation.
                        *state
                            .expected_dialog
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                        state.nav_gen.fetch_add(1, Ordering::SeqCst);
                        if let Some(fid) = frame.get("id").and_then(|v| v.as_str()) {
                            state.set_main_frame_id(fid);
                        }
                        if let Some(url) = frame.get("url").and_then(|v| v.as_str()) {
                            state.set_current_url(url);
                            let is_error_page = url.starts_with("chrome-error://");
                            let fetch_sync = {
                                let mut f = state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                                if !is_error_page {
                                    f.last_blocked_document = None;
                                }
                                if (url.starts_with("http://") || url.starts_with("https://"))
                                    && !state.takeover_active.load(Ordering::SeqCst)
                                {
                                    let next_mode = f.policy.mode_for_page_url(url);
                                    if next_mode != f.page_mode {
                                        f.page_mode = next_mode;
                                        let lean_on = next_mode == LoadingMode::Lean;
                                        let guard_on = f.url_guard.is_some();
                                        if lean_on || guard_on {
                                            Some(Some(build_fetch_patterns(
                                                &f.policy, lean_on, guard_on,
                                            )))
                                        } else {
                                            Some(None)
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            };
                            if let Some(maybe_patterns) = fetch_sync {
                                let child_sids: Vec<String> = state
                                    .child_sessions_snapshot()
                                    .into_iter()
                                    .map(|c| c.session_id)
                                    .collect();
                                state
                                    .fetch_enabled
                                    .store(maybe_patterns.is_some(), Ordering::SeqCst);
                                for target_sid in
                                    std::iter::once(session_id.to_string()).chain(child_sids)
                                {
                                    *internal_id += 1;
                                    let cmd = match &maybe_patterns {
                                        Some(patterns) => json!({
                                            "id": *internal_id,
                                            "sessionId": target_sid,
                                            "method": "Fetch.enable",
                                            "params": { "patterns": patterns }
                                        }),
                                        None => json!({
                                            "id": *internal_id,
                                            "sessionId": target_sid,
                                            "method": "Fetch.disable",
                                            "params": {}
                                        }),
                                    };
                                    send_internal(internal_tx, cmd.to_string());
                                }
                            }
                        }
                        // Chrome does not say how the requests of the page before ended.
                        if let Some(loader) = frame.get("loaderId").and_then(|v| v.as_str()) {
                            *state.document.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(loader.to_string());
                            let mut map =
                                state.request_urls.lock().unwrap_or_else(|e| e.into_inner());
                            map.retain(|_, (_, of)| of == loader);
                            state
                                .in_flight_requests
                                .store(map.len() as u32, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
        "Page.navigatedWithinDocument" => {
            if !is_child {
                let fid = params.get("frameId").and_then(|v| v.as_str()).unwrap_or("");
                let is_main = state
                    .main_frame_id
                    .lock()
                    .map(|m| m.is_empty() || m.as_str() == fid)
                    .unwrap_or(true);
                if is_main {
                    if let Some(url) = params.get("url").and_then(|v| v.as_str()) {
                        state.set_current_url(url);
                    }
                }
            }
        }
        "Fetch.requestPaused" => {
            let Some(request_id) = params.get("requestId").and_then(|v| v.as_str()) else {
                return;
            };
            let resource_type = params
                .get("resourceType")
                .and_then(|v| v.as_str())
                .unwrap_or("Other");
            let url = params
                .get("request")
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let req_frame_id = params.get("frameId").and_then(|v| v.as_str()).unwrap_or("");
            let is_main_frame = !is_child
                && state
                    .main_frame_id
                    .lock()
                    .map(|m| m.is_empty() || req_frame_id.is_empty() || m.as_str() == req_frame_id)
                    .unwrap_or(true);
            let allow = {
                let mut f = state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                f.should_continue(resource_type, url, is_main_frame)
            };
            *internal_id += 1;
            let reply = if allow {
                json!({
                    "id": *internal_id,
                    "sessionId": session_id,
                    "method": "Fetch.continueRequest",
                    "params": { "requestId": request_id }
                })
            } else {
                json!({
                    "id": *internal_id,
                    "sessionId": session_id,
                    "method": "Fetch.failRequest",
                    "params": {
                        "requestId": request_id,
                        "errorReason": "BlockedByClient"
                    }
                })
            };
            send_internal(internal_tx, reply.to_string());
        }
        "Page.screencastFrame" => {
            let frame_sid = params
                .get("sessionId")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let has_viewers = state.screencast_viewers.load(Ordering::SeqCst) > 0
                || state.screencast_tx.receiver_count() > 0;
            if !state.takeover_active.load(Ordering::SeqCst) || !has_viewers {
                *internal_id += 1;
                let stop = json!({
                    "id": *internal_id,
                    "sessionId": session_id,
                    "method": "Page.stopScreencast",
                    "params": {}
                });
                send_internal(internal_tx, stop.to_string());
                return;
            }
            let data = params
                .get("data")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let meta = params.get("metadata");
            let (default_w, default_h) = *state.viewport.lock().unwrap_or_else(|e| e.into_inner());
            let width_px = meta
                .and_then(|m| m.get("deviceWidth"))
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .unwrap_or(default_w);
            let height_px = meta
                .and_then(|m| m.get("deviceHeight"))
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .unwrap_or(default_h);

            // Acknowledge only while takeover is active and at least one viewer is attached.
            *internal_id += 1;
            let ack = json!({
                "id": *internal_id,
                "sessionId": session_id,
                "method": "Page.screencastFrameAck",
                "params": { "sessionId": frame_sid }
            });
            send_internal(internal_tx, ack.to_string());

            if !data.is_empty() {
                let frame = TakeoverFrame {
                    data_base64: data,
                    mime_type: "image/jpeg".to_string(),
                    width_px,
                    height_px,
                    timestamp_ms: ts,
                };
                if let Ok(mut latest) = state.latest_frame.lock() {
                    *latest = Some(frame.clone());
                }
                if state.screencast_tx.receiver_count() > 0 {
                    let _ = state.screencast_tx.send(frame);
                }
            }
        }
        "Page.javascriptDialogOpening" => {
            // Do not hijack human dialogs during interactive Live Takeover.
            if state.takeover_active.load(Ordering::SeqCst) {
                return;
            }
            let msg = params
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let dialog_type = params
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("alert");
            let words = |s: &str| {
                s.to_lowercase()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let mut expected = state
                .expected_dialog
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let fits = expected
                .take_if(|text| words(text) == words(&msg))
                .is_some();
            // Auto-handle dialogs so CDP never deadlocks waiting on a blocking alert/confirm.
            let accept = dialog_type == "beforeunload" || fits;
            let mut last = state.last_dialog.lock().unwrap_or_else(|e| e.into_inner());
            // Keep the first refused interactive dialog (`confirm`/`prompt`), never letting an
            // earlier informational `alert` mask a subsequent refused `confirm`.
            if last.as_ref().is_none_or(|d| {
                d.accepted || (d.kind == "alert" && !accept && dialog_type != "alert")
            }) {
                *last = Some(PageDialog {
                    kind: dialog_type.to_string(),
                    message: msg,
                    accepted: accept,
                });
            }
            *internal_id += 1;
            let reply = json!({
                "id": *internal_id,
                "sessionId": session_id,
                "method": "Page.handleJavaScriptDialog",
                "params": { "accept": accept }
            });
            send_internal(internal_tx, reply.to_string());
        }
        "Page.frameStartedLoading" | "Page.frameStartedNavigating" => {
            if !is_child {
                let fid = params.get("frameId").and_then(|v| v.as_str()).unwrap_or("");
                let is_main = state
                    .main_frame_id
                    .lock()
                    .map(|m| m.is_empty() || fid.is_empty() || m.as_str() == fid)
                    .unwrap_or(true);
                if is_main {
                    state.is_loading.store(true, Ordering::SeqCst);
                    state.nav_started_seq.fetch_add(1, Ordering::SeqCst);
                    if let Ok(mut loaded) = state.loaded_urls.lock() {
                        loaded.clear();
                    }
                    let mut f = state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                    f.deferred_image_urls.clear();
                    f.peek_allowlist.clear();
                    f.peek_redirect_map.clear();
                    f.stats = Default::default();
                }
            }
            state.last_activity_ms.store(ts, Ordering::SeqCst);
        }
        "Page.loadEventFired" => {
            if !is_child {
                state.is_loading.store(false, Ordering::SeqCst);
                state.load_seq.fetch_add(1, Ordering::SeqCst);
            }
            state.last_activity_ms.store(ts, Ordering::SeqCst);
        }
        "Page.frameStoppedLoading" => {
            if !is_child {
                let fid = params.get("frameId").and_then(|v| v.as_str()).unwrap_or("");
                let is_main = state
                    .main_frame_id
                    .lock()
                    .map(|m| m.is_empty() || fid.is_empty() || m.as_str() == fid)
                    .unwrap_or(true);
                if is_main {
                    state.is_loading.store(false, Ordering::SeqCst);
                    state.load_seq.fetch_add(1, Ordering::SeqCst);
                }
            }
            state.last_activity_ms.store(ts, Ordering::SeqCst);
        }
        "Network.requestWillBeSent" => {
            let res_type = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(res_type, "EventSource" | "WebSocket") {
                if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                    let url = params
                        .get("request")
                        .and_then(|r| r.get("url"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    // Propagate surgical-peek allowlist across 301/302 image redirects.
                    if let Some(prev_url) = params
                        .get("redirectResponse")
                        .and_then(|r| r.get("url"))
                        .and_then(|v| v.as_str())
                    {
                        if !url.is_empty() {
                            let mut f = state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                            if f.peek_allowlist.contains(prev_url) {
                                f.peek_allowlist.insert(url.clone());
                                f.peek_redirect_map
                                    .insert(prev_url.to_string(), url.clone());
                            }
                        }
                    }
                    let loader = params.get("loaderId").and_then(|v| v.as_str());
                    let loader = loader.unwrap_or("").to_string();
                    let mut map = state.request_urls.lock().unwrap_or_else(|e| e.into_inner());
                    let key = (session_id.to_string(), req_id.to_string());
                    map.insert(key, (url, loader));
                    state
                        .in_flight_requests
                        .store(map.len() as u32, Ordering::SeqCst);
                }
                state.last_activity_ms.store(ts, Ordering::SeqCst);
            }
        }
        "Network.loadingFinished" => {
            if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                let removed = {
                    let mut map = state.request_urls.lock().unwrap_or_else(|e| e.into_inner());
                    let r = map.remove(&(session_id.to_string(), req_id.to_string()));
                    state
                        .in_flight_requests
                        .store(map.len() as u32, Ordering::SeqCst);
                    r
                };
                if let Some((url, _)) = removed {
                    if let Ok(mut loaded) = state.loaded_urls.lock() {
                        if loaded.len() >= 4096 {
                            loaded.clear();
                        }
                        loaded.insert(url);
                    }
                }
            }
            state.last_activity_ms.store(ts, Ordering::SeqCst);
        }
        "Network.loadingFailed" => {
            if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                let mut map = state.request_urls.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&(session_id.to_string(), req_id.to_string()));
                state
                    .in_flight_requests
                    .store(map.len() as u32, Ordering::SeqCst);
            }
            state.last_activity_ms.store(ts, Ordering::SeqCst);
        }
        "DOM.documentUpdated"
        | "DOM.childNodeInserted"
        | "DOM.childNodeRemoved"
        | "DOM.attributeModified"
        | "DOM.characterDataModified" => {
            state.dom_mutation_seq.fetch_add(1, Ordering::SeqCst);
            state.last_mutation_ms.store(ts, Ordering::SeqCst);
        }
        _ => {}
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
