use semantic_ir::{LoadingMode, Rect, Rgba, ViewportMetrics};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

/// Persistent identity assigned by the layout engine backend to a DOM/layout node.
/// Survives relayouts so the semantic extractor can maintain stable `#id` handles.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
pub struct RawNodeKey(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    None,
    #[default]
    Block,
    Inline,
    InlineBlock,
    Flex,
    Grid,
    Table,
    TableRow,
    TableCell,
    ListItem,
    Contents,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    #[default]
    Visible,
    Hidden,
    Collapse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CssPosition {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputedStyleSummary {
    pub display: DisplayMode,
    pub visibility: Visibility,
    /// Own CSS opacity (`0.0..=1.0`); the semantic extractor multiplies through ancestors once.
    pub opacity: f32,
    pub font_size_px: f32,
    pub color: Rgba,
    /// Effective painted background behind this box (resolved through ancestors).
    pub background_color: Rgba,
    pub z_index: i32,
    pub creates_stacking_context: bool,
    /// Monotonic paint/stacking order from the layout engine: higher paints over lower.
    pub stacking_order: u32,
    /// True when this element or its backdrop paints an opaque cover over lower layers.
    pub is_opaque_backdrop: bool,
    pub overflow_hidden: bool,
    /// Per-axis overflow clipping flags (`overflow-x`/`overflow-y` hidden/clip/scroll/auto).
    #[serde(default)]
    pub clips_x: bool,
    #[serde(default)]
    pub clips_y: bool,
    /// True when clipped to zero area via `clip: rect(0,0,0,0)` or `clip-path: inset(50%)`/`circle(0px)`.
    #[serde(default)]
    pub clipped_zero: bool,
    pub pointer_events_none: bool,
    pub cursor_pointer: bool,
    pub position_fixed_or_sticky: bool,
    #[serde(default)]
    pub position: CssPosition,
    /// True for elements promoted to the browser top layer (e.g. `dialog.showModal()`).
    #[serde(default)]
    pub is_top_layer: bool,
}

impl Default for ComputedStyleSummary {
    fn default() -> Self {
        Self {
            display: DisplayMode::Block,
            visibility: Visibility::Visible,
            opacity: 1.0,
            font_size_px: 16.0,
            color: Rgba::BLACK,
            background_color: Rgba::WHITE,
            z_index: 0,
            creates_stacking_context: false,
            stacking_order: 0,
            is_opaque_backdrop: false,
            overflow_hidden: false,
            clips_x: false,
            clips_y: false,
            clipped_zero: false,
            pointer_events_none: false,
            cursor_pointer: false,
            position_fixed_or_sticky: false,
            position: CssPosition::Static,
            is_top_layer: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InteractivitySignals {
    pub is_focusable: bool,
    pub is_focused: bool,
    pub has_click_listener: bool,
    /// True when the element itself has a direct DOM click handler (`DOMSnapshot.nodes.isClickable`
    /// or inline `onclick`), distinct from inherited CSS `cursor: pointer`.
    #[serde(default)]
    pub has_dom_click_listener: bool,
    pub has_input_listener: bool,
    pub disabled: bool,
    pub readonly: bool,
    pub required: bool,
    pub checked: Option<bool>,
    pub selected: bool,
    pub scrollable_x: bool,
    pub scrollable_y: bool,
}

/// A single post-Stylo, post-Layout box emitted by `EngineBackend` before GPU rasterization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawLayoutBox {
    pub key: RawNodeKey,
    /// Index of parent box inside `RawLayoutFrame::boxes`.
    pub parent: Option<usize>,
    /// Lowercase HTML tag name (e.g., `"div"`, `"button"`, `"nav"`, `"img"`, `"#text"`).
    pub tag: String,
    pub role_attr: Option<String>,
    pub aria_label: Option<String>,
    pub ax_name: Option<String>,
    pub aria_labelledby: Option<String>,
    /// Space-separated element IDs from `aria-controls` / `aria-owns`.
    #[serde(default)]
    pub aria_controls: Option<String>,
    pub aria_hidden: bool,
    pub aria_modal: bool,
    pub aria_expanded: Option<bool>,
    pub aria_checked: Option<bool>,
    pub aria_disabled: bool,
    pub input_type: Option<String>,
    pub id_attr: Option<String>,
    pub name_attr: Option<String>,
    pub for_attr: Option<String>,
    pub form_attr: Option<String>,
    pub classes: Vec<String>,
    /// Direct text content belonging to this node.
    pub text: String,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub href: Option<String>,
    pub src: Option<String>,
    #[serde(default)]
    pub srcset: Option<String>,
    pub alt: Option<String>,
    pub title_attr: Option<String>,
    pub select_options: Vec<String>,
    pub select_option_values: Vec<String>,
    #[serde(default)]
    pub select_option_disabled: Vec<bool>,
    /// Exact CSS pixel box in viewport coordinates (`y` already offset by `scroll_y_px`).
    pub rect: Rect,
    /// Effective clipping rectangle inherited from `overflow: hidden/scroll/clip` ancestors.
    pub clip_rect: Option<Rect>,
    pub style: ComputedStyleSummary,
    pub interactivity: InteractivitySignals,
    pub frame_origin: Option<String>,
    /// Shadow root scope id (`0` = light DOM of the enclosing document; `> 0` = distinct ShadowRoot).
    #[serde(default)]
    pub shadow_scope: u32,
    /// True when the Smart Lean Loader skipped fetching the media/image bytes.
    pub is_skipped_asset: bool,
}

impl Default for RawLayoutBox {
    fn default() -> Self {
        Self {
            key: RawNodeKey(0),
            parent: None,
            tag: "div".to_string(),
            role_attr: None,
            aria_label: None,
            ax_name: None,
            aria_labelledby: None,
            aria_controls: None,
            aria_hidden: false,
            aria_modal: false,
            aria_expanded: None,
            aria_checked: None,
            aria_disabled: false,
            input_type: None,
            id_attr: None,
            name_attr: None,
            for_attr: None,
            form_attr: None,
            classes: Vec::new(),
            text: String::new(),
            value: None,
            placeholder: None,
            href: None,
            src: None,
            srcset: None,
            alt: None,
            title_attr: None,
            select_options: Vec::new(),
            select_option_values: Vec::new(),
            select_option_disabled: Vec::new(),
            rect: Rect::default(),
            clip_rect: None,
            style: ComputedStyleSummary::default(),
            interactivity: InteractivitySignals::default(),
            frame_origin: None,
            shadow_scope: 0,
            is_skipped_asset: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LeanNetworkStats {
    pub requests_allowed: u32,
    pub trackers_blocked: u32,
    pub media_skipped: u32,
    pub images_deferred: u32,
    pub estimated_bytes_saved: u64,
}

/// Complete paint-free layout snapshot produced by `EngineBackend::layout_frame`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawLayoutFrame {
    pub url: String,
    pub title: String,
    pub origin: String,
    pub viewport: ViewportMetrics,
    pub loading_mode: LoadingMode,
    pub boxes: Vec<RawLayoutBox>,
    pub network_stats: LeanNetworkStats,
    pub pending_mutations: u32,
    pub active_animations: u32,
    pub last_mutation_ms: u64,
    /// Document identity that changes on top-level navigation / reload, used to invalidate stale `#id` handles.
    #[serde(default)]
    pub document_id: Option<String>,
}

/// Resource classification for the Smart Lean Loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Document,
    Stylesheet,
    Script,
    XhrFetch,
    Image,
    Video,
    Audio,
    Font,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDecision {
    Allow,
    /// Skip download by default; reserve box dimensions and allow lazy fetch on `peek(#id)`.
    DeferForPeek,
    /// Block tracker/ad/video completely under `LoadingMode::Lean`.
    Block,
}

/// Shared Smart Lean Loader rules with per-site fallback overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeanLoaderPolicy {
    pub default_mode: LoadingMode,
    /// Per-host override (`host -> LoadingMode::Full | LoadingMode::Lean`).
    pub site_overrides: HashMap<String, LoadingMode>,
    pub blocked_tracker_domains: Vec<String>,
}

impl Default for LeanLoaderPolicy {
    fn default() -> Self {
        Self {
            default_mode: LoadingMode::Lean,
            site_overrides: HashMap::new(),
            blocked_tracker_domains: vec![
                "doubleclick.net".into(),
                "googlesyndication.com".into(),
                "google-analytics.com".into(),
                "googletagmanager.com".into(),
                "facebook.net".into(),
                "adservice.google.com".into(),
                "segment.io".into(),
                "hotjar.com".into(),
                "mixpanel.com".into(),
                "clarity.ms".into(),
            ],
        }
    }
}

impl LeanLoaderPolicy {
    pub fn normalize_host(host: &str) -> String {
        host.trim()
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase()
    }

    pub fn extract_host(host_or_url: &str) -> String {
        let trimmed = host_or_url.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return String::new();
        }
        if trimmed.contains("://") {
            return url::Url::parse(trimmed)
                .ok()
                .and_then(|parsed| parsed.host_str().map(Self::normalize_host))
                .unwrap_or_default();
        }
        if let Ok(parsed) = url::Url::parse(trimmed) {
            if let Some(host) = parsed.host_str() {
                return Self::normalize_host(host);
            }
            if matches!(
                parsed.scheme(),
                "about" | "data" | "javascript" | "file" | "blob" | "mailto" | "tel" | "urn"
            ) {
                return String::new();
            }
        }
        url::Url::parse(&format!("https://{trimmed}"))
            .ok()
            .and_then(|parsed| parsed.host_str().map(Self::normalize_host))
            .unwrap_or_default()
    }

    pub fn has_site_override(&self, page_url: &str) -> bool {
        let host = Self::extract_host(page_url);
        !host.is_empty() && self.site_overrides.contains_key(&host)
    }

    pub fn mode_for_page_url(&self, page_url: &str) -> LoadingMode {
        let host = Self::extract_host(page_url);
        if !host.is_empty() {
            if let Some(mode) = self.site_overrides.get(&host) {
                return *mode;
            }
        }
        self.default_mode
    }

    pub fn set_site_mode(&mut self, host_or_url: &str, mode: LoadingMode) {
        let host = Self::extract_host(host_or_url);
        if !host.is_empty() {
            self.site_overrides.insert(host, mode);
        }
    }

    pub fn is_tracker_url(&self, resource_url: &str) -> bool {
        let trimmed = resource_url.trim();
        let normalized = if trimmed.starts_with("//") {
            format!("https:{trimmed}")
        } else {
            trimmed.to_string()
        };
        let Ok(parsed) = url::Url::parse(&normalized) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let h = Self::normalize_host(host);
        if h.is_empty() {
            return false;
        }
        self.blocked_tracker_domains.iter().any(|d| {
            let norm = Self::normalize_host(d);
            !norm.is_empty() && (h == norm || h.ends_with(&format!(".{norm}")))
        })
    }

    pub fn decide(
        &self,
        page_mode: LoadingMode,
        resource_url: &str,
        kind: ResourceKind,
    ) -> ResourceDecision {
        if page_mode == LoadingMode::Full {
            return ResourceDecision::Allow;
        }
        if self.is_tracker_url(resource_url) {
            return ResourceDecision::Block;
        }
        match kind {
            ResourceKind::Document
            | ResourceKind::Stylesheet
            | ResourceKind::Script
            | ResourceKind::XhrFetch => ResourceDecision::Allow,
            ResourceKind::Image => ResourceDecision::DeferForPeek,
            ResourceKind::Video | ResourceKind::Audio | ResourceKind::Font => {
                ResourceDecision::Block
            }
            ResourceKind::Other => ResourceDecision::Allow,
        }
    }
}

/// Engine-level command dispatched after policy + safety validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum EngineCommand {
    Navigate {
        url: String,
    },
    Click {
        target: RawNodeKey,
    },
    /// Raw viewport coordinate click fallback (e.g. `<canvas>`).
    ClickAt {
        x_px: f32,
        y_px: f32,
    },
    Fill {
        target: RawNodeKey,
        value: String,
        #[serde(default)]
        redact: bool,
    },
    Select {
        target: RawNodeKey,
        value: String,
    },
    Check {
        target: RawNodeKey,
        checked: bool,
    },
    KeyPress {
        target: Option<RawNodeKey>,
        key: String,
    },
    Scroll {
        target: Option<RawNodeKey>,
        dx_px: f32,
        dy_px: f32,
    },
    Focus {
        target: RawNodeKey,
    },
    /// Brings an area into view. Its position is relative to `target`.
    ScrollIntoView {
        target: RawNodeKey,
        area: Rect,
    },
    SetViewport {
        width_px: f32,
        height_px: f32,
    },
    SetLoadingMode {
        mode: LoadingMode,
    },
}

/// An `alert`, `confirm` or `prompt` of the page. The engine answers at once, because the page
/// stands still until then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDialog {
    pub kind: String,
    pub message: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeekResult {
    pub target: RawNodeKey,
    pub width_px: u32,
    pub height_px: u32,
    pub mime_type: String,
    pub png_bytes: Vec<u8>,
    pub fetched_lazy_asset: bool,
}

/// Live visual frame streamed during interactive Human Takeover (`/takeover/{token}/ws`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverFrame {
    pub data_base64: String,
    pub mime_type: String,
    pub width_px: u32,
    pub height_px: u32,
    pub timestamp_ms: u64,
}

/// Interactive human input forwarded from `/takeover/{token}/ws` into the live browser tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TakeoverInputEvent {
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseDown {
        x: f32,
        y: f32,
        #[serde(default = "default_mouse_button")]
        button: String,
        #[serde(default = "default_click_count")]
        click_count: u32,
    },
    MouseUp {
        x: f32,
        y: f32,
        #[serde(default = "default_mouse_button")]
        button: String,
        #[serde(default = "default_click_count")]
        click_count: u32,
    },
    Wheel {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },
    KeyDown {
        key: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        modifiers: u32,
    },
    KeyUp {
        key: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        modifiers: u32,
    },
    InsertText {
        text: String,
    },
    Navigate {
        url: String,
    },
    GoBack,
    Reload,
}

fn default_mouse_button() -> String {
    "left".to_string()
}

fn default_click_count() -> u32 {
    1
}

/// Thread-safe interactive streaming handle exposed by backends supporting live visual takeover.
pub trait TakeoverBridge: Send + Sync {
    fn subscribe_frames(&self) -> tokio::sync::broadcast::Receiver<TakeoverFrame>;
    fn latest_frame(&self) -> Option<TakeoverFrame>;
    fn send_input(&self, event: TakeoverInputEvent) -> Result<(), BackendError>;
    fn viewport_size(&self) -> (u32, u32);
    /// Ref-counted screencast viewer registration (starts screencast on 0 -> 1).
    fn acquire_screencast_viewer(&self) {}
    /// Ref-counted screencast viewer release (stops screencast on 1 -> 0).
    fn release_screencast_viewer(&self) {}
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("target node key {0:?} not found in active document")]
    NodeNotFound(RawNodeKey),
    #[error("navigation failed for `{url}`: {reason}")]
    NavigationFailed { url: String, reason: String },
    #[error("invalid action on node {key:?}: {reason}")]
    InvalidAction { key: RawNodeKey, reason: String },
    #[error("surgical peek failed: {0}")]
    PeekFailed(String),
    #[error("backend unavailable: {0}")]
    Unavailable(String),
}

/// Thread-safe callback used to validate navigation URLs at the network layer (CDP `Fetch`).
pub type UrlGuard = std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Clean swap boundary between Phase 1 (`backend-harness`) and Phase 2 (`backend-servo`).
///
/// Downstream crates (`extractor`, `diff-engine`, `shorthand`, `action-policy`, `daemon`)
/// depend strictly on this trait so Servo drops directly underneath without discarding code.
pub trait EngineBackend: Send {
    fn backend_name(&self) -> &'static str;

    fn navigate(&mut self, url: &str) -> Result<(), BackendError>;

    /// Load an inline HTML document directly (useful for fixtures, benchmarks, and tests).
    fn load_html(&mut self, url: &str, html: &str) -> Result<(), BackendError>;

    /// Compute/fetch the current paint-free layout box tree.
    fn layout_frame(&mut self) -> Result<RawLayoutFrame, BackendError>;

    /// Execute an engine-level DOM/input command.
    fn execute(&mut self, cmd: EngineCommand) -> Result<(), BackendError>;

    /// Text and accessible names inside each of `boxes`, read from the page as it is now.
    fn live_texts(&mut self, boxes: &[RawNodeKey]) -> Result<Vec<String>, BackendError>;

    /// Runs `cmd` if `boxes` still read as `texts` and, for a click, if it would land on its
    /// target. Checks as late as possible. Returns whether it ran.
    fn execute_if_same(
        &mut self,
        cmd: EngineCommand,
        boxes: &[RawNodeKey],
        texts: &[String],
    ) -> Result<bool, BackendError>;

    /// Accepts the next dialog of the page if it says `text`, and forgets earlier dialogs. Every
    /// other dialog is refused.
    fn expect_dialog(&mut self, _text: Option<&str>) {}

    /// Another one after every load of the page, or `None` if the backend cannot tell.
    fn document_id(&self) -> Option<String> {
        None
    }

    /// The first refused dialog since `expect_dialog`, or else the last accepted one.
    fn take_dialog(&mut self) -> Option<PageDialog> {
        None
    }

    /// Lazily fetch (if skipped) and rasterize only the cropped bounding box of `target`.
    fn surgical_peek(
        &mut self,
        target: RawNodeKey,
        max_dim_px: u32,
    ) -> Result<PeekResult, BackendError>;

    fn loading_mode(&self) -> LoadingMode;

    fn set_loading_mode(&mut self, mode: LoadingMode);

    /// Record a per-site loading mode override in the backend's `LeanLoaderPolicy` and
    /// immediately apply it if the currently loaded document matches the overridden host
    /// (unless Live Takeover is currently forcing `LoadingMode::Full`).
    fn set_site_loading_mode(&mut self, host_or_url: &str, mode: LoadingMode);

    /// Toggle human Live Takeover mode (switches to full loading + live visual rendering).
    fn set_takeover_active(&mut self, active: bool);

    fn is_takeover_active(&self) -> bool;

    /// Install a network-layer URL guard checked on `Document` navigations/redirects.
    fn set_url_guard(&mut self, _guard: Option<UrlGuard>) {}

    /// True when the current document was injected via `load_html` with a logical URL override.
    fn is_inline_html(&self) -> bool {
        false
    }

    /// Optional HTML representation for human Live Takeover preview / debugging.
    fn current_html(&self) -> Option<String> {
        None
    }

    /// Optional live interactive screencast + input bridge when Live Takeover is active.
    fn takeover_bridge(&self) -> Option<std::sync::Arc<dyn TakeoverBridge>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lean_loader_blocks_trackers_defers_images_and_respects_site_override() {
        let mut policy = LeanLoaderPolicy::default();
        assert_eq!(
            policy.decide(
                LoadingMode::Lean,
                "https://www.google-analytics.com/g/collect",
                ResourceKind::Script
            ),
            ResourceDecision::Block
        );
        assert_eq!(
            policy.decide(
                LoadingMode::Lean,
                "https://cdn.shop.example/grinder.jpg",
                ResourceKind::Image
            ),
            ResourceDecision::DeferForPeek
        );
        assert_eq!(
            policy.decide(
                LoadingMode::Lean,
                "https://shop.example/app.js",
                ResourceKind::Script
            ),
            ResourceDecision::Allow
        );

        assert_eq!(
            policy.decide(
                LoadingMode::Lean,
                "https://www.google-analytics.com./g/collect",
                ResourceKind::Script
            ),
            ResourceDecision::Block
        );
        policy.set_site_mode("https://finicky.bank.example/login", LoadingMode::Full);
        let mode = policy.mode_for_page_url("https://finicky.bank.example./dashboard");
        assert_eq!(mode, LoadingMode::Full);
        assert_eq!(
            policy.decide(
                mode,
                "https://cdn.bank.example/captcha.png",
                ResourceKind::Image
            ),
            ResourceDecision::Allow
        );

        // Edge cases for host extraction: valid hosts, ports, IPv6, trailing dots vs invalid inputs.
        assert_eq!(
            LeanLoaderPolicy::extract_host("Shop.Example.:8443"),
            "shop.example"
        );
        assert_eq!(LeanLoaderPolicy::extract_host("[::1]:8080"), "[::1]");
        assert_eq!(LeanLoaderPolicy::extract_host("https://"), "");
        assert_eq!(LeanLoaderPolicy::extract_host("foo://"), "");
        assert_eq!(LeanLoaderPolicy::extract_host("bad host name"), "");
        assert_eq!(LeanLoaderPolicy::extract_host("..."), "");
        assert_eq!(LeanLoaderPolicy::extract_host("about:blank"), "");
        assert_eq!(LeanLoaderPolicy::extract_host("data:text/html,hi"), "");
        assert_eq!(
            LeanLoaderPolicy::extract_host("mailto:test@example.com"),
            ""
        );
    }
}
