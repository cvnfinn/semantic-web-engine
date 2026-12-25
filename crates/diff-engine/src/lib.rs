use semantic_ir::{
    AlertKind, BatchSummary, DiffOp, NodeFieldDelta, NodeSubtree, Rect, RegionKind, SemanticAlert,
    SemanticDiff, SemanticFrame, SemanticNode, SemanticRole,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct DiffConfig {
    /// Suppress geometry micro-shifts below this CSS-pixel threshold (animation/hover jitter).
    pub geometry_jitter_px: f32,
    /// Quiet period (ms) with no meaningful changes before emitting a settled diff.
    pub quiet_window_ms: u64,
    /// Hard ceiling (ms) so continuously mutating tickers cannot delay settlement forever.
    pub max_settle_wait_ms: u64,
    /// Emit `Moved` deltas for non-jitter position changes (off by default for tiny layout reflows unless >= move_report_px).
    pub move_report_px: f32,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            geometry_jitter_px: 2.5,
            quiet_window_ms: 120,
            max_settle_wait_ms: 1500,
            move_report_px: 12.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum IngestOutcome {
    /// First frame observed for this tab (send full snapshot).
    Initial,
    /// Still inside a rapid mutation burst; waiting to settle.
    Pending,
    /// Rapid flicker / CSS animation jitter produced zero net semantic change.
    NoiseSuppressed { suppressed_events: u32 },
    /// Page settled; emit compact net diff from previous settled baseline.
    Settled(SemanticDiff),
    /// Major unexpected event (modal, error banner, navigation, occlusion) — push immediately!
    Urgent(SemanticDiff),
}

/// Stateful per-tab diff engine with jitter filtering, settle coalescing, and urgent alert detection.
#[derive(Debug, Default)]
pub struct SettleDiffEngine {
    pub config: DiffConfig,
    baseline: Option<SemanticFrame>,
    pending_meaningful: Option<SemanticFrame>,
    pending_latest: Option<SemanticFrame>,
    burst_start_ms: Option<u64>,
    last_meaningful_ms: Option<u64>,
    suppressed_noise_events: u32,
}

impl SettleDiffEngine {
    pub fn new(config: DiffConfig) -> Self {
        Self {
            config,
            baseline: None,
            pending_meaningful: None,
            pending_latest: None,
            burst_start_ms: None,
            last_meaningful_ms: None,
            suppressed_noise_events: 0,
        }
    }

    pub fn baseline(&self) -> Option<&SemanticFrame> {
        self.baseline.as_ref()
    }

    pub fn reset(&mut self) {
        self.baseline = None;
        self.pending_meaningful = None;
        self.pending_latest = None;
        self.burst_start_ms = None;
        self.last_meaningful_ms = None;
        self.suppressed_noise_events = 0;
    }

    /// Directly commits `frame` as the new baseline and returns the immediate net diff from
    /// the prior baseline (used right after synchronous action batches).
    pub fn commit_action_frame(
        &mut self,
        frame: SemanticFrame,
        settled_ms: u64,
        batch: Option<BatchSummary>,
    ) -> Option<SemanticDiff> {
        let Some(prev) = self.baseline.take() else {
            self.baseline = Some(frame);
            return None;
        };
        let mut diff = compute_semantic_diff(&prev, &frame, settled_ms, batch, &self.config);
        diff.suppressed_noise_events += self.suppressed_noise_events;
        self.suppressed_noise_events = 0;
        self.pending_meaningful = None;
        self.pending_latest = None;
        self.burst_start_ms = None;
        self.last_meaningful_ms = None;
        self.baseline = Some(frame);
        Some(diff)
    }

    /// Ingest a live frame stream tick (`now_ms`), filtering animation jitter, coalescing bursts,
    /// and pushing immediate alerts for major unexpected state changes.
    pub fn ingest(&mut self, frame: SemanticFrame, now_ms: u64) -> IngestOutcome {
        let Some(ref baseline) = self.baseline else {
            self.baseline = Some(frame);
            return IngestOutcome::Initial;
        };

        // Check urgent unexpected changes against baseline first (modals, navigation, errors, occlusion).
        let urgent_alerts = detect_urgent_alerts(baseline, &frame);
        if !urgent_alerts.is_empty() {
            let settled_ms = self
                .burst_start_ms
                .map(|s| now_ms.saturating_sub(s))
                .unwrap_or(0);
            let mut diff = compute_semantic_diff_with_alerts(
                baseline,
                &frame,
                settled_ms,
                None,
                &self.config,
                Some(urgent_alerts),
            );
            diff.suppressed_noise_events += self.suppressed_noise_events;
            self.suppressed_noise_events = 0;
            self.pending_meaningful = None;
            self.pending_latest = None;
            self.burst_start_ms = None;
            self.last_meaningful_ms = None;
            self.baseline = Some(frame);
            return IngestOutcome::Urgent(diff);
        }

        // Compare incoming tick against most recent meaningful frame (or baseline if idle) so
        // cumulative micro-shifts aren't masked while keeping `pending_latest` fresh.
        let reference = self.pending_meaningful.as_ref().unwrap_or(baseline);
        let tick_diff = compute_semantic_diff(reference, &frame, 0, None, &self.config);
        let tick_meaningful = !tick_diff.ops.is_empty();
        self.suppressed_noise_events += tick_diff.suppressed_noise_events;

        if tick_meaningful {
            if self.burst_start_ms.is_none() {
                self.burst_start_ms = Some(now_ms);
            }
            self.last_meaningful_ms = Some(now_ms);
            self.pending_meaningful = Some(frame.clone());
            self.pending_latest = Some(frame);
        } else {
            self.suppressed_noise_events += 1;
            if self.burst_start_ms.is_some() {
                self.pending_latest = Some(frame);
            }
        }

        // Check settle conditions: quiet window reached OR max_settle_wait_ms ceiling hit.
        if let (Some(burst_start), Some(last_chg)) = (self.burst_start_ms, self.last_meaningful_ms)
        {
            let quiet_elapsed = now_ms.saturating_sub(last_chg);
            let total_elapsed = now_ms.saturating_sub(burst_start);
            if quiet_elapsed >= self.config.quiet_window_ms
                || total_elapsed >= self.config.max_settle_wait_ms
            {
                self.pending_meaningful = None;
                let latest = self.pending_latest.take().unwrap();
                let mut net_diff =
                    compute_semantic_diff(baseline, &latest, total_elapsed, None, &self.config);
                let suppressed = self.suppressed_noise_events + net_diff.suppressed_noise_events;
                net_diff.suppressed_noise_events = suppressed;
                self.suppressed_noise_events = 0;
                self.burst_start_ms = None;
                self.last_meaningful_ms = None;

                if net_diff.is_empty() {
                    // Rapid A -> B -> A oscillation collapsed cleanly to zero net diff!
                    return IngestOutcome::NoiseSuppressed {
                        suppressed_events: suppressed,
                    };
                }
                self.baseline = Some(latest);
                return IngestOutcome::Settled(net_diff);
            }
            return IngestOutcome::Pending;
        }

        IngestOutcome::NoiseSuppressed {
            suppressed_events: tick_diff.suppressed_noise_events + 1,
        }
    }

    /// Poll time progression without a new frame to flush a settled pending burst once quiet_window elapses.
    pub fn flush_if_settled(&mut self, now_ms: u64) -> Option<IngestOutcome> {
        let baseline = self.baseline.as_ref()?;
        let burst_start = self.burst_start_ms?;
        let last_chg = self.last_meaningful_ms?;
        let quiet_elapsed = now_ms.saturating_sub(last_chg);
        let total_elapsed = now_ms.saturating_sub(burst_start);
        if quiet_elapsed < self.config.quiet_window_ms
            && total_elapsed < self.config.max_settle_wait_ms
        {
            return None;
        }
        self.pending_meaningful = None;
        let latest = self.pending_latest.take()?;
        let mut net_diff =
            compute_semantic_diff(baseline, &latest, total_elapsed, None, &self.config);
        let suppressed = self.suppressed_noise_events + net_diff.suppressed_noise_events;
        net_diff.suppressed_noise_events = suppressed;
        self.suppressed_noise_events = 0;
        self.burst_start_ms = None;
        self.last_meaningful_ms = None;
        if net_diff.is_empty() {
            return Some(IngestOutcome::NoiseSuppressed {
                suppressed_events: suppressed,
            });
        }
        self.baseline = Some(latest);
        Some(IngestOutcome::Settled(net_diff))
    }
}

/// Pure structural diff between two `SemanticFrame` snapshots.
pub fn compute_semantic_diff(
    prev: &SemanticFrame,
    next: &SemanticFrame,
    settled_ms: u64,
    batch: Option<BatchSummary>,
    cfg: &DiffConfig,
) -> SemanticDiff {
    compute_semantic_diff_with_alerts(prev, next, settled_ms, batch, cfg, None)
}

fn compute_semantic_diff_with_alerts(
    prev: &SemanticFrame,
    next: &SemanticFrame,
    settled_ms: u64,
    batch: Option<BatchSummary>,
    cfg: &DiffConfig,
    precomputed_alerts: Option<Vec<SemanticAlert>>,
) -> SemanticDiff {
    let mut ops: Vec<DiffOp> = Vec::new();
    let mut suppressed_noise = 0u32;

    // 1. Viewport / navigation changes.
    let url_chg = (prev.url != next.url).then(|| next.url.clone());
    let title_chg = (prev.title != next.title).then(|| next.title.clone());
    let prev_scroll = prev.viewport.scroll_percentages();
    let next_scroll = next.viewport.scroll_percentages();
    let scroll_chg = (prev_scroll != next_scroll).then_some(next_scroll);
    if url_chg.is_some() || title_chg.is_some() || scroll_chg.is_some() {
        ops.push(DiffOp::ViewportChanged {
            url: url_chg,
            title: title_chg,
            scroll: scroll_chg,
        });
    }

    // Build stable_key indices for O(1) matching.
    let prev_by_key: HashMap<u64, &SemanticNode> =
        prev.nodes.iter().map(|n| (n.stable_key, n)).collect();
    let next_by_key: HashMap<u64, &SemanticNode> =
        next.nodes.iter().map(|n| (n.stable_key, n)).collect();

    // 2. Updates on surviving nodes (emitting fine-grained deltas & filtering micro-jitter).
    for next_node in &next.nodes {
        let Some(prev_node) = prev_by_key.get(&next_node.stable_key) else {
            continue;
        };
        let mut deltas = Vec::new();
        let prev_val = redacted_value(prev_node.role, prev_node.value.as_ref());
        let next_val = redacted_value(next_node.role, next_node.value.as_ref());
        if prev_val != next_val {
            deltas.push(NodeFieldDelta::Value { new: next_val });
        }
        if prev_node.label != next_node.label {
            deltas.push(NodeFieldDelta::Label {
                new: next_node.label.clone(),
            });
        }
        if prev_node.role != next_node.role {
            deltas.push(NodeFieldDelta::Role {
                new: next_node.role,
            });
        }
        if prev_node.href != next_node.href {
            deltas.push(NodeFieldDelta::Href {
                new: next_node.href.clone(),
            });
        }
        if prev_node.placeholder != next_node.placeholder {
            deltas.push(NodeFieldDelta::Placeholder {
                new: next_node.placeholder.clone(),
            });
        }
        if prev_node.clues != next_node.clues {
            deltas.push(NodeFieldDelta::Clues {
                new: next_node.clues.clone(),
            });
        }
        if prev_node.state.checked != next_node.state.checked {
            deltas.push(NodeFieldDelta::Checked {
                new: next_node.state.checked,
            });
        }
        if prev_node.state.disabled != next_node.state.disabled {
            deltas.push(NodeFieldDelta::Disabled {
                new: next_node.state.disabled,
            });
        }
        if prev_node.state.readonly != next_node.state.readonly {
            deltas.push(NodeFieldDelta::Readonly {
                new: next_node.state.readonly,
            });
        }
        if prev_node.state.focused != next_node.state.focused {
            deltas.push(NodeFieldDelta::Focused {
                new: next_node.state.focused,
            });
        }
        if prev_node.state.required != next_node.state.required {
            deltas.push(NodeFieldDelta::Required {
                new: next_node.state.required,
            });
        }
        if prev_node.state.skipped_asset != next_node.state.skipped_asset {
            deltas.push(NodeFieldDelta::SkippedAsset {
                new: next_node.state.skipped_asset,
            });
        }
        if prev_node.state.expanded != next_node.state.expanded {
            deltas.push(NodeFieldDelta::Expanded {
                new: next_node.state.expanded,
            });
        }
        if prev_node.state.selected != next_node.state.selected {
            deltas.push(NodeFieldDelta::Selected {
                new: next_node.state.selected,
            });
        }
        if prev_node.options != next_node.options {
            deltas.push(NodeFieldDelta::Options {
                new: next_node.options.clone(),
            });
        }
        let prev_parent_key = prev_node
            .parent
            .and_then(|pid| prev.node(pid))
            .map(|p| p.stable_key);
        let next_parent_key = next_node
            .parent
            .and_then(|pid| next.node(pid))
            .map(|p| p.stable_key);
        if prev_parent_key != next_parent_key {
            deltas.push(NodeFieldDelta::Reparented {
                new_parent_path: next_node.parent.map(|pid| next.semantic_path(pid)),
            });
        }

        let max_delta_px = rect_max_delta(prev_node.rect_px, next_node.rect_px);
        if max_delta_px > 0.0 && max_delta_px <= cfg.geometry_jitter_px {
            suppressed_noise += 1;
        } else if max_delta_px >= cfg.move_report_px && next_node.handle.is_some() {
            deltas.push(NodeFieldDelta::Moved {
                new_rect_px: next_node.rect_px,
            });
        }

        if !deltas.is_empty() {
            ops.push(DiffOp::Updated {
                handle: next_node.handle,
                stable_key: next_node.stable_key,
                path: next.semantic_path(next_node.ir_id),
                deltas,
            });
        }
    }

    // 3. Removed nodes — collapse entire removed subtrees into their topmost removed ancestor!
    let mut removed_keys: HashSet<u64> = HashSet::new();
    for prev_node in &prev.nodes {
        if !next_by_key.contains_key(&prev_node.stable_key) {
            removed_keys.insert(prev_node.stable_key);
        }
    }
    for prev_node in &prev.nodes {
        if !removed_keys.contains(&prev_node.stable_key) {
            continue;
        }
        // Skip if parent was also removed (it represents the whole removed subtree!).
        if let Some(pid) = prev_node.parent {
            if let Some(parent_node) = prev.node(pid) {
                if removed_keys.contains(&parent_node.stable_key) {
                    continue;
                }
            }
        }
        // Skip noisy removal of top-level landmarks already explained by an occlusion notice
        // (matching `region_stable_key` when present; exact region string fallback otherwise).
        if let SemanticRole::Region(kind) = prev_node.role {
            let exact_region = if prev_node.label.is_empty() {
                kind.short_name().to_string()
            } else {
                format!("{} \"{}\"", kind.short_name(), prev_node.label)
            };
            if next
                .occluded_regions
                .iter()
                .any(|o| match o.region_stable_key {
                    Some(k) => k == prev_node.stable_key,
                    None => o.region == exact_region,
                })
            {
                continue;
            }
        }
        ops.push(DiffOp::Removed {
            handle: prev_node.handle,
            stable_key: prev_node.stable_key,
            path: prev.semantic_path(prev_node.ir_id),
        });
    }

    // 4. Added nodes — emit topmost added ancestors as compact `NodeSubtree`s!
    let mut added_keys: HashSet<u64> = HashSet::new();
    for next_node in &next.nodes {
        if !prev_by_key.contains_key(&next_node.stable_key) {
            added_keys.insert(next_node.stable_key);
        }
    }
    for next_node in &next.nodes {
        if !added_keys.contains(&next_node.stable_key) {
            continue;
        }
        if let Some(pid) = next_node.parent {
            if let Some(parent_node) = next.node(pid) {
                if added_keys.contains(&parent_node.stable_key) {
                    continue;
                }
            }
        }
        let parent_path = next_node.parent.map(|pid| next.semantic_path(pid));
        let subtree = extract_local_subtree(next, next_node.ir_id);
        ops.push(DiffOp::Added {
            parent_path,
            subtree,
        });
    }

    // 5. Occlusion changes.
    if prev.occluded_regions != next.occluded_regions {
        ops.push(DiffOp::OcclusionChanged {
            occluded: next.occluded_regions.clone(),
        });
    }

    let alerts = precomputed_alerts.unwrap_or_else(|| detect_urgent_alerts(prev, next));

    SemanticDiff {
        from_version: prev.version,
        to_version: next.version,
        settled_ms,
        viewport: next.viewport,
        batch,
        ops,
        alerts,
        suppressed_noise_events: suppressed_noise,
    }
}

pub fn detect_urgent_alerts(prev: &SemanticFrame, next: &SemanticFrame) -> Vec<SemanticAlert> {
    let mut alerts = Vec::new();

    if prev.url != next.url {
        alerts.push(SemanticAlert {
            kind: AlertKind::UnexpectedNavigation,
            message: format!("navigated to {}", next.url),
            related_handle: None,
        });
    }

    let prev_by_key: HashMap<u64, &SemanticNode> =
        prev.nodes.iter().map(|n| (n.stable_key, n)).collect();
    for node in &next.nodes {
        let prev_node = prev_by_key.get(&node.stable_key).copied();
        let became_dialog = node.role == SemanticRole::Region(RegionKind::Dialog)
            && prev_node.is_none_or(|p| {
                p.role != SemanticRole::Region(RegionKind::Dialog)
                    || (!p.state.modal && node.state.modal)
            });
        let became_alert = node.role == SemanticRole::Region(RegionKind::Alert)
            && prev_node.is_none_or(|p| p.role != SemanticRole::Region(RegionKind::Alert));
        if became_dialog {
            let msg = if node.label.is_empty() {
                "dialog opened".to_string()
            } else {
                format!("dialog opened: {}", node.label)
            };
            alerts.push(SemanticAlert {
                kind: AlertKind::ModalOpened,
                message: msg,
                related_handle: node.handle,
            });
        } else if became_alert {
            let msg = if node.label.is_empty() {
                "alert banner appeared".to_string()
            } else {
                node.label.clone()
            };
            alerts.push(SemanticAlert {
                kind: AlertKind::ErrorBanner,
                message: msg,
                related_handle: node.handle,
            });
        }
    }

    // Newly occluded landmarks not occluded in `prev` (skip if ModalOpened already alerted,
    // since `! occluded:` already lists every blocked region cleanly without duplicate noise).
    let has_modal_alert = alerts.iter().any(|a| a.kind == AlertKind::ModalOpened);
    if !has_modal_alert {
        for occ in &next.occluded_regions {
            if !prev.occluded_regions.contains(occ) {
                alerts.push(SemanticAlert {
                    kind: AlertKind::RegionsOccluded,
                    message: format!("{} occluded by {}", occ.region, occ.occluded_by),
                    related_handle: None,
                });
                break; // One summary alert avoids repetition alongside `! occluded:`
            }
        }
    }

    alerts
}

fn rect_max_delta(a: Rect, b: Rect) -> f32 {
    (a.x - b.x)
        .abs()
        .max((a.y - b.y).abs())
        .max((a.w - b.w).abs())
        .max((a.h - b.h).abs())
}

fn redacted_value(role: SemanticRole, value: Option<&String>) -> Option<String> {
    if role == SemanticRole::Input(semantic_ir::InputKind::Password) {
        value
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .map(|_| "[redacted]".to_string())
    } else {
        value.cloned()
    }
}

fn extract_local_subtree(frame: &SemanticFrame, root_ir_id: u32) -> NodeSubtree {
    let mut local_nodes = Vec::new();
    let mut visited = HashSet::new();
    fn clone_rec(
        frame: &SemanticFrame,
        ir_id: u32,
        local_parent: Option<u32>,
        depth: usize,
        visited: &mut HashSet<u32>,
        out: &mut Vec<SemanticNode>,
    ) -> Option<u32> {
        if depth > 256 || !visited.insert(ir_id) {
            return None;
        }
        let src = frame.nodes.get(ir_id as usize)?;
        let local_id = out.len() as u32;
        let mut cloned = src.clone();
        cloned.value = redacted_value(cloned.role, cloned.value.as_ref());
        cloned.ir_id = local_id;
        cloned.parent = local_parent;
        cloned.children = Vec::new();
        out.push(cloned);

        let mut local_kids = Vec::with_capacity(src.children.len());
        for &cid in &src.children {
            if let Some(local_child) =
                clone_rec(frame, cid, Some(local_id), depth + 1, visited, out)
            {
                local_kids.push(local_child);
            }
        }
        out[local_id as usize].children = local_kids;
        Some(local_id)
    }
    let root_index =
        clone_rec(frame, root_ir_id, None, 0, &mut visited, &mut local_nodes).unwrap_or(0);
    NodeSubtree {
        nodes: local_nodes,
        root_index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use semantic_ir::{
        HygieneReport, InputKind, LoadingMode, NodeState, OffscreenSummary, ViewportMetrics,
    };

    fn make_frame(version: u64, btn_x: f32, val: &str, with_modal: bool) -> SemanticFrame {
        let mut nodes = vec![SemanticNode {
            ir_id: 0,
            stable_key: 100,
            handle: Some(1),
            role: SemanticRole::Input(InputKind::Text),
            label: "Name".into(),
            value: Some(val.into()),
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(btn_x, 100.0, 200.0, 40.0),
            z_index: 0,
            stacking_layer: 1,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children: vec![],
        }];
        let mut roots = vec![0];
        if with_modal {
            nodes.push(SemanticNode {
                ir_id: 1,
                stable_key: 999,
                handle: None,
                role: SemanticRole::Region(RegionKind::Dialog),
                label: "Verify Address".into(),
                value: None,
                placeholder: None,
                options: vec![],
                clues: vec![],
                rect_px: Rect::new(200.0, 200.0, 600.0, 300.0),
                z_index: 100,
                stacking_layer: 50,
                state: NodeState {
                    modal: true,
                    ..Default::default()
                },
                href: None,
                frame_origin: None,
                parent: None,
                children: vec![],
            });
            roots.push(1);
        }
        SemanticFrame {
            version,
            timestamp_ms: version * 100,
            url: "https://shop.example/cart".into(),
            title: "Cart".into(),
            origin: "https://shop.example".into(),
            viewport: ViewportMetrics::default(),
            loading_mode: LoadingMode::Lean,
            nodes,
            roots,
            occluded_regions: vec![],
            offscreen: OffscreenSummary::default(),
            hygiene: HygieneReport::default(),
        }
    }

    #[test]
    fn suppresses_animation_jitter_and_coalesces_bursts_on_settle() {
        let mut engine = SettleDiffEngine::new(DiffConfig {
            geometry_jitter_px: 3.0,
            quiet_window_ms: 100,
            max_settle_wait_ms: 1000,
            move_report_px: 12.0,
        });
        assert_eq!(
            engine.ingest(make_frame(1, 50.0, "A", false), 0),
            IngestOutcome::Initial
        );

        // 1.5px jitter should be completely suppressed!
        assert!(matches!(
            engine.ingest(make_frame(2, 51.5, "A", false), 30),
            IngestOutcome::NoiseSuppressed { .. }
        ));

        // Rapid typing burst: "A" -> "Al" -> "Alice"
        assert_eq!(
            engine.ingest(make_frame(3, 50.0, "Al", false), 50),
            IngestOutcome::Pending
        );
        assert_eq!(
            engine.ingest(make_frame(4, 50.0, "Alice", false), 90),
            IngestOutcome::Pending
        );

        // Before quiet_window elapses: still pending
        assert_eq!(engine.flush_if_settled(150), None);

        // After quiet_window (90 + 100 = 190): settles cleanly to ONE net diff `"Alice"`!
        let settled = engine.flush_if_settled(200).unwrap();
        match settled {
            IngestOutcome::Settled(diff) => {
                assert_eq!(diff.from_version, 1);
                assert_eq!(diff.to_version, 4);
                assert_eq!(diff.ops.len(), 1);
                match &diff.ops[0] {
                    DiffOp::Updated { handle, deltas, .. } => {
                        assert_eq!(*handle, Some(1));
                        assert_eq!(
                            deltas,
                            &vec![NodeFieldDelta::Value {
                                new: Some("Alice".into())
                            }]
                        );
                    }
                    other => panic!("unexpected op: {other:?}"),
                }
            }
            other => panic!("expected Settled, got {other:?}"),
        }
    }

    #[test]
    fn pushes_urgent_alert_immediately_when_modal_appears() {
        let mut engine = SettleDiffEngine::default();
        assert_eq!(
            engine.ingest(make_frame(1, 50.0, "A", false), 0),
            IngestOutcome::Initial
        );
        let outcome = engine.ingest(make_frame(2, 50.0, "A", true), 20);
        match outcome {
            IngestOutcome::Urgent(diff) => {
                assert!(diff.alerts.iter().any(|a| a.kind == AlertKind::ModalOpened));
            }
            other => panic!("expected Urgent, got {other:?}"),
        }
    }

    #[test]
    fn oscillation_a_b_a_collapses_to_noise_suppressed() {
        let mut engine = SettleDiffEngine::new(DiffConfig {
            quiet_window_ms: 50,
            ..Default::default()
        });
        assert_eq!(
            engine.ingest(make_frame(1, 50.0, "A", false), 0),
            IngestOutcome::Initial
        );
        assert_eq!(
            engine.ingest(make_frame(2, 50.0, "B", false), 10),
            IngestOutcome::Pending
        );
        assert_eq!(
            engine.ingest(make_frame(3, 50.0, "A", false), 20),
            IngestOutcome::Pending
        );
        let settled = engine.flush_if_settled(100).unwrap();
        assert!(matches!(settled, IngestOutcome::NoiseSuppressed { .. }));
    }

    #[test]
    fn tracks_select_options_readonly_deltas_and_exact_occluded_region_removal() {
        let mut f1 = make_frame(1, 50.0, "CA", false);
        f1.nodes[0].role = SemanticRole::Select;
        f1.nodes[0].options = vec!["CA".into(), "NY".into()];
        f1.nodes[0].state.readonly = false;
        // Two sections: sec "Summary" (will be occluded) and sec "Promo" (will be genuinely removed!)
        f1.nodes.push(SemanticNode {
            ir_id: 1,
            stable_key: 201,
            handle: None,
            role: SemanticRole::Region(RegionKind::Section),
            label: "Summary".into(),
            value: None,
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(0.0, 200.0, 500.0, 200.0),
            z_index: 0,
            stacking_layer: 2,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children: vec![],
        });
        f1.nodes.push(SemanticNode {
            ir_id: 2,
            stable_key: 202,
            handle: None,
            role: SemanticRole::Region(RegionKind::Section),
            label: "Promo".into(),
            value: None,
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(500.0, 200.0, 500.0, 200.0),
            z_index: 0,
            stacking_layer: 3,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children: vec![],
        });
        f1.roots = vec![0, 1, 2];

        let mut f2 = make_frame(2, 50.0, "TX", false);
        f2.nodes[0].role = SemanticRole::Select;
        f2.nodes[0].options = vec!["TX".into(), "WA".into()];
        f2.nodes[0].state.readonly = true;
        // Summary is occluded (not in f2.nodes, listed in occluded_regions); Promo is genuinely deleted!
        f2.occluded_regions = vec![semantic_ir::OcclusionNotice {
            region: "sec \"Summary\"".into(),
            occluded_by: "banner".into(),
            region_stable_key: Some(201),
        }];

        let diff = compute_semantic_diff(&f1, &f2, 10, None, &DiffConfig::default());
        let updated = diff
            .ops
            .iter()
            .find_map(|op| match op {
                DiffOp::Updated { deltas, .. } => Some(deltas),
                _ => None,
            })
            .expect("updated op");
        assert!(updated.contains(&NodeFieldDelta::Readonly { new: true }));
        assert!(updated.contains(&NodeFieldDelta::Options {
            new: vec!["TX".into(), "WA".into()]
        }));

        // `sec "Promo"` MUST appear as Removed, while occluded `sec "Summary"` is suppressed!
        let removed_paths: Vec<&str> = diff
            .ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Removed { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            removed_paths.iter().any(|p| p.contains("Promo")),
            "removed: {removed_paths:?}"
        );
        assert!(
            !removed_paths.iter().any(|p| p.contains("Summary")),
            "removed: {removed_paths:?}"
        );
    }

    #[test]
    fn redacts_password_values_and_matches_occlusion_by_stable_key() {
        let mut f1 = make_frame(1, 50.0, "", false);
        f1.nodes[0].role = SemanticRole::Input(InputKind::Password);
        f1.nodes[0].value = Some("".into());
        for (idx, key) in [(1u32, 301u64), (2u32, 302u64)] {
            f1.nodes.push(SemanticNode {
                ir_id: idx,
                stable_key: key,
                handle: None,
                role: SemanticRole::Region(RegionKind::Section),
                label: "Summary".into(),
                value: None,
                placeholder: None,
                options: vec![],
                clues: vec![],
                rect_px: Rect::new(0.0, 200.0, 400.0, 100.0),
                z_index: 0,
                stacking_layer: 1,
                state: NodeState::default(),
                href: None,
                frame_origin: None,
                parent: None,
                children: vec![],
            });
        }
        f1.roots = vec![0, 1, 2];

        let mut f2 = make_frame(2, 50.0, "super-secret-pw", false);
        f2.nodes[0].role = SemanticRole::Input(InputKind::Password);
        f2.nodes[0].value = Some("super-secret-pw".into());
        f2.nodes.push(SemanticNode {
            ir_id: 1,
            stable_key: 400,
            handle: Some(2),
            role: SemanticRole::Input(InputKind::Password),
            label: "Confirm".into(),
            value: Some("added-secret-pw".into()),
            placeholder: None,
            options: vec![],
            clues: vec![],
            rect_px: Rect::new(50.0, 160.0, 200.0, 40.0),
            z_index: 0,
            stacking_layer: 1,
            state: NodeState::default(),
            href: None,
            frame_origin: None,
            parent: None,
            children: vec![],
        });
        f2.roots = vec![0, 1];
        f2.occluded_regions = vec![semantic_ir::OcclusionNotice {
            region: "sec \"Summary\"".into(),
            occluded_by: "banner".into(),
            region_stable_key: Some(301),
        }];

        let diff = compute_semantic_diff(&f1, &f2, 10, None, &DiffConfig::default());
        let rendered = format!("{diff:?}");
        assert!(
            !rendered.contains("super-secret-pw"),
            "leaked updated password: {rendered}"
        );
        assert!(
            !rendered.contains("added-secret-pw"),
            "leaked added password: {rendered}"
        );
        assert!(
            rendered.contains("[redacted]"),
            "missing redacted sentinel: {rendered}"
        );

        let removed_keys: Vec<u64> = diff
            .ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Removed { stable_key, .. } => Some(*stable_key),
                _ => None,
            })
            .collect();
        assert_eq!(removed_keys, vec![302]);
    }
}
