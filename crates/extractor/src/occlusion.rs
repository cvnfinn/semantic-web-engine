use semantic_ir::Rect;

#[derive(Debug, Clone)]
pub struct Occluder {
    /// Index into `RawLayoutFrame::boxes` of the occluding element.
    pub source_idx: usize,
    /// Human-readable label of the occluding overlay (e.g. `"modal"`, `"dialog"`, `"cookie banner"`).
    pub label: String,
    pub rect: Rect,
    pub stacking_order: u32,
    /// True if this occluder is a synthetic full-viewport modal backdrop sitting just under `source_idx`.
    pub is_modal_backdrop: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OcclusionAnalysis {
    /// Exact fraction (`0.0..=1.0`) of target area covered by the union of higher-stacking occluders.
    pub covered_fraction: f32,
    /// True if the center hit-test point of `target` is covered by a higher-stacking occluder.
    pub center_occluded: bool,
    /// Label of the primary occluder covering the target (if any).
    pub primary_occluder_label: Option<String>,
}

/// Computes exact 2D union coverage of `target` by `occluders` using coordinate compression.
/// Complexity is O(k^2) where `k` is the number of occluders intersecting `target` (typically 0..5).
/// `is_ancestor(a, b)` returns `true` iff box `a` is an ancestor of box `b`.
pub fn compute_occlusion(
    target: Rect,
    target_idx: usize,
    target_stacking_order: u32,
    occluders: &[Occluder],
    is_ancestor: impl Fn(usize, usize) -> bool,
) -> OcclusionAnalysis {
    let target_area = target.area();
    if target_area <= 0.0 {
        return OcclusionAnalysis {
            covered_fraction: 0.0,
            center_occluded: false,
            primary_occluder_label: None,
        };
    }

    let (cx, cy) = target.center();
    let mut clipped: Vec<(Rect, &Occluder)> = Vec::new();
    let mut center_occluded = false;
    let mut best_label: Option<String> = None;
    let mut best_area = 0.0f32;

    for occ in occluders {
        if occ.source_idx == target_idx {
            continue;
        }
        // Only higher stacking layers occlude lower layers (or equal stacking order if
        // later in paint order, which already gets strictly higher `stacking_order` from layout).
        if occ.stacking_order <= target_stacking_order {
            continue;
        }
        // A descendant never occludes its own enclosing container.
        if is_ancestor(target_idx, occ.source_idx) {
            continue;
        }
        // A modal backdrop never occludes the modal's own descendants.
        // Note: a non-modal opaque ancestor (like `<body>`) CAN legitimately occlude a
        // negative `z-index` descendant whose stacking_order is strictly lower than `<body>`!
        if occ.is_modal_backdrop && is_ancestor(occ.source_idx, target_idx) {
            continue;
        }
        if let Some(inter) = target.intersect(&occ.rect) {
            if occ.rect.contains_point(cx, cy) {
                center_occluded = true;
            }
            let a = inter.area();
            if a > best_area {
                best_area = a;
                best_label = Some(occ.label.clone());
            }
            clipped.push((inter, occ));
        }
    }

    if clipped.is_empty() {
        return OcclusionAnalysis {
            covered_fraction: 0.0,
            center_occluded: false,
            primary_occluder_label: None,
        };
    }

    // Fast path for single occluder (common case: modal backdrop or banner).
    if clipped.len() == 1 {
        let frac = (clipped[0].0.area() / target_area).clamp(0.0, 1.0);
        return OcclusionAnalysis {
            covered_fraction: frac,
            center_occluded,
            primary_occluder_label: best_label,
        };
    }

    // Exact 2D coordinate-compressed union area for multiple overlapping occluders.
    let mut xs = Vec::with_capacity(clipped.len() * 2);
    let mut ys = Vec::with_capacity(clipped.len() * 2);
    for (r, _) in &clipped {
        xs.push(r.x);
        xs.push(r.right());
        ys.push(r.y);
        ys.push(r.bottom());
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup_by(|a, b| (*a - *b).abs() < 1e-3);
    ys.sort_by(|a, b| a.total_cmp(b));
    ys.dedup_by(|a, b| (*a - *b).abs() < 1e-3);

    let mut covered_area = 0.0f32;
    for xi in 0..xs.len().saturating_sub(1) {
        let x0 = xs[xi];
        let x1 = xs[xi + 1];
        let dx = x1 - x0;
        if dx <= 0.0 {
            continue;
        }
        let mx = (x0 + x1) * 0.5;
        for yi in 0..ys.len().saturating_sub(1) {
            let y0 = ys[yi];
            let y1 = ys[yi + 1];
            let dy = y1 - y0;
            if dy <= 0.0 {
                continue;
            }
            let my = (y0 + y1) * 0.5;
            if clipped.iter().any(|(r, _)| r.contains_point(mx, my)) {
                covered_area += dx * dy;
            }
        }
    }

    OcclusionAnalysis {
        covered_fraction: (covered_area / target_area).clamp(0.0, 1.0),
        center_occluded,
        primary_occluder_label: best_label,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_union_coverage_with_two_adjacent_overlays() {
        let target = Rect::new(0.0, 0.0, 100.0, 100.0);
        // Two overlays each cover half (50% + 50% = 100% with slight overlap)
        let occs = vec![
            Occluder {
                source_idx: 10,
                label: "left-drawer".into(),
                rect: Rect::new(0.0, 0.0, 60.0, 100.0),
                stacking_order: 20,
                is_modal_backdrop: false,
            },
            Occluder {
                source_idx: 11,
                label: "right-drawer".into(),
                rect: Rect::new(50.0, 0.0, 50.0, 100.0),
                stacking_order: 21,
                is_modal_backdrop: false,
            },
        ];
        let res = compute_occlusion(target, 1, 5, &occs, |_, _| false);
        assert!((res.covered_fraction - 1.0).abs() < 1e-4);
        assert!(res.center_occluded);
    }

    #[test]
    fn modal_does_not_occlude_its_own_children() {
        let child_rect = Rect::new(300.0, 250.0, 120.0, 40.0);
        let occs = vec![Occluder {
            source_idx: 5,
            label: "modal".into(),
            rect: Rect::new(0.0, 0.0, 1280.0, 800.0),
            stacking_order: 100,
            is_modal_backdrop: true,
        }];
        let res = compute_occlusion(child_rect, 6, 101, &occs, |a, b| a == 5 && b == 6);
        assert_eq!(res.covered_fraction, 0.0);
        assert!(!res.center_occluded);
    }
}
