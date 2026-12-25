use crate::profiles::{ProfileError, ProfileStore};
use action_policy::{execute_batch, ActionOp, BatchHalt, DoneStep, PendingApproval, SafetyPolicy};
use backend_chromium::{
    BackendMode, Config as ChromiumConfig, Pool as ChromiumPool, RouterBackend,
};
use backend_harness::HarnessBackend;
use backend_trait::{
    BackendError, EngineBackend, EngineCommand, LeanLoaderPolicy, RawNodeKey, TakeoverBridge,
};
use diff_engine::{compute_semantic_diff, DiffConfig, SettleDiffEngine};
use extractor::SemanticExtractor;
use semantic_ir::{
    wire::{encode_frame, WireMessage},
    HygieneReport, LoadingMode, OffscreenSummary, PeekImageFrame, SemanticAlert, SemanticDiff,
    SemanticFrame, SemanticNode, SemanticRole, ViewportMetrics,
};
use serde::{Deserialize, Serialize};
use shorthand::{CompactGridEncoder, ShorthandEncoder};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, RwLock,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::broadcast;
use uuid::Uuid;

mod run;
pub use run::{parse_run_request, RunRequest};

pub const DEFAULT_MAX_TABS: usize = 100;
const EVENT_CHANNEL_CAPACITY: usize = 256;
const TAKEOVER_TOKEN_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
pub enum TabEventKind {
    Diff {
        diff: SemanticDiff,
        diff_shorthand: String,
        completed: u32,
        total: u32,
        halt: Option<BatchHalt>,
        version: u64,
    },
    Alert {
        alert: SemanticAlert,
        shorthand: String,
        version: u64,
    },
}

#[derive(Debug, Clone)]
pub struct TabEvent {
    pub tab_id: String,
    /// Optional WebSocket connection ID that triggered the mutation (excluded from self-echo).
    pub source_client: Option<u64>,
    pub kind: TabEventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabLifecycle {
    Active,
    BackgroundThrottled,
    Hibernated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSummary {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub profile: Option<String>,
    pub lifecycle: TabLifecycle,
    pub loading_mode: LoadingMode,
    pub alerts_subscribed: bool,
    pub takeover_active: bool,
    pub version: u64,
    pub backend: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotResponse {
    pub tab_id: String,
    pub version: u64,
    pub url: String,
    pub title: String,
    pub shorthand: String,
    pub frame: SemanticFrame,
    pub wire_bytes_len: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActResponse {
    pub tab_id: String,
    pub completed: u32,
    pub total: u32,
    pub halt: Option<BatchHalt>,
    pub diff: Option<SemanticDiff>,
    pub diff_shorthand: String,
    pub snapshot_shorthand: String,
    pub version: u64,
    #[serde(skip)]
    pub latest_frame: Option<SemanticFrame>,
    /// Whether the step that stopped the batch may have reached the page.
    #[serde(skip)]
    pub sent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeoverSession {
    pub tab_id: String,
    pub token: String,
    pub takeover_url: String,
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("tab `{0}` not found")]
    TabNotFound(String),
    #[error("maximum live tab limit ({0}) reached; close or hibernate an existing tab")]
    TabLimitReached(usize),
    #[error("node handle #{0} not found in tab `{1}`")]
    HandleNotFound(u32, String),
    #[error("takeover token `{0}` is invalid or expired")]
    InvalidTakeoverToken(String),
    /// What `run` does not do, and why.
    #[error("{0}")]
    Refused(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("profile error: {0}")]
    Profile(#[from] ProfileError),
    #[error("backend error: {0}")]
    Backend(#[from] BackendError),
    #[error("action execution error: {0}")]
    Action(#[from] action_policy::ActionExecError),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HandleFingerprint {
    role: SemanticRole,
    label: String,
    placeholder: Option<String>,
    href: Option<String>,
    clues: Vec<String>,
}

impl HandleFingerprint {
    fn from_node(node: &SemanticNode) -> Self {
        Self {
            role: node.role,
            label: node.label.clone(),
            placeholder: node.placeholder.clone(),
            href: node.href.clone(),
            clues: node.clues.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct HibernatedState {
    url: String,
    title: String,
    saved_html: Option<String>,
    loading_mode: LoadingMode,
    version: u64,
    backend_name: String,
    scroll_x_px: f32,
    scroll_y_px: f32,
    /// Maps `(semantic fingerprint, occurrence index)` -> preserved pre-hibernation `#id` handle.
    saved_handles: HashMap<(HandleFingerprint, usize), u32>,
}

struct TabSession {
    tab_id: String,
    profile_name: Option<String>,
    explicit_loading_mode: Option<LoadingMode>,
    lifecycle: TabLifecycle,
    alerts_subscribed: bool,
    ws_subscribers: Arc<AtomicUsize>,
    last_active_ms: u64,
    backend: Option<Box<dyn EngineBackend>>,
    hibernated: Option<HibernatedState>,
    extractor: SemanticExtractor,
    diff_engine: SettleDiffEngine,
    policy: SafetyPolicy,
    takeover_token: Option<String>,
    last_frame: Option<SemanticFrame>,
    /// What was done in the tab, for `run` to save.
    recent: Vec<DoneStep>,
    /// What a person is doing now.
    handoff: Option<DoneStep>,
    last_run: Option<run::LastRun>,
    /// Secrets typed here, which must not be in what `run` saves.
    typed_secrets: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct TakeoverTokenEntry {
    pub(crate) tab_id: String,
    /// Hidden in the forms of the page, so that an answer comes from someone who sees it.
    pub(crate) form_key: String,
    /// Sent as an `HttpOnly; SameSite=Strict` cookie on `GET /takeover/{token}` and required to
    /// upgrade `/takeover/{token}/ws` so an agent holding only the URL cannot hijack the stream.
    pub(crate) ws_key: String,
    pub(crate) bridge: Option<Arc<dyn TakeoverBridge>>,
    pub(crate) expires_at: Instant,
}

/// Constant-time byte slice comparison (never short-circuits on length mismatch).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = (a.len() ^ b.len()) as u64;
    for i in 0..max_len {
        let x = if i < a.len() { a[i] } else { 0 };
        let y = if i < b.len() { b[i] } else { 0 };
        diff |= (x ^ y) as u64;
    }
    std::hint::black_box(diff) == 0
}

/// Lightweight shared state cloned by `DaemonState` so `/health` and `/takeover/{token}/ws`
/// never contend with any tab's slow CDP operations.
#[derive(Clone)]
pub(crate) struct DaemonSharedState {
    pub(crate) live_tabs: Arc<AtomicUsize>,
    pub(crate) hibernated_tabs: Arc<AtomicUsize>,
    pub(crate) max_tabs: usize,
    pub(crate) policy_locked: Arc<AtomicBool>,
    pub(crate) takeover_tokens: Arc<RwLock<HashMap<String, TakeoverTokenEntry>>>,
}

impl DaemonSharedState {
    pub(crate) fn is_takeover_token_valid(&self, token: &str) -> bool {
        let now = Instant::now();
        self.takeover_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .is_some_and(|e| e.expires_at > now)
    }

    pub(crate) fn takeover_bridge_for_token(
        &self,
        token: &str,
    ) -> Result<(String, Option<Arc<dyn TakeoverBridge>>), DaemonError> {
        let now = Instant::now();
        let map = self
            .takeover_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get(token)
            .filter(|e| e.expires_at > now)
            .ok_or_else(|| DaemonError::InvalidTakeoverToken(token.to_string()))?;
        Ok((entry.tab_id.clone(), entry.bridge.clone()))
    }

    fn form_key(&self, token: &str) -> Option<String> {
        let now = Instant::now();
        let tokens = self.takeover_tokens.read();
        let tokens = tokens.unwrap_or_else(|e| e.into_inner());
        tokens
            .get(token)
            .filter(|e| e.expires_at > now)
            .map(|entry| entry.form_key.clone())
    }

    pub(crate) fn ws_key(&self, token: &str) -> Option<String> {
        let now = Instant::now();
        let tokens = self.takeover_tokens.read();
        let tokens = tokens.unwrap_or_else(|e| e.into_inner());
        tokens
            .get(token)
            .filter(|e| e.expires_at > now)
            .map(|entry| entry.ws_key.clone())
    }

    pub(crate) fn check_form_key(&self, token: &str, key: &str) -> Result<(), DaemonError> {
        match self.form_key(token) {
            Some(real) if constant_time_eq(real.as_bytes(), key.as_bytes()) => Ok(()),
            Some(_) => Err(DaemonError::Refused("answer on the takeover page".into())),
            None => Err(DaemonError::InvalidTakeoverToken(token.into())),
        }
    }

    pub(crate) fn check_ws_key(&self, token: &str, key: &str) -> Result<(), DaemonError> {
        match self.ws_key(token) {
            Some(real) if constant_time_eq(real.as_bytes(), key.as_bytes()) => Ok(()),
            Some(_) => Err(DaemonError::Refused(
                "takeover websocket requires cookie from takeover page".into(),
            )),
            None => Err(DaemonError::InvalidTakeoverToken(token.into())),
        }
    }

    pub(crate) fn takeover_view_meta(
        &self,
        token: &str,
    ) -> Result<(String, String, String), DaemonError> {
        let now = Instant::now();
        let map = self
            .takeover_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map
            .get(token)
            .filter(|e| e.expires_at > now)
            .ok_or_else(|| DaemonError::InvalidTakeoverToken(token.to_string()))?;
        Ok((
            entry.tab_id.clone(),
            entry.form_key.clone(),
            entry.ws_key.clone(),
        ))
    }

    pub(crate) fn tab_id_for_takeover_token(&self, token: &str) -> Result<String, DaemonError> {
        let now = Instant::now();
        let map = self
            .takeover_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(token)
            .filter(|e| e.expires_at > now)
            .map(|e| e.tab_id.clone())
            .ok_or_else(|| DaemonError::InvalidTakeoverToken(token.to_string()))
    }
}

#[derive(Clone)]
pub(crate) struct TabEntry {
    created_seq: u64,
    session: Arc<Mutex<TabSession>>,
    meta: Arc<RwLock<TabSummary>>,
    latest_frame: Arc<RwLock<Option<SemanticFrame>>>,
    ws_subscribers: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    alerts_subscribed: bool,
    profile_name: Option<String>,
}

struct LiveSlotGuard {
    tabs: Arc<Mutex<TabManager>>,
    armed: bool,
}

impl LiveSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LiveSlotGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut mgr = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.reserved_live_slots = mgr.reserved_live_slots.saturating_sub(1);
        }
    }
}

/// Factory closure creating a backend instance for each new tab.
pub type BackendFactory =
    Box<dyn Fn(LeanLoaderPolicy) -> Box<dyn EngineBackend> + Send + Sync + 'static>;

/// Rich per-tab creation context passed to context-aware backend factories (e.g. `RouterBackend`).
#[derive(Debug, Clone)]
pub struct TabBackendContext {
    pub profile: Option<String>,
    pub lean_policy: LeanLoaderPolicy,
    pub initial_url: Option<String>,
    pub has_inline_html: bool,
}

/// Fallible, profile- and URL-aware backend factory used by dual-backend routing.
pub type ContextBackendFactory = Box<
    dyn Fn(TabBackendContext) -> Result<Box<dyn EngineBackend>, BackendError>
        + Send
        + Sync
        + 'static,
>;

/// Multi-tab runtime managing 1–100 live tabs, profiles, site fallback overrides, and live takeovers.
///
/// Each tab owns its own `Arc<Mutex<TabSession>>` while `TabManager` holds only microsecond-locked
/// registry/metadata maps so slow live navigations on one tab NEVER stall `/health`, sibling tabs,
/// or interactive `/takeover/{token}/ws` streams.
pub struct TabManager {
    tabs: HashMap<String, TabEntry>,
    reserved_live_slots: usize,
    shared: DaemonSharedState,
    next_tab_seq: u64,
    max_tabs: usize,
    profile_store: Arc<ProfileStore>,
    encoder: CompactGridEncoder,
    backend_factory: Arc<ContextBackendFactory>,
    global_site_overrides: HashMap<String, LoadingMode>,
    event_tx: broadcast::Sender<TabEvent>,
    policy: Option<SafetyPolicy>,
    flows_dir: std::path::PathBuf,
    runs: HashMap<String, run::OpenRun>,
    flow_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

const MAX_HIBERNATED_TABS: usize = 128;

pub(crate) struct WsSubscriberGuard {
    tabs: Arc<Mutex<TabManager>>,
    tab_id: String,
    active: bool,
}

impl WsSubscriberGuard {
    pub(crate) fn set_active(&mut self, next: bool) {
        if self.active == next {
            return;
        }
        let mut mgr = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
        if next {
            mgr.register_ws_subscriber(&self.tab_id);
        } else {
            mgr.unregister_ws_subscriber(&self.tab_id);
        }
        self.active = next;
    }
}

impl Drop for WsSubscriberGuard {
    fn drop(&mut self) {
        if self.active {
            self.tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unregister_ws_subscriber(&self.tab_id);
        }
    }
}

impl TabManager {
    pub fn new(data_dir: impl Into<std::path::PathBuf>, max_tabs: usize) -> Self {
        Self::with_factory(
            data_dir,
            max_tabs,
            Box::new(|lean_policy| Box::new(HarnessBackend::new(1280.0, 800.0, lean_policy))),
        )
    }

    pub fn with_factory(
        data_dir: impl Into<std::path::PathBuf>,
        max_tabs: usize,
        backend_factory: BackendFactory,
    ) -> Self {
        Self::with_context_factory(
            data_dir,
            max_tabs,
            Box::new(move |ctx| Ok((backend_factory)(ctx.lean_policy))),
        )
    }

    pub fn with_context_factory(
        data_dir: impl Into<std::path::PathBuf>,
        max_tabs: usize,
        backend_factory: ContextBackendFactory,
    ) -> Self {
        let data_dir_buf = data_dir.into();
        let flows_dir = data_dir_buf.join("flows");
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let max_t = max_tabs.max(1);
        Self {
            tabs: HashMap::new(),
            reserved_live_slots: 0,
            shared: DaemonSharedState {
                live_tabs: Arc::new(AtomicUsize::new(0)),
                hibernated_tabs: Arc::new(AtomicUsize::new(0)),
                max_tabs: max_t,
                policy_locked: Arc::new(AtomicBool::new(false)),
                takeover_tokens: Arc::new(RwLock::new(HashMap::new())),
            },
            next_tab_seq: 1,
            max_tabs: max_t,
            profile_store: Arc::new(ProfileStore::new(data_dir_buf)),
            encoder: CompactGridEncoder::default(),
            backend_factory: Arc::new(backend_factory),
            global_site_overrides: HashMap::new(),
            policy: None,
            flows_dir,
            runs: HashMap::new(),
            flow_locks: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
        }
    }

    /// The policy of every tab opened from now on, in place of what a profile has stored.
    /// Locks per-tab HTTP policy modification behind `--admin-token` / `/takeover/{token}` UI.
    pub fn set_policy(&mut self, policy: SafetyPolicy) {
        self.policy = Some(policy);
        self.shared.policy_locked.store(true, Ordering::SeqCst);
    }

    pub fn is_policy_locked(&self) -> bool {
        self.shared.policy_locked.load(Ordering::SeqCst)
    }

    fn apply_url_guard(backend: &mut dyn EngineBackend, policy: &SafetyPolicy) {
        let policy_clone = policy.clone();
        backend.set_url_guard(Some(Arc::new(move |url: &str| policy_clone.check_url(url))));
    }

    fn sync_backend_url_guard(tab: &mut TabSession) {
        let policy_clone = tab.policy.clone();
        if let Some(ref mut backend) = tab.backend {
            backend.set_url_guard(Some(Arc::new(move |url: &str| policy_clone.check_url(url))));
        }
    }

    fn next_random_tab_id(&mut self) -> (u64, String) {
        let seq = self.next_tab_seq;
        self.next_tab_seq += 1;
        loop {
            let candidate = format!("t_{}", &Uuid::new_v4().simple().to_string()[..12]);
            if !self.tabs.contains_key(&candidate) {
                return (seq, candidate);
            }
        }
    }

    pub(crate) fn shared_state(&self) -> DaemonSharedState {
        self.shared.clone()
    }

    fn sync_counters(&self) {
        let mut live = 0usize;
        let mut hib = 0usize;
        for entry in self.tabs.values() {
            let meta = entry.meta.read().unwrap_or_else(|e| e.into_inner());
            if meta.lifecycle == TabLifecycle::Hibernated {
                hib += 1;
            } else {
                live += 1;
            }
        }
        self.shared.live_tabs.store(live, Ordering::SeqCst);
        self.shared.hibernated_tabs.store(hib, Ordering::SeqCst);
    }

    fn try_reserve_live_slot(&mut self) -> Result<(), DaemonError> {
        if self.live_tab_count() + self.reserved_live_slots >= self.max_tabs {
            return Err(DaemonError::TabLimitReached(self.max_tabs));
        }
        self.reserved_live_slots += 1;
        Ok(())
    }

    /// Creates a `TabManager` wired to the Phase 2A dual-backend router (`Auto` / `Chromium` /
    /// `Harness` / `Servo`) backed by a shared `ChromiumPool` for live websites.
    pub fn with_router(
        data_dir: impl Into<std::path::PathBuf>,
        max_tabs: usize,
        mode: BackendMode,
        mut chromium_config: ChromiumConfig,
    ) -> Self {
        let data_dir_buf = data_dir.into();
        chromium_config.data_dir = data_dir_buf.clone();
        let pool = Arc::new(ChromiumPool::new(chromium_config));
        Self::with_context_factory(
            data_dir_buf,
            max_tabs,
            Box::new(move |ctx| {
                let effective_url = if ctx.has_inline_html && mode == BackendMode::Auto {
                    None
                } else {
                    ctx.initial_url.as_deref()
                };
                let router = RouterBackend::new(
                    mode,
                    Arc::clone(&pool),
                    ctx.profile,
                    ctx.lean_policy,
                    effective_url,
                )?;
                Ok(Box::new(router))
            }),
        )
    }

    pub fn event_sender(&self) -> broadcast::Sender<TabEvent> {
        self.event_tx.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<TabEvent> {
        self.event_tx.subscribe()
    }

    pub fn max_tabs(&self) -> usize {
        self.max_tabs
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn live_tab_count(&self) -> usize {
        self.tabs
            .values()
            .filter(|e| {
                e.meta.read().unwrap_or_else(|p| p.into_inner()).lifecycle
                    != TabLifecycle::Hibernated
            })
            .count()
    }

    pub fn hibernated_tab_count(&self) -> usize {
        self.tabs
            .values()
            .filter(|e| {
                e.meta.read().unwrap_or_else(|p| p.into_inner()).lifecycle
                    == TabLifecycle::Hibernated
            })
            .count()
    }

    pub fn is_alerts_subscribed(&self, tab_id: &str) -> Result<bool, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        Ok(entry.alerts_subscribed)
    }

    /// Returns the latest cached live `SemanticFrame` for `tab_id` without rehydrating
    /// hibernated tabs or bumping frame versions (used to resync lagged binary WS clients).
    pub fn latest_live_frame(&self, tab_id: &str) -> Option<SemanticFrame> {
        let entry = self.tabs.get(tab_id)?;
        if entry
            .meta
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lifecycle
            == TabLifecycle::Hibernated
        {
            return None;
        }
        entry
            .latest_frame
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn register_ws_subscriber(&mut self, tab_id: &str) {
        if let Some(entry) = self.tabs.get(tab_id) {
            entry.ws_subscribers.fetch_add(1, Ordering::SeqCst);
            let mut m = entry.meta.write().unwrap_or_else(|e| e.into_inner());
            m.alerts_subscribed =
                entry.alerts_subscribed || entry.ws_subscribers.load(Ordering::SeqCst) > 0;
        }
    }

    pub fn unregister_ws_subscriber(&mut self, tab_id: &str) {
        if let Some(entry) = self.tabs.get(tab_id) {
            let mut cur = entry.ws_subscribers.load(Ordering::SeqCst);
            while cur > 0 {
                match entry.ws_subscribers.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => {
                        let mut m = entry.meta.write().unwrap_or_else(|e| e.into_inner());
                        m.alerts_subscribed = entry.alerts_subscribed
                            || entry.ws_subscribers.load(Ordering::SeqCst) > 0;
                        break;
                    }
                    Err(next) => cur = next,
                }
            }
        }
    }

    /// Push a semantic alert directly to all subscribed WebSocket clients watching `tab_id`.
    pub fn push_alert(&mut self, tab_id: &str, alert: SemanticAlert) -> Result<(), DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let version = entry.meta.read().unwrap_or_else(|e| e.into_inner()).version;
        let shorthand = self.encoder.encode_alert(&alert);
        let _ = self.event_tx.send(TabEvent {
            tab_id: tab_id.to_string(),
            source_client: None,
            kind: TabEventKind::Alert {
                alert,
                shorthand,
                version,
            },
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_diff_and_alerts_via(
        event_tx: &broadcast::Sender<TabEvent>,
        encoder: &CompactGridEncoder,
        tab_id: &str,
        source_client: Option<u64>,
        diff: &SemanticDiff,
        diff_shorthand: &str,
        completed: u32,
        total: u32,
        halt: Option<BatchHalt>,
        version: u64,
    ) {
        let _ = event_tx.send(TabEvent {
            tab_id: tab_id.to_string(),
            source_client,
            kind: TabEventKind::Diff {
                diff: diff.clone(),
                diff_shorthand: diff_shorthand.to_string(),
                completed,
                total,
                halt,
                version,
            },
        });
        for alert in &diff.alerts {
            let shorthand = encoder.encode_alert(alert);
            let _ = event_tx.send(TabEvent {
                tab_id: tab_id.to_string(),
                source_client,
                kind: TabEventKind::Alert {
                    alert: alert.clone(),
                    shorthand,
                    version,
                },
            });
        }
    }

    fn build_lean_policy_from(
        global_site_overrides: &HashMap<String, LoadingMode>,
        profile_store: &ProfileStore,
        profile_name: Option<&str>,
        explicit_loading_mode: Option<LoadingMode>,
    ) -> Result<LeanLoaderPolicy, DaemonError> {
        let mut lean_policy = LeanLoaderPolicy::default();
        for (h, &m) in global_site_overrides {
            lean_policy.set_site_mode(h, m);
        }
        if let Some(pname) = profile_name {
            let pdata = profile_store.load_or_create(pname)?;
            for (h, m) in pdata.site_loading_modes {
                lean_policy.set_site_mode(&h, m);
            }
        }
        if let Some(m) = explicit_loading_mode {
            lean_policy.default_mode = m;
        }
        Ok(lean_policy)
    }

    fn build_summary(t: &TabSession) -> TabSummary {
        let has_ws_subs = t.ws_subscribers.load(Ordering::SeqCst) > 0;
        if let Some(ref b) = t.backend {
            let (url, title, version) = t
                .last_frame
                .as_ref()
                .map(|f| (f.url.clone(), f.title.clone(), f.version))
                .unwrap_or_else(|| ("about:blank".into(), String::new(), 0));
            TabSummary {
                tab_id: t.tab_id.clone(),
                url,
                title,
                profile: t.profile_name.clone(),
                lifecycle: t.lifecycle,
                loading_mode: b.loading_mode(),
                alerts_subscribed: t.alerts_subscribed || has_ws_subs,
                takeover_active: b.is_takeover_active(),
                version,
                backend: b.backend_name().to_string(),
            }
        } else if let Some(ref h) = t.hibernated {
            TabSummary {
                tab_id: t.tab_id.clone(),
                url: h.url.clone(),
                title: h.title.clone(),
                profile: t.profile_name.clone(),
                lifecycle: TabLifecycle::Hibernated,
                loading_mode: h.loading_mode,
                alerts_subscribed: t.alerts_subscribed || has_ws_subs,
                takeover_active: false,
                version: h.version,
                backend: h.backend_name.clone(),
            }
        } else {
            TabSummary {
                tab_id: t.tab_id.clone(),
                url: "about:blank".into(),
                title: String::new(),
                profile: t.profile_name.clone(),
                lifecycle: t.lifecycle,
                loading_mode: t.explicit_loading_mode.unwrap_or(LoadingMode::Lean),
                alerts_subscribed: t.alerts_subscribed || has_ws_subs,
                takeover_active: false,
                version: 0,
                backend: "hibernated".into(),
            }
        }
    }

    fn sync_entry_meta(entry: &TabEntry, tab: &TabSession) {
        let summary = Self::build_summary(tab);
        *entry.meta.write().unwrap_or_else(|e| e.into_inner()) = summary;
        *entry
            .latest_frame
            .write()
            .unwrap_or_else(|e| e.into_inner()) = if tab.lifecycle == TabLifecycle::Hibernated {
            None
        } else {
            tab.last_frame.clone()
        };
    }

    fn hydrate_tab_session_body(
        tab: &mut TabSession,
        entry: &TabEntry,
        backend_factory: &Arc<ContextBackendFactory>,
        lean_policy: LeanLoaderPolicy,
        for_navigation: bool,
    ) -> Result<(), DaemonError> {
        let profile_name = tab.profile_name.clone();
        let explicit_mode = tab.explicit_loading_mode;
        let saved = tab.hibernated.clone();
        let initial_url = if for_navigation {
            None
        } else {
            saved.as_ref().map(|h| h.url.clone())
        };
        let has_inline_html = saved.as_ref().is_some_and(|h| h.saved_html.is_some());

        let mut backend = (backend_factory)(TabBackendContext {
            profile: profile_name,
            lean_policy,
            initial_url,
            has_inline_html,
        })?;
        if let Some(m) = explicit_mode {
            backend.set_loading_mode(m);
        }
        Self::apply_url_guard(backend.as_mut(), &tab.policy);

        if !for_navigation {
            if let Some(ref h) = saved {
                if !h.url.is_empty() {
                    if let Err(reason) = tab.policy.check_url(&h.url) {
                        return Err(DaemonError::Backend(BackendError::NavigationFailed {
                            url: h.url.clone(),
                            reason,
                        }));
                    }
                }
                if let Some(ref html) = h.saved_html {
                    backend.load_html(&h.url, html)?;
                } else if !h.url.is_empty() && h.url != "about:blank" {
                    backend.navigate(&h.url)?;
                }
                if h.scroll_x_px.abs() > 0.5 || h.scroll_y_px.abs() > 0.5 {
                    let _ = backend.execute(EngineCommand::Scroll {
                        target: None,
                        dx_px: h.scroll_x_px,
                        dy_px: h.scroll_y_px,
                    });
                }
            }
        }

        let initial_raw = if !for_navigation {
            Some(backend.layout_frame()?)
        } else {
            None
        };

        let now = now_ms();
        tab.backend = Some(backend);
        tab.hibernated = None;
        tab.lifecycle = TabLifecycle::Active;
        tab.last_active_ms = now;

        if let Some(raw) = initial_raw {
            tab.extractor.registry.clear();
            tab.diff_engine.reset();
            let mut next_h = tab.extractor.registry.next_handle();
            let mut preview_frame = tab.extractor.extract_preview(&raw, now);
            // A page loaded from a server again can show other records.
            if let Some(h) = saved.as_ref().filter(|h| h.saved_html.is_some()) {
                let mut counts: HashMap<HandleFingerprint, usize> = HashMap::new();
                let mut new_bindings: Vec<(RawNodeKey, u32)> = Vec::new();
                for node in &mut preview_frame.nodes {
                    if node.handle.is_some() {
                        let fp = HandleFingerprint::from_node(node);
                        let occ = *counts.get(&fp).unwrap_or(&0);
                        counts.insert(fp.clone(), occ + 1);
                        let assigned = if let Some(&orig) = h.saved_handles.get(&(fp, occ)) {
                            orig
                        } else {
                            let fresh = next_h;
                            next_h = next_h.saturating_add(1);
                            fresh
                        };
                        node.handle = Some(assigned);
                        new_bindings.push((RawNodeKey(node.stable_key), assigned));
                    }
                }
                tab.extractor
                    .registry
                    .rebind_from_saved(new_bindings, next_h);
            }
            tab.diff_engine
                .commit_action_frame(preview_frame.clone(), 0, None);
            tab.last_frame = Some(preview_frame);
        }
        Self::sync_entry_meta(entry, tab);
        Ok(())
    }

    fn ensure_hydrated_direct(
        &mut self,
        tab_id: &str,
        for_navigation: bool,
    ) -> Result<bool, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        if tab.backend.is_some() {
            return Ok(false);
        }
        if self.live_tab_count() + self.reserved_live_slots >= self.max_tabs {
            return Err(DaemonError::TabLimitReached(self.max_tabs));
        }
        let lean_policy = Self::build_lean_policy_from(
            &self.global_site_overrides,
            &self.profile_store,
            tab.profile_name.as_deref(),
            tab.explicit_loading_mode,
        )?;
        let factory = Arc::clone(&self.backend_factory);
        Self::hydrate_tab_session_body(&mut tab, &entry, &factory, lean_policy, for_navigation)?;
        drop(tab);
        self.sync_counters();
        Ok(true)
    }

    fn backend_mut(tab: &mut TabSession) -> Result<&mut Box<dyn EngineBackend>, DaemonError> {
        tab.backend.as_mut().ok_or_else(|| {
            DaemonError::Backend(BackendError::Unavailable(
                "tab backend is not hydrated".into(),
            ))
        })
    }

    /// Acquires `entry.session` with its backend guaranteed hydrated, while NEVER acquiring
    /// `Mutex<TabManager>` while `Mutex<TabSession>` is held (prevents AB-BA deadlocks).
    fn lock_hydrated_session<'a>(
        tabs: &Arc<Mutex<TabManager>>,
        entry: &'a TabEntry,
        for_navigation: bool,
    ) -> Result<std::sync::MutexGuard<'a, TabSession>, DaemonError> {
        for _ in 0..8 {
            let (profile_name, explicit_loading_mode) = {
                let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
                if entry.closed.load(Ordering::SeqCst) {
                    return Err(DaemonError::TabNotFound(tab.tab_id.clone()));
                }
                if tab.backend.is_some() {
                    return Ok(tab);
                }
                (tab.profile_name.clone(), tab.explicit_loading_mode)
            };
            let (lean_policy, factory) = {
                let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
                mgr.try_reserve_live_slot()?;
                let lp = Self::build_lean_policy_from(
                    &mgr.global_site_overrides,
                    &mgr.profile_store,
                    profile_name.as_deref(),
                    explicit_loading_mode,
                );
                match lp {
                    Ok(p) => (p, Arc::clone(&mgr.backend_factory)),
                    Err(e) => {
                        mgr.reserved_live_slots = mgr.reserved_live_slots.saturating_sub(1);
                        return Err(e);
                    }
                }
            };
            // Declare `guard` BEFORE locking `entry.session` so `tab` ALWAYS drops before `guard`,
            // preserving strict lock ordering (`Mutex<TabManager>` is never taken under `TabSession`).
            let mut guard = LiveSlotGuard {
                tabs: Arc::clone(tabs),
                armed: true,
            };
            let hydrate_res = {
                let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
                if entry.closed.load(Ordering::SeqCst) {
                    Err(DaemonError::TabNotFound(tab.tab_id.clone()))
                } else if tab.backend.is_some() {
                    Ok(())
                } else {
                    Self::hydrate_tab_session_body(
                        &mut tab,
                        entry,
                        &factory,
                        lean_policy,
                        for_navigation,
                    )
                }
            };
            {
                let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
                guard.disarm();
                mgr.reserved_live_slots = mgr.reserved_live_slots.saturating_sub(1);
                mgr.sync_counters();
            }
            hydrate_res?;
        }
        Err(DaemonError::Backend(BackendError::Unavailable(
            "tab could not be hydrated due to concurrent hibernation".into(),
        )))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_new_tab_resources(
        backend_factory: &Arc<ContextBackendFactory>,
        encoder: &CompactGridEncoder,
        url: Option<&str>,
        html: Option<&str>,
        profile_name: Option<String>,
        loading_mode: Option<LoadingMode>,
        lean_policy: LeanLoaderPolicy,
        safety_policy: SafetyPolicy,
        alerts_subscribed: bool,
    ) -> Result<(TabSession, SemanticFrame, String, usize), DaemonError> {
        let mut backend = (backend_factory)(TabBackendContext {
            profile: profile_name.clone(),
            lean_policy,
            initial_url: url.map(|s| s.to_string()),
            has_inline_html: html.is_some(),
        })?;
        if let Some(m) = loading_mode {
            backend.set_loading_mode(m);
        }
        Self::apply_url_guard(backend.as_mut(), &safety_policy);
        if let Some(raw_html) = html {
            backend.load_html(url.unwrap_or("https://inline.local/"), raw_html)?;
        } else if let Some(u) = url {
            backend.navigate(u)?;
        }

        let now = now_ms();
        let mut extractor = SemanticExtractor::default();
        let mut diff_engine = SettleDiffEngine::default();
        let raw = backend.layout_frame()?;
        if !raw.url.is_empty() {
            if let Err(reason) = safety_policy.check_url(&raw.url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: raw.url,
                    reason,
                }));
            }
        }
        let frame = extractor.extract(&raw, now);
        diff_engine.commit_action_frame(frame.clone(), 0, None);
        let shorthand = encoder.encode_frame(&frame);
        let wire_bytes_len = encode_frame(&WireMessage::Snapshot(frame.clone()))
            .map(|b| b.len())
            .unwrap_or(0);

        let mut session = TabSession {
            tab_id: String::new(), // filled on registration
            profile_name,
            explicit_loading_mode: loading_mode,
            lifecycle: TabLifecycle::Active,
            alerts_subscribed,
            ws_subscribers: Arc::new(AtomicUsize::new(0)),
            last_active_ms: now,
            backend: Some(backend),
            hibernated: None,
            extractor,
            diff_engine,
            policy: safety_policy,
            takeover_token: None,
            last_frame: Some(frame.clone()),
            recent: Vec::new(),
            handoff: None,
            last_run: None,
            typed_secrets: Vec::new(),
        };
        if let Some(url) = url.filter(|_| html.is_none()) {
            Self::remember_page(&mut session, url);
        }
        Ok((session, frame, shorthand, wire_bytes_len))
    }

    pub fn open_tab(
        &mut self,
        url: Option<&str>,
        html: Option<&str>,
        profile: Option<&str>,
        loading_mode: Option<LoadingMode>,
        alerts_subscribed: bool,
    ) -> Result<SnapshotResponse, DaemonError> {
        if self.live_tab_count() + self.reserved_live_slots >= self.max_tabs {
            return Err(DaemonError::TabLimitReached(self.max_tabs));
        }

        let mut lean_policy = LeanLoaderPolicy::default();
        for (h, &m) in &self.global_site_overrides {
            lean_policy.set_site_mode(h, m);
        }
        let mut safety_policy = SafetyPolicy::default();

        let profile_name = if let Some(pname) = profile {
            let trimmed = pname.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ephemeral") {
                None
            } else {
                let pdata = self.profile_store.load_or_create(trimmed)?;
                for (h, m) in pdata.site_loading_modes {
                    lean_policy.set_site_mode(&h, m);
                }
                safety_policy = pdata.safety_policy;
                Some(trimmed.to_string())
            }
        } else {
            None
        };

        if let Some(m) = loading_mode {
            lean_policy.default_mode = m;
        }
        safety_policy = self.policy.clone().unwrap_or(safety_policy);

        let effective_open_url = url.or_else(|| html.map(|_| "https://inline.local/"));
        if let Some(u) = effective_open_url {
            if let Err(reason) = safety_policy.check_url(u) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: u.to_string(),
                    reason,
                }));
            }
        }

        let (mut session, frame, shorthand, wire_bytes_len) = Self::build_new_tab_resources(
            &self.backend_factory,
            &self.encoder,
            url,
            html,
            profile_name.clone(),
            loading_mode,
            lean_policy,
            safety_policy,
            alerts_subscribed,
        )?;

        let (created_seq, tab_id) = self.next_random_tab_id();
        session.tab_id = tab_id.clone();
        let ws_subscribers = Arc::clone(&session.ws_subscribers);
        let summary = Self::build_summary(&session);
        let entry = TabEntry {
            created_seq,
            session: Arc::new(Mutex::new(session)),
            meta: Arc::new(RwLock::new(summary)),
            latest_frame: Arc::new(RwLock::new(Some(frame.clone()))),
            ws_subscribers,
            closed: Arc::new(AtomicBool::new(false)),
            alerts_subscribed,
            profile_name,
        };
        self.tabs.insert(tab_id.clone(), entry);
        self.sync_counters();

        Ok(SnapshotResponse {
            tab_id,
            version: frame.version,
            url: frame.url.clone(),
            title: frame.title.clone(),
            shorthand,
            frame,
            wire_bytes_len,
        })
    }

    /// Concurrent `open_tab`: reserves a live slot in microseconds, builds & navigates the browser
    /// backend completely OUTSIDE `Mutex<TabManager>`, then registers the ready tab in microseconds.
    pub(crate) fn open_tab_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        url: Option<&str>,
        html: Option<&str>,
        profile: Option<&str>,
        loading_mode: Option<LoadingMode>,
        alerts_subscribed: bool,
    ) -> Result<SnapshotResponse, DaemonError> {
        let (backend_factory, encoder, profile_name, lean_policy, safety_policy) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.try_reserve_live_slot()?;

            let prep = (|| -> Result<_, DaemonError> {
                let mut lean_policy = LeanLoaderPolicy::default();
                for (h, &m) in &mgr.global_site_overrides {
                    lean_policy.set_site_mode(h, m);
                }
                let mut safety_policy = SafetyPolicy::default();
                let profile_name = if let Some(pname) = profile {
                    let trimmed = pname.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ephemeral") {
                        None
                    } else {
                        let pdata = mgr.profile_store.load_or_create(trimmed)?;
                        for (h, m) in pdata.site_loading_modes {
                            lean_policy.set_site_mode(&h, m);
                        }
                        safety_policy = pdata.safety_policy;
                        Some(trimmed.to_string())
                    }
                } else {
                    None
                };
                if let Some(m) = loading_mode {
                    lean_policy.default_mode = m;
                }
                safety_policy = mgr.policy.clone().unwrap_or(safety_policy);
                let effective_open_url = url.or_else(|| html.map(|_| "https://inline.local/"));
                if let Some(u) = effective_open_url {
                    if let Err(reason) = safety_policy.check_url(u) {
                        return Err(DaemonError::Backend(BackendError::NavigationFailed {
                            url: u.to_string(),
                            reason,
                        }));
                    }
                }
                Ok((
                    Arc::clone(&mgr.backend_factory),
                    mgr.encoder.clone(),
                    profile_name,
                    lean_policy,
                    safety_policy,
                ))
            })();
            match prep {
                Ok(res) => res,
                Err(e) => {
                    mgr.reserved_live_slots = mgr.reserved_live_slots.saturating_sub(1);
                    return Err(e);
                }
            }
        };

        let mut guard = LiveSlotGuard {
            tabs: Arc::clone(tabs),
            armed: true,
        };

        let (mut session, frame, shorthand, wire_bytes_len) = Self::build_new_tab_resources(
            &backend_factory,
            &encoder,
            url,
            html,
            profile_name.clone(),
            loading_mode,
            lean_policy,
            safety_policy,
            alerts_subscribed,
        )?;

        let tab_id = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let (created_seq, tab_id) = mgr.next_random_tab_id();
            session.tab_id = tab_id.clone();
            let ws_subscribers = Arc::clone(&session.ws_subscribers);
            let summary = Self::build_summary(&session);
            let entry = TabEntry {
                created_seq,
                session: Arc::new(Mutex::new(session)),
                meta: Arc::new(RwLock::new(summary)),
                latest_frame: Arc::new(RwLock::new(Some(frame.clone()))),
                ws_subscribers,
                closed: Arc::new(AtomicBool::new(false)),
                alerts_subscribed,
                profile_name,
            };
            mgr.tabs.insert(tab_id.clone(), entry);
            guard.disarm();
            mgr.reserved_live_slots = mgr.reserved_live_slots.saturating_sub(1);
            mgr.sync_counters();
            tab_id
        };

        Ok(SnapshotResponse {
            tab_id,
            version: frame.version,
            url: frame.url.clone(),
            title: frame.title.clone(),
            shorthand,
            frame,
            wire_bytes_len,
        })
    }

    pub fn list_tabs(&self) -> Vec<TabSummary> {
        let mut list: Vec<(u64, TabSummary)> = self
            .tabs
            .values()
            .map(|e| {
                (
                    e.created_seq,
                    e.meta.read().unwrap_or_else(|p| p.into_inner()).clone(),
                )
            })
            .collect();
        list.sort_by_key(|(seq, _)| *seq);
        list.into_iter().map(|(_, s)| s).collect()
    }

    pub fn close_tab(&mut self, tab_id: &str) -> Result<(), DaemonError> {
        let entry = self
            .tabs
            .remove(tab_id)
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        entry.closed.store(true, Ordering::SeqCst);
        let _ = self.remove_runs_for_tab(tab_id);
        {
            let mut tokens = self
                .shared
                .takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner());
            tokens.retain(|_, v| v.tab_id != tab_id);
        }
        self.sync_counters();
        drop(entry);
        Ok(())
    }

    pub(crate) fn close_tab_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
    ) -> Result<(), DaemonError> {
        let entry = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .remove(tab_id)
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            entry.closed.store(true, Ordering::SeqCst);
            let _ = mgr.remove_runs_for_tab(tab_id);
            {
                let mut tokens = mgr
                    .shared
                    .takeover_tokens
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                tokens.retain(|_, v| v.tab_id != tab_id);
            }
            mgr.sync_counters();
            entry
        };
        // Drop `TabEntry` (and ChromiumBackend -> Target.closeTarget) OUTSIDE `Mutex<TabManager>`.
        drop(entry);
        Ok(())
    }

    fn remove_runs_for_tab(&mut self, tab_id: &str) -> Vec<String> {
        let removed: Vec<String> = self
            .runs
            .iter()
            .filter(|(_, r)| r.tab_id == tab_id)
            .map(|(id, _)| id.clone())
            .collect();
        self.runs.retain(|_, r| r.tab_id != tab_id);
        removed
    }

    fn evict_excess_hibernated_tabs(
        &mut self,
        keep_tab_id: &str,
    ) -> (Vec<TabEntry>, Vec<String>, std::path::PathBuf) {
        let mut hibernated: Vec<(u64, String)> = self
            .tabs
            .iter()
            .filter(|(id, e)| {
                id.as_str() != keep_tab_id
                    && e.meta.read().unwrap_or_else(|p| p.into_inner()).lifecycle
                        == TabLifecycle::Hibernated
            })
            .map(|(id, e)| (e.created_seq, id.clone()))
            .collect();
        let total_hib = hibernated.len()
            + usize::from(self.tabs.get(keep_tab_id).is_some_and(|e| {
                e.meta.read().unwrap_or_else(|p| p.into_inner()).lifecycle
                    == TabLifecycle::Hibernated
            }));
        if total_hib <= MAX_HIBERNATED_TABS {
            return (Vec::new(), Vec::new(), self.runs_dir());
        }
        hibernated.sort_by_key(|(seq, _)| *seq);
        let to_evict = total_hib - MAX_HIBERNATED_TABS;
        let mut evicted = Vec::with_capacity(to_evict);
        let mut removed_runs = Vec::new();
        for (_, id) in hibernated.into_iter().take(to_evict) {
            if let Some(entry) = self.tabs.remove(&id) {
                entry.closed.store(true, Ordering::SeqCst);
                removed_runs.extend(self.remove_runs_for_tab(&id));
                self.shared
                    .takeover_tokens
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|_, v| v.tab_id != id);
                evicted.push(entry);
            }
        }
        (evicted, removed_runs, self.runs_dir())
    }

    fn hibernate_locked_session(
        entry: &TabEntry,
        tab: &mut TabSession,
        takeover_tokens: &Arc<RwLock<HashMap<String, TakeoverTokenEntry>>>,
    ) -> (TabSummary, Option<Box<dyn EngineBackend>>) {
        if tab.lifecycle == TabLifecycle::Hibernated && tab.backend.is_none() {
            return (Self::build_summary(tab), None);
        }

        if let Some(tok) = tab.takeover_token.take() {
            takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tok);
        }

        let (url, title, version, scroll_x_px, scroll_y_px, saved_handles) =
            if let Some(ref f) = tab.last_frame {
                let mut counts: HashMap<HandleFingerprint, usize> = HashMap::new();
                let mut map: HashMap<(HandleFingerprint, usize), u32> = HashMap::new();
                for node in &f.nodes {
                    if let Some(handle) = node.handle {
                        let fp = HandleFingerprint::from_node(node);
                        let occ = *counts.get(&fp).unwrap_or(&0);
                        counts.insert(fp.clone(), occ + 1);
                        map.insert((fp, occ), handle);
                    }
                }
                (
                    f.url.clone(),
                    f.title.clone(),
                    f.version,
                    f.viewport.scroll_x_px,
                    f.viewport.scroll_y_px,
                    map,
                )
            } else {
                (
                    "about:blank".into(),
                    String::new(),
                    tab.extractor.current_version(),
                    0.0,
                    0.0,
                    HashMap::new(),
                )
            };

        let old_backend = tab.backend.take();
        let (saved, old_backend) = if let Some(mut backend) = old_backend {
            if backend.is_takeover_active() {
                backend.set_takeover_active(false);
            }
            let h = HibernatedState {
                url,
                title,
                saved_html: backend.current_html(),
                loading_mode: backend.loading_mode(),
                version,
                backend_name: backend.backend_name().to_string(),
                scroll_x_px,
                scroll_y_px,
                saved_handles,
            };
            (h, Some(backend))
        } else {
            let h = tab.hibernated.clone().unwrap_or(HibernatedState {
                url,
                title,
                saved_html: None,
                loading_mode: tab.explicit_loading_mode.unwrap_or(LoadingMode::Lean),
                version,
                backend_name: "hibernated".into(),
                scroll_x_px,
                scroll_y_px,
                saved_handles,
            });
            (h, None)
        };

        tab.last_frame = None;
        tab.handoff = None;
        tab.policy.invalidate_approvals();
        tab.extractor.registry.clear();
        tab.diff_engine.reset();
        tab.lifecycle = TabLifecycle::Hibernated;
        tab.hibernated = Some(saved);
        let summary = Self::build_summary(tab);
        Self::sync_entry_meta(entry, tab);
        (summary, old_backend)
    }

    /// Hibernates a live tab: retains URL, title, profile, safety policy, and serialized HTML
    /// snapshot while dropping the live layout/DOM backend to reclaim memory and live-tab capacity.
    pub fn hibernate_tab(&mut self, tab_id: &str) -> Result<TabSummary, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let (summary, old_backend) = {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            Self::hibernate_locked_session(&entry, &mut tab, &self.shared.takeover_tokens)
        };
        drop(old_backend);
        let (evicted, removed_runs, runs_dir) = self.evict_excess_hibernated_tabs(tab_id);
        self.sync_counters();
        drop(evicted);
        for run_id in removed_runs {
            run::remove_uncommitted_run_record(&runs_dir, &run_id);
        }
        Ok(summary)
    }

    pub(crate) fn hibernate_tab_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
    ) -> Result<TabSummary, DaemonError> {
        let (entry, takeover_tokens) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, Arc::clone(&mgr.shared.takeover_tokens))
        };
        let (summary, old_backend) = {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            Self::hibernate_locked_session(&entry, &mut tab, &takeover_tokens)
        };
        let (evicted, removed_runs, runs_dir) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let res = mgr.evict_excess_hibernated_tabs(tab_id);
            mgr.sync_counters();
            res
        };
        drop(old_backend);
        drop(evicted);
        for run_id in removed_runs {
            run::remove_uncommitted_run_record(&runs_dir, &run_id);
        }
        Ok(summary)
    }

    pub fn set_lifecycle(
        &mut self,
        tab_id: &str,
        lifecycle: TabLifecycle,
    ) -> Result<(), DaemonError> {
        match lifecycle {
            TabLifecycle::Hibernated => {
                self.hibernate_tab(tab_id)?;
                Ok(())
            }
            TabLifecycle::Active => {
                self.ensure_hydrated_direct(tab_id, false)?;
                let entry = self
                    .tabs
                    .get(tab_id)
                    .cloned()
                    .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
                let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
                tab.lifecycle = TabLifecycle::Active;
                tab.last_active_ms = now_ms();
                Self::sync_entry_meta(&entry, &tab);
                Ok(())
            }
            TabLifecycle::BackgroundThrottled => {
                let entry = self
                    .tabs
                    .get(tab_id)
                    .cloned()
                    .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
                let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
                if tab.lifecycle != TabLifecycle::Hibernated {
                    tab.lifecycle = TabLifecycle::BackgroundThrottled;
                    Self::sync_entry_meta(&entry, &tab);
                }
                Ok(())
            }
        }
    }

    /// Reclaims expired takeover tokens and restores zero-paint lean mode on tabs whose
    /// takeover token TTL elapsed without an explicit handback.
    pub fn sweep_expired_takeovers(&mut self) -> usize {
        let now = Instant::now();
        let expired: Vec<(String, String)> = {
            let mut map = self
                .shared
                .takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let dead: Vec<(String, String)> = map
                .iter()
                .filter(|(_, e)| e.expires_at <= now)
                .map(|(tok, e)| (tok.clone(), e.tab_id.clone()))
                .collect();
            for (tok, _) in &dead {
                map.remove(tok);
            }
            dead
        };
        let mut restored = 0usize;
        for (tok, tab_id) in expired {
            if let Some(entry) = self.tabs.get(&tab_id) {
                if let Ok(mut tab) = entry.session.try_lock() {
                    if tab.takeover_token.as_deref() == Some(tok.as_str()) {
                        if let Some(ref mut backend) = tab.backend {
                            backend.set_takeover_active(false);
                        }
                        tab.takeover_token = None;
                        Self::remember_takeover(&mut tab, false);
                        Self::sync_entry_meta(entry, &tab);
                        restored += 1;
                    }
                }
            }
        }
        // Also catch any tab whose token was already evicted from the map during an earlier sweep
        // while the tab lock was busy.
        let active_tokens: std::collections::HashSet<String> = self
            .shared
            .takeover_tokens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for entry in self.tabs.values() {
            if let Ok(mut tab) = entry.session.try_lock() {
                if let Some(ref tok) = tab.takeover_token {
                    if !active_tokens.contains(tok) {
                        if let Some(ref mut backend) = tab.backend {
                            backend.set_takeover_active(false);
                        }
                        tab.takeover_token = None;
                        Self::remember_takeover(&mut tab, false);
                        Self::sync_entry_meta(entry, &tab);
                        restored += 1;
                    }
                }
            }
        }
        restored
    }

    /// Auto-throttles idle background tabs (except those subscribed to push alerts or under human takeover).
    /// Uses non-blocking `try_lock` per tab so active/navigating tabs are never stalled.
    pub fn throttle_idle_tabs(&mut self, idle_threshold_ms: u64, now: u64) -> usize {
        let mut throttled = 0usize;
        for entry in self.tabs.values() {
            let Ok(mut tab) = entry.session.try_lock() else {
                continue;
            };
            let takeover_active = tab.backend.as_ref().is_some_and(|b| b.is_takeover_active());
            if tab.lifecycle == TabLifecycle::Active
                && !tab.alerts_subscribed
                && tab.ws_subscribers.load(Ordering::SeqCst) == 0
                && !takeover_active
                && now.saturating_sub(tab.last_active_ms) >= idle_threshold_ms
            {
                tab.lifecycle = TabLifecycle::BackgroundThrottled;
                Self::sync_entry_meta(entry, &tab);
                throttled += 1;
            }
        }
        throttled
    }

    fn snapshot_locked_session(
        entry: &TabEntry,
        tab: &mut TabSession,
        encoder: &CompactGridEncoder,
    ) -> Result<SnapshotResponse, DaemonError> {
        let now = now_ms();
        tab.lifecycle = TabLifecycle::Active;
        tab.last_active_ms = now;
        let raw = Self::backend_mut(tab)?.layout_frame()?;
        let is_default_inline = tab.backend.as_ref().is_some_and(|b| b.is_inline_html())
            && raw.url == "https://inline.local/";
        if !is_default_inline && !raw.url.is_empty() {
            if let Err(reason) = tab.policy.check_url(&raw.url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: raw.url,
                    reason,
                }));
            }
        }
        let frame = tab.extractor.extract(&raw, now);
        tab.diff_engine.commit_action_frame(frame.clone(), 0, None);
        let shorthand = encoder.encode_frame(&frame);
        let wire_bytes_len = encode_frame(&WireMessage::Snapshot(frame.clone()))
            .map(|b| b.len())
            .unwrap_or(0);
        tab.last_frame = Some(frame.clone());
        Self::sync_entry_meta(entry, tab);
        Ok(SnapshotResponse {
            tab_id: tab.tab_id.clone(),
            version: frame.version,
            url: frame.url.clone(),
            title: frame.title.clone(),
            shorthand,
            frame,
            wire_bytes_len,
        })
    }

    pub fn snapshot(&mut self, tab_id: &str) -> Result<SnapshotResponse, DaemonError> {
        self.ensure_hydrated_direct(tab_id, false)?;
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Self::snapshot_locked_session(&entry, &mut tab, &self.encoder)
    }

    pub(crate) fn snapshot_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
    ) -> Result<SnapshotResponse, DaemonError> {
        let (entry, encoder) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, mgr.encoder.clone())
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        Self::snapshot_locked_session(&entry, &mut tab, &encoder)
    }

    /// Atomically snapshots `tab_id`, subscribes to `events`, and registers the WS subscriber
    /// while holding ONLY `tab_id`'s per-tab lock (never blocking sibling tabs). Returns an RAII
    /// `WsSubscriberGuard` immediately so cancelling the caller never leaks `ws_subscribers`.
    pub(crate) fn ws_connect_snapshot_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        query_subscribe: Option<bool>,
        events: &broadcast::Sender<TabEvent>,
    ) -> Result<
        (
            SnapshotResponse,
            bool,
            broadcast::Receiver<TabEvent>,
            WsSubscriberGuard,
        ),
        DaemonError,
    > {
        let (entry, encoder) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, mgr.encoder.clone())
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        let subscribed_init = query_subscribe.unwrap_or(tab.alerts_subscribed);
        let snap = Self::snapshot_locked_session(&entry, &mut tab, &encoder)?;
        let rx = events.subscribe();
        if subscribed_init {
            entry.ws_subscribers.fetch_add(1, Ordering::SeqCst);
            let mut m = entry.meta.write().unwrap_or_else(|e| e.into_inner());
            m.alerts_subscribed =
                entry.alerts_subscribed || entry.ws_subscribers.load(Ordering::SeqCst) > 0;
        }
        let guard = WsSubscriberGuard {
            tabs: Arc::clone(tabs),
            tab_id: tab_id.to_string(),
            active: subscribed_init,
        };
        Ok((snap, subscribed_init, rx, guard))
    }

    pub fn snapshot_binary(&mut self, tab_id: &str) -> Result<Vec<u8>, DaemonError> {
        let snap = self.snapshot(tab_id)?;
        encode_frame(&WireMessage::Snapshot(snap.frame))
            .map_err(|e| DaemonError::Backend(BackendError::Unavailable(e.to_string())))
    }

    pub(crate) fn snapshot_binary_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
    ) -> Result<Vec<u8>, DaemonError> {
        let snap = Self::snapshot_concurrent(tabs, tab_id)?;
        encode_frame(&WireMessage::Snapshot(snap.frame))
            .map_err(|e| DaemonError::Backend(BackendError::Unavailable(e.to_string())))
    }

    fn prior_frame_for_diff(tab: &TabSession) -> Option<SemanticFrame> {
        if let Some(ref f) = tab.last_frame {
            return Some(f.clone());
        }
        tab.hibernated.as_ref().map(|h| SemanticFrame {
            version: h.version,
            timestamp_ms: tab.last_active_ms,
            url: h.url.clone(),
            title: h.title.clone(),
            origin: String::new(),
            viewport: ViewportMetrics {
                scroll_x_px: h.scroll_x_px,
                scroll_y_px: h.scroll_y_px,
                ..ViewportMetrics::default()
            },
            loading_mode: h.loading_mode,
            nodes: Vec::new(),
            roots: Vec::new(),
            occluded_regions: Vec::new(),
            offscreen: OffscreenSummary::default(),
            hygiene: HygieneReport::default(),
        })
    }

    pub fn navigate(&mut self, tab_id: &str, url: &str) -> Result<SnapshotResponse, DaemonError> {
        self.navigate_from(tab_id, url, None)
    }

    pub fn navigate_from(
        &mut self,
        tab_id: &str,
        url: &str,
        source_client: Option<u64>,
    ) -> Result<SnapshotResponse, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let prev_frame = {
            let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(reason) = tab.policy.check_url(url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: url.to_string(),
                    reason,
                }));
            }
            Self::prior_frame_for_diff(&tab)
        };

        self.ensure_hydrated_direct(tab_id, true)?;
        let snap = {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            Self::backend_mut(&mut tab)?.navigate(url)?;
            tab.policy.invalidate_approvals();
            Self::remember_page(&mut tab, url);
            tab.extractor.registry.clear();
            tab.diff_engine.reset();
            Self::snapshot_locked_session(&entry, &mut tab, &self.encoder)?
        };
        if let Some(prev) = prev_frame {
            let diff = compute_semantic_diff(&prev, &snap.frame, 0, None, &DiffConfig::default());
            let diff_shorthand = self.encoder.encode_diff(&diff);
            Self::emit_diff_and_alerts_via(
                &self.event_tx,
                &self.encoder,
                tab_id,
                source_client,
                &diff,
                &diff_shorthand,
                0,
                0,
                None,
                snap.version,
            );
        }
        Ok(snap)
    }

    pub(crate) fn navigate_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        url: &str,
        source_client: Option<u64>,
    ) -> Result<SnapshotResponse, DaemonError> {
        let (entry, encoder, event_tx) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, mgr.encoder.clone(), mgr.event_tx.clone())
        };
        let prev_frame = {
            let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(reason) = tab.policy.check_url(url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: url.to_string(),
                    reason,
                }));
            }
            Self::prior_frame_for_diff(&tab)
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, true)?;
        if let Err(reason) = tab.policy.check_url(url) {
            return Err(DaemonError::Backend(BackendError::NavigationFailed {
                url: url.to_string(),
                reason,
            }));
        }
        Self::backend_mut(&mut tab)?.navigate(url)?;
        tab.policy.invalidate_approvals();
        Self::remember_page(&mut tab, url);
        tab.extractor.registry.clear();
        tab.diff_engine.reset();
        let snap = Self::snapshot_locked_session(&entry, &mut tab, &encoder)?;
        drop(tab);

        if let Some(prev) = prev_frame {
            let diff = compute_semantic_diff(&prev, &snap.frame, 0, None, &DiffConfig::default());
            let diff_shorthand = encoder.encode_diff(&diff);
            Self::emit_diff_and_alerts_via(
                &event_tx,
                &encoder,
                tab_id,
                source_client,
                &diff,
                &diff_shorthand,
                0,
                0,
                None,
                snap.version,
            );
        }
        Ok(snap)
    }

    pub fn load_html(
        &mut self,
        tab_id: &str,
        url: &str,
        html: &str,
    ) -> Result<SnapshotResponse, DaemonError> {
        self.load_html_from(tab_id, url, html, None)
    }

    pub fn load_html_from(
        &mut self,
        tab_id: &str,
        url: &str,
        html: &str,
        source_client: Option<u64>,
    ) -> Result<SnapshotResponse, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let prev_frame = {
            let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(reason) = tab.policy.check_url(url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: url.to_string(),
                    reason,
                }));
            }
            Self::prior_frame_for_diff(&tab)
        };

        self.ensure_hydrated_direct(tab_id, true)?;
        let snap = {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            Self::backend_mut(&mut tab)?.load_html(url, html)?;
            tab.last_run = None;
            tab.policy.invalidate_approvals();
            tab.extractor.registry.clear();
            tab.diff_engine.reset();
            Self::snapshot_locked_session(&entry, &mut tab, &self.encoder)?
        };
        let removed_runs = self.remove_runs_for_tab(tab_id);
        let runs_dir = self.runs_dir();
        for run_id in removed_runs {
            run::remove_uncommitted_run_record(&runs_dir, &run_id);
        }
        if let Some(prev) = prev_frame {
            let diff = compute_semantic_diff(&prev, &snap.frame, 0, None, &DiffConfig::default());
            let diff_shorthand = self.encoder.encode_diff(&diff);
            Self::emit_diff_and_alerts_via(
                &self.event_tx,
                &self.encoder,
                tab_id,
                source_client,
                &diff,
                &diff_shorthand,
                0,
                0,
                None,
                snap.version,
            );
        }
        Ok(snap)
    }

    pub(crate) fn load_html_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        url: &str,
        html: &str,
        source_client: Option<u64>,
    ) -> Result<SnapshotResponse, DaemonError> {
        let (entry, encoder, event_tx) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, mgr.encoder.clone(), mgr.event_tx.clone())
        };
        let prev_frame = {
            let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(reason) = tab.policy.check_url(url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: url.to_string(),
                    reason,
                }));
            }
            Self::prior_frame_for_diff(&tab)
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, true)?;
        if let Err(reason) = tab.policy.check_url(url) {
            return Err(DaemonError::Backend(BackendError::NavigationFailed {
                url: url.to_string(),
                reason,
            }));
        }
        Self::backend_mut(&mut tab)?.load_html(url, html)?;
        tab.last_run = None;
        tab.policy.invalidate_approvals();
        tab.extractor.registry.clear();
        tab.diff_engine.reset();
        let snap = Self::snapshot_locked_session(&entry, &mut tab, &encoder)?;
        drop(tab);
        let (removed_runs, runs_dir) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let removed = mgr.remove_runs_for_tab(tab_id);
            (removed, mgr.runs_dir())
        };
        for run_id in removed_runs {
            run::remove_uncommitted_run_record(&runs_dir, &run_id);
        }

        if let Some(prev) = prev_frame {
            let diff = compute_semantic_diff(&prev, &snap.frame, 0, None, &DiffConfig::default());
            let diff_shorthand = encoder.encode_diff(&diff);
            Self::emit_diff_and_alerts_via(
                &event_tx,
                &encoder,
                tab_id,
                source_client,
                &diff,
                &diff_shorthand,
                0,
                0,
                None,
                snap.version,
            );
        }
        Ok(snap)
    }

    pub fn act(
        &mut self,
        tab_id: &str,
        ops: &[ActionOp],
        approval_token: Option<&str>,
    ) -> Result<ActResponse, DaemonError> {
        self.act_from(tab_id, ops, approval_token, None)
    }

    fn act_locked_session(
        entry: &TabEntry,
        tab: &mut TabSession,
        encoder: &CompactGridEncoder,
        event_tx: &broadcast::Sender<TabEvent>,
        ops: &[ActionOp],
        approval_token: Option<&str>,
        source_client: Option<u64>,
    ) -> Result<ActResponse, DaemonError> {
        let now = now_ms();
        tab.lifecycle = TabLifecycle::Active;
        tab.last_active_ms = now;

        let backend = tab.backend.as_mut().ok_or_else(|| {
            DaemonError::Backend(BackendError::Unavailable(
                "tab backend is not hydrated".into(),
            ))
        })?;
        let res = execute_batch(
            backend.as_mut(),
            &mut tab.extractor,
            &mut tab.diff_engine,
            &mut tab.policy,
            ops,
            approval_token,
            now,
        )?;
        tab.last_frame = Some(res.latest_frame.clone());
        Self::remember(tab, res.steps);
        Self::sync_entry_meta(entry, tab);

        let diff_shorthand = res
            .diff
            .as_ref()
            .map(|d| encoder.encode_diff(d))
            .unwrap_or_default();
        let snapshot_shorthand = encoder.encode_frame(&res.latest_frame);
        let version = res.latest_frame.version;

        if let Some(ref diff) = res.diff {
            Self::emit_diff_and_alerts_via(
                event_tx,
                encoder,
                &tab.tab_id,
                source_client,
                diff,
                &diff_shorthand,
                res.completed,
                res.total,
                res.halt.clone(),
                version,
            );
        }

        Ok(ActResponse {
            tab_id: tab.tab_id.clone(),
            completed: res.completed,
            total: res.total,
            halt: res.halt,
            diff: res.diff,
            diff_shorthand,
            snapshot_shorthand,
            version,
            latest_frame: Some(res.latest_frame),
            sent: res.sent,
        })
    }

    pub fn act_from(
        &mut self,
        tab_id: &str,
        ops: &[ActionOp],
        approval_token: Option<&str>,
        source_client: Option<u64>,
    ) -> Result<ActResponse, DaemonError> {
        self.ensure_hydrated_direct(tab_id, false)?;
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Self::act_locked_session(
            &entry,
            &mut tab,
            &self.encoder,
            &self.event_tx,
            ops,
            approval_token,
            source_client,
        )
    }

    pub(crate) fn act_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        ops: &[ActionOp],
        approval_token: Option<&str>,
        source_client: Option<u64>,
    ) -> Result<ActResponse, DaemonError> {
        let (entry, encoder, event_tx) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, mgr.encoder.clone(), mgr.event_tx.clone())
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        Self::act_locked_session(
            &entry,
            &mut tab,
            &encoder,
            &event_tx,
            ops,
            approval_token,
            source_client,
        )
    }

    fn peek_locked_session(
        entry: &TabEntry,
        tab: &mut TabSession,
        handle: u32,
        max_dim_px: u32,
    ) -> Result<PeekImageFrame, DaemonError> {
        tab.lifecycle = TabLifecycle::Active;
        tab.last_active_ms = now_ms();
        let is_inline = tab.backend.as_ref().is_some_and(|b| b.is_inline_html());
        if let Some(ref f) = tab.last_frame {
            let is_default_inline = is_inline && f.url == "https://inline.local/";
            if !is_default_inline && !f.url.is_empty() {
                if let Err(reason) = tab.policy.check_url(&f.url) {
                    return Err(DaemonError::Backend(BackendError::NavigationFailed {
                        url: f.url.clone(),
                        reason,
                    }));
                }
            }
        }
        // Also verify the live backend URL right before pixel capture so an asynchronous
        // client-side redirect after the last snapshot cannot exfiltrate pixels of a blocked page.
        let live_raw = Self::backend_mut(tab)?.layout_frame()?;
        let is_live_default_inline = is_inline && live_raw.url == "https://inline.local/";
        if !is_live_default_inline && !live_raw.url.is_empty() {
            if let Err(reason) = tab.policy.check_url(&live_raw.url) {
                return Err(DaemonError::Backend(BackendError::NavigationFailed {
                    url: live_raw.url,
                    reason,
                }));
            }
        }
        let key = tab
            .extractor
            .registry
            .key_for_handle(handle)
            .ok_or_else(|| DaemonError::HandleNotFound(handle, tab.tab_id.clone()))?;
        let res = Self::backend_mut(tab)?.surgical_peek(key, max_dim_px)?;
        Self::sync_entry_meta(entry, tab);
        Ok(PeekImageFrame {
            handle,
            width_px: res.width_px,
            height_px: res.height_px,
            mime_type: res.mime_type,
            fetched_lazy_asset: res.fetched_lazy_asset,
            image_bytes: res.png_bytes,
        })
    }

    pub fn peek(
        &mut self,
        tab_id: &str,
        handle: u32,
        max_dim_px: u32,
    ) -> Result<PeekImageFrame, DaemonError> {
        self.ensure_hydrated_direct(tab_id, false)?;
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Self::peek_locked_session(&entry, &mut tab, handle, max_dim_px)
    }

    pub(crate) fn peek_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        handle: u32,
        max_dim_px: u32,
    ) -> Result<PeekImageFrame, DaemonError> {
        let entry = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        Self::peek_locked_session(&entry, &mut tab, handle, max_dim_px)
    }

    fn collect_tabs_for_site_loading_mode(
        &mut self,
        tab_id: Option<&str>,
        host_or_url: &str,
        mode: LoadingMode,
    ) -> Result<(String, Vec<TabEntry>), DaemonError> {
        let resolved = backend_harness::fixtures::load_fixture(host_or_url)
            .map(|(canonical, _)| canonical)
            .unwrap_or(host_or_url);
        let host = LeanLoaderPolicy::extract_host(resolved);
        if host.is_empty() {
            return Err(DaemonError::InvalidArgument(format!(
                "invalid host_or_url `{host_or_url}`: expected hostname or URL"
            )));
        }

        let target_profile = if let Some(tid) = tab_id {
            let entry = self
                .tabs
                .get(tid)
                .ok_or_else(|| DaemonError::TabNotFound(tid.to_string()))?;
            entry.profile_name.clone()
        } else {
            None
        };

        let mut matching = Vec::new();
        if let Some(ref pname) = target_profile {
            let host_clone = host.clone();
            self.profile_store.update(pname, move |pdata| {
                pdata.site_loading_modes.insert(host_clone, mode);
            })?;

            for entry in self.tabs.values() {
                if entry.profile_name.as_deref() == Some(pname.as_str()) {
                    matching.push(entry.clone());
                }
            }
        } else {
            self.global_site_overrides.insert(host.clone(), mode);
            let mut profile_has_override: HashMap<String, bool> = HashMap::new();
            for entry in self.tabs.values() {
                if let Some(ref pname) = entry.profile_name {
                    let has_own = *profile_has_override
                        .entry(pname.clone())
                        .or_insert_with(|| {
                            self.profile_store
                                .load_or_create(pname)
                                .map(|p| {
                                    p.site_loading_modes
                                        .keys()
                                        .any(|k| LeanLoaderPolicy::extract_host(k) == host)
                                })
                                .unwrap_or(false)
                        });
                    if has_own {
                        continue;
                    }
                }
                matching.push(entry.clone());
            }
        }
        Ok((host, matching))
    }

    fn apply_site_loading_mode_to_entries(entries: Vec<TabEntry>, host: &str, mode: LoadingMode) {
        for entry in entries {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut backend) = tab.backend {
                backend.set_site_loading_mode(host, mode);
            } else if let Some(ref mut hib) = tab.hibernated {
                if LeanLoaderPolicy::extract_host(&hib.url) == host {
                    hib.loading_mode = mode;
                }
            }
            Self::sync_entry_meta(&entry, &tab);
        }
    }

    pub fn set_site_loading_mode(
        &mut self,
        tab_id: Option<&str>,
        host_or_url: &str,
        mode: LoadingMode,
    ) -> Result<(), DaemonError> {
        let (host, entries) = self.collect_tabs_for_site_loading_mode(tab_id, host_or_url, mode)?;
        Self::apply_site_loading_mode_to_entries(entries, &host, mode);
        Ok(())
    }

    pub(crate) fn set_site_loading_mode_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: Option<&str>,
        host_or_url: &str,
        mode: LoadingMode,
    ) -> Result<(), DaemonError> {
        let (host, entries) = {
            let mut mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.collect_tabs_for_site_loading_mode(tab_id, host_or_url, mode)?
        };
        Self::apply_site_loading_mode_to_entries(entries, &host, mode);
        Ok(())
    }

    pub fn configure_policy(
        &mut self,
        tab_id: &str,
        policy: SafetyPolicy,
    ) -> Result<(), DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        tab.policy = policy.clone();
        Self::sync_backend_url_guard(&mut tab);
        if let Some(ref pname) = tab.profile_name {
            self.profile_store.update(pname, move |pdata| {
                pdata.safety_policy = policy;
            })?;
        }
        Ok(())
    }

    pub(crate) fn configure_policy_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        policy: SafetyPolicy,
    ) -> Result<(), DaemonError> {
        let (entry, profile_store) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, Arc::clone(&mgr.profile_store))
        };
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        tab.policy = policy.clone();
        Self::sync_backend_url_guard(&mut tab);
        if let Some(ref pname) = tab.profile_name {
            profile_store.update(pname, move |pdata| {
                pdata.safety_policy = policy;
            })?;
        }
        Ok(())
    }

    pub fn approve_policy_token(&mut self, tab_id: &str, token: &str) -> Result<bool, DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tab.policy.approve_token(token))
    }

    pub(crate) fn approve_policy_token_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        token: &str,
    ) -> Result<bool, DaemonError> {
        let entry = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?
        };
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Ok(tab.policy.approve_token(token))
    }

    /// The answer of a person on the takeover page to a step that needs an approval.
    pub fn answer_approval_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        takeover_token: &str,
        approval: &str,
        approve: bool,
    ) -> Result<bool, DaemonError> {
        let entry = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let tab_id = mgr.shared.tab_id_for_takeover_token(takeover_token)?;
            let entry = mgr.tabs.get(&tab_id).cloned();
            entry.ok_or(DaemonError::TabNotFound(tab_id))?
        };
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Ok(if approve {
            tab.policy.approve_token(approval)
        } else {
            tab.policy.deny_token(approval)
        })
    }

    /// What waits for an answer, as buttons for the takeover page.
    fn questions(tab: &TabSession, token: &str, key: &str) -> String {
        let key = format!(
            "<input type=\"hidden\" name=\"key\" value=\"{}\">",
            html_escape(key)
        );
        let policy = &tab.policy;
        let open = policy.pending_approvals.values();
        let open = open.filter(|p| {
            !policy.approved_tokens.contains(&p.token) && !policy.is_pending_expired(&p.token)
        });
        let form = |p: &PendingApproval| {
            let mut masked_summary = p.action_summary.clone();
            let mut masked_url = p.url.clone();
            tab.extractor.mask_sensitive_text(&mut masked_summary);
            tab.extractor.mask_sensitive_text(&mut masked_url);
            format!(
                "<form class=\"ask\" method=\"POST\" action=\"/takeover/{}/approvals/{}\">{key}\
                 The agent asks to <strong>{}</strong> on {} \
                 <button name=\"answer\" value=\"approve\">Approve once</button> \
                 <button name=\"answer\" value=\"deny\">Deny</button></form>",
                html_escape(token),
                html_escape(&p.token),
                html_escape(&masked_summary),
                html_escape(&masked_url)
            )
        };
        let mut asks: String = open.map(form).collect();
        if let Some((step_text, run_id, step_num)) =
            tab.last_run.as_ref().and_then(|run| run.question_meta())
        {
            asks += &format!(
                "<form class=\"ask\" method=\"POST\" action=\"/takeover/{}/run\">{key}\
                 <input type=\"hidden\" name=\"run_id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"step\" value=\"{step_num}\">\
                 {} was sent, but its result did not show up. Has it happened? \
                 <button name=\"answer\" value=\"happened\">It has happened</button> \
                 <button name=\"answer\" value=\"again\">It has not, send it again</button></form>",
                html_escape(token),
                html_escape(&run_id),
                html_escape(&step_text)
            );
        }
        asks
    }

    fn start_takeover_locked(
        entry: &TabEntry,
        tab: &mut TabSession,
        takeover_tokens: &Arc<RwLock<HashMap<String, TakeoverTokenEntry>>>,
        server_base_url: &str,
    ) -> Result<TakeoverSession, DaemonError> {
        if entry.closed.load(Ordering::SeqCst) {
            return Err(DaemonError::TabNotFound(tab.tab_id.clone()));
        }
        if let Some(old_tok) = tab.takeover_token.take() {
            takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&old_tok);
        }
        Self::remember_takeover(tab, true);
        let token = format!("tk_{}", Uuid::new_v4().simple());
        tab.lifecycle = TabLifecycle::Active;
        tab.last_active_ms = now_ms();
        let backend = Self::backend_mut(tab)?;
        backend.set_takeover_active(true);
        let bridge = backend.takeover_bridge();
        let now_inst = Instant::now();
        {
            let mut map = takeover_tokens.write().unwrap_or_else(|e| e.into_inner());
            // Re-check `entry.closed` inside `takeover_tokens.write()` so a concurrent `close_tab`
            // cannot race and leave an orphaned token + `TakeoverBridge` in the map.
            if entry.closed.load(Ordering::SeqCst) {
                drop(map);
                if let Some(ref mut b) = tab.backend {
                    b.set_takeover_active(false);
                }
                return Err(DaemonError::TabNotFound(tab.tab_id.clone()));
            }
            map.retain(|_, e| e.expires_at > now_inst);
            map.insert(
                token.clone(),
                TakeoverTokenEntry {
                    tab_id: tab.tab_id.clone(),
                    form_key: Uuid::new_v4().simple().to_string(),
                    ws_key: Uuid::new_v4().simple().to_string(),
                    bridge,
                    expires_at: now_inst + TAKEOVER_TOKEN_TTL,
                },
            );
        }
        tab.takeover_token = Some(token.clone());
        Self::sync_entry_meta(entry, tab);

        let base = server_base_url.trim_end_matches('/');
        Ok(TakeoverSession {
            tab_id: tab.tab_id.clone(),
            takeover_url: format!("{base}/takeover/{token}"),
            token,
        })
    }

    pub fn start_takeover(
        &mut self,
        tab_id: &str,
        server_base_url: &str,
    ) -> Result<TakeoverSession, DaemonError> {
        self.ensure_hydrated_direct(tab_id, false)?;
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        Self::start_takeover_locked(
            &entry,
            &mut tab,
            &self.shared.takeover_tokens,
            server_base_url,
        )
    }

    pub(crate) fn start_takeover_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
        server_base_url: &str,
    ) -> Result<TakeoverSession, DaemonError> {
        let (entry, takeover_tokens) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, Arc::clone(&mgr.shared.takeover_tokens))
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        Self::start_takeover_locked(&entry, &mut tab, &takeover_tokens, server_base_url)
    }

    pub fn end_takeover_by_token(&mut self, token: &str) -> Result<String, DaemonError> {
        let removed = self
            .shared
            .takeover_tokens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token)
            .ok_or_else(|| DaemonError::InvalidTakeoverToken(token.to_string()))?;
        let tab_id = removed.tab_id;
        if let Some(entry) = self.tabs.get(&tab_id).cloned() {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if tab.takeover_token.as_deref() == Some(token) {
                if let Some(ref mut backend) = tab.backend {
                    backend.set_takeover_active(false);
                }
                tab.takeover_token = None;
                Self::remember_takeover(&mut tab, false);
                tab.last_active_ms = now_ms();
                Self::sync_entry_meta(&entry, &tab);
            }
        }
        Ok(tab_id)
    }

    pub(crate) fn end_takeover_by_token_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        token: &str,
    ) -> Result<String, DaemonError> {
        let (tab_id, entry_opt) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let removed = mgr
                .shared
                .takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(token)
                .ok_or_else(|| DaemonError::InvalidTakeoverToken(token.to_string()))?;
            let entry_opt = mgr.tabs.get(&removed.tab_id).cloned();
            (removed.tab_id, entry_opt)
        };
        if let Some(entry) = entry_opt {
            let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            if tab.takeover_token.as_deref() == Some(token) {
                if let Some(ref mut backend) = tab.backend {
                    backend.set_takeover_active(false);
                }
                tab.takeover_token = None;
                Self::remember_takeover(&mut tab, false);
                tab.last_active_ms = now_ms();
                Self::sync_entry_meta(&entry, &tab);
            }
        }
        Ok(tab_id)
    }

    pub fn end_takeover_by_tab(&mut self, tab_id: &str) -> Result<(), DaemonError> {
        let entry = self
            .tabs
            .get(tab_id)
            .cloned()
            .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = tab.takeover_token.take() {
            self.shared
                .takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tok);
        }
        if let Some(ref mut backend) = tab.backend {
            backend.set_takeover_active(false);
        }
        Self::remember_takeover(&mut tab, false);
        tab.last_active_ms = now_ms();
        Self::sync_entry_meta(&entry, &tab);
        Ok(())
    }

    pub(crate) fn end_takeover_by_tab_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        tab_id: &str,
    ) -> Result<(), DaemonError> {
        let (entry, takeover_tokens) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = mgr
                .tabs
                .get(tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.to_string()))?;
            (entry, Arc::clone(&mgr.shared.takeover_tokens))
        };
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = tab.takeover_token.take() {
            takeover_tokens
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tok);
        }
        if let Some(ref mut backend) = tab.backend {
            backend.set_takeover_active(false);
        }
        Self::remember_takeover(&mut tab, false);
        tab.last_active_ms = now_ms();
        Self::sync_entry_meta(&entry, &tab);
        Ok(())
    }

    /// Validates a takeover token and returns `(tab_id, Option<TakeoverBridge>)` for live streaming.
    pub fn takeover_bridge_for_token(
        &self,
        token: &str,
    ) -> Result<(String, Option<Arc<dyn TakeoverBridge>>), DaemonError> {
        self.shared.takeover_bridge_for_token(token)
    }

    pub fn is_takeover_token_valid(&self, token: &str) -> bool {
        self.shared.is_takeover_token_valid(token)
    }

    pub fn snapshot_by_takeover_token(
        &mut self,
        token: &str,
    ) -> Result<SnapshotResponse, DaemonError> {
        let tab_id = self.shared.tab_id_for_takeover_token(token)?;
        self.snapshot(&tab_id)
    }

    pub(crate) fn snapshot_by_takeover_token_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        token: &str,
    ) -> Result<SnapshotResponse, DaemonError> {
        let tab_id = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            mgr.shared.tab_id_for_takeover_token(token)?
        };
        Self::snapshot_concurrent(tabs, &tab_id)
    }

    pub(crate) fn check_takeover_navigate_url_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        token: &str,
        url: &str,
    ) -> Result<(), DaemonError> {
        let entry = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let tab_id = mgr.shared.tab_id_for_takeover_token(token)?;
            mgr.tabs
                .get(&tab_id)
                .cloned()
                .ok_or(DaemonError::TabNotFound(tab_id))?
        };
        let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        tab.policy.check_url(url).map_err(DaemonError::Refused)
    }

    pub(crate) fn check_takeover_current_url_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        token: &str,
    ) -> Result<(), DaemonError> {
        let entry = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let tab_id = mgr.shared.tab_id_for_takeover_token(token)?;
            mgr.tabs
                .get(&tab_id)
                .cloned()
                .ok_or(DaemonError::TabNotFound(tab_id))?
        };
        let mut tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
        let TabSession {
            ref mut backend,
            ref policy,
            ..
        } = *tab;
        let Some(backend) = backend.as_mut() else {
            return Ok(());
        };
        if let Ok(raw) = backend.layout_frame() {
            let is_default_inline = backend.is_inline_html() && raw.url == "https://inline.local/";
            if !is_default_inline && !raw.url.is_empty() {
                if let Err(reason) = policy.check_url(&raw.url) {
                    let _ = backend.navigate("about:blank");
                    return Err(DaemonError::Refused(reason));
                }
            }
        }
        Ok(())
    }

    pub fn render_takeover_view(&mut self, token: &str) -> Result<String, DaemonError> {
        let (tab_id, key, _) = self.shared.takeover_view_meta(token)?;
        let snap = self.snapshot(&tab_id)?;
        let (bridge, raw_html, asks) = {
            let entry = self
                .tabs
                .get(&tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.clone()))?;
            let tab = entry.session.lock().unwrap_or_else(|e| e.into_inner());
            let b = tab.backend.as_ref().and_then(|bk| bk.takeover_bridge());
            let h = tab
                .backend
                .as_ref()
                .and_then(|bk| bk.current_html())
                .unwrap_or_default();
            (b, h, Self::questions(&tab, token, &key))
        };
        Ok(Self::format_takeover_view(
            &tab_id, token, &key, &snap, bridge, &raw_html, &asks,
        ))
    }

    pub(crate) fn render_takeover_view_concurrent(
        tabs: &Arc<Mutex<TabManager>>,
        token: &str,
    ) -> Result<(String, String), DaemonError> {
        let (tab_id, entry, encoder, key, ws_key) = {
            let mgr = tabs.lock().unwrap_or_else(|e| e.into_inner());
            let (tab_id, key, ws_key) = mgr.shared.takeover_view_meta(token)?;
            let entry = mgr
                .tabs
                .get(&tab_id)
                .cloned()
                .ok_or_else(|| DaemonError::TabNotFound(tab_id.clone()))?;
            (tab_id, entry, mgr.encoder.clone(), key, ws_key)
        };
        let mut tab = Self::lock_hydrated_session(tabs, &entry, false)?;
        let snap = Self::snapshot_locked_session(&entry, &mut tab, &encoder)?;
        let bridge = tab.backend.as_ref().and_then(|bk| bk.takeover_bridge());
        let raw_html = tab
            .backend
            .as_ref()
            .and_then(|bk| bk.current_html())
            .unwrap_or_default();
        let asks = Self::questions(&tab, token, &key);
        drop(tab);
        Ok((
            Self::format_takeover_view(&tab_id, token, &key, &snap, bridge, &raw_html, &asks),
            ws_key,
        ))
    }

    fn format_takeover_view(
        tab_id: &str,
        token: &str,
        form_key: &str,
        snap: &SnapshotResponse,
        bridge: Option<Arc<dyn TakeoverBridge>>,
        raw_html: &str,
        asks: &str,
    ) -> String {
        if let Some(live_bridge) = bridge {
            let (vw, vh) = live_bridge.viewport_size();
            return format!(
                r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Live Takeover — {safe_tab_id}</title>
<style>
  * {{ box-sizing: border-box; }}
  body {{ font-family: system-ui, -apple-system, sans-serif; margin: 0; background: #0b1120; color: #f8fafc; height: 100vh; display: flex; flex-direction: column; }}
  .bar {{ display: flex; gap: 10px; justify-content: space-between; align-items: center; padding: 10px 16px; background: #1e293b; border-bottom: 1px solid #334155; flex-wrap: wrap; }}
  .nav-group {{ display: flex; gap: 8px; align-items: center; flex: 1; min-width: 280px; }}
  .pill {{ background: #16a34a; color: #fff; font-size: 11px; font-weight: 700; padding: 3px 8px; border-radius: 999px; letter-spacing: 0.04em; }}
  .nav-btn {{ background: #334155; color: #f8fafc; border: 1px solid #475569; padding: 6px 10px; border-radius: 6px; cursor: pointer; font-weight: 600; }}
  .nav-btn:hover {{ background: #475569; }}
  .url-input {{ flex: 1; background: #0f172a; color: #f8fafc; border: 1px solid #475569; border-radius: 6px; padding: 6px 10px; font-family: ui-monospace, monospace; font-size: 13px; }}
  .handback {{ background: #22c55e; color: #052e16; border: none; padding: 8px 16px; border-radius: 6px; font-weight: 700; cursor: pointer; }}
  .handback:hover {{ background: #4ade80; }}
  .grid {{ display: grid; grid-template-columns: 2fr 1fr; gap: 12px; padding: 12px; flex: 1; min-height: 0; }}
  .stage {{ background: #020617; border: 1px solid #334155; border-radius: 8px; display: flex; align-items: center; justify-content: center; overflow: hidden; position: relative; }}
  canvas {{ max-width: 100%; max-height: 100%; background: #ffffff; cursor: default; outline: none; display: block; }}
  .side {{ display: flex; flex-direction: column; min-height: 0; background: #020617; border: 1px solid #334155; border-radius: 8px; padding: 10px; }}
  .side-head {{ display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; font-size: 13px; color: #94a3b8; }}
  pre {{ margin: 0; flex: 1; overflow: auto; font-size: 12px; line-height: 1.45; color: #e2e8f0; white-space: pre-wrap; }}
  .status {{ font-size: 12px; color: #94a3b8; }}
  .ask {{ padding: 10px 16px; background: #78350f; }}
</style></head>
<body>
  <div class="bar">
    <div style="display:flex;align-items:center;gap:8px;">
      <span class="pill" id="conn-pill">LIVE</span>
      <strong>Live Human Takeover</strong>
      <span>Tab <code>{safe_tab_id}</code> · Mode: <code>FULL</code></span>
    </div>
    <div class="nav-group">
      <button class="nav-btn" id="btn-back" type="button" title="Back">&#8592;</button>
      <button class="nav-btn" id="btn-reload" type="button" title="Reload">&#8635;</button>
      <input class="url-input" id="url-bar" type="text" value="{url}" />
      <button class="nav-btn" id="btn-go" type="button">Go</button>
    </div>
    <form method="POST" action="/takeover/{safe_token}/handback">
      <input type="hidden" name="key" value="{safe_form_key}">
      <button class="handback" type="submit">Hand Back to Agent (Restore Zero-Paint)</button>
    </form>
  </div>
  {asks}
  <div class="grid">
    <div class="stage">
      <canvas id="screen" width="{vw}" height="{vh}" tabindex="0"></canvas>
    </div>
    <div class="side">
      <div class="side-head">
        <span>Live Semantic View (<span id="sem-ver">v{ver}</span>)</span>
        <button class="nav-btn" id="btn-refresh-sem" type="button" style="padding:3px 8px;font-size:11px;">Refresh</button>
      </div>
      <pre id="semantic-view">{escaped_shorthand}</pre>
      <div class="status" id="status-line">Click the browser canvas to interact directly with tab {safe_tab_id}.</div>
    </div>
  </div>
<script>
(() => {{
  const token = {json_token};
  const canvas = document.getElementById('screen');
  const ctx = canvas.getContext('2d');
  const urlBar = document.getElementById('url-bar');
  const semPre = document.getElementById('semantic-view');
  const semVer = document.getElementById('sem-ver');
  const pill = document.getElementById('conn-pill');
  const statusLine = document.getElementById('status-line');
  let vpW = {vw};
  let vpH = {vh};
  let lastMove = 0;

  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const ws = new WebSocket(`${{proto}}//${{location.host}}/takeover/${{encodeURIComponent(token)}}/ws`);

  function send(obj) {{
    if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
  }}

  function toViewportCoords(e) {{
    const r = canvas.getBoundingClientRect();
    const x = ((e.clientX - r.left) / Math.max(1, r.width)) * vpW;
    const y = ((e.clientY - r.top) / Math.max(1, r.height)) * vpH;
    return {{ x, y }};
  }}

  function mouseButtonName(b) {{
    return b === 2 ? 'right' : (b === 1 ? 'middle' : 'left');
  }}

  function keyModifiers(e) {{
    return (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
  }}

  ws.onopen = () => {{
    pill.textContent = 'STREAMING';
    pill.style.background = '#16a34a';
    canvas.focus();
  }};
  ws.onclose = () => {{
    pill.textContent = 'ENDED';
    pill.style.background = '#64748b';
    statusLine.textContent = 'Takeover session closed or handed back to agent.';
  }};
  ws.onmessage = (ev) => {{
    const msg = JSON.parse(ev.data);
    if (msg.type === 'init') {{
      vpW = msg.width_px || vpW;
      vpH = msg.height_px || vpH;
      canvas.width = vpW;
      canvas.height = vpH;
      if (msg.url) urlBar.value = msg.url;
      if (msg.shorthand) semPre.textContent = msg.shorthand;
      if (msg.version) semVer.textContent = 'v' + msg.version;
    }} else if (msg.type === 'frame') {{
      const img = new Image();
      img.onload = () => {{
        if (msg.width_px && msg.height_px && (canvas.width !== msg.width_px || canvas.height !== msg.height_px)) {{
          vpW = msg.width_px;
          vpH = msg.height_px;
          canvas.width = vpW;
          canvas.height = vpH;
        }}
        ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
      }};
      img.src = `data:${{msg.mime_type}};base64,${{msg.data_base64}}`;
    }} else if (msg.type === 'semantic') {{
      if (msg.url) urlBar.value = msg.url;
      if (msg.shorthand) semPre.textContent = msg.shorthand;
      if (msg.version) semVer.textContent = 'v' + msg.version;
    }}
  }};

  canvas.addEventListener('mousemove', (e) => {{
    const now = performance.now();
    if (now - lastMove < 35) return;
    lastMove = now;
    const p = toViewportCoords(e);
    send({{ type: 'mouse_move', x: p.x, y: p.y }});
  }});
  canvas.addEventListener('mousedown', (e) => {{
    e.preventDefault();
    canvas.focus();
    const p = toViewportCoords(e);
    send({{ type: 'mouse_down', x: p.x, y: p.y, button: mouseButtonName(e.button), click_count: e.detail || 1 }});
  }});
  canvas.addEventListener('mouseup', (e) => {{
    e.preventDefault();
    const p = toViewportCoords(e);
    send({{ type: 'mouse_up', x: p.x, y: p.y, button: mouseButtonName(e.button), click_count: e.detail || 1 }});
    setTimeout(() => send({{ type: 'refresh_semantic' }}), 250);
  }});
  canvas.addEventListener('contextmenu', (e) => e.preventDefault());
  canvas.addEventListener('wheel', (e) => {{
    e.preventDefault();
    const p = toViewportCoords(e);
    send({{ type: 'wheel', x: p.x, y: p.y, delta_x: e.deltaX, delta_y: e.deltaY }});
  }}, {{ passive: false }});
  canvas.addEventListener('keydown', (e) => {{
    e.preventDefault();
    send({{
      type: 'key_down',
      key: e.key,
      code: e.code,
      text: e.key.length === 1 && !e.ctrlKey && !e.metaKey ? e.key : null,
      modifiers: keyModifiers(e)
    }});
    if (e.key === 'Enter') setTimeout(() => send({{ type: 'refresh_semantic' }}), 300);
  }});
  canvas.addEventListener('keyup', (e) => {{
    e.preventDefault();
    send({{ type: 'key_up', key: e.key, code: e.code, modifiers: keyModifiers(e) }});
  }});
  document.addEventListener('paste', (e) => {{
    if (document.activeElement === urlBar) return;
    const text = (e.clipboardData || window.clipboardData)?.getData('text');
    if (text) {{
      e.preventDefault();
      send({{ type: 'insert_text', text }});
    }}
  }});

  document.getElementById('btn-back').addEventListener('click', () => {{
    send({{ type: 'go_back' }});
    setTimeout(() => send({{ type: 'refresh_semantic' }}), 400);
  }});
  document.getElementById('btn-reload').addEventListener('click', () => {{
    send({{ type: 'reload' }});
    setTimeout(() => send({{ type: 'refresh_semantic' }}), 400);
  }});
  document.getElementById('btn-go').addEventListener('click', () => {{
    send({{ type: 'navigate', url: urlBar.value.trim() }});
    setTimeout(() => send({{ type: 'refresh_semantic' }}), 600);
  }});
  urlBar.addEventListener('keydown', (e) => {{
    if (e.key === 'Enter') {{
      send({{ type: 'navigate', url: urlBar.value.trim() }});
      setTimeout(() => send({{ type: 'refresh_semantic' }}), 600);
    }}
  }});
  document.getElementById('btn-refresh-sem').addEventListener('click', () => send({{ type: 'refresh_semantic' }}));
}})();
</script>
</body></html>"#,
                safe_tab_id = html_escape(tab_id),
                safe_token = html_escape(token),
                safe_form_key = html_escape(form_key),
                json_token = serde_json::to_string(token)
                    .unwrap_or_else(|_| "\"\"".into())
                    .replace('<', "\\u003c"),
                url = html_escape(&snap.url),
                ver = snap.version,
                vw = vw,
                vh = vh,
                escaped_shorthand = html_escape(&snap.shorthand),
            );
        }

        format!(
            r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Live Takeover — {safe_tab_id}</title>
<style>
  body {{ font-family: system-ui, sans-serif; margin: 0; background: #0f172a; color: #f8fafc; }}
  .bar {{ display: flex; justify-content: space-between; align-items: center; padding: 12px 20px; background: #1e293b; border-bottom: 1px solid #334155; }}
  .grid {{ display: grid; grid-template-columns: 1fr 1fr; gap: 16px; padding: 16px; height: calc(100vh - 64px); box-sizing: border-box; }}
  iframe {{ width: 100%; height: 100%; border: 1px solid #334155; background: #ffffff; border-radius: 6px; }}
  pre {{ background: #020617; padding: 12px; border-radius: 6px; overflow: auto; font-size: 12px; border: 1px solid #334155; }}
  button {{ background: #22c55e; color: #052e16; border: none; padding: 8px 16px; border-radius: 6px; font-weight: 700; cursor: pointer; }}
  .ask {{ padding: 10px 20px; background: #78350f; }}
</style></head>
<body>
  <div class="bar">
    <div><strong>Live Human Takeover</strong> · Tab <code>{safe_tab_id}</code> · Mode: <code>FULL</code> · {url}</div>
    <form method="POST" action="/takeover/{safe_token}/handback"><input type="hidden" name="key" value="{safe_form_key}"><button type="submit">Hand Back to Agent (Restore Zero-Paint)</button></form>
  </div>
  {asks}
  <div class="grid">
    <iframe sandbox="" srcdoc="{escaped_doc}"></iframe>
    <div>
      <h3>Live Semantic View (v{ver})</h3>
      <pre>{escaped_shorthand}</pre>
    </div>
  </div>
</body></html>"#,
            safe_tab_id = html_escape(tab_id),
            safe_token = html_escape(token),
            safe_form_key = html_escape(form_key),
            url = html_escape(&snap.url),
            ver = snap.version,
            escaped_doc = html_escape(raw_html),
            escaped_shorthand = html_escape(&snap.shorthand),
        )
    }
}

pub(crate) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manages_100_live_tabs_and_enforces_limit_and_background_throttling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 100);

        // Open 100 live tabs cleanly!
        for i in 0..100 {
            let sub = i % 10 == 0;
            let snap = mgr
                .open_tab(Some("fixture://shop-checkout"), None, None, None, sub)
                .unwrap();
            assert_eq!(snap.version, 1);
        }
        assert_eq!(mgr.tab_count(), 100);

        // 101st tab MUST fail with TabLimitReached(100)!
        assert!(matches!(
            mgr.open_tab(Some("fixture://shop-checkout"), None, None, None, false),
            Err(DaemonError::TabLimitReached(100))
        ));

        // Idle throttling throttles the 90 unsubscribed tabs while keeping the 10 subscribed tabs active!
        let future_ms = now_ms() + 120_000;
        let throttled = mgr.throttle_idle_tabs(30_000, future_ms);
        assert_eq!(throttled, 90);
        let active_count = mgr
            .list_tabs()
            .iter()
            .filter(|t| t.lifecycle == TabLifecycle::Active)
            .count();
        assert_eq!(active_count, 10);
    }

    #[test]
    fn live_takeover_switches_to_full_loading_and_restores_lean_on_handback() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 10);
        let snap = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap();
        assert_eq!(snap.frame.loading_mode, LoadingMode::Lean);

        let tk = mgr
            .start_takeover(&snap.tab_id, "http://127.0.0.1:7331")
            .unwrap();
        assert!(tk
            .takeover_url
            .starts_with("http://127.0.0.1:7331/takeover/tk_"));
        let html = mgr.render_takeover_view(&tk.token).unwrap();
        assert!(html.contains("Hand Back to Agent"));
        assert_eq!(mgr.list_tabs()[0].loading_mode, LoadingMode::Full);

        let returned_tab = mgr.end_takeover_by_token(&tk.token).unwrap();
        assert_eq!(returned_tab, snap.tab_id);
        assert_eq!(mgr.list_tabs()[0].loading_mode, LoadingMode::Lean);
        assert!(!mgr.list_tabs()[0].takeover_active);
    }

    #[test]
    fn site_loading_mode_trims_trailing_dots_isolates_hosts_and_persists_across_navigation_and_takeover(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 10);

        let gh = mgr
            .open_tab(
                Some("fixture://github-pr"),
                None,
                Some("persist-prof"),
                None,
                false,
            )
            .unwrap();
        let shop_same_prof = mgr
            .open_tab(
                Some("fixture://shop-checkout"),
                None,
                Some("persist-prof"),
                None,
                false,
            )
            .unwrap();
        let shop_other_prof = mgr
            .open_tab(
                Some("fixture://shop-checkout"),
                None,
                Some("isolated-prof"),
                None,
                false,
            )
            .unwrap();
        let shop_ephemeral = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap();
        assert_eq!(gh.frame.loading_mode, LoadingMode::Lean);
        assert_eq!(shop_same_prof.frame.loading_mode, LoadingMode::Lean);
        assert_eq!(shop_other_prof.frame.loading_mode, LoadingMode::Lean);
        assert_eq!(shop_ephemeral.frame.loading_mode, LoadingMode::Lean);

        // Set profile-scoped per-site override with trailing FQDN dot while targeting `gh` (on github.com).
        mgr.set_site_loading_mode(
            Some(&gh.tab_id),
            "https://shop.example./cart",
            LoadingMode::Full,
        )
        .unwrap();

        // `gh` is on github.com -> MUST remain Lean!
        // `shop_same_prof` (same profile, matching host) -> MUST switch to Full!
        // `shop_other_prof` (different profile) & `shop_ephemeral` -> MUST remain Lean (no cross-contamination)!
        let tabs = mgr.list_tabs();
        let mode_of = |id: &str| tabs.iter().find(|t| t.tab_id == id).unwrap().loading_mode;
        assert_eq!(mode_of(&gh.tab_id), LoadingMode::Lean);
        assert_eq!(mode_of(&shop_same_prof.tab_id), LoadingMode::Full);
        assert_eq!(mode_of(&shop_other_prof.tab_id), LoadingMode::Lean);
        assert_eq!(mode_of(&shop_ephemeral.tab_id), LoadingMode::Lean);

        // Navigating `gh` onto shop.example MUST honor the persisted site override (`Full`)!
        let nav_shop = mgr.navigate(&gh.tab_id, "fixture://shop-checkout").unwrap();
        assert_eq!(nav_shop.frame.loading_mode, LoadingMode::Full);

        // Starting & ending Live Takeover on `gh` MUST restore `Full` (NOT revert to `Lean`)!
        let tk = mgr
            .start_takeover(&gh.tab_id, "http://127.0.0.1:7331")
            .unwrap();
        mgr.end_takeover_by_token(&tk.token).unwrap();
        let after_tk = mgr
            .list_tabs()
            .into_iter()
            .find(|t| t.tab_id == gh.tab_id)
            .unwrap();
        assert_eq!(after_tk.loading_mode, LoadingMode::Full);
        assert!(!after_tk.takeover_active);

        // Conflicting explicit Lean override in `isolated-prof` survives global Full override + hibernation!
        mgr.set_site_loading_mode(
            Some(&shop_other_prof.tab_id),
            "fixture://shop-checkout",
            LoadingMode::Lean,
        )
        .unwrap();
        mgr.set_site_loading_mode(None, "fixture://shop-checkout", LoadingMode::Full)
            .unwrap();
        let tabs2 = mgr.list_tabs();
        assert_eq!(
            tabs2
                .iter()
                .find(|t| t.tab_id == shop_ephemeral.tab_id)
                .unwrap()
                .loading_mode,
            LoadingMode::Full
        );
        assert_eq!(
            tabs2
                .iter()
                .find(|t| t.tab_id == shop_other_prof.tab_id)
                .unwrap()
                .loading_mode,
            LoadingMode::Lean
        );

        // Hibernating and rehydrating both profiles retains their distinct modes!
        mgr.hibernate_tab(&gh.tab_id).unwrap();
        mgr.hibernate_tab(&shop_other_prof.tab_id).unwrap();
        assert_eq!(
            mgr.snapshot(&gh.tab_id).unwrap().frame.loading_mode,
            LoadingMode::Full
        );
        assert_eq!(
            mgr.snapshot(&shop_other_prof.tab_id)
                .unwrap()
                .frame
                .loading_mode,
            LoadingMode::Lean
        );

        // Navigating away from shop.example to github.com restores `Lean`.
        let nav_gh = mgr.navigate(&gh.tab_id, "fixture://github-pr").unwrap();
        assert_eq!(nav_gh.frame.loading_mode, LoadingMode::Lean);

        // Invalid empty or malformed hosts are rejected cleanly.
        for bad in ["...", "https://", "bad host name", "about:blank", "foo://"] {
            assert!(
                matches!(
                    mgr.set_site_loading_mode(None, bad, LoadingMode::Full),
                    Err(DaemonError::InvalidArgument(_))
                ),
                "expected InvalidArgument for `{bad}`"
            );
        }
    }

    #[test]
    fn hibernation_preserves_handles_after_dom_removal_scroll_peek_and_revokes_takeover() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 5);

        // 1. Open checkout, record handles, click Remove (deleting earlier cart nodes #4/#5/#6),
        //    start takeover, then hibernate mid-takeover!
        let snap = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap();
        let remove_id = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Remove")
            .unwrap()
            .handle
            .unwrap();
        let name_id = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Full name")
            .unwrap()
            .handle
            .unwrap();
        let email_id = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Email")
            .unwrap()
            .handle
            .unwrap();
        let submit_id = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Continue to Payment")
            .unwrap()
            .handle
            .unwrap();
        assert!(remove_id < name_id && name_id < email_id && email_id < submit_id);

        mgr.act(&snap.tab_id, &[ActionOp::Click { id: remove_id }], None)
            .unwrap();

        let tk = mgr
            .start_takeover(&snap.tab_id, "http://127.0.0.1:7331")
            .unwrap();
        mgr.hibernate_tab(&snap.tab_id).unwrap();

        // Takeover token MUST be revoked when hibernating!
        assert!(matches!(
            mgr.render_takeover_view(&tk.token),
            Err(DaemonError::InvalidTakeoverToken(_))
        ));

        // Waking with the REMOVED handle (`remove_id`) MUST halt with TargetNotFound (never shift onto another control!)
        let deleted_res = mgr
            .act(&snap.tab_id, &[ActionOp::Click { id: remove_id }], None)
            .unwrap();
        assert_eq!(deleted_res.completed, 0);
        assert_eq!(
            deleted_res.halt,
            Some(BatchHalt::TargetNotFound { id: remove_id })
        );

        // Pre-hibernation handles for `Full name`, `Email`, and `Continue to Payment` MUST still target
        // their exact controls without shifting!
        let ok_res = mgr
            .act(
                &snap.tab_id,
                &[
                    ActionOp::Fill {
                        id: name_id,
                        value: "Jane Post-Hib".into(),
                    },
                    ActionOp::Fill {
                        id: email_id,
                        value: "jane@posthib.example".into(),
                    },
                    ActionOp::Click { id: submit_id },
                ],
                None,
            )
            .unwrap();
        assert_eq!(ok_res.completed, 3);
        assert!(ok_res.halt.is_none());
        assert!(ok_res.diff_shorthand.contains("Verify Address"));

        // 2. Scroll offset & surgical peek preservation across hibernation!
        let s_tab = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap();
        let img_id = s_tab
            .frame
            .nodes
            .iter()
            .find(|n| n.role == SemanticRole::Image)
            .unwrap()
            .handle
            .unwrap();
        mgr.hibernate_tab(&s_tab.tab_id).unwrap();
        let peek = mgr.peek(&s_tab.tab_id, img_id, 128).unwrap();
        assert_eq!(&peek.image_bytes[0..8], b"\x89PNG\r\n\x1a\n");

        // Scroll down to reveal footer, hibernate, and wake -> footer remains visible!
        mgr.act(
            &s_tab.tab_id,
            &[ActionOp::Scroll {
                id: None,
                dx_px: 0.0,
                dy_px: 1200.0,
            }],
            None,
        )
        .unwrap();
        mgr.hibernate_tab(&s_tab.tab_id).unwrap();
        let woke_scrolled = mgr.snapshot(&s_tab.tab_id).unwrap();
        assert!(woke_scrolled.frame.viewport.scroll_y_px > 500.0);
        assert!(woke_scrolled.shorthand.contains("Customer Care"));
    }

    #[test]
    fn hibernation_frees_live_tab_capacity_preserves_dom_state_and_lazily_rehydrates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 2);

        let t1 = mgr
            .open_tab(
                Some("fixture://shop-checkout"),
                None,
                Some("hib-prof"),
                None,
                false,
            )
            .unwrap();
        let name_id = t1
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Full name")
            .unwrap()
            .handle
            .unwrap();
        let email_id = t1
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Email")
            .unwrap()
            .handle
            .unwrap();
        mgr.act(
            &t1.tab_id,
            &[ActionOp::Fill {
                id: name_id,
                value: "Alice Hibernated".into(),
            }],
            None,
        )
        .unwrap();

        let _t2 = mgr
            .open_tab(Some("fixture://github-pr"), None, None, None, false)
            .unwrap();

        // At max live tabs (2), opening a 3rd tab MUST fail.
        assert!(matches!(
            mgr.open_tab(Some("fixture://saas-dashboard"), None, None, None, false),
            Err(DaemonError::TabLimitReached(2))
        ));

        // Hibernate `t1` -> drops live backend and releases 1 live tab slot!
        let hib = mgr.hibernate_tab(&t1.tab_id).unwrap();
        assert_eq!(hib.lifecycle, TabLifecycle::Hibernated);
        assert_eq!(hib.url, "https://shop.example/cart");
        assert_eq!(mgr.live_tab_count(), 1);
        assert_eq!(mgr.hibernated_tab_count(), 1);
        assert_eq!(mgr.tab_count(), 2);

        // Now opening `t3` succeeds because `t1` freed a live slot!
        let t3 = mgr
            .open_tab(Some("fixture://saas-dashboard"), None, None, None, false)
            .unwrap();
        assert_eq!(mgr.live_tab_count(), 2);

        // Attempting to rehydrate `t1` while live_tab_count == max_tabs MUST fail cleanly!
        assert!(matches!(
            mgr.snapshot(&t1.tab_id),
            Err(DaemonError::TabLimitReached(2))
        ));

        // Closing `t3` frees capacity -> calling `act` directly on hibernated `t1` lazily rehydrates
        // AND preserves previously filled `"Alice Hibernated"` DOM state!
        mgr.close_tab(&t3.tab_id).unwrap();
        let act_res = mgr
            .act(
                &t1.tab_id,
                &[ActionOp::Fill {
                    id: email_id,
                    value: "alice@example.com".into(),
                }],
                None,
            )
            .unwrap();
        assert_eq!(act_res.completed, 1);
        assert!(act_res.snapshot_shorthand.contains("Alice Hibernated"));
        assert!(act_res.snapshot_shorthand.contains("alice@example.com"));
        let t1_sum = mgr
            .list_tabs()
            .into_iter()
            .find(|t| t.tab_id == t1.tab_id)
            .unwrap();
        assert_eq!(t1_sum.lifecycle, TabLifecycle::Active);

        // Hibernate again and wake directly via `navigate`.
        mgr.hibernate_tab(&t1.tab_id).unwrap();
        let nav = mgr
            .navigate(&t1.tab_id, "fixture://flight-booking")
            .unwrap();
        assert!(nav.title.contains("SkyRoute"));
    }

    #[test]
    fn list_tabs_preserves_creation_order_with_random_ids_and_html_escape_escapes_single_quotes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = TabManager::new(tmp.path(), 20);
        let mut created = Vec::new();
        for _ in 0..12 {
            let snap = mgr
                .open_tab(Some("about:blank"), None, None, None, false)
                .unwrap();
            assert!(
                snap.tab_id.starts_with("t_") && snap.tab_id.len() == 14,
                "expected random t_<12hex> tab id, got {}",
                snap.tab_id
            );
            created.push(snap.tab_id);
        }
        let ids: Vec<String> = mgr.list_tabs().into_iter().map(|t| t.tab_id).collect();
        assert_eq!(ids, created);

        assert_eq!(
            html_escape("O'Reilly & \"Co\" <tag>"),
            "O&#39;Reilly &amp; &quot;Co&quot; &lt;tag&gt;"
        );
    }
}
