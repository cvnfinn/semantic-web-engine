pub mod cdp;
pub mod discovery;
pub mod input;
pub mod launcher;
pub mod lean_fetch;
pub mod peek;
pub mod setup;
pub mod snapshot;
pub mod takeover;

use backend_harness::HarnessBackend;
use backend_servo::{ServoBackend, ServoBackendConfig};
use backend_trait::{
    BackendError, EngineBackend, EngineCommand, LeanLoaderPolicy, PageDialog, PeekResult,
    RawLayoutFrame, RawNodeKey, TakeoverBridge,
};
use cdp::{now_ms, SessionEventState};
use launcher::{BrowserHandle, ChromiumPool};
use lean_fetch::{build_fetch_patterns, LeanFetchState};
use semantic_ir::LoadingMode;
use serde_json::json;
use snapshot::{capture_native_snapshot, NodeTargetInfo};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use takeover::ChromiumTakeoverBridge;

pub use discovery::{discover_browser, BrowserSource, DetectedBrowser};
pub use input::is_same;
pub use launcher::{ChromiumConfig as Config, ChromiumPool as Pool};
pub use setup::{
    install_chrome_for_testing, install_chrome_for_testing_with_sha256, SetupResult, SetupVariant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Route `fixture://` to the zero-overhead Phase 1 harness and `http(s)://` to live Chromium.
    #[default]
    Auto,
    /// Always run inside live Chromium via native zero-JS CDP.
    Chromium,
    /// Always run inside the Phase 1 paint-free HTML5/Taffy harness.
    Harness,
    /// Phase 2B paint-free Servo backend.
    Servo,
}

/// Live Chromium backend powered 100% by native Chrome DevTools Protocol commands
/// (`DOMSnapshot.captureSnapshot`, `Accessibility.getFullAXTree`, `Fetch`, `Input`,
/// `Page.captureScreenshot`, `Page.startScreencast`) with ZERO JavaScript injected into pages.
pub struct ChromiumBackend {
    browser: Arc<BrowserHandle>,
    target_id: String,
    browser_context_id: Option<String>,
    session_id: String,
    main_frame_id: String,
    event_state: Arc<SessionEventState>,
    takeover_bridge: Arc<ChromiumTakeoverBridge>,
    viewport_w: f32,
    viewport_h: f32,
    current_url: String,
    logical_url_override: Option<String>,
    inline_html: Option<String>,
    takeover_active: bool,
    targets: HashMap<RawNodeKey, NodeTargetInfo>,
}

impl ChromiumBackend {
    pub fn open_tab(
        pool: &ChromiumPool,
        profile: Option<&str>,
        lean_policy: LeanLoaderPolicy,
    ) -> Result<Self, BackendError> {
        let browser = pool.acquire(profile)?;
        let vw = pool.config().viewport_width.max(320);
        let vh = pool.config().viewport_height.max(240);

        // For ephemeral tabs (`profile == None`), isolate cookies & storage in a disposable
        // incognito BrowserContext — fail closed instead of silently sharing state if creation fails.
        let browser_context_id = if profile.is_none() && !browser.attached_external {
            let ctx = browser.cdp.send(
                None,
                "Target.createBrowserContext",
                // On a Chrome we launched, disposing on detach races with its exit and can cancel it.
                json!({ "disposeOnDetach": browser.attached_external }),
                Duration::from_secs(5),
            )?;
            let ctx_id = ctx
                .get("browserContextId")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BackendError::Unavailable(
                        "Target.createBrowserContext returned no browserContextId".into(),
                    )
                })?;
            Some(ctx_id.to_string())
        } else {
            None
        };

        let mut create_params = json!({
            "url": "about:blank"
        });
        if let Some(ref ctx_id) = browser_context_id {
            create_params["browserContextId"] = json!(ctx_id);
        }

        let created = match browser.cdp.send(
            None,
            "Target.createTarget",
            create_params,
            Duration::from_secs(10),
        ) {
            Ok(v) => v,
            Err(e) => {
                if let Some(ref ctx_id) = browser_context_id {
                    let _ = browser.cdp.send(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": ctx_id }),
                        Duration::from_secs(2),
                    );
                }
                return Err(e);
            }
        };
        let target_id = match created.get("targetId").and_then(|v| v.as_str()) {
            Some(tid) => tid.to_string(),
            None => {
                if let Some(ref ctx_id) = browser_context_id {
                    let _ = browser.cdp.send(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": ctx_id }),
                        Duration::from_secs(2),
                    );
                }
                return Err(BackendError::Unavailable(
                    "Target.createTarget returned no targetId".into(),
                ));
            }
        };

        let attached = match browser.cdp.send(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            Duration::from_secs(10),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = browser.cdp.send(
                    None,
                    "Target.closeTarget",
                    json!({ "targetId": target_id }),
                    Duration::from_secs(2),
                );
                if let Some(ref ctx_id) = browser_context_id {
                    let _ = browser.cdp.send(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": ctx_id }),
                        Duration::from_secs(2),
                    );
                }
                return Err(e);
            }
        };
        let session_id = match attached.get("sessionId").and_then(|v| v.as_str()) {
            Some(sid) if !sid.is_empty() => sid.to_string(),
            _ => {
                let _ = browser.cdp.send(
                    None,
                    "Target.closeTarget",
                    json!({ "targetId": target_id }),
                    Duration::from_secs(2),
                );
                if let Some(ref ctx_id) = browser_context_id {
                    let _ = browser.cdp.send(
                        None,
                        "Target.disposeBrowserContext",
                        json!({ "browserContextId": ctx_id }),
                        Duration::from_secs(2),
                    );
                }
                return Err(BackendError::Unavailable(
                    "Target.attachToTarget returned no sessionId".into(),
                ));
            }
        };

        let initial_mode = lean_policy.default_mode;
        let event_state = Arc::new(SessionEventState::new(
            LeanFetchState::new(lean_policy),
            vw,
            vh,
        ));
        browser
            .cdp
            .register_session(session_id.clone(), Arc::clone(&event_state));

        // Enable native CDP domains (strictly zero Runtime.evaluate / Page.addScriptToEvaluateOnNewDocument!).
        let _ = browser.cdp.send(
            Some(&session_id),
            "Page.enable",
            json!({}),
            Duration::from_secs(5),
        );
        let _ = browser.cdp.send(
            Some(&session_id),
            "DOM.enable",
            json!({}),
            Duration::from_secs(5),
        );
        let _ = browser.cdp.send(
            Some(&session_id),
            "DOMSnapshot.enable",
            json!({}),
            Duration::from_secs(5),
        );
        let _ = browser.cdp.send(
            Some(&session_id),
            "Accessibility.enable",
            json!({}),
            Duration::from_secs(5),
        );
        let _ = browser.cdp.send(
            Some(&session_id),
            "Network.enable",
            json!({}),
            Duration::from_secs(5),
        );
        // Auto-attach to cross-site out-of-process iframe (OOPIF) targets so third-party iframes
        // are extracted natively with zero JS injection!
        let _ = browser.cdp.send(
            Some(&session_id),
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true
            }),
            Duration::from_secs(5),
        );
        // Without it, a tab that opens another one waits 5 s with each click after that.
        let _ = browser.cdp.send(
            Some(&session_id),
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }),
            Duration::from_secs(5),
        );
        let _ = browser.cdp.send(
            Some(&session_id),
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": vw,
                "height": vh,
                "deviceScaleFactor": 1.0,
                "mobile": false
            }),
            Duration::from_secs(5),
        );

        let main_frame_id = browser
            .cdp
            .send(
                Some(&session_id),
                "Page.getFrameTree",
                json!({}),
                Duration::from_secs(5),
            )
            .ok()
            .and_then(|v| {
                v.get("frameTree")
                    .and_then(|ft| ft.get("frame"))
                    .and_then(|f| f.get("id"))
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        event_state.set_main_frame_id(&main_frame_id);

        let takeover_bridge = Arc::new(ChromiumTakeoverBridge::new(
            Arc::clone(&browser.cdp),
            session_id.clone(),
            Arc::clone(&event_state),
        ));

        let mut backend = Self {
            browser,
            target_id,
            browser_context_id,
            session_id,
            main_frame_id,
            event_state,
            takeover_bridge,
            viewport_w: vw as f32,
            viewport_h: vh as f32,
            current_url: "about:blank".to_string(),
            logical_url_override: None,
            inline_html: None,
            takeover_active: false,
            targets: HashMap::new(),
        };

        backend.sync_fetch_interception(initial_mode);
        Ok(backend)
    }

    fn sync_fetch_interception(&mut self, mode: LoadingMode) {
        let child_sids: Vec<String> = self
            .event_state
            .child_sessions_snapshot()
            .into_iter()
            .map(|c| c.session_id)
            .collect();
        let lean_on = mode == LoadingMode::Lean && !self.takeover_active;
        let (patterns, want_fetch) = {
            let f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let guard_on = f.url_guard.is_some();
            (
                build_fetch_patterns(&f.policy, lean_on, guard_on),
                lean_on || guard_on,
            )
        };
        if want_fetch {
            let res = self.browser.cdp.send(
                Some(&self.session_id),
                "Fetch.enable",
                json!({ "patterns": patterns }),
                Duration::from_secs(5),
            );
            let enabled = res.is_ok();
            self.event_state
                .fetch_enabled
                .store(enabled, Ordering::SeqCst);
            if enabled {
                for csid in child_sids {
                    let _ = self.browser.cdp.send_fire_and_forget(
                        Some(&csid),
                        "Fetch.enable",
                        json!({ "patterns": patterns }),
                    );
                }
            }
        } else if self.event_state.fetch_enabled.load(Ordering::SeqCst) {
            let _ = self.browser.cdp.send(
                Some(&self.session_id),
                "Fetch.disable",
                json!({}),
                Duration::from_secs(5),
            );
            for csid in child_sids {
                let _ =
                    self.browser
                        .cdp
                        .send_fire_and_forget(Some(&csid), "Fetch.disable", json!({}));
            }
            self.event_state
                .fetch_enabled
                .store(false, Ordering::SeqCst);
        }
    }

    fn wait_for_navigation_settle(&self, prev_load_seq: u64, max_wait: Duration) {
        let start = Instant::now();
        let mut saw_load = false;
        while start.elapsed() < max_wait {
            if self.event_state.load_seq.load(Ordering::SeqCst) > prev_load_seq {
                saw_load = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // Brief network/DOM quiet window after load event so SPA hydration finishes cleanly.
        let quiet_start = Instant::now();
        let quiet_cap = if saw_load {
            Duration::from_millis(600)
        } else {
            Duration::from_millis(250)
        };
        while quiet_start.elapsed() < quiet_cap {
            let inflight = self.event_state.in_flight_requests.load(Ordering::SeqCst);
            let since_act =
                now_ms().saturating_sub(self.event_state.last_activity_ms.load(Ordering::SeqCst));
            if inflight == 0 && since_act >= 90 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_action_settle(&self, prev_load_seq: u64, prev_nav_seq: u64) {
        // Give synchronous event handlers / form submissions / framework renders a brief tick
        // to either initiate navigation or complete microtasks.
        std::thread::sleep(Duration::from_millis(65));
        let nav_started = self.event_state.is_loading.load(Ordering::SeqCst)
            || self.event_state.nav_started_seq.load(Ordering::SeqCst) > prev_nav_seq;
        let max_wait = if nav_started {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(3)
        };
        let start = Instant::now();
        while start.elapsed() < max_wait {
            let still_loading = self.event_state.is_loading.load(Ordering::SeqCst);
            let loaded = self.event_state.load_seq.load(Ordering::SeqCst) > prev_load_seq;
            let inflight = self.event_state.in_flight_requests.load(Ordering::SeqCst);
            let since_act =
                now_ms().saturating_sub(self.event_state.last_activity_ms.load(Ordering::SeqCst));
            if still_loading {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
            if nav_started {
                if loaded && inflight == 0 && since_act >= 90 {
                    break;
                }
                if !still_loading && inflight == 0 && since_act >= 300 {
                    break;
                }
            } else if inflight == 0 && (loaded || since_act >= 60) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn resolve_target(&self, key: RawNodeKey) -> Result<NodeTargetInfo, BackendError> {
        self.targets
            .get(&key)
            .cloned()
            .ok_or(BackendError::NodeNotFound(key))
    }

    fn resolve_targets(&self, keys: &[RawNodeKey]) -> Result<Vec<NodeTargetInfo>, BackendError> {
        keys.iter().map(|&key| self.resolve_target(key)).collect()
    }

    /// Runs `cmd`. With `expected`, only if the control is still what was found, and tells whether
    /// it was.
    fn run(
        &mut self,
        cmd: EngineCommand,
        expected: Option<&input::Expected>,
    ) -> Result<bool, BackendError> {
        match cmd {
            EngineCommand::Navigate { url } => self.navigate(&url)?,
            EngineCommand::SetViewport {
                width_px,
                height_px,
            } => {
                let w = if width_px.is_finite() {
                    width_px.clamp(320.0, 7680.0).round() as u32
                } else {
                    self.viewport_w as u32
                };
                let h = if height_px.is_finite() {
                    height_px.clamp(240.0, 4320.0).round() as u32
                } else {
                    self.viewport_h as u32
                };
                self.viewport_w = w as f32;
                self.viewport_h = h as f32;
                if let Ok(mut vp) = self.event_state.viewport.lock() {
                    *vp = (w, h);
                }
                self.browser.cdp.send(
                    Some(&self.session_id),
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": w,
                        "height": h,
                        "deviceScaleFactor": 1.0,
                        "mobile": false
                    }),
                    Duration::from_secs(5),
                )?;
            }
            EngineCommand::SetLoadingMode { mode } => {
                self.set_loading_mode(mode);
            }
            EngineCommand::Click { target } => {
                let info = self.resolve_target(target)?;
                let prev_load = self.event_state.load_seq.load(Ordering::SeqCst);
                let prev_nav = self.event_state.nav_started_seq.load(Ordering::SeqCst);
                let clicked = input::dispatch_click_target(
                    &self.browser.cdp,
                    &self.session_id,
                    &info,
                    self.viewport_w,
                    self.viewport_h,
                    expected,
                )
                .map(|clicked| clicked || expected.is_none());
                // Also if the control is gone, because that can be what the click did.
                if !matches!(clicked, Ok(false)) {
                    self.wait_for_action_settle(prev_load, prev_nav);
                }
                return clicked;
            }
            EngineCommand::ClickAt { x_px, y_px } => {
                let prev_load = self.event_state.load_seq.load(Ordering::SeqCst);
                let prev_nav = self.event_state.nav_started_seq.load(Ordering::SeqCst);
                input::dispatch_click_at(&self.browser.cdp, &self.session_id, x_px, y_px)?;
                self.wait_for_action_settle(prev_load, prev_nav);
            }
            EngineCommand::Fill {
                target,
                value,
                redact,
            } => {
                let info = self.resolve_target(target)?;
                if !input::dispatch_fill_target(
                    &self.browser.cdp,
                    &self.session_id,
                    &info,
                    &value,
                    self.viewport_w,
                    self.viewport_h,
                    expected,
                    redact,
                )? {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            EngineCommand::Select { target, value } => {
                let info = self.resolve_target(target)?;
                if !input::dispatch_select_target(
                    &self.browser.cdp,
                    &self.session_id,
                    &info,
                    &value,
                    self.viewport_w,
                    self.viewport_h,
                    expected,
                )? {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            EngineCommand::Check { target, checked } => {
                let info = self.resolve_target(target)?;
                if !input::dispatch_check_target(
                    &self.browser.cdp,
                    &self.session_id,
                    &info,
                    checked,
                    self.viewport_w,
                    self.viewport_h,
                    expected,
                )? {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            EngineCommand::KeyPress { target, key } => {
                if let Some(k) = target {
                    let info = self.resolve_target(k)?;
                    if !input::dispatch_focus_target(
                        &self.browser.cdp,
                        &self.session_id,
                        &info,
                        self.viewport_w,
                        self.viewport_h,
                        expected,
                    )? {
                        return Ok(false);
                    }
                }
                let prev_load = self.event_state.load_seq.load(Ordering::SeqCst);
                let prev_nav = self.event_state.nav_started_seq.load(Ordering::SeqCst);
                input::dispatch_key_press(&self.browser.cdp, &self.session_id, &key)?;
                self.wait_for_action_settle(prev_load, prev_nav);
            }
            EngineCommand::Scroll {
                target,
                dx_px,
                dy_px,
            } => {
                let target_info = match target {
                    Some(k) => Some(self.resolve_target(k)?),
                    None => None,
                };
                if let Some(expected) = expected {
                    if !expected.holds(&self.browser.cdp)? {
                        return Ok(false);
                    }
                }
                input::dispatch_scroll(
                    &self.browser.cdp,
                    &self.session_id,
                    target_info.as_ref(),
                    self.viewport_w,
                    self.viewport_h,
                    dx_px,
                    dy_px,
                )?;
            }
            EngineCommand::ScrollIntoView { target, area } => {
                let info = self.resolve_target(target)?;
                self.browser.cdp.send(
                    Some(&info.session_id),
                    "DOM.scrollIntoViewIfNeeded",
                    json!({
                        "backendNodeId": info.backend_node_id,
                        "rect": { "x": area.x, "y": area.y, "width": area.w, "height": area.h }
                    }),
                    Duration::from_secs(5),
                )?;
                // Lets the page's `scroll` listeners run, as in `dispatch_scroll`.
                std::thread::sleep(Duration::from_millis(50));
            }
            EngineCommand::Focus { target } => {
                let info = self.resolve_target(target)?;
                return input::dispatch_focus_target(
                    &self.browser.cdp,
                    &self.session_id,
                    &info,
                    self.viewport_w,
                    self.viewport_h,
                    expected,
                );
            }
        }
        Ok(true)
    }
}

impl Drop for ChromiumBackend {
    fn drop(&mut self) {
        self.event_state
            .takeover_active
            .store(false, Ordering::SeqCst);
        if let Ok(mut latest) = self.event_state.latest_frame.lock() {
            *latest = None;
        }
        if self.takeover_active {
            let _ = self.browser.cdp.send_fire_and_forget(
                Some(&self.session_id),
                "Page.stopScreencast",
                json!({}),
            );
        }
        // Close the target BEFORE unregistering session handlers so any `beforeunload` dialog
        // fired during `Target.closeTarget` is still auto-accepted instead of hanging teardown.
        let _ = self.browser.cdp.send(
            None,
            "Target.closeTarget",
            json!({ "targetId": self.target_id }),
            Duration::from_secs(2),
        );
        for child in self.event_state.child_sessions_snapshot() {
            self.browser.cdp.unregister_session(&child.session_id);
        }
        self.browser.cdp.unregister_session(&self.session_id);
        if let Some(ref ctx_id) = self.browser_context_id {
            let _ = self.browser.cdp.send(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": ctx_id }),
                Duration::from_secs(2),
            );
        }
    }
}

impl EngineBackend for ChromiumBackend {
    fn backend_name(&self) -> &'static str {
        "chromium-cdp-zero-js"
    }

    fn navigate(&mut self, url: &str) -> Result<(), BackendError> {
        // Support built-in `fixture://` URLs directly even in explicit `--backend chromium` mode.
        if let Some((canonical, html)) = backend_harness::fixtures::load_fixture(url) {
            return self.load_html(canonical, &html);
        }

        // Enforce strict scheme hygiene directly at the backend boundary so `javascript:`,
        // `file://`, `chrome://`, and `data:` cannot bypass the zero-JS invariant or read local files.
        let parsed = url::Url::parse(url).map_err(|_| BackendError::NavigationFailed {
            url: url.to_string(),
            reason: "invalid navigation URL".into(),
        })?;
        let scheme_ok = matches!(parsed.scheme(), "http" | "https")
            || (parsed.scheme() == "about" && parsed.as_str() == "about:blank");
        if !scheme_ok {
            return Err(BackendError::NavigationFailed {
                url: url.to_string(),
                reason: format!(
                    "URL scheme `{}` is not permitted by Chromium backend (only http, https, about:blank)",
                    parsed.scheme()
                ),
            });
        }

        let target_mode = {
            let mut f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f.reset_for_navigation(url, self.takeover_active);
            f.page_mode
        };
        self.sync_fetch_interception(target_mode);
        self.event_state.reset_network_tracking();
        *self
            .event_state
            .expected_dialog
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.logical_url_override = None;
        self.inline_html = None;

        let prev_load_seq = self.event_state.load_seq.load(Ordering::SeqCst);
        let nav = self.browser.cdp.send(
            Some(&self.session_id),
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(15),
        )?;

        if let Some(err_txt) = nav.get("errorText").and_then(|v| v.as_str()) {
            if !err_txt.is_empty() {
                return Err(BackendError::NavigationFailed {
                    url: url.to_string(),
                    reason: err_txt.to_string(),
                });
            }
        }
        if let Some(fid) = nav.get("frameId").and_then(|v| v.as_str()) {
            if !fid.is_empty() {
                self.main_frame_id = fid.to_string();
                self.event_state.set_main_frame_id(fid);
            }
        }

        self.wait_for_navigation_settle(prev_load_seq, Duration::from_secs(12));
        if let Some((blocked_url, reason)) = self
            .event_state
            .fetch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_blocked_document
            .clone()
        {
            return Err(BackendError::NavigationFailed {
                url: blocked_url,
                reason,
            });
        }
        let live_url = self.event_state.current_url();
        self.current_url = if !live_url.is_empty() && live_url != "about:blank" {
            live_url
        } else {
            self.event_state.set_current_url(url);
            url.to_string()
        };
        self.targets.clear();
        Ok(())
    }

    fn load_html(&mut self, url: &str, html: &str) -> Result<(), BackendError> {
        let target_mode = {
            let mut f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f.reset_for_navigation(url, self.takeover_active);
            f.page_mode
        };
        self.sync_fetch_interception(target_mode);
        self.event_state.reset_network_tracking();
        *self
            .event_state
            .expected_dialog
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        // Ensure we have a clean frameId on about:blank before setting content natively.
        if self.main_frame_id.is_empty() {
            if let Ok(ft) = self.browser.cdp.send(
                Some(&self.session_id),
                "Page.getFrameTree",
                json!({}),
                Duration::from_secs(5),
            ) {
                if let Some(fid) = ft
                    .get("frameTree")
                    .and_then(|f| f.get("frame"))
                    .and_then(|f| f.get("id"))
                    .and_then(|s| s.as_str())
                {
                    self.main_frame_id = fid.to_string();
                }
            }
        }

        let prev_load_seq = self.event_state.load_seq.load(Ordering::SeqCst);
        self.browser.cdp.send(
            Some(&self.session_id),
            "Page.setDocumentContent",
            json!({
                "frameId": self.main_frame_id,
                "html": html
            }),
            Duration::from_secs(10),
        )?;

        self.wait_for_navigation_settle(prev_load_seq, Duration::from_secs(3));
        self.event_state.nav_gen.fetch_add(1, Ordering::SeqCst);
        self.current_url = url.to_string();
        self.logical_url_override = Some(url.to_string());
        self.inline_html = Some(html.to_string());
        self.targets.clear();
        Ok(())
    }

    fn expect_dialog(&mut self, text: Option<&str>) {
        let state = &self.event_state;
        *state.last_dialog.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let mut expected = state
            .expected_dialog
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *expected = text.map(str::to_string);
    }

    fn document_id(&self) -> Option<String> {
        let document = &self.event_state.document;
        document.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn take_dialog(&mut self) -> Option<PageDialog> {
        *self
            .event_state
            .expected_dialog
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let last = &self.event_state.last_dialog;
        last.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn layout_frame(&mut self) -> Result<RawLayoutFrame, BackendError> {
        let (loading_mode, network_stats, deferred_urls) = {
            let f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (f.page_mode, f.stats.clone(), f.deferred_image_urls.clone())
        };
        let last_mut = self.event_state.last_mutation_ms.load(Ordering::SeqCst);
        let child_sessions = self.event_state.child_sessions_snapshot();
        let nav_gen = self.event_state.nav_gen.load(Ordering::SeqCst);
        let doc_id = self
            .document_id()
            .map(|loader| format!("{loader}:{nav_gen}"))
            .or_else(|| Some(format!("gen:{nav_gen}")));

        let snap = capture_native_snapshot(
            &self.browser.cdp,
            &self.session_id,
            &child_sessions,
            self.viewport_w,
            self.viewport_h,
            loading_mode,
            network_stats,
            &deferred_urls,
            self.logical_url_override.as_deref(),
            last_mut,
            doc_id,
            nav_gen,
        )?;
        if snap.actual_url.starts_with("chrome-error://") {
            if let Some((blocked_url, reason)) = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_blocked_document
                .clone()
            {
                return Err(BackendError::NavigationFailed {
                    url: blocked_url,
                    reason,
                });
            }
        }
        self.targets = snap.targets;
        self.current_url = snap.actual_url.clone();
        self.event_state.set_current_url(&snap.actual_url);
        Ok(snap.frame)
    }

    fn live_texts(&mut self, boxes: &[RawNodeKey]) -> Result<Vec<String>, BackendError> {
        let infos = self.resolve_targets(boxes)?;
        match input::read_live(&self.browser.cdp, &infos)? {
            Some(now) => Ok(now.texts),
            None => Err(BackendError::NodeNotFound(boxes[0])),
        }
    }

    fn execute_if_same(
        &mut self,
        cmd: EngineCommand,
        boxes: &[RawNodeKey],
        texts: &[String],
    ) -> Result<bool, BackendError> {
        let boxes = &self.resolve_targets(boxes)?;
        self.run(cmd, Some(&input::Expected { boxes, texts }))
    }

    fn execute(&mut self, cmd: EngineCommand) -> Result<(), BackendError> {
        let mut ran = self.run(cmd.clone(), None);
        // The options of a list can be loaded when it gets the focus, which it has by now.
        let is_select = matches!(cmd, EngineCommand::Select { .. });
        if is_select && matches!(ran, Err(BackendError::NodeNotFound(_))) {
            self.layout_frame()?;
            ran = self.run(cmd, None);
        }
        ran.map(|_| ())
    }

    fn surgical_peek(
        &mut self,
        target: RawNodeKey,
        max_dim_px: u32,
    ) -> Result<PeekResult, BackendError> {
        let info = self.resolve_target(target)?;
        peek::execute_surgical_peek(
            &self.browser.cdp,
            &self.session_id,
            &self.event_state,
            target,
            &info,
            max_dim_px,
        )
    }

    fn loading_mode(&self) -> LoadingMode {
        self.event_state
            .fetch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page_mode
    }

    fn set_loading_mode(&mut self, mode: LoadingMode) {
        {
            let mut f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f.policy.default_mode = mode;
            if !self.takeover_active {
                f.page_mode = mode;
            }
        }
        if !self.takeover_active {
            self.sync_fetch_interception(mode);
        }
    }

    fn set_site_loading_mode(&mut self, host_or_url: &str, mode: LoadingMode) {
        let live_url = self.event_state.current_url();
        let active_url = if self.logical_url_override.is_none()
            && !live_url.is_empty()
            && live_url != "about:blank"
        {
            self.current_url = live_url.clone();
            live_url
        } else {
            self.current_url.clone()
        };
        let new_effective = {
            let mut f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f.policy.set_site_mode(host_or_url, mode);
            let target_host = LeanLoaderPolicy::extract_host(host_or_url);
            let cur_host = LeanLoaderPolicy::extract_host(&active_url);
            if !self.takeover_active && !target_host.is_empty() && cur_host == target_host {
                f.page_mode = mode;
                Some(mode)
            } else {
                None
            }
        };
        if let Some(m) = new_effective {
            self.sync_fetch_interception(m);
        }
    }

    fn set_takeover_active(&mut self, active: bool) {
        if self.takeover_active == active {
            return;
        }
        self.takeover_active = active;
        self.event_state
            .takeover_active
            .store(active, Ordering::SeqCst);
        if active {
            {
                let mut f = self
                    .event_state
                    .fetch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                f.page_mode = LoadingMode::Full;
            }
            self.sync_fetch_interception(LoadingMode::Full);
            // Prime one immediate visual frame so newly attached viewers see the page right away;
            // continuous `Page.startScreencast` starts only when a viewer attaches via
            // `TakeoverBridge::acquire_screencast_viewer` and stops when the last viewer drops.
            self.takeover_bridge.prime_initial_frame();
            if self.event_state.screencast_viewers.load(Ordering::SeqCst) > 0 {
                let (vw, vh) = (self.viewport_w as u32, self.viewport_h as u32);
                let _ = self.browser.cdp.send(
                    Some(&self.session_id),
                    "Page.startScreencast",
                    json!({
                        "format": "jpeg",
                        "quality": 75,
                        "maxWidth": vw,
                        "maxHeight": vh,
                        "everyNthFrame": 1
                    }),
                    Duration::from_secs(5),
                );
            }
        } else {
            self.event_state
                .screencast_viewers
                .store(0, Ordering::SeqCst);
            let _ = self.browser.cdp.send(
                Some(&self.session_id),
                "Page.stopScreencast",
                json!({}),
                Duration::from_secs(5),
            );
            if let Ok(mut latest) = self.event_state.latest_frame.lock() {
                *latest = None;
            }
            // Refresh `self.current_url` from live CDP navigation state (in case the human navigated
            // across hosts during Live Takeover!) so per-site loading overrides apply accurately.
            let live_url = self.event_state.current_url();
            if !live_url.is_empty() && live_url != "about:blank" && live_url != self.current_url {
                self.current_url = live_url;
                self.inline_html = None;
                self.logical_url_override = None;
            }
            let restored = {
                let mut f = self
                    .event_state
                    .fetch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let m = f.policy.mode_for_page_url(&self.current_url);
                f.page_mode = m;
                m
            };
            self.sync_fetch_interception(restored);
        }
    }

    fn is_takeover_active(&self) -> bool {
        self.takeover_active
    }

    fn set_url_guard(&mut self, guard: Option<backend_trait::UrlGuard>) {
        let mode = {
            let mut f = self
                .event_state
                .fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            f.url_guard = guard;
            f.page_mode
        };
        self.sync_fetch_interception(mode);
    }

    fn is_inline_html(&self) -> bool {
        self.logical_url_override.is_some()
    }

    fn current_html(&self) -> Option<String> {
        // For inline HTML tabs, preserve HTML across hibernation; for live http(s) URLs return
        // `None` so rehydration navigates cleanly with persisted profile cookies & scripts.
        self.inline_html.clone()
    }

    fn takeover_bridge(&self) -> Option<Arc<dyn TakeoverBridge>> {
        if self.takeover_active {
            Some(Arc::clone(&self.takeover_bridge) as Arc<dyn TakeoverBridge>)
        } else {
            None
        }
    }
}

/// Dual-backend router implementing `EngineBackend`:
/// - `BackendMode::Auto`: routes `fixture://` to the ultra-fast Phase 1 `HarnessBackend` and
///   live `http://` / `https://` URLs to `ChromiumBackend` (ready for Phase 2B Servo fast lane).
/// - `BackendMode::Chromium`: always uses `ChromiumBackend`.
/// - `BackendMode::Harness`: always uses `HarnessBackend`.
/// - `BackendMode::Servo`: always uses `ServoBackend`.
pub struct RouterBackend {
    mode: BackendMode,
    pool: Arc<ChromiumPool>,
    profile: Option<String>,
    lean_policy: LeanLoaderPolicy,
    viewport_w: f32,
    viewport_h: f32,
    url_guard: Option<backend_trait::UrlGuard>,
    active: Box<dyn EngineBackend>,
    active_is_chromium: bool,
}

impl RouterBackend {
    pub fn new(
        mode: BackendMode,
        pool: Arc<ChromiumPool>,
        profile: Option<String>,
        lean_policy: LeanLoaderPolicy,
        initial_url: Option<&str>,
    ) -> Result<Self, BackendError> {
        let vw = pool.config().viewport_width as f32;
        let vh = pool.config().viewport_height as f32;

        let (active, active_is_chromium): (Box<dyn EngineBackend>, bool) = match mode {
            BackendMode::Harness => (
                Box::new(HarnessBackend::new(vw, vh, lean_policy.clone())),
                false,
            ),
            BackendMode::Servo => {
                let s = ServoBackend::try_new(ServoBackendConfig {
                    viewport_width_px: vw,
                    viewport_height_px: vh,
                    lean_loader: lean_policy.clone(),
                    ..Default::default()
                })?;
                (Box::new(s), false)
            }
            BackendMode::Chromium => (
                Box::new(ChromiumBackend::open_tab(
                    &pool,
                    profile.as_deref(),
                    lean_policy.clone(),
                )?),
                true,
            ),
            BackendMode::Auto => {
                let want_chromium = initial_url.is_some_and(is_live_http_url);
                if want_chromium {
                    (
                        Box::new(ChromiumBackend::open_tab(
                            &pool,
                            profile.as_deref(),
                            lean_policy.clone(),
                        )?),
                        true,
                    )
                } else {
                    (
                        Box::new(HarnessBackend::new(vw, vh, lean_policy.clone())),
                        false,
                    )
                }
            }
        };

        Ok(Self {
            mode,
            pool,
            profile,
            lean_policy,
            viewport_w: vw,
            viewport_h: vh,
            url_guard: None,
            active,
            active_is_chromium,
        })
    }

    fn ensure_backend_for_url(&mut self, url: &str) -> Result<(), BackendError> {
        if self.mode != BackendMode::Auto {
            return Ok(());
        }
        let want_chromium = is_live_http_url(url);
        if want_chromium && !self.active_is_chromium {
            let mut next = ChromiumBackend::open_tab(
                &self.pool,
                self.profile.as_deref(),
                self.lean_policy.clone(),
            )?;
            if (self.viewport_w - self.pool.config().viewport_width as f32).abs() > 0.5
                || (self.viewport_h - self.pool.config().viewport_height as f32).abs() > 0.5
            {
                let _ = next.execute(EngineCommand::SetViewport {
                    width_px: self.viewport_w,
                    height_px: self.viewport_h,
                });
            }
            if self.active.is_takeover_active() {
                next.set_takeover_active(true);
            }
            if let Some(ref g) = self.url_guard {
                next.set_url_guard(Some(Arc::clone(g)));
            }
            self.active = Box::new(next);
            self.active_is_chromium = true;
        } else if !want_chromium && self.active_is_chromium && url.starts_with("fixture://") {
            let mut next =
                HarnessBackend::new(self.viewport_w, self.viewport_h, self.lean_policy.clone());
            if self.active.is_takeover_active() {
                next.set_takeover_active(true);
            }
            if let Some(ref g) = self.url_guard {
                next.set_url_guard(Some(Arc::clone(g)));
            }
            self.active = Box::new(next);
            self.active_is_chromium = false;
        }
        Ok(())
    }
}

fn is_live_http_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://")
}

impl EngineBackend for RouterBackend {
    fn backend_name(&self) -> &'static str {
        self.active.backend_name()
    }

    fn navigate(&mut self, url: &str) -> Result<(), BackendError> {
        self.ensure_backend_for_url(url)?;
        self.active.navigate(url)
    }

    fn load_html(&mut self, url: &str, html: &str) -> Result<(), BackendError> {
        self.active.load_html(url, html)
    }

    fn expect_dialog(&mut self, text: Option<&str>) {
        self.active.expect_dialog(text);
    }

    fn document_id(&self) -> Option<String> {
        self.active.document_id()
    }

    fn take_dialog(&mut self) -> Option<PageDialog> {
        self.active.take_dialog()
    }

    fn layout_frame(&mut self) -> Result<RawLayoutFrame, BackendError> {
        self.active.layout_frame()
    }

    fn live_texts(&mut self, boxes: &[RawNodeKey]) -> Result<Vec<String>, BackendError> {
        self.active.live_texts(boxes)
    }

    fn execute_if_same(
        &mut self,
        cmd: EngineCommand,
        boxes: &[RawNodeKey],
        texts: &[String],
    ) -> Result<bool, BackendError> {
        self.active.execute_if_same(cmd, boxes, texts)
    }

    fn execute(&mut self, cmd: EngineCommand) -> Result<(), BackendError> {
        match &cmd {
            EngineCommand::Navigate { url } => {
                self.ensure_backend_for_url(url)?;
            }
            EngineCommand::SetViewport {
                width_px,
                height_px,
            } => {
                self.viewport_w = *width_px;
                self.viewport_h = *height_px;
            }
            _ => {}
        }
        self.active.execute(cmd)
    }

    fn surgical_peek(
        &mut self,
        target: RawNodeKey,
        max_dim_px: u32,
    ) -> Result<PeekResult, BackendError> {
        self.active.surgical_peek(target, max_dim_px)
    }

    fn loading_mode(&self) -> LoadingMode {
        self.active.loading_mode()
    }

    fn set_loading_mode(&mut self, mode: LoadingMode) {
        self.lean_policy.default_mode = mode;
        self.active.set_loading_mode(mode);
    }

    fn set_site_loading_mode(&mut self, host_or_url: &str, mode: LoadingMode) {
        self.lean_policy.set_site_mode(host_or_url, mode);
        self.active.set_site_loading_mode(host_or_url, mode);
    }

    fn set_takeover_active(&mut self, active: bool) {
        self.active.set_takeover_active(active);
    }

    fn is_takeover_active(&self) -> bool {
        self.active.is_takeover_active()
    }

    fn set_url_guard(&mut self, guard: Option<backend_trait::UrlGuard>) {
        self.url_guard = guard.clone();
        self.active.set_url_guard(guard);
    }

    fn is_inline_html(&self) -> bool {
        self.active.is_inline_html()
    }

    fn current_html(&self) -> Option<String> {
        self.active.current_html()
    }

    fn takeover_bridge(&self) -> Option<Arc<dyn TakeoverBridge>> {
        self.active.takeover_bridge()
    }
}
