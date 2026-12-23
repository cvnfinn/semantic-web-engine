use backend_trait::{BackendError, EngineBackend, EngineCommand, RawLayoutFrame, RawNodeKey};
use diff_engine::SettleDiffEngine;
use extractor::{row_text, SemanticExtractor};
pub use extractor::{Target, TargetRole};
use semantic_ir::{
    BatchSummary, InputKind, Rect, SemanticDiff, SemanticFrame, SemanticNode, SemanticRole,
};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::iter::successors;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

/// High-level semantic agent action (addressed by node ID or by label, with a coordinate fallback
/// for `<canvas>`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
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
    /// `op` on the control that `target` names. The `id` inside `op` is not used.
    #[serde(skip)]
    At {
        target: Target,
        op: Box<ActionOp>,
    },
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
            Self::ClickAt { .. } | Self::Navigate { .. } | Self::At { .. } => None,
        }
    }

    fn id_mut(&mut self) -> Option<&mut u32> {
        match self {
            Self::Click { id }
            | Self::Fill { id, .. }
            | Self::Select { id, .. }
            | Self::Check { id, .. } => Some(id),
            Self::KeyPress { id, .. } | Self::Scroll { id, .. } => Some(id.get_or_insert(0)),
            Self::ClickAt { .. } | Self::Navigate { .. } | Self::At { .. } => None,
        }
    }
}

/// Reads `{"op": "click", "id": 3}` or `{"op": "click", "target": {"role": .., "label": ..}}`.
impl<'de> Deserialize<'de> for ActionOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = serde_json::Map::deserialize(deserializer)?;
        // Some clients send every field, with null for the ones they do not use.
        fields.retain(|_, value| !value.is_null());
        for field in ["role", "label", "row", "under"] {
            if fields.contains_key(field) {
                return Err(D::Error::custom(format!(
                    "put `{field}` inside `target` and leave out `id`"
                )));
            }
        }
        let mut target = fields.remove("target");
        if let Some(target) = target.as_mut().and_then(|t| t.as_object_mut()) {
            target.retain(|_, value| !value.is_null());
        }
        if target.is_some() && fields.insert("id".into(), 0.into()).is_some() {
            return Err(D::Error::custom("give `id` or `target`, not both"));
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
pub struct SafetyPolicy {
    /// If non-empty, only hosts matching these domains (exact or subdomain) are permitted.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Hosts matching these domains are always denied.
    #[serde(default)]
    pub blocked_domains: Vec<String>,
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
}

fn default_shift_fraction() -> f32 {
    0.25
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            require_approval_for_payments: false,
            require_approval_for_deletions: false,
            require_approval_for_logins: false,
            max_layout_shift_fraction: default_shift_fraction(),
            pending_approvals: HashMap::new(),
            approved_tokens: HashSet::new(),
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
    /// Marks a previously requested approval token as approved by a human operator.
    pub fn approve_token(&mut self, token: &str) -> bool {
        if self.pending_approvals.contains_key(token) {
            self.approved_tokens.insert(token.to_string());
            true
        } else {
            false
        }
    }

    pub fn check_url(&self, raw_url: &str) -> Result<(), String> {
        let Ok(parsed) = url::Url::parse(raw_url) else {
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
        // Built-in local fixture scheme is permitted unless explicitly restricted by domain rules.
        if scheme == "fixture" && self.allowed_domains.is_empty() && self.blocked_domains.is_empty()
        {
            return Ok(());
        }
        if self.blocked_domains.iter().any(|d| host_matches(&host, d)) {
            return Err(format!("domain `{host}` is blocked by safety policy"));
        }
        if !self.allowed_domains.is_empty()
            && !self.allowed_domains.iter().any(|d| host_matches(&host, d))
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
        let (op, place) = match op {
            ActionOp::At { target, op } => (&**op, Some(target)),
            _ => (op, None),
        };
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
            }
        }

        // 2. Check risky action approval gates.
        let risk = self.classify_risk(op, target, place);
        if let Some((category, summary)) = risk {
            // Approval token MUST be explicitly approved AND strictly bound to the exact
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
                    return PolicyDecision::Allow;
                }
            }
            // Cap unapproved pending token accumulation to prevent unbounded memory growth.
            if self.pending_approvals.len() >= 1024 {
                self.pending_approvals
                    .retain(|k, _| self.approved_tokens.contains(k));
            }
            let token = format!("apr_{}", Uuid::new_v4().simple());
            let pending = PendingApproval {
                token: token.clone(),
                category,
                action_summary: summary,
                url: current_url.to_string(),
            };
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
        // An approval is for one record. A row says which, and unlike the `#id` it stays the same
        // when the page redraws.
        let mut name = match place
            .and_then(|p| p.row.as_ref())
            .filter(|row| !row.is_empty())
        {
            Some(row) => format!("{label:?} in row {row:?}"),
            None => format!("#{} \"{label}\"", node.handle.unwrap_or(0)),
        };
        if let Some(heading) = place.and_then(|p| p.under.as_ref()) {
            name += &format!(" under {heading:?}");
        }
        let label_lower = node.label.to_ascii_lowercase();

        // Authentication risk: filling password fields or clicking sign-in/login buttons
        if self.require_approval_for_logins {
            if matches!(op, ActionOp::Fill { .. })
                && node.role == SemanticRole::Input(InputKind::Password)
            {
                return Some((
                    RiskCategory::Authentication,
                    format!("fill password input {name}"),
                ));
            }
            if matches!(op, ActionOp::Click { .. })
                && matches!(node.role, SemanticRole::Button | SemanticRole::Link)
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
            && matches!(node.role, SemanticRole::Button | SemanticRole::Link)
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

/// Strict domain matching: `host == rule` or `host.ends_with(".rule")`.
/// Strips trailing FQDN dots (e.g. `evil.com.`) and URL wrappers so trailing-dot spoofing cannot bypass rules.
fn host_matches(host: &str, rule: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let rule_host = if let Ok(parsed) = url::Url::parse(rule.trim()) {
        parsed.host_str().unwrap_or(rule).to_string()
    } else {
        rule.to_string()
    };
    let r = rule_host
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty() || r.is_empty() {
        return false;
    }
    h == r || h.ends_with(&format!(".{r}"))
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
            Self::BackendError { message } => format!("backend error: {message}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BatchExecutionResult {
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
    let named = matches!(step, ActionOp::At { .. });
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
                candidates: found.candidates,
            });
        };
        if let Some(read) = read.filter(|read| read.matched_by == found.matched_by) {
            return Ok(Located {
                found: control.clone(),
                ..read
            });
        }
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
    let total = ops.len() as u32;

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
    let ids: Vec<u32> = ops.iter().filter_map(ActionOp::id).collect();
    if !ids.is_empty() && ops.iter().any(|op| matches!(op, ActionOp::At { .. })) {
        let raw = backend.layout_frame()?;
        for id in ids {
            if let Some(key) = extractor.registry.key_for_handle(id) {
                rows.insert(id, row_text(&raw, key));
            }
        }
    }
    let mut moved = false;

    let mut completed = 0u32;
    let mut halt: Option<BatchHalt> = None;

    let mut idx = 0;
    let mut tries = 0;
    let mut scrolled = false;
    while let Some(step) = ops.get(idx) {
        if let Some(reason) = &halt {
            let pause = PAUSES_MS.get(tries).filter(|_| can_pass(reason, step, idx));
            let Some(&ms) = pause else { break };
            std::thread::sleep(Duration::from_millis(ms));
            tries += 1;
            halt = None;
        }
        let mut raw = backend.layout_frame()?;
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
        let described = located.as_ref().map(|l| ActionOp::At {
            target: l.found.clone(),
            op: Box::new(op.clone()),
        });
        match policy.evaluate_action(
            described.as_ref().unwrap_or(op),
            target_node_cloned.as_ref(),
            &raw.url,
            approval_token,
        ) {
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
            ActionOp::At { .. } => unreachable!("replaced by the op it wraps"),
        };

        let ran = match &located {
            Some(found) => backend.execute_if_same(cmd, &found.matched_by, &found.texts),
            None => backend.execute(cmd).map(|()| true),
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
                left.iter().all(was_there)
            }),
            _ => false,
        };
        let undone = matches!(ran, Ok(false) | Err(BackendError::InvalidAction { .. }));
        if let Some(before) = before.filter(|_| undone) {
            // An approval used up above was for an op that did not run.
            *policy = before;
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
            Err(err) => {
                let reason = match err {
                    BackendError::InvalidAction { reason, .. } => reason,
                    BackendError::NodeNotFound(_) if located.is_some() => {
                        "the page took it out as the mouse went down, so it may not have been clicked"
                            .into()
                    }
                    err => err.to_string(),
                };
                let id = target_handle.map_or(String::new(), |id| format!("#{id}: "));
                halt = Some(BatchHalt::BackendError {
                    message: id + &reason,
                });
                continue;
            }
        }
        completed += 1;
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
    let final_frame = extractor.extract(&final_raw, now_ms + elapsed_ms.max(1));
    let batch_summary = BatchSummary {
        completed,
        total,
        halted_reason: halt.as_ref().map(|h| h.short_description()),
    };
    let diff =
        diff_engine.commit_action_frame(final_frame.clone(), elapsed_ms, Some(batch_summary));

    Ok(BatchExecutionResult {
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
}
