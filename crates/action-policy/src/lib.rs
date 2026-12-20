use backend_trait::{BackendError, EngineBackend, EngineCommand};
use diff_engine::SettleDiffEngine;
use extractor::SemanticExtractor;
use semantic_ir::{
    BatchSummary, InputKind, Rect, SemanticDiff, SemanticFrame, SemanticNode, SemanticRole,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

/// High-level semantic agent action (node-ID addressed + `<canvas>` coordinate fallback).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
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
        let risk = self.classify_risk(op, target);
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
    ) -> Option<(RiskCategory, String)> {
        let node = target?;
        let label_lower = node.label.to_ascii_lowercase();

        // Authentication risk: filling password fields or clicking sign-in/login buttons
        if self.require_approval_for_logins {
            if matches!(op, ActionOp::Fill { .. })
                && node.role == SemanticRole::Input(InputKind::Password)
            {
                return Some((
                    RiskCategory::Authentication,
                    format!(
                        "fill password input #{} \"{}\"",
                        node.handle.unwrap_or(0),
                        node.label
                    ),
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
                    format!(
                        "click authentication control #{} \"{}\"",
                        node.handle.unwrap_or(0),
                        node.label
                    ),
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
                format!(
                    "click payment control #{} \"{}\"",
                    node.handle.unwrap_or(0),
                    node.label
                ),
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
                format!(
                    "click destructive control #{} \"{}\"",
                    node.handle.unwrap_or(0),
                    node.label
                ),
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
    TargetNotFound { id: u32 },
    TargetNotVisible { id: u32 },
    TargetDisabled { id: u32 },
    OccludedBy { id: u32, occluder: String },
    UnexpectedLayoutShift { id: u32, shift_px: f32 },
    PolicyDenied { message: String },
    ApprovalRequired { pending: PendingApproval },
    BackendError { message: String },
}

impl BatchHalt {
    pub fn short_description(&self) -> String {
        match self {
            Self::TargetNotFound { id } => format!("#{id} not found"),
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

    let mut completed = 0u32;
    let mut halt: Option<BatchHalt> = None;

    for (idx, op) in ops.iter().enumerate() {
        let raw = backend.layout_frame()?;
        // Use preview extraction so intermediate validation steps do NOT inflate `frame.version`.
        let cur_frame = extractor.extract_preview(&raw, now_ms + idx as u64);

        // Reject non-finite floating-point coordinates/deltas before dispatching.
        match op {
            ActionOp::ClickAt { x_pct, y_pct } if !x_pct.is_finite() || !y_pct.is_finite() => {
                halt = Some(BatchHalt::BackendError {
                    message: "click_at coordinates must be finite numbers".into(),
                });
                break;
            }
            ActionOp::Scroll { dx_px, dy_px, .. } if !dx_px.is_finite() || !dy_px.is_finite() => {
                halt = Some(BatchHalt::BackendError {
                    message: "scroll deltas must be finite numbers".into(),
                });
                break;
            }
            _ => {}
        }

        // Pre-step validation for node-targeted operations.
        let target_handle = match op {
            ActionOp::Click { id }
            | ActionOp::Fill { id, .. }
            | ActionOp::Select { id, .. }
            | ActionOp::Check { id, .. } => Some(*id),
            ActionOp::KeyPress { id, .. } | ActionOp::Scroll { id, .. } => *id,
            ActionOp::ClickAt { .. } | ActionOp::Navigate { .. } => None,
        };

        let mut resolved_key = None;
        let mut target_node_cloned: Option<SemanticNode> = None;

        if let Some(id) = target_handle {
            let Some(key) = extractor.registry.key_for_handle(id) else {
                halt = Some(BatchHalt::TargetNotFound { id });
                break;
            };
            // Check exact occlusion in the live layout tree FIRST!
            if let Some(occluder) = extractor.check_target_occlusion(&raw, key) {
                halt = Some(BatchHalt::OccludedBy { id, occluder });
                break;
            }
            let Some(node) = cur_frame.node_by_handle(id) else {
                halt = Some(BatchHalt::TargetNotVisible { id });
                break;
            };
            if node.state.disabled
                || (matches!(op, ActionOp::Fill { .. } | ActionOp::Select { .. })
                    && node.state.readonly)
            {
                halt = Some(BatchHalt::TargetDisabled { id });
                break;
            }
            // Layout shift guard (only after step 0, and skipped for Scroll ops).
            if idx > 0 && !matches!(op, ActionOp::Scroll { .. }) {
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
                        break;
                    }
                }
            }
            resolved_key = Some(key);
            target_node_cloned = Some(node.clone());
        }

        // Policy evaluation (domain rules & risky-action approval gate).
        match policy.evaluate_action(op, target_node_cloned.as_ref(), &raw.url, approval_token) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(message) => {
                halt = Some(BatchHalt::PolicyDenied { message });
                break;
            }
            PolicyDecision::RequireApproval(pending) => {
                halt = Some(BatchHalt::ApprovalRequired { pending });
                break;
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
        };

        if let Err(err) = backend.execute(cmd) {
            halt = Some(BatchHalt::BackendError {
                message: err.to_string(),
            });
            break;
        }
        completed += 1;

        // If the caller intentionally scrolled or navigated within this batch, refresh
        // `initial_rects` so expected scroll movement does not trigger a false layout-shift halt
        // on subsequent steps in the same batch.
        if matches!(op, ActionOp::Scroll { .. } | ActionOp::Navigate { .. }) {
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
