use backend_trait::{LeanLoaderPolicy, LeanNetworkStats, ResourceDecision, ResourceKind, UrlGuard};
use semantic_ir::LoadingMode;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
pub struct LeanFetchState {
    pub policy: LeanLoaderPolicy,
    pub page_mode: LoadingMode,
    pub peek_allowlist: HashSet<String>,
    /// Tracks redirect targets for allowlisted peek URLs (`original_url -> redirected_url`).
    pub peek_redirect_map: HashMap<String, String>,
    pub deferred_image_urls: HashSet<String>,
    pub stats: LeanNetworkStats,
    pub url_guard: Option<UrlGuard>,
    pub last_blocked_document: Option<(String, String)>,
}

impl std::fmt::Debug for LeanFetchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeanFetchState")
            .field("policy", &self.policy)
            .field("page_mode", &self.page_mode)
            .field("peek_allowlist", &self.peek_allowlist)
            .field("deferred_image_urls", &self.deferred_image_urls)
            .field("stats", &self.stats)
            .field("url_guard", &self.url_guard.is_some())
            .field("last_blocked_document", &self.last_blocked_document)
            .finish()
    }
}

impl LeanFetchState {
    pub fn new(policy: LeanLoaderPolicy) -> Self {
        let page_mode = policy.default_mode;
        Self {
            policy,
            page_mode,
            peek_allowlist: HashSet::new(),
            peek_redirect_map: HashMap::new(),
            deferred_image_urls: HashSet::new(),
            stats: LeanNetworkStats::default(),
            url_guard: None,
            last_blocked_document: None,
        }
    }

    pub fn reset_for_navigation(&mut self, url: &str, takeover_active: bool) {
        self.stats = LeanNetworkStats::default();
        self.deferred_image_urls.clear();
        self.peek_allowlist.clear();
        self.peek_redirect_map.clear();
        self.last_blocked_document = None;
        self.page_mode = if takeover_active {
            LoadingMode::Full
        } else {
            self.policy.mode_for_page_url(url)
        };
    }

    /// Evaluates a CDP `Fetch.requestPaused` event and returns `true` if the request should
    /// continue, or `false` if it should be aborted with `BlockedByClient`.
    pub fn should_continue(&mut self, resource_type: &str, url: &str, is_main_frame: bool) -> bool {
        // Always enforce network-layer URL guard on Document navigations/redirects, even in Full/takeover mode.
        if resource_type == "Document"
            && !url.starts_with("data:")
            && !url.starts_with("blob:")
            && url != "about:blank"
        {
            if let Some(ref guard) = self.url_guard {
                if let Err(reason) = guard(url) {
                    // Only surface main-frame document denials as navigation failures so a blocked
                    // third-party <iframe> does not abort an allowed top-level page load.
                    if is_main_frame {
                        self.last_blocked_document = Some((url.to_string(), reason));
                    }
                    return false;
                }
            }
        }
        if self.page_mode == LoadingMode::Full {
            self.stats.requests_allowed = self.stats.requests_allowed.saturating_add(1);
            return true;
        }
        // Never block data: or blob: URIs (inline SVGs, local canvas blobs, etc.).
        if url.starts_with("data:") || url.starts_with("blob:") {
            self.stats.requests_allowed = self.stats.requests_allowed.saturating_add(1);
            return true;
        }
        // Surgical peek temporary allowlist overrides image deferral for that specific URL.
        if self.peek_allowlist.contains(url) {
            self.stats.requests_allowed = self.stats.requests_allowed.saturating_add(1);
            return true;
        }

        let kind = map_cdp_resource_type(resource_type);
        match self.policy.decide(self.page_mode, url, kind) {
            ResourceDecision::Allow => {
                self.stats.requests_allowed = self.stats.requests_allowed.saturating_add(1);
                true
            }
            ResourceDecision::DeferForPeek => {
                self.stats.images_deferred = self.stats.images_deferred.saturating_add(1);
                self.stats.estimated_bytes_saved =
                    self.stats.estimated_bytes_saved.saturating_add(120_000);
                if self.deferred_image_urls.len() < 4096 {
                    self.deferred_image_urls.insert(url.to_string());
                }
                false
            }
            ResourceDecision::Block => {
                if self.policy.is_tracker_url(url) {
                    self.stats.trackers_blocked = self.stats.trackers_blocked.saturating_add(1);
                    self.stats.estimated_bytes_saved =
                        self.stats.estimated_bytes_saved.saturating_add(35_000);
                } else {
                    self.stats.media_skipped = self.stats.media_skipped.saturating_add(1);
                    let est = match kind {
                        ResourceKind::Font => 85_000,
                        _ => 450_000,
                    };
                    self.stats.estimated_bytes_saved =
                        self.stats.estimated_bytes_saved.saturating_add(est);
                }
                false
            }
        }
    }
}

pub fn map_cdp_resource_type(resource_type: &str) -> ResourceKind {
    match resource_type {
        "Document" => ResourceKind::Document,
        "Stylesheet" => ResourceKind::Stylesheet,
        "Script" => ResourceKind::Script,
        "XHR" | "Fetch" | "EventSource" | "WebSocket" => ResourceKind::XhrFetch,
        "Image" => ResourceKind::Image,
        "Media" => ResourceKind::Video,
        "Font" => ResourceKind::Font,
        _ => ResourceKind::Other,
    }
}

/// Builds targeted CDP `Fetch.enable` request patterns so site HTML/CSS/JS/XHR requests
/// bypass interception completely (zero latency overhead) while Images, Media, Fonts, and
/// known tracker domains are intercepted and aborted at the network layer.
pub fn build_fetch_patterns(
    policy: &LeanLoaderPolicy,
    lean_enabled: bool,
    url_guard_active: bool,
) -> Vec<Value> {
    let mut patterns = Vec::new();
    if url_guard_active {
        patterns.push(json!({
            "urlPattern": "*",
            "resourceType": "Document",
            "requestStage": "Request"
        }));
    }
    if !lean_enabled {
        return patterns;
    }
    patterns.extend([
        json!({ "urlPattern": "*", "resourceType": "Image", "requestStage": "Request" }),
        json!({ "urlPattern": "*", "resourceType": "Media", "requestStage": "Request" }),
        json!({ "urlPattern": "*", "resourceType": "Font", "requestStage": "Request" }),
    ]);
    for domain in &policy.blocked_tracker_domains {
        let norm = LeanLoaderPolicy::normalize_host(domain);
        if norm.is_empty() {
            continue;
        }
        // Broad patterns cover subdomains, userinfo (`x@host`), explicit ports (`:443`), and
        // trailing-dot FQDNs (`host.`); `should_continue` applies exact host matching.
        patterns.push(json!({
            "urlPattern": format!("*://*{norm}/*"),
            "requestStage": "Request"
        }));
        patterns.push(json!({
            "urlPattern": format!("*://*{norm}:*/*"),
            "requestStage": "Request"
        }));
        patterns.push(json!({
            "urlPattern": format!("*://*{norm}.*/*"),
            "requestStage": "Request"
        }));
    }
    patterns
}
