//! Phase 2 — Native Paint-Free Servo Backend (`EngineBackend` adapter).
//!
//! ## Architecture Contract (Phase 2 Swap-In)
//!
//! When compiled with `--features servo-native` against the paint-free Servo fork,
//! this crate implements `EngineBackend` by hooking directly into Servo's pipeline
//! **after** HTML5 parsing (`html5ever`), CSS cascade (`style`/Stylo), and Layout 2020
//! (`layout_2020` `FragmentTree` + `StackingContextTree`), and **before** GPU/WebRender
//! display-list rasterization:
//!
//! 1. **Zero-Paint Layout Hook (`layout_frame`)**:
//!    - Walks Servo's `FragmentTree` and `StackingContextTree` directly in Rust to emit
//!      `RawLayoutBox` entries with exact viewport-relative `Rect`, effective clip rects,
//!      resolved foreground/background `Rgba` from Stylo `ComputedValues`, paint-order
//!      `stacking_order`, and SpiderMonkey DOM event listener flags (`has_click_listener`).
//!    - Uses Servo's `UntrustedNodeAddress` / `TrustedNodeAddress` as `RawNodeKey` so
//!      node handles (`#1`, `#2`, ...) remain stable across JS mutations without HTML re-parsing.
//! 2. **Smart Lean Loader (`FetchContext` interceptor)**:
//!    - Applies `backend_trait::LeanLoaderPolicy` inside Servo's `net` fetch pipeline:
//!      blocks tracker/ad domains and video/audio/font downloads under `LoadingMode::Lean`,
//!      and resolves unviewed `<img>` requests to zero-download layout placeholders
//!      (retaining `width`/`height` attributes or aspect-ratio hints) while flagging
//!      `is_skipped_asset = true`.
//!    - Automatically switches to `LoadingMode::Full` per-host on fallback or during
//!      human Live Takeover.
//! 3. **On-Demand Surgical Peek (`surgical_peek`)**:
//!    - Only when explicitly called for `target: RawNodeKey`, fetches the deferred asset
//!      (if `is_skipped_asset == true`), runs WebRender's software/offscreen display-list
//!      rasterizer clipped strictly to the target node's bounding rect, and returns PNG bytes.
//! 4. **Actions (`execute`)**:
//!    - Dispatches synthetic DOM pointer/keyboard/input/scroll events directly into Servo's
//!      `ScriptThread` / `Constellation` without synthesizing OS mouse events.

use backend_trait::{
    BackendError, EngineBackend, EngineCommand, LeanLoaderPolicy, PeekResult, RawLayoutFrame,
    RawNodeKey,
};
use semantic_ir::LoadingMode;

#[derive(Debug, Clone)]
pub struct ServoBackendConfig {
    pub viewport_width_px: f32,
    pub viewport_height_px: f32,
    pub lean_loader: LeanLoaderPolicy,
    pub profile_dir: Option<String>,
    /// Skip WebRender GPU frame presentation unless `takeover_active` or `surgical_peek` is invoked.
    pub paint_free: bool,
}

impl Default for ServoBackendConfig {
    fn default() -> Self {
        Self {
            viewport_width_px: 1280.0,
            viewport_height_px: 800.0,
            lean_loader: LeanLoaderPolicy::default(),
            profile_dir: None,
            paint_free: true,
        }
    }
}

/// Phase 2 paint-free Servo embedder implementing `EngineBackend`.
pub struct ServoBackend {
    config: ServoBackendConfig,
    current_url: String,
    loading_mode: LoadingMode,
    takeover_active: bool,
}

impl ServoBackend {
    /// Construct a Servo backend. In Phase 1 (without `--features servo-native`), returns
    /// `BackendError::Unavailable` with explicit build instructions so callers never get
    /// silently faked Servo behavior.
    pub fn try_new(config: ServoBackendConfig) -> Result<Self, BackendError> {
        #[cfg(not(feature = "servo-native"))]
        {
            let _ = config;
            Err(BackendError::Unavailable(
                "Servo native embedding is Phase 2: rebuild with `--features backend-servo/servo-native` linked to the paint-free Servo workspace; use `backend-harness` for Phase 1".into(),
            ))
        }
        #[cfg(feature = "servo-native")]
        {
            let loading_mode = config.lean_loader.default_mode;
            Ok(Self {
                config,
                current_url: "about:blank".into(),
                loading_mode,
                takeover_active: false,
            })
        }
    }

    pub fn config(&self) -> &ServoBackendConfig {
        &self.config
    }
}

impl EngineBackend for ServoBackend {
    fn backend_name(&self) -> &'static str {
        "servo-paint-free"
    }

    fn navigate(&mut self, url: &str) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(format!(
            "servo-native constellation not linked (navigate {url})"
        )))
    }

    fn load_html(&mut self, url: &str, _html: &str) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(format!(
            "servo-native constellation not linked (load_html {url})"
        )))
    }

    fn layout_frame(&mut self) -> Result<RawLayoutFrame, BackendError> {
        Err(BackendError::Unavailable(
            "servo-native layout_2020 bridge not linked".into(),
        ))
    }

    fn live_texts(&mut self, _boxes: &[RawNodeKey]) -> Result<Vec<String>, BackendError> {
        Err(BackendError::Unavailable(
            "servo-native layout_2020 bridge not linked".into(),
        ))
    }

    fn execute_if_same(
        &mut self,
        cmd: EngineCommand,
        _boxes: &[RawNodeKey],
        _texts: &[String],
    ) -> Result<bool, BackendError> {
        self.execute(cmd).map(|()| true)
    }

    fn execute(&mut self, _cmd: EngineCommand) -> Result<(), BackendError> {
        Err(BackendError::Unavailable(
            "servo-native script thread bridge not linked".into(),
        ))
    }

    fn surgical_peek(
        &mut self,
        _target: RawNodeKey,
        _max_dim_px: u32,
    ) -> Result<PeekResult, BackendError> {
        Err(BackendError::Unavailable(
            "servo-native offscreen surgical peek not linked".into(),
        ))
    }

    fn loading_mode(&self) -> LoadingMode {
        self.loading_mode
    }

    fn set_loading_mode(&mut self, mode: LoadingMode) {
        self.loading_mode = mode;
    }

    fn set_site_loading_mode(&mut self, host_or_url: &str, mode: LoadingMode) {
        self.config.lean_loader.set_site_mode(host_or_url, mode);
        if !self.takeover_active {
            let target_host = LeanLoaderPolicy::extract_host(host_or_url);
            let current_host = LeanLoaderPolicy::extract_host(&self.current_url);
            if !target_host.is_empty() && target_host == current_host {
                self.loading_mode = mode;
            }
        }
    }

    fn set_takeover_active(&mut self, active: bool) {
        self.takeover_active = active;
        if active {
            self.loading_mode = LoadingMode::Full;
        } else {
            self.loading_mode = self.config.lean_loader.mode_for_page_url(&self.current_url);
        }
    }

    fn is_takeover_active(&self) -> bool {
        self.takeover_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "servo-native"))]
    #[test]
    fn phase1_construction_returns_explicit_unavailable_error() {
        let res = ServoBackend::try_new(ServoBackendConfig::default());
        assert!(matches!(res, Err(BackendError::Unavailable(_))));
    }

    #[cfg(feature = "servo-native")]
    #[test]
    fn servo_native_persists_site_loading_mode_across_takeover_and_isolates_hosts() {
        let mut backend = ServoBackend::try_new(ServoBackendConfig::default()).unwrap();
        backend.current_url = "https://github.com/servo/servo".into();
        assert_eq!(backend.loading_mode(), LoadingMode::Lean);

        // Override for a different host (with trailing dot) must NOT flip github.com tab.
        backend.set_site_loading_mode("https://shop.example./cart", LoadingMode::Full);
        assert_eq!(backend.loading_mode(), LoadingMode::Lean);
        assert_eq!(
            backend
                .config()
                .lean_loader
                .mode_for_page_url("https://shop.example/cart"),
            LoadingMode::Full
        );

        // Switching to shop.example + takeover handback must restore Full (not revert to Lean).
        backend.current_url = "https://shop.example/cart".into();
        backend.set_takeover_active(true);
        assert_eq!(backend.loading_mode(), LoadingMode::Full);
        assert!(backend.is_takeover_active());

        backend.set_takeover_active(false);
        assert!(!backend.is_takeover_active());
        assert_eq!(backend.loading_mode(), LoadingMode::Full);

        // Switching override back to Lean updates matching active host immediately.
        backend.set_site_loading_mode("shop.example.", LoadingMode::Lean);
        assert_eq!(backend.loading_mode(), LoadingMode::Lean);
    }
}
