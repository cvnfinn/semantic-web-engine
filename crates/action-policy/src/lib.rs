use backend_trait::{BackendError, EngineBackend, EngineCommand, RawLayoutFrame, RawNodeKey};
use diff_engine::SettleDiffEngine;
use extractor::{page_texts, row_text, SemanticExtractor, MAX_CANDIDATES};
pub use extractor::{Target, TargetRole};
use semantic_ir::{
    BatchSummary, InputKind, Rect, SemanticDiff, SemanticFrame, SemanticNode, SemanticRole,
};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::iter::successors;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

/// High-level semantic agent action (addressed by node ID or by label, with a coordinate fallback
/// for `<canvas>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", remote = "Self")]
pub enum ActionOp {
    Click {
        id: u32,
    },
    /// Coordinate fallback in 0–100 viewport grid percentages (for `<canvas>` / maps).
    ClickAt {
        x_pct: f32,
        y_pct: f32,
    },
    Fill {
        id: u32,
        value: String,
    },
    Select {
        id: u32,
        value: String,
    },
    Check {
        id: u32,
        checked: bool,
    },
    KeyPress {
        id: Option<u32>,
        key: String,
    },
    Scroll {
        id: Option<u32>,
        #[serde(default)]
        dx_px: f32,
        #[serde(default)]
        dy_px: f32,
    },
    Navigate {
        url: String,
    },
    /// Fills in every field, or none if one of them does not fit exactly one control. Submits
    /// nothing.
    FillForm {
        fields: Vec<FormField>,
        /// Heading of the part of the page that the fields are in.
        under: Option<String>,
    },
    /// `op` on the control that `target` names. The `id` inside `op` is not used.
    #[serde(skip)]
    At {
        target: Target,
        op: Box<ActionOp>,
    },
    /// `op`, during which the page asks `dialog` and gets a yes.
    #[serde(skip)]
    Answering {
        dialog: String,
        op: Box<ActionOp>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormField {
    pub label: String,
    /// For a text field or a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// For a checkbox, radio button or switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
}

/// Keys that go by a name. Any other key goes by its character.
const KEYS: &str = "Enter, Tab, Escape, Backspace, Delete, Insert, Space, ArrowUp, ArrowDown, \
    ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, \
    F11, F12, Return, Esc, Up, Down, Left, Right";

impl ActionOp {
    fn id(&self) -> Option<u32> {
        match self {
            Self::Click { id }
            | Self::Fill { id, .. }
            | Self::Select { id, .. }
            | Self::Check { id, .. } => Some(*id),
            Self::KeyPress { id, .. } | Self::Scroll { id, .. } => *id,
            Self::ClickAt { .. }
            | Self::Navigate { .. }
            | Self::FillForm { .. }
            | Self::At { .. }
            | Self::Answering { .. } => None,
        }
    }

    fn id_mut(&mut self) -> Option<&mut u32> {
        match self {
            Self::Click { id }
            | Self::Fill { id, .. }
            | Self::Select { id, .. }
            | Self::Check { id, .. } => Some(id),
            Self::KeyPress { id, .. } | Self::Scroll { id, .. } => Some(id.get_or_insert(0)),
            Self::ClickAt { .. }
            | Self::Navigate { .. }
            | Self::FillForm { .. }
            | Self::At { .. }
            | Self::Answering { .. } => None,
        }
    }
}

/// Reads `{"op": "click", "id": 3}` or `{"op": "click", "target": {"role": .., "label": ..}}`.
impl<'de> Deserialize<'de> for ActionOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = serde_json::Map::deserialize(deserializer)?;
        // Some clients send every field, with null for the ones they do not use.
        fields.retain(|_, value| !value.is_null());
        let form = fields.get("op").is_some_and(|op| op == "fill_form");
        for field in ["role", "label", "row", "under"] {
            if fields.contains_key(field) && !(form && field == "under") {
                return Err(D::Error::custom(format!(
                    "put `{field}` inside `target` and leave out `id`"
                )));
            }
        }
        if let Some(dialog) = fields.remove("dialog") {
            return Ok(Self::Answering {
                dialog: serde_json::from_value(dialog).map_err(D::Error::custom)?,
                op: serde_json::from_value(fields.into()).map_err(D::Error::custom)?,
            });
        }
        let mut target = fields.remove("target");
        if let Some(target) = target.as_mut().and_then(|t| t.as_object_mut()) {
            target.retain(|_, value| !value.is_null());
        }
        if target.is_some() && fields.insert("id".into(), 0.into()).is_some() {
            return Err(D::Error::custom("give `id` or `target`, not both"));
        }
        if form && fields.contains_key("id") {
            return Err(D::Error::custom("fill_form names its controls in `fields`"));
        }
        let mut op =
            Self::deserialize(serde_json::Value::Object(fields)).map_err(D::Error::custom)?;
        if let Self::KeyPress { key, .. } = &op {
            let is_character = key.chars().count() == 1 && !key.contains(char::is_control);
            if !is_character && !KEYS.split(", ").any(|name| name == key) {
                return Err(D::Error::custom(format!(
                    "unknown key `{key}`, use one character or one of {KEYS}"
                )));
            }
        }
        if let Self::FillForm { fields, .. } = &op {
            let one = |f: &FormField| f.value.is_some() != f.checked.is_some();
            if fields.is_empty() || !fields.iter().all(one) {
                return Err(D::Error::custom(
                    "fill_form needs `fields`, each with `value` or `checked`",
                ));
            }
        }
        let Some(target) = target else {
            return Ok(op);
        };
        if op.id_mut().is_none() {
            return Err(D::Error::custom("this op takes no target"));
        }
        Ok(Self::At {
            target: serde_json::from_value(target).map_err(D::Error::custom)?,
            op: Box::new(op),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskCategory {
    Payment,
    Deletion,
    Authentication,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub token: String,
    pub category: RiskCategory,
    pub action_summary: String,
    pub url: String,
}

/// Opt-in policy layer for domain restrictions and human approval on risky actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyPolicy {
    /// If non-empty, only hosts matching these domains (exact or subdomain) are permitted.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Hosts matching these domains are always denied.
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    /// Opt-in SSRF guard: blocks loopback, RFC1918 private networks, link-local / cloud metadata
    /// (`169.254.169.254`), and IPv6 ULA/link-local addresses.
    #[serde(default)]
    pub block_private_networks: bool,
    #[serde(default)]
    pub require_approval_for_payments: bool,
    #[serde(default)]
    pub require_approval_for_deletions: bool,
    #[serde(default)]
    pub require_approval_for_logins: bool,
    /// Abort batch step if target jumped by more than this fraction of viewport size mid-batch.
    #[serde(default = "default_shift_fraction")]
    pub max_layout_shift_fraction: f32,
    #[serde(skip)]
    pub pending_approvals: HashMap<String, PendingApproval>,
    #[serde(skip)]
    pub approved_tokens: HashSet<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub pending_created: HashMap<String, Instant>,
}

const APPROVAL_TTL: Duration = Duration::from_secs(300);

fn default_shift_fraction() -> f32 {
    0.25
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            block_private_networks: false,
            require_approval_for_payments: false,
            require_approval_for_deletions: false,
            require_approval_for_logins: false,
            max_layout_shift_fraction: default_shift_fraction(),
            pending_approvals: HashMap::new(),
            approved_tokens: HashSet::new(),
            pending_created: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Deny(String),
    RequireApproval(PendingApproval),
}

impl SafetyPolicy {
    /// Returns true if a pending approval token has exceeded `APPROVAL_TTL`.
    pub fn is_pending_expired(&self, token: &str) -> bool {
        self.pending_created
            .get(token)
            .is_some_and(|created| created.elapsed() > APPROVAL_TTL)
    }

    /// Drops any pending or approved tokens that have exceeded `APPROVAL_TTL`.
    pub fn prune_expired_approvals(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .pending_created
            .iter()
            .filter(|(_, created)| now.saturating_duration_since(**created) > APPROVAL_TTL)
            .map(|(k, _)| k.clone())
            .collect();
        for tok in expired {
            self.pending_created.remove(&tok);
            self.pending_approvals.remove(&tok);
            self.approved_tokens.remove(&tok);
        }
    }

    /// Invalidates all pending and approved tokens after a mutating action alters page state.
    pub fn invalidate_approvals(&mut self) {
        self.pending_approvals.clear();
        self.approved_tokens.clear();
        self.pending_created.clear();
    }

    /// Marks a previously requested approval token as approved by a human operator.
    pub fn approve_token(&mut self, token: &str) -> bool {
        self.prune_expired_approvals();
        if self.pending_approvals.contains_key(token) {
            self.approved_tokens.insert(token.to_string());
            true
        } else {
            false
        }
    }

    /// Turns down a requested approval, also one that was approved and not used yet.
    pub fn deny_token(&mut self, token: &str) -> bool {
        self.approved_tokens.remove(token);
        self.pending_created.remove(token);
        self.pending_approvals.remove(token).is_some()
    }

    /// Of what an op presses without naming it, the control that needs an approval.
    fn gated<'a>(&self, pressed: &'a [SemanticNode]) -> Option<&'a SemanticNode> {
        let click = ActionOp::Click { id: 0 };
        let needs = |n: &&SemanticNode| self.classify_risk(&click, Some(n), None).is_some();
        pressed.iter().find(needs)
    }

    pub fn check_url(&self, raw_url: &str) -> Result<(), String> {
        let trimmed = raw_url.trim();
        let effective_url = resolve_fixture_canonical_url(trimmed).unwrap_or(trimmed);
        let Ok(parsed) = url::Url::parse(effective_url) else {
            return Err(format!("invalid URL: {raw_url}"));
        };
        let scheme = parsed.scheme();
        if scheme == "about" {
            if parsed.as_str() == "about:blank" {
                return Ok(());
            }
            return Err(format!(
                "URL scheme `about` only permits about:blank (got `{raw_url}`)"
            ));
        }
        if !matches!(scheme, "http" | "https" | "fixture") {
            return Err(format!(
                "URL scheme `{scheme}` is blocked by safety policy (only http, https, fixture, about:blank permitted)"
            ));
        }
        let host = parsed
            .host_str()
            .unwrap_or("")
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if matches!(scheme, "http" | "https") && host.is_empty() {
            return Err(format!("URL `{raw_url}` is missing a host"));
        }
        // An agent must not answer in place of a person. By path, because the server goes by more
        // than one name.
        let decoded = |part: &str| {
            let pair = format!("v={part}");
            let value = url::form_urlencoded::parse(pair.as_bytes()).next();
            value.map(|(_, v)| v.into_owned()).unwrap_or_default()
        };
        let parts: Vec<String> = parsed
            .path()
            .split('/')
            .map(decoded)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.windows(2).any(|p| {
            p[0].eq_ignore_ascii_case("takeover") && p[1].to_ascii_lowercase().starts_with("tk_")
        }) {
            return Err("the takeover page is for a person, give them its URL".into());
        }
        // Always block cloud metadata SSRF endpoints regardless of `block_private_networks`.
        if matches!(scheme, "http" | "https") && is_cloud_metadata_host(&host) {
            return Err(format!(
                "cloud metadata host `{host}` is blocked by safety policy"
            ));
        }
        if self.block_private_networks
            && matches!(scheme, "http" | "https")
            && is_private_host(&host)
        {
            return Err(format!(
                "host `{host}` is blocked by block_private_networks policy"
            ));
        }
        // Built-in local fixture scheme is permitted unless explicitly restricted by domain rules.
        if scheme == "fixture" && self.allowed_domains.is_empty() && self.blocked_domains.is_empty()
        {
            return Ok(());
        }
        if self
            .blocked_domains
            .iter()
            .any(|d| url_matches_rule(&parsed, d))
        {
            return Err(format!("domain `{host}` is blocked by safety policy"));
        }
        if !self.allowed_domains.is_empty()
            && !self
                .allowed_domains
                .iter()
                .any(|d| url_matches_rule(&parsed, d))
        {
            return Err(format!("domain `{host}` is not in allowed_domains policy"));
        }
        Ok(())
    }

    pub fn evaluate_action(
        &mut self,
        op: &ActionOp,
        target: Option<&SemanticNode>,
        current_url: &str,
        provided_approval_token: Option<&str>,
    ) -> PolicyDecision {
        let mut inner = op;
        let mut place = None;
        loop {
            match inner {
                ActionOp::Answering { op, .. } => inner = op,
                ActionOp::At { target, op } => {
                    place = Some(target);
                    inner = op;
                }
                _ => break,
            }
        }
        let op = inner;
        // 1. Check domain rules on navigation, current page, and cross-origin iframe target.
        match op {
            ActionOp::Navigate { url } => {
                if let Err(reason) = self.check_url(url) {
                    return PolicyDecision::Deny(reason);
                }
            }
            _ => {
                if !current_url.is_empty() {
                    if let Err(reason) = self.check_url(current_url) {
                        return PolicyDecision::Deny(reason);
                    }
                } else if !self.allowed_domains.is_empty() {
                    return PolicyDecision::Deny(
                        "current URL is empty while allowed_domains policy is active".into(),
                    );
                }
                if let Some(frame_origin) = target.and_then(|t| t.frame_origin.as_deref()) {
                    if !frame_origin.is_empty() {
                        if let Err(reason) = self.check_url(frame_origin) {
                            return PolicyDecision::Deny(format!(
                                "cross-origin iframe blocked: {reason}"
                            ));
                        }
                    }
                }
                if matches!(op, ActionOp::Click { .. }) {
                    if let Some(href) = target
                        .filter(|t| t.role == SemanticRole::Link)
                        .and_then(|t| t.href.as_deref())
                        .map(str::trim)
                        .filter(|h| !h.is_empty() && !h.starts_with('#'))
                    {
                        let resolved = url::Url::parse(current_url)
                            .ok()
                            .and_then(|base| base.join(href).ok())
                            .map(|u| u.to_string())
                            .unwrap_or_else(|| href.to_string());
                        if matches!(
                            url::Url::parse(&resolved)
                                .ok()
                                .map(|u| u.scheme().to_string())
                                .as_deref(),
                            Some("http" | "https" | "fixture" | "file" | "javascript" | "data")
                        ) {
                            // Allow `javascript:` void links on the same page; enforce domain rules on real navigations.
                            if !resolved.to_ascii_lowercase().starts_with("javascript:") {
                                if let Err(reason) = self.check_url(&resolved) {
                                    return PolicyDecision::Deny(format!(
                                        "link destination blocked: {reason}"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Check risky action approval gates.
        self.prune_expired_approvals();
        let risk = self.classify_risk(op, target, place);
        if let Some((category, summary)) = risk {
            // Approval token MUST be explicitly approved, unexpired, AND strictly bound to the exact
            // (category, url, action_summary) that the human authorized!
            if let Some(tok) = provided_approval_token {
                let bound_match = self.approved_tokens.contains(tok)
                    && self.pending_approvals.get(tok).is_some_and(|p| {
                        p.category == category
                            && p.url == current_url
                            && p.action_summary == summary
                    });
                if bound_match {
                    self.approved_tokens.remove(tok);
                    self.pending_approvals.remove(tok);
                    self.pending_created.remove(tok);
                    return PolicyDecision::Allow;
                }
            }
            // The same request again: a person should be asked once.
            let same = self.pending_approvals.values().find(|p| {
                p.category == category && p.url == current_url && p.action_summary == summary
            });
            if let Some(pending) = same {
                return PolicyDecision::RequireApproval(pending.clone());
            }
            // Cap both unapproved and approved token accumulation to prevent unbounded memory growth.
            if self.pending_approvals.len() >= 1024 {
                self.pending_approvals
                    .retain(|k, _| self.approved_tokens.contains(k));
                self.pending_created
                    .retain(|k, _| self.pending_approvals.contains_key(k));
            }
            if self.approved_tokens.len() >= 256 {
                let mut by_age: Vec<(String, Instant)> = self
                    .approved_tokens
                    .iter()
                    .map(|k| {
                        let ts = self
                            .pending_created
                            .get(k)
                            .copied()
                            .unwrap_or_else(Instant::now);
                        (k.clone(), ts)
                    })
                    .collect();
                by_age.sort_by_key(|(_, ts)| *ts);
                let drop_n = by_age.len().saturating_sub(255);
                for (old_k, _) in by_age.into_iter().take(drop_n) {
                    self.approved_tokens.remove(&old_k);
                    self.pending_approvals.remove(&old_k);
                    self.pending_created.remove(&old_k);
                }
            }
            let token = format!("apr_{}", Uuid::new_v4().simple());
            let pending = PendingApproval {
                token: token.clone(),
                category,
                action_summary: summary,
                url: current_url.to_string(),
            };
            self.pending_created.insert(token.clone(), Instant::now());
            self.pending_approvals.insert(token, pending.clone());
            return PolicyDecision::RequireApproval(pending);
        }

        PolicyDecision::Allow
    }

    fn classify_risk(
        &self,
        op: &ActionOp,
        target: Option<&SemanticNode>,
        place: Option<&Target>,
    ) -> Option<(RiskCategory, String)> {
        let node = target?;
        let label = &node.label;
        // An approval is for one record. A row or non-empty heading says which, and unlike the `#id`
        // it stays the same when the page redraws.
        let has_row = place
            .and_then(|p| p.row.as_ref())
            .filter(|row| !row.is_empty());
        let heading = place
            .and_then(|p| p.under.as_ref())
            .filter(|h| !h.is_empty());
        let mut name = match (has_row, heading) {
            (Some(row), _) => format!("{label:?} in row {row:?}"),
            (None, Some(_)) => format!("{label:?}"),
            (None, None) => format!("#{} \"{label}\"", node.handle.unwrap_or(0)),
        };
        if let Some(heading) = heading {
            name += &format!(" under {heading:?}");
        }
        let label_lower = node.label.to_ascii_lowercase();

        // Authentication risk: filling or typing into password fields, or clicking sign-in/login controls
        if self.require_approval_for_logins {
            if matches!(op, ActionOp::Fill { .. } | ActionOp::KeyPress { .. })
                && node.role == SemanticRole::Input(InputKind::Password)
            {
                return Some((
                    RiskCategory::Authentication,
                    format!("fill password input {name}"),
                ));
            }
            if matches!(op, ActionOp::Click { .. })
                && matches!(
                    node.role,
                    SemanticRole::Button | SemanticRole::Link | SemanticRole::MenuItem
                )
                && contains_any_phrase(
                    &label_lower,
                    &["sign in", "log in", "login", "authenticate"],
                )
            {
                return Some((
                    RiskCategory::Authentication,
                    format!("click authentication control {name}"),
                ));
            }
        }

        // Payment / checkout submission risk
        if self.require_approval_for_payments
            && matches!(op, ActionOp::Click { .. })
            && matches!(
                node.role,
                SemanticRole::Button | SemanticRole::Link | SemanticRole::MenuItem
            )
            && contains_any_phrase(
                &label_lower,
                &[
                    "pay",
                    "place order",
                    "complete purchase",
                    "buy now",
                    "confirm payment",
                    "continue to payment",
                    "checkout",
                    "subscribe",
                    "submit payment",
                    "charge",
                ],
            )
        {
            return Some((
                RiskCategory::Payment,
                format!("click payment control {name}"),
            ));
        }

        // Destructive deletion risk
        if self.require_approval_for_deletions
            && matches!(op, ActionOp::Click { .. })
            && matches!(
                node.role,
                SemanticRole::Button | SemanticRole::Link | SemanticRole::MenuItem
            )
            && contains_any_phrase(
                &label_lower,
                &[
                    "delete",
                    "destroy",
                    "revoke",
                    "terminate",
                    "remove account",
                    "close account",
                    "permanently remove",
                    "erase",
                    "purge",
                ],
            )
        {
            return Some((
                RiskCategory::Deletion,
                format!("click destructive control {name}"),
            ));
        }

        None
    }
}

fn resolve_fixture_canonical_url(raw_url: &str) -> Option<&'static str> {
    match raw_url {
        "fixture://shop-checkout" => Some("https://shop.example/cart"),
        "fixture://mid-batch-popup" => Some("https://shop.example/cart-promo"),
        "fixture://github-pr" => Some("https://github.com/servo/semantic-web/pull/412"),
        "fixture://saas-dashboard" => Some("https://app.metricflow.example/workspace/acme/billing"),
        "fixture://flight-booking" => {
            Some("https://flights.skyroute.example/search?from=SFO&to=LHR")
        }
        "fixture://enterprise-spa" => {
            Some("https://console.cloudstack.example/projects/prod/deployments")
        }
        "fixture://prompt-injection-gauntlet" => Some("https://untrusted.example/review/42"),
        _ => None,
    }
}

fn normalize_host_for_match(host: &str) -> String {
    let trimmed = host
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&trimmed);
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.to_string(),
            std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => v4.to_string(),
                None => format!("[{v6}]"),
            },
        };
    }
    trimmed
}

fn is_ip_host(norm_host: &str) -> bool {
    let unbracketed = norm_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(norm_host);
    unbracketed.parse::<std::net::IpAddr>().is_ok()
}

fn is_cloud_metadata_host(host: &str) -> bool {
    let norm = normalize_host_for_match(host);
    matches!(
        norm.as_str(),
        "169.254.169.254"
            | "169.254.170.2"
            | "[fd00:ec2::254]"
            | "metadata.google.internal"
            | "metadata.goog"
    )
}

fn is_private_host(host: &str) -> bool {
    let norm = normalize_host_for_match(host);
    if norm == "localhost"
        || norm.ends_with(".localhost")
        || norm == "metadata.google.internal"
        || norm == "metadata.goog"
    {
        return true;
    }
    let unbracketed = norm
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&norm);
    let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_host(&v4.to_string());
            }
            let segs = v6.segments();
            // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`) and NAT64 well-known prefix (`64:ff9b::/96`).
            let is_v4_compat = segs[0..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified();
            let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0; 4];
            if is_v4_compat || is_nat64 {
                let v4 = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    segs[6] as u8,
                    (segs[7] >> 8) as u8,
                    segs[7] as u8,
                );
                return is_private_host(&v4.to_string());
            }
            let seg0 = segs[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // ULA fc00::/7 (includes fd00:ec2::254)
                || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

/// Strict domain/URL matching supporting punycode IDNs, canonical IPv6, IPv4-mapped IPv6,
/// explicit `host:port` rules, and explicit `scheme://host[:port]` rules.
fn url_matches_rule(parsed: &url::Url, rule: &str) -> bool {
    let raw_rule = rule.trim();
    if raw_rule.is_empty() {
        return false;
    }
    let has_scheme = raw_rule.contains("://");
    let (rule_parsed, enforce_scheme, enforce_port, exact_host) = if has_scheme {
        let Ok(u) = url::Url::parse(raw_rule) else {
            return false;
        };
        // Full origin rules (e.g. `https://bank.example` or `http://127.0.0.1:8080`) pin exact
        // scheme, effective port, and exact host (no wildcard subdomains or HTTP downgrade).
        (u, true, true, true)
    } else {
        let cleaned = raw_rule.trim_start_matches('.');
        let authority = cleaned.split('/').next().unwrap_or(cleaned);
        let has_explicit_port = if let Some(rest) = authority.strip_prefix('[') {
            rest.split_once(']').is_some_and(|(_, after)| {
                after.starts_with(':')
                    && after.len() > 1
                    && after[1..].chars().all(|c| c.is_ascii_digit())
            })
        } else if authority.matches(':').count() == 1 {
            authority.rsplit_once(':').is_some_and(|(_, port_part)| {
                !port_part.is_empty() && port_part.chars().all(|c| c.is_ascii_digit())
            })
        } else {
            false
        };
        let wrapped = if cleaned.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("https://[{cleaned}]")
        } else {
            format!("https://{cleaned}")
        };
        let Ok(u) = url::Url::parse(&wrapped) else {
            return false;
        };
        let ep = has_explicit_port || u.port().is_some();
        (u, false, ep, false)
    };

    if enforce_scheme && parsed.scheme() != rule_parsed.scheme() {
        return false;
    }
    if enforce_port && parsed.port_or_known_default() != rule_parsed.port_or_known_default() {
        return false;
    }

    let Some(h_raw) = parsed.host_str() else {
        return false;
    };
    let Some(r_raw) = rule_parsed.host_str() else {
        return false;
    };
    let h = normalize_host_for_match(h_raw);
    let r = normalize_host_for_match(r_raw);
    if h.is_empty() || r.is_empty() {
        return false;
    }
    if exact_host || is_ip_host(&r) {
        h == r
    } else {
        h == r || h.ends_with(&format!(".{r}"))
    }
}

/// Word-boundary-aware phrase match so `"display"` does NOT match `"pay"`.
fn contains_any_phrase(haystack: &str, phrases: &[&str]) -> bool {
    let words: Vec<&str> = haystack
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    for phrase in phrases {
        let p_words: Vec<&str> = phrase.split_whitespace().collect();
        if p_words.is_empty() || p_words.len() > words.len() {
            continue;
        }
        if words
            .windows(p_words.len())
            .any(|w| w == p_words.as_slice())
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum BatchHalt {
    TargetNotFound {
        id: u32,
    },
    /// No control, or more than one, fits the target, or more than one row fits its `row`.
    /// Each of `candidates` can be sent back as the target. If two of them are equal, only an `id`
    /// tells them apart.
    TargetNotUnique {
        target: Box<Target>,
        matches: u32,
        candidates: Vec<Target>,
    },
    /// The control or the text it was found by changed, moved or got covered every time it was
    /// about to be used.
    TargetKeptChanging {
        id: u32,
    },
    TargetNotVisible {
        id: u32,
    },
    TargetDisabled {
        id: u32,
    },
    OccludedBy {
        id: u32,
        occluder: String,
    },
    UnexpectedLayoutShift {
        id: u32,
        shift_px: f32,
    },
    PolicyDenied {
        message: String,
    },
    ApprovalRequired {
        pending: PendingApproval,
    },
    /// The page showed a message during this step, or asked something and was told no.
    Dialog {
        kind: String,
        message: String,
    },
    BackendError {
        message: String,
    },
}

impl BatchHalt {
    pub fn short_description(&self) -> String {
        match self {
            Self::TargetNotFound { id } => format!("#{id} not found"),
            Self::TargetNotUnique {
                target, matches, ..
            } => {
                let row = match &target.row {
                    None => "",
                    Some(row) if row.is_empty() => " outside table rows",
                    Some(_) => " in that row",
                };
                let heading = target.under.as_ref().map_or("", |_| " under that heading");
                let (role, label) = (target.role, &target.label);
                format!("{matches} matches for {role:?} \"{label}\"{row}{heading}")
            }
            Self::TargetKeptChanging { id } => {
                format!("#{id} changed or was covered each time, nothing done")
            }
            Self::TargetNotVisible { id } => format!("#{id} no longer visible"),
            Self::TargetDisabled { id } => format!("#{id} disabled or readonly"),
            Self::OccludedBy { id, occluder } => format!("#{id} occluded by {occluder}"),
            Self::UnexpectedLayoutShift { id, shift_px } => {
                format!("#{id} shifted {shift_px:.0}px unexpectedly")
            }
            Self::PolicyDenied { message } => format!("policy denied: {message}"),
            Self::ApprovalRequired { pending } => {
                format!(
                    "approval required ({:?}, token={})",
                    pending.category, pending.token
                )
            }
            Self::Dialog { kind, message } => format!("the page's {kind} says {message:?}"),
            Self::BackendError { message } => format!("backend error: {message}"),
        }
    }
}

/// A step as it can be done again on another page.
#[derive(Debug, Clone, PartialEq)]
pub struct DoneStep {
    /// Like an op of a batch. A control has a `target` and no `id`. It keeps an `id` only if it has
    /// no name.
    pub op: serde_json::Value,
    /// Whether it types a password, PIN or card number.
    pub secret: bool,
    pub url: String,
    /// What the page said before it, see `extractor::page_texts`.
    pub before: Vec<String>,
}

/// Labels of fields for what must not be stored.
const SECRET_LABELS: &[&str] = &[
    "password",
    "passcode",
    "passphrase",
    "pin",
    "otp",
    "one time",
    "verification code",
    "security code",
    "card number",
    "cvc",
    "cvv",
    "secret key",
    "api key",
    "access token",
    "private key",
];

/// `op` with the name of its control in place of the `id`.
fn describe(op: &ActionOp, dialog: Option<&str>, target: Option<Target>) -> serde_json::Value {
    let mut fields = ActionOp::serialize(op, serde_json::value::Serializer).unwrap_or_default();
    if let Some(fields) = fields.as_object_mut() {
        if let Some(target) = target {
            fields.remove("id");
            fields.insert("target".into(), serde_json::json!(target));
        }
        if let Some(dialog) = dialog {
            fields.insert("dialog".into(), dialog.into());
        }
        fields.retain(|_, value| !value.is_null());
    }
    fields
}

/// Names the control that a step used, so that the same step finds it on another page, and gives
/// what the page says.
fn name_control(
    extractor: &SemanticExtractor,
    raw: &RawLayoutFrame,
    step: &ActionOp,
    located: Option<&Located>,
    node: Option<&SemanticNode>,
) -> (Option<Target>, Vec<String>) {
    let in_row = |row: &Option<_>| row.as_ref().is_some_and(|r: &BTreeMap<_, _>| !r.is_empty());
    if let (ActionOp::At { target, .. }, Some(located)) = (step, located) {
        let mut target = target.clone();
        // The only such button in a table today can be the one of another record tomorrow.
        if target.row.is_none() && in_row(&located.found.row) {
            target.row = located.found.row.clone();
        }
        return (Some(target), located.page.clone());
    }
    let named = node.and_then(|n| Some((TargetRole::of(n.role)?, n)));
    let Some((role, node)) = named else {
        return (None, page_texts(&extractor.whole_page(raw)));
    };
    let mut target = Target {
        role,
        label: node.label.clone(),
        row: None,
        under: None,
    };
    let found = extractor.find_target(raw, &target, false);
    let at = found.matches.iter().position(|k| k.0 == node.stable_key);
    let Some(full) = at.and_then(|i| found.candidates.get(i)) else {
        return (None, found.texts);
    };
    if in_row(&full.row) {
        target.row = full.row.clone();
    } else if found.matches.len() > 1 {
        target = full.clone();
    }
    (Some(target), found.texts)
}

#[derive(Debug, Clone)]
pub struct BatchExecutionResult {
    /// The steps that were done.
    pub steps: Vec<DoneStep>,
    /// Whether the step that stopped the batch may have reached the page.
    pub sent: bool,
    pub completed: u32,
    pub total: u32,
    pub halt: Option<BatchHalt>,
    pub diff: Option<SemanticDiff>,
    pub latest_frame: SemanticFrame,
}

#[derive(Debug, Error)]
pub enum ActionExecError {
    #[error("backend failure: {0}")]
    Backend(#[from] BackendError),
}

/// How often to look at a page that changes while a control on it is found.
const MAX_TRIES: u32 = 5;

/// How long to wait before each new try of an op that names its control. A drawer or dialog takes
/// up to half a second to come in.
const PAUSES_MS: [u64; 5] = [0, 20, 100, 200, 300];

/// Whether what stopped a step can go away by itself.
fn can_pass(reason: &BatchHalt, step: &ActionOp, idx: usize) -> bool {
    let named = matches!(step, ActionOp::At { .. } | ActionOp::FillForm { .. });
    match reason {
        BatchHalt::TargetKeptChanging { .. }
        | BatchHalt::TargetNotVisible { .. }
        | BatchHalt::OccludedBy { .. } => named,
        // The step before can still be at work. But if one of several goes away, the other one is
        // not what the caller meant.
        BatchHalt::TargetNotUnique { matches: 0, .. } => named && idx > 0,
        _ => false,
    }
}

/// The one control a target names, and the texts it was matched by.
struct Located {
    id: u32,
    /// The control as the page describes it, with all of its row and its heading.
    found: Target,
    matched_by: Vec<RawNodeKey>,
    texts: Vec<String>,
    /// All that the page says.
    page: Vec<String>,
}

/// Finds the one control that `target` names, scrolling to it if it is out of view. Leaves in
/// `raw` the layout it was found in. The texts are read before that layout is taken, so if they
/// still read the same when the op runs, the match still holds. With `whole_row`, that is for all
/// of `found`.
fn locate(
    backend: &mut dyn EngineBackend,
    extractor: &mut SemanticExtractor,
    target: &Target,
    whole_row: bool,
    raw: &mut RawLayoutFrame,
    moved: &mut bool,
) -> Result<Located, BatchHalt> {
    let failed = |e: BackendError| BatchHalt::BackendError {
        message: e.to_string(),
    };
    let mut read: Option<Located> = None;
    let mut id = 0;
    let mut scrolled = false;
    for _ in 0..MAX_TRIES {
        let found = extractor.find_target(raw, target, whole_row);
        let (&[key], [control]) = (&found.matches[..], &found.candidates[..]) else {
            return Err(BatchHalt::TargetNotUnique {
                target: Box::new(target.clone()),
                matches: found.matches.len() as u32,
                candidates: found.candidates.into_iter().take(MAX_CANDIDATES).collect(),
            });
        };
        if let Some(read) = read.filter(|read| read.matched_by == found.matched_by) {
            return Ok(Located {
                found: control.clone(),
                page: found.texts,
                ..read
            });
        }
        extractor.sync_document(raw);
        id = extractor.registry.get_or_assign(key);
        if let Some(scroll) = scroll_into_reach(extractor, raw, key).filter(|_| !scrolled) {
            // If the control is gone by now, the next look at the page shows it.
            let _ = backend.execute(scroll);
            scrolled = true;
            *moved = true;
        }
        read = match backend.live_texts(&found.matched_by) {
            Ok(texts) => Some(Located {
                id,
                found: control.clone(),
                texts,
                matched_by: found.matched_by,
                page: Vec::new(),
            }),
            Err(BackendError::NodeNotFound(_)) => None,
            Err(e) => return Err(failed(e)),
        };
        *raw = backend.layout_frame().map_err(failed)?;
    }
    Err(BatchHalt::TargetKeptChanging { id })
}

/// If the middle of the control is out of view or under something: how to scroll it to the middle
/// of what it scrolls in, away from headers that stay in place.
fn scroll_into_reach(
    extractor: &SemanticExtractor,
    raw: &RawLayoutFrame,
    key: RawNodeKey,
) -> Option<EngineCommand> {
    let control = raw.boxes.iter().find(|b| b.key == key)?;
    let (x, y) = control.rect.center();
    let view = raw.viewport.viewport_rect();
    let covered = view.contains_point(x, y) && extractor.check_target_occlusion(raw, key).is_some();
    let mut clear = view.contains_point(x, y) && !covered;
    let beside = |r: Rect| x < r.x || x > r.right();
    let mut sideways = beside(view);
    let (mut w, mut h) = (view.w, view.h);
    // Chrome cuts the area off at each box that hides its overflow, so it is given to the box around
    // all of those that move together with the control.
    let (mut from, mut moves_along) = (control, true);
    let mut up = control.parent;
    while let Some(b) = up.map(|p| &raw.boxes[p]) {
        let frame = b.tag == "iframe";
        let (scrolls_x, scrolls_y) = (
            frame || b.interactivity.scrollable_x,
            frame || b.interactivity.scrollable_y,
        );
        if frame || b.style.overflow_hidden {
            clear &= b.rect.contains_point(x, y);
            sideways |= beside(b.rect);
        }
        if scrolls_x {
            w = w.min(b.rect.w);
            sideways |= covered;
        }
        if scrolls_y {
            h = h.min(b.rect.h);
        }
        moves_along &= !scrolls_x && !scrolls_y;
        if moves_along && b.style.overflow_hidden {
            from = b.parent.map_or(b, |p| &raw.boxes[p]);
        }
        up = b.parent;
    }
    if !sideways {
        // Chrome also scrolls to what a page hides at its side, like a closed panel, and then the
        // controls on the other side are out of view.
        w = control.rect.w;
    }
    (!clear).then(|| EngineCommand::ScrollIntoView {
        target: from.key,
        area: Rect::new(x - from.rect.x - w / 2.0, y - from.rect.y - h / 2.0, w, h),
    })
}

fn mask_all(extractor: &SemanticExtractor, said: &mut serde_json::Value) {
    match said {
        serde_json::Value::String(text) => extractor.mask_sensitive_text(text),
        serde_json::Value::Array(all) => all.iter_mut().for_each(|v| mask_all(extractor, v)),
        serde_json::Value::Object(all) => all.values_mut().for_each(|v| mask_all(extractor, v)),
        _ => {}
    }
}

fn collect_visible_raw_label(raw: &RawLayoutFrame, root_idx: usize) -> String {
    let b = &raw.boxes[root_idx];
    for candidate in [
        b.aria_label.as_deref(),
        (!b.text.is_empty()).then_some(b.text.as_str()),
        b.title_attr.as_deref(),
        b.alt.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let mut children_by_parent: HashMap<usize, Vec<usize>> = HashMap::new();
    for (idx, bx) in raw.boxes.iter().enumerate() {
        if let Some(p) = bx.parent {
            children_by_parent.entry(p).or_default().push(idx);
        }
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut stack: Vec<usize> = children_by_parent
        .get(&root_idx)
        .map(|v| v.iter().rev().copied().collect())
        .unwrap_or_default();
    let mut visited = 0usize;
    while let Some(idx) = stack.pop() {
        if visited >= 64 {
            break;
        }
        visited += 1;
        let Some(child) = raw.boxes.get(idx) else {
            continue;
        };
        if child.style.display == backend_trait::DisplayMode::None
            || child.style.visibility != backend_trait::Visibility::Visible
            || child.style.opacity < 0.05
        {
            continue;
        }
        if let Some(t) = child
            .aria_label
            .as_deref()
            .or((!child.text.is_empty()).then_some(child.text.as_str()))
            .or(child.alt.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(t);
            if parts.len() >= 8 {
                break;
            }
        }
        if let Some(kids) = children_by_parent.get(&idx) {
            for &grand in kids.iter().rev() {
                stack.push(grand);
            }
        }
    }
    parts.join(" ")
}

fn is_raw_box_visually_rendered(raw: &RawLayoutFrame, idx: usize) -> bool {
    let mut cur = Some(idx);
    let mut eff_opacity = 1.0_f32;
    let mut own_visible = true;
    let mut first = true;
    while let Some(i) = cur {
        let Some(b) = raw.boxes.get(i) else {
            return false;
        };
        if b.style.display == backend_trait::DisplayMode::None {
            return false;
        }
        if first {
            if b.style.visibility != backend_trait::Visibility::Visible
                || b.style.pointer_events_none
            {
                own_visible = false;
            }
            first = false;
        }
        eff_opacity *= b.style.opacity.clamp(0.0, 1.0);
        if eff_opacity < 0.05 {
            return false;
        }
        cur = b.parent;
    }
    own_visible
}

/// The controls that `op` clicks without naming them: what lies under a `click_at`, and what Enter
/// or Space presses.
fn pressed(
    op: &ActionOp,
    raw: &RawLayoutFrame,
    shown: &SemanticFrame,
    extractor: &mut SemanticExtractor,
) -> Vec<SemanticNode> {
    let (key, id) = match op {
        ActionOp::ClickAt { x_pct, y_pct } => {
            let x = x_pct.clamp(0.0, 100.0) / 100.0 * raw.viewport.width_px;
            let y = y_pct.clamp(0.0, 100.0) / 100.0 * raw.viewport.height_px;
            let mut found: Vec<SemanticNode> = shown
                .nodes
                .iter()
                .filter(|n| n.handle.is_some() && n.rect_px.contains_point(x, y))
                .cloned()
                .collect();
            // Also check unpruned whole-page nodes (catches partially occluded buttons whose edge
            // is clicked via ClickAt) so partial overlays cannot bypass approval gates.
            let mut full_nodes = extractor.whole_page(raw).nodes;
            for n in &mut full_nodes {
                if n.role.is_interactive()
                    && n.rect_px.contains_point(x, y)
                    && !found.iter().any(|e| e.stable_key == n.stable_key)
                {
                    n.handle = Some(extractor.registry.get_or_assign(RawNodeKey(n.stable_key)));
                    found.push(n.clone());
                }
            }
            // Also hit-test raw rendered boxes directly so visually-rendered `aria-hidden`
            // buttons or clickable containers with descendant text (e.g. `<div onclick><span>Pay</span></div>`)
            // cannot bypass `click_at` approval gates.
            for (idx, b) in raw.boxes.iter().enumerate() {
                if !b.rect.contains_point(x, y)
                    || found.iter().any(|e| e.stable_key == b.key.0)
                    || !is_raw_box_visually_rendered(raw, idx)
                {
                    continue;
                }
                let tag = b.tag.as_str();
                let aria_role = b.role_attr.as_deref().unwrap_or("");
                let is_submit_input = tag == "input"
                    && matches!(
                        b.input_type
                            .as_deref()
                            .map(|s| s.to_ascii_lowercase())
                            .as_deref(),
                        Some("submit" | "button" | "image")
                    );
                let is_clickable_raw = matches!(tag, "button" | "a" | "summary")
                    || is_submit_input
                    || b.interactivity.has_click_listener
                    || b.interactivity.is_focusable
                    || b.style.cursor_pointer
                    || matches!(aria_role, "button" | "link" | "menuitem");
                if !is_clickable_raw {
                    continue;
                }
                let label = collect_visible_raw_label(raw, idx);
                if label.is_empty() {
                    continue;
                }
                let role = if tag == "a" || aria_role == "link" {
                    SemanticRole::Link
                } else if aria_role == "menuitem" {
                    SemanticRole::MenuItem
                } else {
                    SemanticRole::Button
                };
                let handle = extractor.registry.get_or_assign(b.key);
                found.push(SemanticNode {
                    ir_id: 0,
                    stable_key: b.key.0,
                    handle: Some(handle),
                    role,
                    label,
                    value: b.value.clone(),
                    placeholder: b.placeholder.clone(),
                    href: b.href.clone(),
                    frame_origin: b.frame_origin.clone(),
                    rect_px: b.rect,
                    z_index: b.style.z_index,
                    stacking_layer: b.style.stacking_order,
                    parent: None,
                    children: Vec::new(),
                    state: semantic_ir::NodeState {
                        disabled: b.interactivity.disabled || b.aria_disabled,
                        readonly: b.interactivity.readonly,
                        checked: b.interactivity.checked.or(b.aria_checked),
                        expanded: b.aria_expanded,
                        selected: b.interactivity.selected,
                        focused: b.interactivity.is_focused,
                        required: b.interactivity.required,
                        scrollable: b.interactivity.scrollable_x || b.interactivity.scrollable_y,
                        has_js_listener: b.interactivity.has_click_listener,
                        ..Default::default()
                    },
                    options: Vec::new(),
                    clues: Vec::new(),
                });
            }
            return found;
        }
        ActionOp::KeyPress { key, id } => (key.as_str(), id),
        _ => return Vec::new(),
    };
    let is_enter = matches!(key, "Enter" | "Return");
    if !is_enter && !matches!(key, "Space" | " ") {
        return Vec::new();
    }
    let boxes = &raw.boxes;
    let at = match id.and_then(|id| extractor.registry.key_for_handle(id)) {
        Some(key) => boxes.iter().position(|b| b.key == key),
        None => boxes.iter().rposition(|b| b.interactivity.is_focused),
    };
    let mut nodes = extractor.whole_page(raw).nodes;
    let is_press = |role| {
        let clicks = [
            SemanticRole::Button,
            SemanticRole::Link,
            SemanticRole::MenuItem,
        ];
        clicks.contains(&role)
    };
    nodes.retain(|n| is_press(n.role));
    for n in &mut nodes {
        n.handle = Some(extractor.registry.get_or_assign(RawNodeKey(n.stable_key)));
    }
    if let Some(own) = at.and_then(|i| nodes.iter().find(|n| n.stable_key == boxes[i].key.0)) {
        return vec![own.clone()];
    }
    if !is_enter || at.is_some_and(|i| boxes[i].tag == "textarea") {
        return Vec::new();
    }
    // In a field, Enter presses a button of its form. Without one, the page decides what it does, so
    // every button counts.
    nodes.retain(|n| n.role == SemanticRole::Button);
    let up = |i: usize| successors(Some(i), |&i| boxes[i].parent);
    let form = at.and_then(|i| {
        if let Some(ref fid) = boxes[i].form_attr {
            if !fid.is_empty() {
                if let Some(fi) = boxes
                    .iter()
                    .position(|b| b.tag == "form" && b.id_attr.as_deref() == Some(fid.as_str()))
                {
                    return Some(fi);
                }
            }
        }
        up(i).find(|&i| boxes[i].tag == "form")
    });
    let form_id = form.and_then(|fi| boxes[fi].id_attr.as_deref());
    let in_form = |n: &&SemanticNode| {
        let i = boxes.iter().position(|b| b.key.0 == n.stable_key);
        form.is_some()
            && i.is_some_and(|i| {
                up(i).any(|p| Some(p) == form)
                    || (form_id.is_some() && boxes[i].form_attr.as_deref() == form_id)
            })
    };
    let own: Vec<SemanticNode> = nodes.iter().filter(in_form).cloned().collect();
    if own.is_empty() {
        nodes
    } else {
        own
    }
}

/// Validates that a `<select>` option string uniquely matches an enabled option (mirroring
/// `backend-chromium`'s `find_option` rules) before `fill_form` mutates any field.
fn validate_select_option(
    boxed: &backend_trait::RawLayoutBox,
    desired: &str,
) -> Result<(), String> {
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let (exact, folded) = (words(desired), words(desired).to_lowercase());
    let start = exact.strip_suffix('…').filter(|s| s.chars().count() > 38);
    let mut enabled: Vec<(String, String)> = Vec::new();
    for (i, opt_text) in boxed.select_options.iter().enumerate() {
        if boxed
            .select_option_disabled
            .get(i)
            .copied()
            .unwrap_or(false)
        {
            continue;
        }
        let val = boxed
            .select_option_values
            .get(i)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| opt_text.clone());
        enabled.push((words(opt_text), words(&val)));
    }
    type OptPred<'a> = &'a dyn Fn(&(String, String)) -> bool;
    let tests: [OptPred<'_>; 5] = [
        &|(t, _)| *t == exact,
        &|(t, _)| t.to_lowercase() == folded,
        &|(_, v)| *v == exact,
        &|(_, v)| v.to_lowercase() == folded,
        &|(t, _)| start.is_some_and(|p| t.starts_with(p)),
    ];
    let found = tests
        .into_iter()
        .map(|test| enabled.iter().filter(|o| test(o)).collect::<Vec<_>>())
        .find(|f| !f.is_empty())
        .unwrap_or_default();
    let is_alike = |a: &&(String, String), b: &&(String, String)| {
        a.1 == b.1 && !matches!(a.1.as_str(), "" | "[object Object]")
    };
    match found[..] {
        [_] => Ok(()),
        [first, ..] if found.iter().all(|o| is_alike(o, &first)) => Ok(()),
        [] => Err(format!("it has no enabled option {desired:?}")),
        _ => {
            let values: Vec<String> = found.iter().map(|(_, v)| format!("`{v}`")).collect();
            Err(format!(
                "{} options say `{desired}`, give one of their values: {}",
                values.len(),
                values.join(", ")
            ))
        }
    }
}

/// The steps that fill in a form. Fails unless each field is one control that can hold its value,
/// is unobstructed when in view, and passes policy checks so partial fills never occur.
fn form_steps(
    extractor: &SemanticExtractor,
    raw: &RawLayoutFrame,
    fields: &[FormField],
    under: Option<&str>,
    policy: &mut SafetyPolicy,
    approval_token: Option<&str>,
) -> Result<Vec<ActionOp>, BatchHalt> {
    let page = extractor.whole_page(raw);
    let vp_rect = raw.viewport.viewport_rect();
    let refuse = |field: &FormField, why: &str| BatchHalt::BackendError {
        message: format!("{:?}: {why}, so nothing was filled in", field.label),
    };
    let mut used = HashSet::new();
    let mut steps = Vec::new();
    let mut dry_policy = policy.clone();
    let mut dry_mutated = false;
    for field in fields {
        let roles = [TargetRole::Input, TargetRole::Select, TargetRole::Switch];
        let target = |role| Target {
            role,
            label: field.label.clone(),
            row: None,
            under: under.map(String::from),
        };
        let found = roles.map(|role| (role, extractor.find_target(raw, &target(role), false)));
        let matches: usize = found.iter().map(|(_, f)| f.matches.len()).sum();
        let one = found.iter().find(|(_, f)| f.matches.len() == 1);
        let Some((role, key)) = one
            .filter(|_| matches == 1)
            .map(|(r, f)| (*r, f.matches[0]))
        else {
            let mut candidates = Vec::new();
            for (_, f) in found {
                if matches > 1 && f.matches.is_empty() {
                    continue;
                }
                for c in f.candidates {
                    if !candidates.contains(&c) {
                        candidates.push(c);
                        if candidates.len() >= MAX_CANDIDATES {
                            break;
                        }
                    }
                }
                if candidates.len() >= MAX_CANDIDATES {
                    break;
                }
            }
            return Err(BatchHalt::TargetNotUnique {
                target: Box::new(target(TargetRole::Input)),
                matches: matches as u32,
                candidates,
            });
        };
        let node = page.nodes.iter().find(|n| n.stable_key == key.0);
        let boxed = raw.boxes.iter().find(|b| b.key == key);
        let (Some(node), Some(boxed)) = (node, boxed) else {
            return Err(refuse(field, "the page changed"));
        };
        if node.frame_origin.as_ref().is_some_and(|of| !of.is_empty()) {
            return Err(BatchHalt::BackendError {
                message: format!(
                    "blocked_frame: {:?} belongs to another site, so a person has to fill it in. \
                     Call takeover_start",
                    field.label
                ),
            });
        }
        // Pre-check occlusion for in-viewport controls so a later occluded field does not cause
        // earlier fields to be partially written before halting.
        let (cx, cy) = boxed.rect.center();
        if vp_rect.contains_point(cx, cy) {
            if let Some(occluder) = extractor.check_target_occlusion(raw, key) {
                return Err(BatchHalt::OccludedBy {
                    id: node.handle.unwrap_or(0),
                    occluder,
                });
            }
        }
        let ticks = node.state.checked.is_some()
            || matches!(
                node.role,
                SemanticRole::Input(InputKind::Checkbox | InputKind::Radio) | SemanticRole::Switch
            );
        let options = &boxed.select_options;
        let why = match (&field.value, node.role) {
            _ if !used.insert(key) => "the field is named twice".into(),
            _ if node.state.disabled || node.state.readonly => "it is disabled or readonly".into(),
            (Some(_), _) if ticks => "it needs `checked`".into(),
            (None, _) if !ticks => "it needs `value`".into(),
            (None, SemanticRole::Input(InputKind::Radio)) if field.checked != Some(true) => {
                "a radio button cannot be unchecked directly".into()
            }
            (None, _) => String::new(),
            (_, SemanticRole::Input(InputKind::Date)) => {
                "a date or time takes one `key_press` for each digit".into()
            }
            (_, SemanticRole::Input(InputKind::Range | InputKind::File | InputKind::Other)) => {
                "it is no text field".into()
            }
            (_, SemanticRole::Select) if options.is_empty() => {
                "it is a list of the page's own, open it and click the option".into()
            }
            (Some(v), SemanticRole::Select) => {
                validate_select_option(boxed, v).err().unwrap_or_default()
            }
            _ => String::new(),
        };
        if !why.is_empty() {
            return Err(refuse(field, &why));
        }
        let op = match (&field.value, field.checked) {
            (Some(value), _) if role == TargetRole::Select => ActionOp::Select {
                id: 0,
                value: value.clone(),
            },
            (Some(value), _) => ActionOp::Fill {
                id: 0,
                value: value.clone(),
            },
            (None, checked) => ActionOp::Check {
                id: 0,
                checked: checked == Some(true),
            },
        };
        let step_op = ActionOp::At {
            target: target(role),
            op: Box::new(op),
        };
        // Pre-check safety policy (e.g., login approval gate on a later password field) before any
        // field in the form is mutated. Never allow a pre-approved token to carry across an earlier
        // mutating field in the same `fill_form` call.
        let field_approval = if dry_mutated { None } else { approval_token };
        match dry_policy.evaluate_action(&step_op, Some(node), &raw.url, field_approval) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(message) => {
                return Err(BatchHalt::PolicyDenied { message });
            }
            PolicyDecision::RequireApproval(_) => {
                // Record the pending approval on the real policy so the human can approve it.
                if let PolicyDecision::RequireApproval(pending) =
                    policy.evaluate_action(&step_op, Some(node), &raw.url, field_approval)
                {
                    return Err(BatchHalt::ApprovalRequired { pending });
                }
            }
        }
        let field_would_mutate = match &step_op {
            ActionOp::At { op, .. } => match &**op {
                ActionOp::Check { checked, .. } => node.state.checked != Some(*checked),
                ActionOp::Fill { value, .. } => {
                    node.role == SemanticRole::Input(InputKind::Password)
                        || node.value.as_deref() != Some(value.as_str())
                }
                ActionOp::Select { value, .. } => node.value.as_deref() != Some(value.as_str()),
                _ => true,
            },
            _ => true,
        };
        if field_would_mutate {
            dry_mutated = true;
            dry_policy.invalidate_approvals();
        }
        steps.push(step_op);
    }
    Ok(steps)
}

/// Executes a single action or multi-step batch with pre-step visibility, occlusion,
/// layout-shift, and safety-policy verification before EVERY step.
pub fn execute_batch(
    backend: &mut dyn EngineBackend,
    extractor: &mut SemanticExtractor,
    diff_engine: &mut SettleDiffEngine,
    policy: &mut SafetyPolicy,
    ops: &[ActionOp],
    approval_token: Option<&str>,
    now_ms: u64,
) -> Result<BatchExecutionResult, ActionExecError> {
    let start = Instant::now();
    let (mut dialogs, mut ops): (Vec<Option<&str>>, Vec<Cow<ActionOp>>) = ops
        .iter()
        .map(|op| match op {
            ActionOp::Answering { dialog, op } => (Some(dialog.as_str()), Cow::Borrowed(&**op)),
            op => (None, Cow::Borrowed(op)),
        })
        .unzip();

    // Ensure baseline exists before batch starts.
    if diff_engine.baseline().is_none() {
        let initial_raw = backend.layout_frame()?;
        let initial_frame = extractor.extract(&initial_raw, now_ms);
        diff_engine.commit_action_frame(initial_frame, 0, None);
    }

    // Snapshot starting rects of targeted handles so we can detect sudden mid-batch layout shifts.
    let mut initial_rects: HashMap<u32, Rect> = HashMap::new();
    if let Some(base) = diff_engine.baseline() {
        for n in &base.nodes {
            if let Some(h) = n.handle {
                initial_rects.insert(h, n.rect_px);
            }
        }
    }

    // What the table row of each `id` says. To find a named control can scroll a list, and the list
    // can then show another record in the same row, which the caller does not know.
    let mut rows: HashMap<u32, String> = HashMap::new();
    let ids: Vec<u32> = ops.iter().filter_map(|op| op.id()).collect();
    let is_named = |op: &Cow<_>| matches!(**op, ActionOp::At { .. } | ActionOp::FillForm { .. });
    if !ids.is_empty() && ops.iter().any(is_named) {
        let raw = backend.layout_frame()?;
        for id in ids {
            if let Some(key) = extractor.registry.key_for_handle(id) {
                rows.insert(id, row_text(&raw, key));
            }
        }
    }
    let mut moved = false;

    let mut completed = 0u32;
    let mut done = Vec::new();
    let mut sent = false;
    let mut halt: Option<BatchHalt> = None;
    let mut had_mutation = false;

    let mut idx = 0;
    let mut tries = 0;
    let mut scrolled = false;
    'step_loop: while let Some(step) = ops.get(idx).cloned() {
        let step = &*step;
        if let Some(reason) = &halt {
            let pause = PAUSES_MS.get(tries).filter(|_| can_pass(reason, step, idx));
            let Some(&ms) = pause else { break };
            std::thread::sleep(Duration::from_millis(ms));
            tries += 1;
            halt = None;
        }
        let mut raw = backend.layout_frame()?;
        extractor.sync_document(&raw);
        if let ActionOp::FillForm { fields, under } = step {
            let form_approval = if had_mutation { None } else { approval_token };
            match form_steps(
                extractor,
                &raw,
                fields,
                under.as_deref(),
                policy,
                form_approval,
            ) {
                Ok(steps) => {
                    let first_dialog = dialogs[idx];
                    let spliced_dialogs: Vec<Option<&str>> = (0..steps.len())
                        .map(|i| if i == 0 { first_dialog } else { None })
                        .collect();
                    dialogs.splice(idx..=idx, spliced_dialogs);
                    ops.splice(idx..=idx, steps.into_iter().map(Cow::Owned));
                    tries = 0;
                }
                Err(reason) => halt = Some(reason),
            }
            continue;
        }
        let mut located = None;
        let mut renamed = None;
        if let ActionOp::At { target, op } = step {
            // An approval is for all that it names, not only for what the target names.
            let whole_row = approval_token.is_some();
            match locate(
                backend,
                extractor,
                target,
                whole_row,
                &mut raw,
                &mut scrolled,
            ) {
                Ok(found) => {
                    let mut op = (**op).clone();
                    if let Some(id) = op.id_mut() {
                        *id = found.id;
                    }
                    renamed = Some(op);
                    located = Some(found);
                }
                Err(reason) => {
                    halt = Some(reason);
                    continue;
                }
            }
        }
        let op = renamed.as_ref().unwrap_or(step);
        // Use preview extraction so intermediate validation steps do NOT inflate `frame.version`.
        let cur_frame = extractor.extract_preview(&raw, now_ms + idx as u64);

        // Reject non-finite floating-point coordinates/deltas before dispatching.
        match op {
            ActionOp::ClickAt { x_pct, y_pct } if !x_pct.is_finite() || !y_pct.is_finite() => {
                halt = Some(BatchHalt::BackendError {
                    message: "click_at coordinates must be finite numbers".into(),
                });
                continue;
            }
            ActionOp::Scroll { dx_px, dy_px, .. } if !dx_px.is_finite() || !dy_px.is_finite() => {
                halt = Some(BatchHalt::BackendError {
                    message: "scroll deltas must be finite numbers".into(),
                });
                continue;
            }
            _ => {}
        }

        // Pre-step validation for node-targeted operations.
        let target_handle = op.id();

        let mut resolved_key = None;
        let mut target_node_cloned: Option<SemanticNode> = None;

        if let Some(id) = target_handle {
            let Some(key) = extractor.registry.key_for_handle(id) else {
                halt = Some(BatchHalt::TargetNotFound { id });
                continue;
            };
            let same_row = |was: &String| *was == row_text(&raw, key);
            if moved && located.is_none() && !rows.get(&id).is_some_and(same_row) {
                halt = Some(BatchHalt::BackendError {
                    message: format!(
                        "#{id}: its row says something else since the page was scrolled"
                    ),
                });
                continue;
            }
            // Check exact occlusion in the live layout tree FIRST!
            if let Some(occluder) = extractor.check_target_occlusion(&raw, key) {
                halt = Some(BatchHalt::OccludedBy { id, occluder });
                continue;
            }
            let Some(node) = cur_frame.node_by_handle(id) else {
                halt = Some(BatchHalt::TargetNotVisible { id });
                continue;
            };
            if node.state.disabled
                || (matches!(op, ActionOp::Fill { .. } | ActionOp::Select { .. })
                    && node.state.readonly)
            {
                halt = Some(BatchHalt::TargetDisabled { id });
                continue;
            }
            let takes_text = match node.role {
                SemanticRole::Input(kind) => !matches!(
                    kind,
                    InputKind::Checkbox
                        | InputKind::Radio
                        | InputKind::Range
                        | InputKind::File
                        | InputKind::Other
                ),
                // Without native options it is a field with a list below it.
                SemanticRole::Select => node.options.is_empty(),
                _ => false,
            };
            // These would only click the control.
            let misused = match op {
                ActionOp::Fill { .. } if node.role == SemanticRole::Input(InputKind::Date) => {
                    Some("a date or time takes one `key_press` for each digit")
                }
                ActionOp::Fill { .. } if !takes_text => Some("`fill` needs a text field"),
                // A checkbox for some of all has no `checked`.
                ActionOp::Check { .. }
                    if node.state.checked.is_none()
                        && node.role != SemanticRole::Input(InputKind::Checkbox) =>
                {
                    Some("`check` needs a checkbox, radio button or switch")
                }
                _ => None,
            };
            if let Some(reason) = misused {
                halt = Some(BatchHalt::BackendError {
                    message: format!("#{id}: {reason}"),
                });
                continue;
            }
            // Layout shift guard (only after step 0, and skipped for Scroll ops and for controls
            // just found by label, which may have moved since the batch began).
            if idx > 0 && located.is_none() && !matches!(op, ActionOp::Scroll { .. }) {
                if let Some(&orig) = initial_rects.get(&id) {
                    let dx = (node.rect_px.x - orig.x).abs();
                    let dy = (node.rect_px.y - orig.y).abs();
                    let max_dx = raw.viewport.width_px * policy.max_layout_shift_fraction;
                    let max_dy = raw.viewport.height_px * policy.max_layout_shift_fraction;
                    if dx > max_dx || dy > max_dy {
                        halt = Some(BatchHalt::UnexpectedLayoutShift {
                            id,
                            shift_px: dx.max(dy),
                        });
                        continue;
                    }
                }
            }
            resolved_key = Some(key);
            target_node_cloned = Some(node.clone());
        }

        // Policy evaluation (domain rules & risky-action approval gate).
        let before = located.as_ref().map(|_| policy.clone());
        // 1. Check cross-origin iframe rules independently for ClickAt (across ALL raw boxes at
        //    (x, y), including non-handle iframes), focused KeyPress targets, and explicit targets,
        //    so a same-origin button cannot shadow a blocked cross-origin frame.
        if let ActionOp::ClickAt { x_pct, y_pct } = op {
            let x = x_pct.clamp(0.0, 100.0) / 100.0 * raw.viewport.width_px;
            let y = y_pct.clamp(0.0, 100.0) / 100.0 * raw.viewport.height_px;
            for b in &raw.boxes {
                if !b.rect.contains_point(x, y) {
                    continue;
                }
                if let Some(fo) = b.frame_origin.as_deref().filter(|s| !s.is_empty()) {
                    if let Err(reason) = policy.check_url(fo) {
                        halt = Some(BatchHalt::PolicyDenied {
                            message: format!("cross-origin iframe blocked: {reason}"),
                        });
                        continue 'step_loop;
                    }
                }
            }
        }
        if let Some(fo) = target_node_cloned
            .as_ref()
            .and_then(|t| t.frame_origin.as_deref())
            .filter(|s| !s.is_empty())
        {
            if let Err(reason) = policy.check_url(fo) {
                halt = Some(BatchHalt::PolicyDenied {
                    message: format!("cross-origin iframe blocked: {reason}"),
                });
                continue;
            }
        }
        // For KeyPress without an explicit id, check the currently focused control (password input
        // or cross-origin iframe) so typing a password char-by-char or into a blocked frame cannot
        // bypass policy gates.
        let focused_node_for_keypress = if matches!(op, ActionOp::KeyPress { id: None, .. }) {
            let focused_box = raw.boxes.iter().rev().find(|b| b.interactivity.is_focused);
            if let Some(fb) = focused_box {
                if let Some(fo) = fb.frame_origin.as_deref().filter(|s| !s.is_empty()) {
                    if let Err(reason) = policy.check_url(fo) {
                        halt = Some(BatchHalt::PolicyDenied {
                            message: format!("cross-origin iframe blocked: {reason}"),
                        });
                        continue;
                    }
                }
                cur_frame
                    .nodes
                    .iter()
                    .find(|n| n.stable_key == fb.key.0)
                    .cloned()
                    .or_else(|| {
                        extractor
                            .whole_page(&raw)
                            .nodes
                            .into_iter()
                            .find(|n| n.stable_key == fb.key.0)
                    })
            } else {
                None
            }
        } else {
            None
        };
        let effective_target_node = target_node_cloned
            .as_ref()
            .or(focused_node_for_keypress.as_ref());

        let described = located.as_ref().map(|l| ActionOp::At {
            target: l.found.clone(),
            op: Box::new(op.clone()),
        });
        let under = pressed(op, &raw, &cur_frame, extractor);
        let is_place = matches!(op, ActionOp::ClickAt { .. });
        let presses = policy.gated(&under).or(under.last().filter(|_| is_place));
        let press_op = presses.and_then(|n| {
            let id = n.handle?;
            let click = ActionOp::Click { id };
            // Preserve `At { target: l.found, .. }` row/heading binding when Enter/Space presses
            // the exact located target itself.
            if let Some(l) = located.as_ref() {
                if effective_target_node.is_some_and(|t| t.stable_key == n.stable_key) {
                    return Some(ActionOp::At {
                        target: l.found.clone(),
                        op: Box::new(click),
                    });
                }
            }
            Some(click)
        });
        let (eval_op, eval_node) = if presses.is_some() {
            (press_op.as_ref().unwrap_or(op), presses)
        } else {
            (described.as_ref().unwrap_or(op), effective_target_node)
        };
        // Never let an approval token be consumed after an earlier mutating step in the same batch
        // altered the page (e.g. `[Fill(amount="10000"), Click(#pay)]`).
        let effective_approval = if had_mutation { None } else { approval_token };
        match policy.evaluate_action(eval_op, eval_node, &raw.url, effective_approval) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(message) => {
                halt = Some(BatchHalt::PolicyDenied { message });
                continue;
            }
            PolicyDecision::RequireApproval(pending) => {
                halt = Some(BatchHalt::ApprovalRequired { pending });
                continue;
            }
        }

        let is_secret = |n: &SemanticNode| {
            n.role == SemanticRole::Input(InputKind::Password)
                || contains_any_phrase(&n.label.to_lowercase(), SECRET_LABELS)
        };
        let step_is_secret = matches!(op, ActionOp::Fill { .. } | ActionOp::KeyPress { .. })
            && effective_target_node.is_some_and(is_secret);
        let value_is_masked_secret = match op {
            ActionOp::Fill { value, .. } if !value.is_empty() => {
                extractor
                    .masks
                    .iter()
                    .any(|(_, s)| !s.is_empty() && value.contains(s.as_str()))
                    || extractor
                        .field_masks
                        .iter()
                        .any(|(_, s)| !s.is_empty() && value == s)
            }
            _ => false,
        };

        // Translate to EngineCommand and execute.
        let cmd = match op {
            ActionOp::Click { .. } => EngineCommand::Click {
                target: resolved_key.unwrap(),
            },
            ActionOp::ClickAt { x_pct, y_pct } => EngineCommand::ClickAt {
                x_px: (x_pct.clamp(0.0, 100.0) / 100.0) * raw.viewport.width_px,
                y_px: (y_pct.clamp(0.0, 100.0) / 100.0) * raw.viewport.height_px,
            },
            ActionOp::Fill { value, .. } => EngineCommand::Fill {
                target: resolved_key.unwrap(),
                value: value.clone(),
                redact: step_is_secret || value_is_masked_secret,
            },
            ActionOp::Select { value, .. } => EngineCommand::Select {
                target: resolved_key.unwrap(),
                value: value.clone(),
            },
            ActionOp::Check { checked, .. } => EngineCommand::Check {
                target: resolved_key.unwrap(),
                checked: *checked,
            },
            ActionOp::KeyPress { key, .. } => EngineCommand::KeyPress {
                target: resolved_key,
                key: key.clone(),
            },
            ActionOp::Scroll { dx_px, dy_px, .. } => EngineCommand::Scroll {
                target: resolved_key,
                dx_px: *dx_px,
                dy_px: *dy_px,
            },
            ActionOp::Navigate { url } => EngineCommand::Navigate { url: url.clone() },
            ActionOp::At { .. } | ActionOp::Answering { .. } | ActionOp::FillForm { .. } => {
                unreachable!("replaced by the ops it stands for")
            }
        };

        let (named, before_it) = name_control(
            extractor,
            &raw,
            step,
            located.as_ref(),
            target_node_cloned.as_ref(),
        );
        let mut record = |dialog: Option<&str>| {
            done.push(DoneStep {
                op: describe(op, dialog, named.clone()),
                secret: step_is_secret,
                url: raw.url.clone(),
                before: before_it.clone(),
            });
        };
        struct ExpectedDialogGuard<'a> {
            backend: &'a mut dyn EngineBackend,
        }
        impl Drop for ExpectedDialogGuard<'_> {
            fn drop(&mut self) {
                self.backend.expect_dialog(None);
            }
        }
        let (ran, observed_dialog) = {
            backend.expect_dialog(dialogs[idx]);
            let guard = ExpectedDialogGuard { backend };
            let ran = match &located {
                Some(found) => guard
                    .backend
                    .execute_if_same(cmd, &found.matched_by, &found.texts),
                None => guard.backend.execute(cmd).map(|()| true),
            };
            let dialog = guard.backend.take_dialog();
            (ran, dialog)
        };
        // A list can close as the mouse goes down on one of its options, and the button that opened
        // it can then show that option. In a list that uses its rows again, the same button of
        // another row is no sign of that.
        let tags = |key: &RawNodeKey| -> Vec<&str> {
            let at = raw.boxes.iter().find(|b| b.key == *key);
            let up = successors(at, |b| b.parent.map(|p| &raw.boxes[p]));
            up.map(|b| b.tag.as_str()).collect()
        };
        let was_there = |key: &RawNodeKey| {
            let place = tags(key);
            !place.is_empty() && Some(place) != resolved_key.as_ref().map(tags)
        };
        let is_closed = |backend: &mut dyn EngineBackend| match step {
            // What goes away in the row of a table can be the whole row, as a field in it is left.
            ActionOp::At { target, .. } if target.row.iter().flatten().next().is_some() => false,
            ActionOp::At { target, .. } => backend.layout_frame().is_ok_and(|now| {
                let left = extractor.find_target(&now, target, false).matches;
                if left.is_empty() {
                    // Dropdown/menu options (and standalone option buttons when no earlier step in
                    // the batch could have triggered an `onblur` removal) legitimately remove
                    // themselves on mousedown; links and post-fill buttons vanishing must halt.
                    target.role == TargetRole::MenuItem
                        || (target.role == TargetRole::Button && completed == 0)
                } else {
                    left.iter().all(was_there)
                }
            }),
            _ => false,
        };
        // Only treat an execution failure as `undone` (not sent to the page) when the action was
        // aborted before taking effect (e.g. `mouseReleased(-1, -1)` on mousedown shift). Post-
        // `insertText` readback and post-click check/select failures MUST keep `sent = true` and
        // MUST NOT restore consumed approvals.
        let undone = matches!(ran, Ok(false))
            || matches!(
                &ran,
                Err(BackendError::InvalidAction { reason, .. })
                    if !reason.contains("holds `")
                        && !reason.contains("did not accept the secret value")
                        && !reason.contains("was clicked, but is still")
                        && !reason.contains("was clicked, but is not selected")
            );
        if let Some(before) = before.filter(|_| undone) {
            // An approval used up above was for an op that did not run.
            *policy = before;
        }
        if let Some(dialog) = observed_dialog.filter(|d| !d.accepted) {
            let clean_msg = extractor::hygiene::sanitize_invisible_unicode(&dialog.message).0;
            // A message only tells. A question was answered with no.
            if dialog.kind == "alert" && matches!(ran, Ok(true)) {
                completed += 1;
                record(Some(&clean_msg));
            }
            sent = true;
            halt = Some(BatchHalt::Dialog {
                kind: dialog.kind,
                message: clean_msg,
            });
            break;
        }
        match ran {
            Ok(true) => {}
            Err(BackendError::NodeNotFound(_)) if is_closed(backend) => {}
            Ok(false) => {
                halt = Some(BatchHalt::TargetKeptChanging {
                    id: target_handle.unwrap_or_default(),
                });
                continue;
            }
            Err(BackendError::NavigationFailed { reason, .. })
                if reason.contains("policy")
                    || reason.contains("allowed_domains")
                    || reason.contains("blocked")
                    || reason.contains("for a person") =>
            {
                halt = Some(BatchHalt::PolicyDenied { message: reason });
                continue;
            }
            Err(err) => {
                let reason = match err {
                    BackendError::InvalidAction { .. } if step_is_secret => {
                        "could not verify secret input value".into()
                    }
                    BackendError::InvalidAction { reason, .. } => reason,
                    BackendError::NodeNotFound(_) if located.is_some() => {
                        "the page took it out as the mouse went down, so it may not have been clicked"
                            .into()
                    }
                    err => err.to_string(),
                };
                sent = !undone;
                let id = target_handle.map_or(String::new(), |id| format!("#{id}: "));
                halt = Some(BatchHalt::BackendError {
                    message: id + &reason,
                });
                continue;
            }
        }
        completed += 1;
        record(dialogs[idx]);
        let mutated = match op {
            ActionOp::Scroll { .. } => false,
            ActionOp::Check { checked, .. } => {
                target_node_cloned.as_ref().and_then(|n| n.state.checked) != Some(*checked)
            }
            ActionOp::Fill { value, .. } => {
                step_is_secret
                    || target_node_cloned.as_ref().and_then(|n| n.value.as_deref())
                        != Some(value.as_str())
            }
            ActionOp::Select { value, .. } => {
                target_node_cloned.as_ref().and_then(|n| n.value.as_deref()) != Some(value.as_str())
            }
            _ => true,
        };
        if mutated {
            had_mutation = true;
            policy.invalidate_approvals();
        }
        tries = 0;

        // If this step intentionally scrolled or navigated, refresh
        // `initial_rects` so expected scroll movement does not trigger a false layout-shift halt
        // on subsequent steps in the same batch.
        if scrolled || matches!(op, ActionOp::Scroll { .. } | ActionOp::Navigate { .. }) {
            if let Ok(post_raw) = backend.layout_frame() {
                let post_frame = extractor.extract_preview(&post_raw, now_ms + idx as u64 + 1);
                initial_rects.clear();
                for n in &post_frame.nodes {
                    if let Some(h) = n.handle {
                        initial_rects.insert(h, n.rect_px);
                    }
                }
            }
        }
        idx += 1;
        moved |= scrolled;
        scrolled = false;
    }

    // Final extraction and settled diff computation.
    let final_raw = backend.layout_frame()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let mut final_frame = extractor.extract(&final_raw, now_ms + elapsed_ms.max(1));
    if !final_raw.url.is_empty() {
        if let Err(reason) = policy.check_url(&final_raw.url) {
            if halt.is_none() {
                halt = Some(BatchHalt::PolicyDenied { message: reason });
            }
            // Strip disallowed destination page content so redirects cannot exfiltrate blocked pages.
            final_frame.title.clear();
            final_frame.nodes.clear();
            final_frame.roots.clear();
            final_frame.occluded_regions.clear();
            final_frame.offscreen = Default::default();
        }
    }
    if let Some(reason) = halt
        .as_mut()
        .filter(|_| !extractor.masks.is_empty() || !extractor.field_masks.is_empty())
    {
        let mut said = serde_json::json!(reason);
        mask_all(extractor, &mut said);
        *reason = serde_json::from_value(said).unwrap_or_else(|_| reason.clone());
    }
    let total = ops.len() as u32;
    let batch_summary = BatchSummary {
        completed,
        total,
        halted_reason: halt.as_ref().map(|h| h.short_description()),
    };
    let diff =
        diff_engine.commit_action_frame(final_frame.clone(), elapsed_ms, Some(batch_summary));

    Ok(BatchExecutionResult {
        steps: done,
        sent,
        completed,
        total,
        halt,
        diff,
        latest_frame: final_frame,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use semantic_ir::NodeState;

    fn sample_btn(handle: u32, label: &str) -> SemanticNode {
        SemanticNode {
            ir_id: 0,
            stable_key: handle as u64,
            handle: Some(handle),
            role: SemanticRole::Button,
            label: label.into(),
            value: None,
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(0.0, 0.0, 100.0, 32.0),
            z_index: 0,
            stacking_layer: 1,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children: vec![],
        }
    }

    #[test]
    fn domain_allowlist_and_denylist_prevent_subdomain_spoofing() {
        let policy = SafetyPolicy {
            allowed_domains: vec!["github.com".into()],
            ..Default::default()
        };
        assert!(policy.check_url("https://github.com/servo/servo").is_ok());
        assert!(policy.check_url("https://api.github.com/repos").is_ok());
        // Must NOT match spoofing domain or bypass via FQDN trailing dot or dangerous schemes!
        assert!(policy.check_url("https://evil-github.com/phish").is_err());
        assert!(policy.check_url("https://github.com.evil.net/").is_err());
        assert!(policy.check_url("https://github.com./servo/servo").is_ok());
        assert!(policy.check_url("file:///etc/passwd").is_err());
        assert!(policy.check_url("javascript:alert(1)").is_err());
        assert!(policy.check_url("data:text/html,<h1>hi</h1>").is_err());

        let block_policy = SafetyPolicy {
            blocked_domains: vec!["evil.example".into()],
            ..Default::default()
        };
        assert!(block_policy
            .check_url("https://evil.example./steal")
            .is_err());
        assert!(block_policy
            .check_url("https://sub.evil.example./steal")
            .is_err());
        assert!(block_policy.check_url("file:///etc/hosts").is_err());

        // Cross-origin iframe target MUST be checked against allowed_domains / blocked_domains!
        let mut iframe_policy = SafetyPolicy {
            allowed_domains: vec!["shop.example".into()],
            ..Default::default()
        };
        let mut iframe_btn = sample_btn(9, "Embedded Pay");
        iframe_btn.frame_origin = Some("https://evil-widget.example".into());
        assert!(matches!(
            iframe_policy.evaluate_action(
                &ActionOp::Click { id: 9 },
                Some(&iframe_btn),
                "https://shop.example/checkout",
                None
            ),
            PolicyDecision::Deny(msg) if msg.contains("cross-origin iframe blocked")
        ));
    }

    #[test]
    fn word_boundary_risk_detection_avoids_false_positives_and_enforces_approval_flow() {
        let mut policy = SafetyPolicy {
            require_approval_for_payments: true,
            require_approval_for_deletions: true,
            ..Default::default()
        };
        // "Display Settings" contains substring "pay" ONLY inside "display" -> MUST be allowed!
        let safe_btn = sample_btn(1, "Display Settings");
        assert_eq!(
            policy.evaluate_action(
                &ActionOp::Click { id: 1 },
                Some(&safe_btn),
                "https://app.example/settings",
                None
            ),
            PolicyDecision::Allow
        );

        // "Continue to Payment" / "Pay $89.00" MUST require approval!
        let pay_btn = sample_btn(10, "Pay $89.00");
        let pending = match policy.evaluate_action(
            &ActionOp::Click { id: 10 },
            Some(&pay_btn),
            "https://shop.example/cart",
            None,
        ) {
            PolicyDecision::RequireApproval(p) => p,
            other => panic!("expected RequireApproval, got {other:?}"),
        };
        assert_eq!(pending.category, RiskCategory::Payment);

        // Unapproved random token still blocked
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::Click { id: 10 },
                Some(&pay_btn),
                "https://shop.example/cart",
                Some("fake_token")
            ),
            PolicyDecision::RequireApproval(_)
        ));

        // After human approves token for `pay_btn` -> MUST NOT authorize a different risky action (e.g. Delete)!
        assert!(policy.approve_token(&pending.token));
        let del_btn = sample_btn(11, "Delete Workspace");
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::Click { id: 11 },
                Some(&del_btn),
                "https://shop.example/cart",
                Some(&pending.token)
            ),
            PolicyDecision::RequireApproval(p) if p.category == RiskCategory::Deletion
        ));
        // MUST NOT authorize the same label on a different URL either!
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::Click { id: 10 },
                Some(&pay_btn),
                "https://attacker.example/cart",
                Some(&pending.token)
            ),
            PolicyDecision::RequireApproval(_)
        ));
        // Original approved action on original URL succeeds once, then token is consumed!
        assert_eq!(
            policy.evaluate_action(
                &ActionOp::Click { id: 10 },
                Some(&pay_btn),
                "https://shop.example/cart",
                Some(&pending.token)
            ),
            PolicyDecision::Allow
        );
        // Token cannot be replayed!
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::Click { id: 10 },
                Some(&pay_btn),
                "https://shop.example/cart",
                Some(&pending.token)
            ),
            PolicyDecision::RequireApproval(_)
        ));
    }

    #[test]
    fn scroll_action_op_defaults_omitted_axes_to_zero() {
        let vertical: ActionOp =
            serde_json::from_str(r#"{"op":"scroll","dy_px":800}"#).expect("scroll without dx_px");
        assert_eq!(
            vertical,
            ActionOp::Scroll {
                id: None,
                dx_px: 0.0,
                dy_px: 800.0
            }
        );
        let horizontal: ActionOp = serde_json::from_str(r#"{"op":"scroll","id":4,"dx_px":120}"#)
            .expect("scroll without dy_px");
        assert_eq!(
            horizontal,
            ActionOp::Scroll {
                id: Some(4),
                dx_px: 120.0,
                dy_px: 0.0
            }
        );
    }

    #[test]
    fn ssrf_cloud_metadata_always_blocked_and_private_networks_opt_in() {
        let default_policy = SafetyPolicy::default();
        for metadata in [
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.170.2/v2/credentials",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.goog/",
        ] {
            assert!(
                default_policy.check_url(metadata).is_err(),
                "cloud metadata URL must always be blocked: {metadata}"
            );
        }
        // Loopback stays open by default for local dev servers.
        assert!(default_policy.check_url("http://127.0.0.1:8080/").is_ok());
        assert!(default_policy.check_url("http://localhost:3000/").is_ok());

        // Opt-in block_private_networks blocks loopback + RFC1918 + ULA/link-local.
        let strict = SafetyPolicy {
            block_private_networks: true,
            ..Default::default()
        };
        for priv_url in [
            "http://127.0.0.1:8080/",
            "http://localhost:3000/",
            "http://10.0.0.5/admin",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://[::1]:7331/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
        ] {
            assert!(
                strict.check_url(priv_url).is_err(),
                "private URL must be blocked when block_private_networks=true: {priv_url}"
            );
        }
        assert!(strict.check_url("https://example.com/").is_ok());

        // Full-origin rule enforces exact scheme, host, and port!
        let origin_policy = SafetyPolicy {
            allowed_domains: vec!["https://app.example:8443".into()],
            ..Default::default()
        };
        assert!(origin_policy
            .check_url("https://app.example:8443/ok")
            .is_ok());
        assert!(origin_policy
            .check_url("http://app.example:8443/downgrade")
            .is_err());
        assert!(origin_policy
            .check_url("https://app.example:9000/other-port")
            .is_err());
        assert!(origin_policy
            .check_url("https://sub.app.example:8443/sub")
            .is_err());
    }

    #[test]
    fn keypress_password_gate_menuitem_risk_and_approval_invalidation() {
        let mut policy = SafetyPolicy {
            require_approval_for_logins: true,
            require_approval_for_payments: true,
            ..Default::default()
        };
        let mut pw_node = sample_btn(1, "Password");
        pw_node.role = SemanticRole::Input(InputKind::Password);
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::KeyPress {
                    id: Some(1),
                    key: "a".into(),
                },
                Some(&pw_node),
                "https://app.example/login",
                None,
            ),
            PolicyDecision::RequireApproval(p) if p.category == RiskCategory::Authentication
        ));

        let menu_pay = SemanticNode {
            role: SemanticRole::MenuItem,
            label: "Confirm Payment".into(),
            ..pw_node.clone()
        };
        let pending = match policy.evaluate_action(
            &ActionOp::Click { id: 2 },
            Some(&menu_pay),
            "https://shop.example/checkout",
            None,
        ) {
            PolicyDecision::RequireApproval(p) => p,
            other => panic!("expected MenuItem payment approval, got {other:?}"),
        };
        assert!(policy.approve_token(&pending.token));
        // Mutating another step invalidates all pending/approved tokens.
        policy.invalidate_approvals();
        assert!(matches!(
            policy.evaluate_action(
                &ActionOp::Click { id: 2 },
                Some(&menu_pay),
                "https://shop.example/checkout",
                Some(&pending.token),
            ),
            PolicyDecision::RequireApproval(_)
        ));
    }

    #[test]
    fn wave2_validate_select_option_rejects_disabled_and_ambiguous_options() {
        let boxed = backend_trait::RawLayoutBox {
            select_options: vec![
                "Free Plan".into(),
                "Pro  Plan".into(),
                "Enterprise".into(),
                "Enterprise".into(),
            ],
            select_option_values: vec![
                "free".into(),
                "pro".into(),
                "ent_us".into(),
                "ent_eu".into(),
            ],
            select_option_disabled: vec![true, false, false, false],
            ..Default::default()
        };

        assert!(
            validate_select_option(&boxed, "Free Plan").is_err(),
            "disabled option must be rejected before fill_form mutates earlier fields"
        );
        assert!(
            validate_select_option(&boxed, "Pro Plan").is_ok(),
            "whitespace-normalized enabled option must match"
        );
        assert!(
            validate_select_option(&boxed, "Enterprise").is_err(),
            "ambiguous duplicate option labels with distinct values must be rejected"
        );
        assert!(
            validate_select_option(&boxed, "ent_eu").is_ok(),
            "disambiguating by option value must succeed"
        );
    }
}
