use crate::cdp::{CdpConnection, ChildTargetSession};
use backend_trait::{
    BackendError, ComputedStyleSummary, DisplayMode, InteractivitySignals, LeanNetworkStats,
    RawLayoutBox, RawLayoutFrame, RawNodeKey, Visibility,
};
use semantic_ir::{LoadingMode, Rect, Rgba, ViewportMetrics};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub const COMPUTED_STYLE_PROPS: &[&str] = &[
    "display",                 // 0
    "visibility",              // 1
    "opacity",                 // 2
    "color",                   // 3
    "background-color",        // 4
    "font-size",               // 5
    "z-index",                 // 6
    "overflow",                // 7
    "overflow-x",              // 8
    "overflow-y",              // 9
    "position",                // 10
    "cursor",                  // 11
    "pointer-events",          // 12
    "content-visibility",      // 13
    "background-image",        // 14
    "clip-path",               // 15
    "clip",                    // 16
    "filter",                  // 17
    "-webkit-text-fill-color", // 18
];

/// Metadata cached from the most recent snapshot so `input.rs` and `peek.rs` can target
/// any `RawNodeKey` natively via CDP with zero JS injection.
#[derive(Debug, Clone)]
pub struct NodeTargetInfo {
    pub key: RawNodeKey,
    pub backend_node_id: i64,
    pub frame_id: String,
    /// CDP flattened session owning `backend_node_id` (main tab session or attached OOPIF session).
    pub session_id: String,
    pub tag: String,
    pub input_type: Option<String>,
    pub rect_vp: Rect,
    pub frame_offset_x: f32,
    pub frame_offset_y: f32,
    pub src: Option<String>,
    pub srcset: Option<String>,
    pub srcset_urls: Vec<String>,
    pub select_options: Vec<SelectOptionInfo>,
    /// The `<iframe>` around the document, if Chrome runs the two in different processes.
    pub frame_owner: Option<Arc<NodeTargetInfo>>,
}

#[derive(Debug, Clone)]
pub struct SelectOptionInfo {
    pub backend_node_id: i64,
    pub text: String,
    pub value: Option<String>,
    pub selected: bool,
    pub disabled: bool,
}

#[derive(Debug, Clone, Default)]
struct AxNodeInfo {
    role: Option<String>,
    name: Option<String>,
    value: Option<String>,
    focused: bool,
    disabled: bool,
    readonly: bool,
    required: bool,
    modal: bool,
    expanded: Option<bool>,
    checked: Option<bool>,
    selected: bool,
    ignored: bool,
}

pub struct SnapshotOutput {
    pub frame: RawLayoutFrame,
    pub targets: HashMap<RawNodeKey, NodeTargetInfo>,
    pub actual_url: String,
}

struct CapturedSessionBundle {
    session_id: String,
    target_id: String,
    target_url: String,
    root_frame_id: String,
    strings: Vec<String>,
    documents: Vec<Value>,
    ax_map: HashMap<i64, AxNodeInfo>,
}

fn capture_session_bundle(
    cdp: &CdpConnection,
    session_id: &str,
    target_id: &str,
    target_url: &str,
    snap_timeout: Duration,
) -> Result<CapturedSessionBundle, BackendError> {
    let snap_val = cdp.send(
        Some(session_id),
        "DOMSnapshot.captureSnapshot",
        json!({
            "computedStyles": COMPUTED_STYLE_PROPS,
            "includePaintOrder": true,
            "includeDOMRects": true,
            "includeBlendedBackgroundColors": true,
            "includeTextColorOpacities": true
        }),
        snap_timeout,
    )?;

    let strings: Vec<String> = snap_val
        .get("strings")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|s| s.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();

    let documents = snap_val
        .get("documents")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| {
            BackendError::Unavailable("DOMSnapshot.captureSnapshot returned no documents".into())
        })?;

    let mut ax_map: HashMap<i64, AxNodeInfo> = HashMap::new();
    if let Ok(ax_val) = cdp.send(
        Some(session_id),
        "Accessibility.getFullAXTree",
        json!({}),
        Duration::from_secs(10),
    ) {
        ingest_ax_tree(&ax_val, &mut ax_map);
    }
    let mut seen_frame_ids: HashSet<String> = HashSet::new();
    for (idx, doc) in documents.iter().enumerate() {
        let fid = str_at(&strings, doc.get("frameId").and_then(|v| v.as_i64()));
        if idx > 0 && !fid.is_empty() && seen_frame_ids.insert(fid.clone()) {
            if let Ok(ax_val) = cdp.send(
                Some(session_id),
                "Accessibility.getFullAXTree",
                json!({ "frameId": fid }),
                Duration::from_secs(5),
            ) {
                ingest_ax_tree(&ax_val, &mut ax_map);
            }
        }
    }

    let root_frame_id = documents
        .first()
        .map(|d| str_at(&strings, d.get("frameId").and_then(|v| v.as_i64())))
        .unwrap_or_default();

    Ok(CapturedSessionBundle {
        session_id: session_id.to_string(),
        target_id: target_id.to_string(),
        target_url: target_url.to_string(),
        root_frame_id,
        strings,
        documents,
        ax_map,
    })
}

/// Captures a complete zero-JS layout + accessibility snapshot directly from Blink via:
/// 1. `DOMSnapshot.captureSnapshot` (computed styles, paint orders, rects, blended backgrounds, live form values, Shadow DOM, nested & cross-origin iframes)
/// 2. `Accessibility.getFullAXTree` (computed WAI-ARIA roles, focus/disabled/checked/expanded/modal states, accessible names)
/// 3. Attached cross-site out-of-process iframe (OOPIF) CDP child sessions stitched at their host `<iframe>` bounds.
#[allow(clippy::too_many_arguments)]
pub fn capture_native_snapshot(
    cdp: &CdpConnection,
    session_id: &str,
    child_sessions: &[ChildTargetSession],
    viewport_w: f32,
    viewport_h: f32,
    loading_mode: LoadingMode,
    network_stats: LeanNetworkStats,
    deferred_image_urls: &HashSet<String>,
    logical_url_override: Option<&str>,
    last_mutation_ms: u64,
    document_id: Option<String>,
    nav_gen: u64,
) -> Result<SnapshotOutput, BackendError> {
    let main_bundle = capture_session_bundle(cdp, session_id, "", "", Duration::from_secs(15))?;

    if main_bundle.documents.is_empty() {
        let url = logical_url_override.unwrap_or("about:blank").to_string();
        return Ok(SnapshotOutput {
            frame: RawLayoutFrame {
                url: url.clone(),
                title: String::new(),
                origin: extract_origin(&url),
                viewport: ViewportMetrics {
                    width_px: viewport_w,
                    height_px: viewport_h,
                    scroll_x_px: 0.0,
                    scroll_y_px: 0.0,
                    doc_width_px: viewport_w,
                    doc_height_px: viewport_h,
                },
                loading_mode,
                boxes: Vec::new(),
                network_stats,
                pending_mutations: 0,
                active_animations: 0,
                last_mutation_ms,
                document_id,
            },
            targets: HashMap::new(),
            actual_url: url,
        });
    }

    // Capture any attached cross-site OOPIF child sessions (each runs in its own renderer target).
    let mut oopifs: Vec<CapturedSessionBundle> = Vec::new();
    for child in child_sessions {
        if child.target_type != "iframe" {
            continue;
        }
        if let Ok(bundle) = capture_session_bundle(
            cdp,
            &child.session_id,
            &child.target_id,
            &child.url,
            Duration::from_secs(6),
        ) {
            if !bundle.documents.is_empty() {
                oopifs.push(bundle);
            }
        }
    }

    let top_doc = &main_bundle.documents[0];
    let raw_doc_url = str_at(
        &main_bundle.strings,
        top_doc.get("documentURL").and_then(|v| v.as_i64()),
    );
    let actual_url = if !raw_doc_url.is_empty() && raw_doc_url != "about:blank" {
        raw_doc_url
    } else if let Some(ov) = logical_url_override {
        ov.to_string()
    } else if !raw_doc_url.is_empty() {
        raw_doc_url
    } else {
        "about:blank".to_string()
    };
    let title = str_at(
        &main_bundle.strings,
        top_doc.get("title").and_then(|v| v.as_i64()),
    );
    let top_origin = extract_origin(&actual_url);

    let scroll_x = top_doc
        .get("scrollOffsetX")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as f32;
    let scroll_y = top_doc
        .get("scrollOffsetY")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as f32;
    let content_w = top_doc
        .get("contentWidth")
        .and_then(|v| v.as_f64())
        .unwrap_or(viewport_w as f64) as f32;
    let content_h = top_doc
        .get("contentHeight")
        .and_then(|v| v.as_f64())
        .unwrap_or(viewport_h as f64) as f32;

    let mut boxes: Vec<RawLayoutBox> = Vec::new();
    let mut targets: HashMap<RawNodeKey, NodeTargetInfo> = HashMap::new();
    let mut visited_oopifs: HashSet<usize> = HashSet::new();

    let mut ctx = MergeCtx {
        cdp,
        top_origin: &top_origin,
        deferred_image_urls,
        oopifs: &oopifs,
        visited_oopifs: &mut visited_oopifs,
        boxes: &mut boxes,
        targets: &mut targets,
        top_doc_tag: document_id.as_deref().unwrap_or(""),
        nav_gen,
    };
    let mut visited_docs: HashSet<usize> = HashSet::new();

    emit_document(
        &mut ctx,
        &main_bundle,
        &mut visited_docs,
        0,
        None,
        0.0,
        0.0,
        None,
        None,
        0,
        0,
        &actual_url,
        None,
    );

    let frame = RawLayoutFrame {
        url: actual_url.clone(),
        title,
        origin: top_origin,
        viewport: ViewportMetrics {
            width_px: viewport_w,
            height_px: viewport_h,
            scroll_x_px: scroll_x.max(0.0),
            scroll_y_px: scroll_y.max(0.0),
            doc_width_px: content_w.max(viewport_w),
            doc_height_px: content_h.max(viewport_h),
        },
        loading_mode,
        boxes,
        network_stats,
        pending_mutations: 0,
        active_animations: 0,
        last_mutation_ms,
        document_id,
    };

    Ok(SnapshotOutput {
        frame,
        targets,
        actual_url,
    })
}

struct MergeCtx<'a> {
    cdp: &'a CdpConnection,
    top_origin: &'a str,
    deferred_image_urls: &'a HashSet<String>,
    oopifs: &'a [CapturedSessionBundle],
    visited_oopifs: &'a mut HashSet<usize>,
    boxes: &'a mut Vec<RawLayoutBox>,
    targets: &'a mut HashMap<RawNodeKey, NodeTargetInfo>,
    top_doc_tag: &'a str,
    nav_gen: u64,
}

#[derive(Clone, Copy)]
struct LayoutNodeAggregate {
    rect_doc: Rect,
    styles_idx: Option<usize>,
    paint_order: i64,
    creates_stacking_context: bool,
    blended_bg: Option<Rgba>,
    text_opacity: Option<f32>,
    /// Index of the text that a style sheet puts into a `::before`.
    text: Option<i64>,
    scrollable_x: bool,
    scrollable_y: bool,
}

const MAX_DOM_DEPTH: usize = 256;
const MAX_SNAPSHOT_BOXES: usize = 50_000;
const MAX_FRAME_DEPTH: u32 = 8;

#[allow(clippy::too_many_arguments)]
fn emit_document(
    ctx: &mut MergeCtx<'_>,
    bundle: &CapturedSessionBundle,
    visited_docs: &mut HashSet<usize>,
    doc_idx: usize,
    parent_box_idx: Option<usize>,
    frame_offset_x: f32,
    frame_offset_y: f32,
    frame_clip: Option<Rect>,
    inherited_frame_origin: Option<String>,
    base_stacking_order: u32,
    frame_depth: u32,
    fallback_url: &str,
    frame_owner: Option<Arc<NodeTargetInfo>>,
) {
    if frame_depth > MAX_FRAME_DEPTH
        || doc_idx >= bundle.documents.len()
        || !visited_docs.insert(doc_idx)
        || ctx.boxes.len() >= MAX_SNAPSHOT_BOXES
    {
        return;
    }
    let is_top_doc = frame_depth == 0;
    let doc = &bundle.documents[doc_idx];
    let doc_url_raw = str_at(
        &bundle.strings,
        doc.get("documentURL").and_then(|v| v.as_i64()),
    );
    let base_url_raw = str_at(&bundle.strings, doc.get("baseURL").and_then(|v| v.as_i64()));
    let doc_url = if !doc_url_raw.is_empty() && doc_url_raw != "about:blank" {
        doc_url_raw
    } else if !base_url_raw.is_empty() && base_url_raw != "about:blank" {
        base_url_raw
    } else {
        fallback_url.to_string()
    };
    let doc_origin = extract_origin(&doc_url);
    let frame_id = str_at(&bundle.strings, doc.get("frameId").and_then(|v| v.as_i64()));
    // Keep frame_hash within 30 bits (`0x3FFF_FFFF`) so DOM RawNodeKeys occupy strictly
    // the `0b00 << 62` namespace (disjoint from synthetic direct-text and spatial-row keys).
    // Mix loaderId/nav_gen into top documents so cross-navigation backendNodeIds never collide,
    // and disambiguate multiple `about:blank` iframes via `doc_idx` + `parent_box_idx`.
    let frame_hash: u32 = if is_top_doc {
        let seed = if !ctx.top_doc_tag.is_empty() {
            format!("top:{}:{}", ctx.top_doc_tag, ctx.nav_gen)
        } else {
            format!("top-gen:{}", ctx.nav_gen)
        };
        fnv1a_32(&seed) & 0x3FFF_FFFF
    } else {
        let seed = if !frame_id.is_empty() {
            format!("f:{frame_id}:{}", ctx.nav_gen)
        } else if !bundle.target_id.is_empty() {
            format!("t:{}:{}", bundle.target_id, ctx.nav_gen)
        } else {
            format!(
                "u:{doc_url}:{doc_idx}:{}:{}",
                parent_box_idx.unwrap_or(0),
                ctx.nav_gen
            )
        };
        fnv1a_32(&seed) & 0x3FFF_FFFF
    };

    let current_frame_origin = if is_top_doc {
        None
    } else if !doc_origin.is_empty() && doc_origin != ctx.top_origin {
        Some(doc_origin.clone())
    } else {
        inherited_frame_origin
    };

    let scroll_x = doc
        .get("scrollOffsetX")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as f32;
    let scroll_y = doc
        .get("scrollOffsetY")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as f32;

    let Some(nodes_obj) = doc.get("nodes") else {
        return;
    };
    let Some(layout_obj) = doc.get("layout") else {
        return;
    };
    // Chrome leaves out what is behind a frame of another site.
    let behind = parent_box_idx.map_or(Rgba::WHITE, |i| ctx.boxes[i].style.background_color);

    let parent_indices = i64_array(nodes_obj.get("parentIndex"));
    let node_types = i64_array(nodes_obj.get("nodeType"));
    let node_names = i64_array(nodes_obj.get("nodeName"));
    let node_values = i64_array(nodes_obj.get("nodeValue"));
    let backend_node_ids = i64_array(nodes_obj.get("backendNodeId"));
    let attributes: &[Value] = nodes_obj
        .get("attributes")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let n_nodes = node_types
        .len()
        .max(node_names.len())
        .max(parent_indices.len());
    if n_nodes == 0 {
        return;
    }

    let text_values = parse_rare_string(nodes_obj.get("textValue"), &bundle.strings);
    let input_values = parse_rare_string(nodes_obj.get("inputValue"), &bundle.strings);
    let input_checked = parse_rare_bool(nodes_obj.get("inputChecked"));
    let option_selected = parse_rare_bool(nodes_obj.get("optionSelected"));
    let is_clickable = parse_rare_bool(nodes_obj.get("isClickable"));
    let content_doc_indices = parse_rare_int(nodes_obj.get("contentDocumentIndex"));

    // Build DOM children adjacency list.
    let mut dom_children: Vec<Vec<usize>> = vec![Vec::new(); n_nodes];
    let mut dom_roots: Vec<usize> = Vec::new();
    for i in 0..n_nodes {
        let p = parent_indices.get(i).copied().unwrap_or(-1);
        if p >= 0 && (p as usize) < n_nodes && (p as usize) != i {
            dom_children[p as usize].push(i);
        } else {
            dom_roots.push(i);
        }
    }

    // Aggregate layout entries per DOM node index (borrowing JSON arrays directly to avoid huge clones).
    let layout_node_indices = i64_array(layout_obj.get("nodeIndex"));
    let layout_bounds: &[Value] = layout_obj
        .get("bounds")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let layout_styles: &[Value] = layout_obj
        .get("styles")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let layout_texts = i64_array(layout_obj.get("text"));
    let layout_paint_orders = i64_array(layout_obj.get("paintOrders"));
    let layout_stacking = parse_rare_bool(layout_obj.get("stackingContexts"));
    let layout_blended_bgs = i64_array(layout_obj.get("blendedBackgroundColors"));
    let layout_text_opacities: Vec<f64> = layout_obj
        .get("textColorOpacities")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(1.0)).collect())
        .unwrap_or_default();
    let layout_scroll_rects: &[Value] = layout_obj
        .get("scrollRects")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let layout_client_rects: &[Value] = layout_obj
        .get("clientRects")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut layout_map: HashMap<usize, LayoutNodeAggregate> = HashMap::new();
    for (li, &ni_raw) in layout_node_indices.iter().enumerate() {
        if ni_raw < 0 || (ni_raw as usize) >= n_nodes {
            continue;
        }
        let ni = ni_raw as usize;
        let rect = parse_rect_4(layout_bounds.get(li));
        let paint_order = layout_paint_orders.get(li).copied().unwrap_or(-1);
        let creates_sc = layout_stacking.contains(&li);
        let blended_bg = layout_blended_bgs.get(li).and_then(|&si| {
            let s = str_at(&bundle.strings, Some(si));
            parse_css_color(&s).map(|bg| bg.composite_over(behind))
        });
        let text_op = layout_text_opacities.get(li).map(|&v| v as f32);
        let text = layout_texts.get(li).copied().filter(|&text| text >= 0);
        let (scroll_x_ok, scroll_y_ok) = match (
            layout_scroll_rects.get(li).map(|v| parse_rect_4(Some(v))),
            layout_client_rects.get(li).map(|v| parse_rect_4(Some(v))),
        ) {
            (Some(sr), Some(cr)) => (
                cr.w > 10.0 && sr.w > cr.w + 4.0,
                cr.h > 10.0 && sr.h > cr.h + 4.0,
            ),
            _ => (false, false),
        };

        layout_map
            .entry(ni)
            .and_modify(|agg| {
                agg.rect_doc = union_rect(agg.rect_doc, rect);
                if paint_order > agg.paint_order {
                    agg.paint_order = paint_order;
                }
                agg.creates_stacking_context |= creates_sc;
                agg.text = agg.text.or(text);
                if agg.blended_bg.is_none() {
                    agg.blended_bg = blended_bg;
                }
                agg.scrollable_x |= scroll_x_ok;
                agg.scrollable_y |= scroll_y_ok;
            })
            .or_insert(LayoutNodeAggregate {
                rect_doc: rect,
                styles_idx: Some(li),
                paint_order,
                creates_stacking_context: creates_sc,
                blended_bg,
                text_opacity: text_op,
                text,
                scrollable_x: scroll_x_ok,
                scrollable_y: scroll_y_ok,
            });
    }

    // Chrome lays out what is in a `content-visibility: auto` section only when the section comes
    // near the view. Until then, take it to be where the section is.
    for (li, &section) in layout_node_indices.iter().enumerate() {
        let style = layout_styles.get(li).and_then(|v| v.get(13));
        let Some(&place) = layout_map.get(&(section as usize)) else {
            continue;
        };
        if str_at(&bundle.strings, style.and_then(Value::as_i64)) != "auto" {
            continue;
        }
        let mut inside = dom_children[section as usize].clone();
        let mut at = 0;
        while let Some(&u) = inside.get(at) {
            inside.extend(&dom_children[u]);
            at += 1;
        }
        if !inside.iter().any(|u| layout_map.contains_key(u)) {
            let place = LayoutNodeAggregate {
                styles_idx: None,
                scrollable_x: false,
                scrollable_y: false,
                ..place
            };
            layout_map.extend(inside.into_iter().map(|u| (u, place)));
        }
    }

    // Precompute which DOM subtrees have at least one laid-out descendant (so `display: contents`
    // and ShadowRoot hosts remain traversable while truly `display: none` subtrees are detected).
    let mut has_laid_out_desc = vec![false; n_nodes];
    fn compute_laid_out(
        u: usize,
        depth: usize,
        children: &[Vec<usize>],
        layout_map: &HashMap<usize, LayoutNodeAggregate>,
        out: &mut [bool],
    ) -> bool {
        if depth > MAX_DOM_DEPTH || u >= out.len() {
            return false;
        }
        let mut any = layout_map.contains_key(&u);
        for &c in &children[u] {
            if compute_laid_out(c, depth + 1, children, layout_map, out) {
                any = true;
            }
        }
        out[u] = any;
        any
    }
    for &r in &dom_roots {
        compute_laid_out(r, 0, &dom_children, &layout_map, &mut has_laid_out_desc);
    }

    // Helper: check if a DOM node has any non-empty `#text` descendants.
    let mut has_text_desc = vec![false; n_nodes];
    fn compute_has_text(
        u: usize,
        depth: usize,
        children: &[Vec<usize>],
        node_types: &[i64],
        node_values: &[i64],
        strings: &[String],
        out: &mut [bool],
    ) -> bool {
        if depth > MAX_DOM_DEPTH || u >= out.len() {
            return false;
        }
        let nt = node_types.get(u).copied().unwrap_or(0);
        if nt == 3 {
            let txt = str_at(strings, node_values.get(u).copied());
            let ok = !txt.trim().is_empty();
            out[u] = ok;
            return ok;
        }
        let mut any = false;
        for &c in &children[u] {
            if compute_has_text(
                c,
                depth + 1,
                children,
                node_types,
                node_values,
                strings,
                out,
            ) {
                any = true;
            }
        }
        out[u] = any;
        any
    }
    for &r in &dom_roots {
        compute_has_text(
            r,
            0,
            &dom_children,
            &node_types,
            &node_values,
            &bundle.strings,
            &mut has_text_desc,
        );
    }

    struct DocWalk<'a, 'b> {
        ctx: &'a mut MergeCtx<'b>,
        bundle: &'a CapturedSessionBundle,
        visited_docs: &'a mut HashSet<usize>,
        doc_url: &'a str,
        frame_id: &'a str,
        frame_hash: u32,
        frame_offset_x: f32,
        frame_offset_y: f32,
        scroll_x: f32,
        scroll_y: f32,
        frame_clip: Option<Rect>,
        frame_origin: &'a Option<String>,
        base_stacking_order: u32,
        frame_depth: u32,
        node_types: &'a [i64],
        node_names: &'a [i64],
        node_values: &'a [i64],
        backend_node_ids: &'a [i64],
        attributes: &'a [Value],
        dom_children: &'a [Vec<usize>],
        layout_map: &'a HashMap<usize, LayoutNodeAggregate>,
        layout_styles: &'a [Value],
        text_values: &'a HashMap<usize, String>,
        input_values: &'a HashMap<usize, String>,
        input_checked: &'a HashSet<usize>,
        option_selected: &'a HashSet<usize>,
        is_clickable: &'a HashSet<usize>,
        content_doc_indices: &'a HashMap<usize, i64>,
        frame_owner: &'a Option<Arc<NodeTargetInfo>>,
        has_laid_out_desc: &'a [bool],
        has_text_desc: &'a [bool],
        next_shadow_scope: u32,
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dom(
        u: usize,
        depth: usize,
        parent_box: Option<usize>,
        parent_style: &ComputedStyleSummary,
        parent_paint_order: u32,
        shadow_scope: u32,
        walk: &mut DocWalk<'_, '_>,
    ) {
        if depth > MAX_DOM_DEPTH || walk.ctx.boxes.len() >= MAX_SNAPSHOT_BOXES {
            return;
        }
        let node_type = walk.node_types.get(u).copied().unwrap_or(0);
        let raw_name = str_at(&walk.bundle.strings, walk.node_names.get(u).copied());
        let tag = raw_name.to_ascii_lowercase();

        // Skip non-rendered document metadata/script/style/option/template elements.
        if matches!(
            tag.as_str(),
            "head"
                | "script"
                | "style"
                | "noscript"
                | "meta"
                | "link"
                | "title"
                | "template"
                | "option"
                | "optgroup"
                | "datalist"
                | "#comment"
        ) {
            return;
        }

        // Transparently descend through #document, #document-fragment (Shadow DOM!), and <html>.
        if node_type == 9 || node_type == 11 || tag == "#document" || tag == "#document-fragment" {
            let child_scope = if node_type == 11 || tag == "#document-fragment" {
                walk.next_shadow_scope = walk.next_shadow_scope.saturating_add(1);
                walk.next_shadow_scope
            } else {
                shadow_scope
            };
            for &c in &walk.dom_children[u] {
                walk_dom(
                    c,
                    depth + 1,
                    parent_box,
                    parent_style,
                    parent_paint_order,
                    child_scope,
                    walk,
                );
            }
            return;
        }

        let backend_id = walk.backend_node_ids.get(u).copied().unwrap_or(0);
        let key = make_node_key(walk.frame_hash, backend_id, u);

        // Text node (`#text`)
        if node_type == 3 || tag == "#text" {
            let txt = str_at(&walk.bundle.strings, walk.node_values.get(u).copied());
            if txt.trim().is_empty() {
                return;
            }
            let Some(agg) = walk.layout_map.get(&u) else {
                // Text node without layout (inside display:none) -> ignore here; its element handles hidden counting.
                return;
            };
            let rect_vp = doc_rect_to_vp(
                agg.rect_doc,
                walk.scroll_x,
                walk.scroll_y,
                walk.frame_offset_x,
                walk.frame_offset_y,
            );
            let mut style = parent_style.clone();
            if let Some(bg) = agg.blended_bg {
                style.background_color = bg;
            }
            if let Some(top) = agg.text_opacity {
                if top.is_finite() {
                    style.color.a = (style.color.a * top).clamp(0.0, 1.0);
                }
            }
            style.is_opaque_backdrop = false;
            style.overflow_hidden = false;
            let paint = map_paint_order(
                agg.paint_order,
                parent_paint_order,
                walk.base_stacking_order,
                walk.frame_depth,
            );
            style.stacking_order = paint;

            walk.ctx.boxes.push(RawLayoutBox {
                key,
                parent: parent_box,
                tag: "#text".to_string(),
                text: txt,
                rect: rect_vp,
                clip_rect: walk.frame_clip,
                style,
                frame_origin: walk.frame_origin.clone(),
                shadow_scope,
                ..Default::default()
            });
            return;
        }

        // Only process Element nodes (nodeType == 1) beyond this point.
        if node_type != 1 {
            return;
        }

        let attrs = parse_attrs(walk.attributes.get(u), &walk.bundle.strings);

        // Check if element has a Blink layout entry.
        let agg_opt = walk.layout_map.get(&u);
        if agg_opt.is_none() {
            if walk.has_laid_out_desc[u] {
                // E.g. `display: contents` or `<html>` wrapper with laid-out children -> pass through!
                // Only a table row is kept, because it says which cells belong together.
                let role_attr = attrs.get("role").cloned();
                let row = walk.ctx.boxes.len();
                let is_row = tag == "tr" || role_attr.as_deref() == Some("row");
                if is_row {
                    let mut style = parent_style.clone();
                    style.display = DisplayMode::Contents;
                    // The box around it already has that opacity.
                    style.opacity = 1.0;
                    style.is_opaque_backdrop = false;
                    style.overflow_hidden = false;
                    walk.ctx.boxes.push(RawLayoutBox {
                        key,
                        parent: parent_box,
                        tag,
                        role_attr,
                        clip_rect: walk.frame_clip,
                        style,
                        frame_origin: walk.frame_origin.clone(),
                        shadow_scope,
                        ..Default::default()
                    });
                }
                let parent_box = if is_row { Some(row) } else { parent_box };
                for &c in &walk.dom_children[u] {
                    walk_dom(
                        c,
                        depth + 1,
                        parent_box,
                        parent_style,
                        parent_paint_order,
                        shadow_scope,
                        walk,
                    );
                }
                if is_row {
                    let cells = walk.ctx.boxes[row + 1..].iter();
                    walk.ctx.boxes[row].rect = cells
                        .filter(|b| b.parent == Some(row))
                        .fold(Rect::default(), |all, b| union_rect(all, b.rect));
                }
            } else if walk.has_text_desc[u] || tag == "label" {
                // Truly `display: none` element containing hidden text (e.g. prompt injection trap)
                // or hidden `<label for="...">` (preserve `for_attr`/`id_attr` so `dom_label_targets`
                // blocks Blink `ax_name` from resurrecting hidden labels).
                let mut hidden_style = parent_style.clone();
                hidden_style.display = DisplayMode::None;
                walk.ctx.boxes.push(RawLayoutBox {
                    key,
                    parent: parent_box,
                    tag,
                    id_attr: attrs.get("id").cloned(),
                    for_attr: attrs.get("for").cloned(),
                    text: collect_raw_dom_text(
                        u,
                        walk.dom_children,
                        walk.node_types,
                        walk.node_values,
                        &walk.bundle.strings,
                    ),
                    style: hidden_style,
                    frame_origin: walk.frame_origin.clone(),
                    shadow_scope,
                    ..Default::default()
                });
            }
            return;
        }

        let agg = agg_opt.unwrap();
        let style_indices = agg
            .styles_idx
            .and_then(|si| walk.layout_styles.get(si))
            .and_then(|v| v.as_array());

        let (mut style, own_bg_alpha, overflow_scrollable) = parse_computed_style(
            style_indices,
            &walk.bundle.strings,
            parent_style,
            agg,
            &tag,
            walk.base_stacking_order,
            walk.frame_depth,
            parent_paint_order,
        );

        let mut rect_vp = doc_rect_to_vp(
            agg.rect_doc,
            walk.scroll_x,
            walk.scroll_y,
            walk.frame_offset_x,
            walk.frame_offset_y,
        );
        // Unresolved external/deferred SVG `<use>` elements report a `[0, 0, 0, 0]` box in Blink,
        // which also gets clipped by `<svg>`'s UA default `overflow: hidden`. Inherit the enclosing
        // `<svg>`'s rendered bounds so hygiene & visual-clue extraction reflect the visible icon.
        if tag == "use" && rect_vp.is_degenerate() {
            let mut cur = parent_box;
            for _ in 0..8 {
                let Some(pb) = cur else {
                    break;
                };
                let ancestor = &walk.ctx.boxes[pb];
                if !ancestor.rect.is_degenerate() {
                    rect_vp = ancestor.rect;
                    break;
                }
                if ancestor.tag == "svg" {
                    break;
                }
                cur = ancestor.parent;
            }
        }

        // Fetch AXTree info for this backendNodeId.
        let ax = if backend_id > 0 {
            walk.bundle.ax_map.get(&backend_id)
        } else {
            None
        };

        let id_attr = attrs.get("id").cloned();
        let name_attr = attrs.get("name").cloned();
        let for_attr = attrs.get("for").cloned();
        let input_type = attrs.get("type").map(|s| s.to_ascii_lowercase());
        let drawn = agg.text.filter(|_| tag == "::before");
        let drawn = drawn.map(|text| str_at(&walk.bundle.strings, Some(text)));
        let placeholder = drawn.or_else(|| attrs.get("placeholder").cloned());
        let href = attrs
            .get("href")
            .or_else(|| attrs.get("xlink:href"))
            .cloned();
        let src = attrs.get("src").cloned();
        let alt = attrs.get("alt").cloned();
        let title_attr = attrs.get("title").cloned();
        let classes: Vec<String> = attrs
            .get("class")
            .map(|c| c.split_whitespace().map(|s| s.to_string()).collect())
            .unwrap_or_default();

        let aria_hidden = attrs
            .get("aria-hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let mut aria_modal = attrs
            .get("aria-modal")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let mut aria_expanded = parse_opt_bool(attrs.get("aria-expanded"));
        let mut aria_checked = parse_opt_bool(attrs.get("aria-checked"));
        let aria_selected = parse_opt_bool(attrs.get("aria-selected"));
        let mut aria_disabled = attrs
            .get("aria-disabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let aria_labelledby = attrs.get("aria-labelledby").cloned();
        let aria_controls = match (attrs.get("aria-controls"), attrs.get("aria-owns")) {
            (Some(c), Some(o)) if c != o => Some(format!("{c} {o}")),
            (Some(c), _) => Some(c.clone()),
            (None, Some(o)) => Some(o.clone()),
            (None, None) => None,
        };
        let mut role_attr = attrs.get("role").cloned();
        let aria_label = attrs.get("aria-label").cloned();
        let mut ax_name: Option<String> = None;

        let is_checkable =
            tag == "input" && matches!(input_type.as_deref(), Some("checkbox") | Some("radio"));
        let is_password = tag == "input"
            && input_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("password"));

        // Live form control state from DOMSnapshot. Never expose plaintext `<input type="password">` values.
        let mut value = walk
            .input_values
            .get(&u)
            .or_else(|| walk.text_values.get(&u))
            .cloned()
            .or_else(|| {
                if tag == "input" && !is_checkable {
                    attrs.get("value").cloned()
                } else {
                    None
                }
            });
        if is_password {
            value = value
                .filter(|v| !v.is_empty())
                .map(|_| "[redacted]".to_string());
        }

        let mut select_options_info: Vec<SelectOptionInfo> = Vec::new();
        let mut select_options: Vec<String> = Vec::new();
        let mut select_option_values: Vec<String> = Vec::new();
        let mut select_option_disabled: Vec<bool> = Vec::new();
        if tag == "select" {
            collect_select_options(
                u,
                walk.dom_children,
                walk.node_types,
                walk.node_names,
                walk.node_values,
                walk.backend_node_ids,
                walk.attributes,
                walk.option_selected,
                &walk.bundle.strings,
                false,
                &mut select_options_info,
            );
            for opt in &select_options_info {
                select_options.push(opt.text.clone());
                select_option_values.push(opt.value.clone().unwrap_or_else(|| opt.text.clone()));
                select_option_disabled.push(opt.disabled);
                if opt.selected {
                    value = Some(opt.text.clone());
                }
            }
        }

        // Authoritative live checked state from Blink DOMSnapshot `inputChecked` (never OR with
        // the static HTML `checked` attribute, which remains present after unchecking!).
        let mut checked = if is_checkable {
            Some(walk.input_checked.contains(&u))
        } else {
            None
        };

        let has_dom_click = walk.is_clickable.contains(&u) || attrs.contains_key("onclick");
        let mut interactivity = InteractivitySignals {
            is_focusable: attrs.contains_key("tabindex")
                || matches!(
                    tag.as_str(),
                    "a" | "button" | "input" | "select" | "textarea"
                ),
            is_focused: false,
            has_click_listener: has_dom_click || style.cursor_pointer,
            has_dom_click_listener: has_dom_click,
            has_input_listener: matches!(tag.as_str(), "input" | "textarea" | "select")
                || attrs.contains_key("oninput")
                || attrs.contains_key("onchange"),
            disabled: attrs.contains_key("disabled"),
            readonly: attrs.contains_key("readonly"),
            required: attrs.contains_key("required"),
            checked,
            selected: aria_selected == Some(true),
            scrollable_x: overflow_scrollable.0 && agg.scrollable_x,
            scrollable_y: overflow_scrollable.1 && agg.scrollable_y,
        };

        // Merge native Blink Accessibility tree signals (roles, live focus/disabled/checked/modal,
        // and accessible names for inputs/landmarks/icon-buttons/Shadow DOM without leaking
        // camouflaged child text!).
        if let Some(ax_info) = ax {
            interactivity.is_focused |= ax_info.focused;
            interactivity.disabled |= ax_info.disabled;
            interactivity.readonly |= ax_info.readonly;
            interactivity.required |= ax_info.required;
            interactivity.selected |= ax_info.selected;
            aria_modal |= ax_info.modal;
            aria_disabled |= ax_info.disabled;
            if aria_expanded.is_none() {
                aria_expanded = ax_info.expanded;
            }
            if aria_checked.is_none() {
                aria_checked = ax_info.checked;
            }
            if checked.is_none() && ax_info.checked.is_some() {
                checked = ax_info.checked;
                interactivity.checked = checked;
            }
            if value.is_none()
                && !is_password
                && (matches!(tag.as_str(), "input" | "textarea" | "select")
                    || role_attr.as_deref() == Some("combobox"))
                && ax_info.value.is_some()
            {
                value = ax_info.value.clone();
            }
            if role_attr.is_none() && !ax_info.ignored {
                if let Some(ref ax_role) = ax_info.role {
                    if let Some(mapped) = map_ax_role_to_aria(ax_role, &tag) {
                        role_attr = Some(mapped.to_string());
                    }
                }
            }
            // Store Blink's computed AX name separately as a restricted fallback rather than
            // overwriting `aria_label`, so `extractor` enforces visual hygiene on `aria-labelledby`
            // and `<label>` elements before ever consulting AX names.
            if aria_label.is_none() && aria_labelledby.is_none() && !ax_info.ignored {
                if let Some(ref raw_ax_name) = ax_info.name {
                    let trimmed = raw_ax_name.trim();
                    let has_shadow_slot = walk.dom_children[u].iter().any(|&c| {
                        str_at(&walk.bundle.strings, walk.node_names.get(c).copied())
                            .eq_ignore_ascii_case("slot")
                    });
                    let safe_for_ax_name = matches!(
                        tag.as_str(),
                        "input" | "select" | "textarea" | "img" | "canvas" | "dialog" | "svg"
                    ) || walk.dom_children[u].is_empty()
                        || has_shadow_slot;
                    if !trimmed.is_empty() && safe_for_ax_name {
                        ax_name = Some(trimmed.to_string());
                    }
                }
            }
        }

        // Top-layer native `dialog.showModal()` is marked modal in Blink's AXTree.
        if tag == "dialog" && ax.is_some_and(|a| a.modal) {
            style.is_top_layer = true;
        }

        // Dialog / modal opaque backdrop signal. Non-modal `<dialog open>` only counts as opaque
        // if it actually paints a background (never blinding the entire viewport).
        if aria_modal || style.is_top_layer || tag == "body" {
            style.is_opaque_backdrop = true;
        } else {
            style.is_opaque_backdrop = own_bg_alpha >= 0.35 && style.opacity >= 0.35;
        }

        // Check if this <img> was deferred by our Lean Fetch interceptor (checking both `src` and `srcset`).
        let resolved_src = src.as_deref().map(|s| resolve_url(walk.doc_url, s));
        let srcset = attrs.get("srcset").cloned();
        let srcset_urls: Vec<String> = srcset
            .as_deref()
            .map(|ss| parse_srcset_urls(walk.doc_url, ss))
            .unwrap_or_default();
        let is_skipped_asset = tag == "img"
            && (resolved_src
                .as_deref()
                .is_some_and(|u_abs| walk.ctx.deferred_image_urls.contains(u_abs))
                || srcset_urls
                    .iter()
                    .any(|u_abs| walk.ctx.deferred_image_urls.contains(u_abs)));

        // Do not emit `<html>` itself as a box (it has root size and can confuse parent checks);
        // pass through its style to `<body>`.
        if tag == "html" {
            for &c in &walk.dom_children[u] {
                walk_dom(
                    c,
                    depth + 1,
                    parent_box,
                    &style,
                    style.stacking_order,
                    shadow_scope,
                    walk,
                );
            }
            return;
        }

        let box_idx = walk.ctx.boxes.len();
        let target_info = NodeTargetInfo {
            key,
            backend_node_id: backend_id,
            frame_id: walk.frame_id.to_string(),
            session_id: walk.bundle.session_id.clone(),
            tag: tag.clone(),
            input_type: input_type.clone(),
            rect_vp,
            frame_offset_x: walk.frame_offset_x,
            frame_offset_y: walk.frame_offset_y,
            src: resolved_src.or_else(|| src.clone()),
            srcset: srcset.clone(),
            srcset_urls,
            select_options: select_options_info,
            frame_owner: walk.frame_owner.clone(),
        };
        walk.ctx.targets.insert(key, target_info);

        let child_style_snapshot = style.clone();
        let my_paint_order = style.stacking_order;

        walk.ctx.boxes.push(RawLayoutBox {
            key,
            parent: parent_box,
            tag: tag.clone(),
            role_attr,
            aria_label,
            ax_name,
            aria_labelledby,
            aria_controls,
            aria_hidden,
            aria_modal,
            aria_expanded,
            aria_checked,
            aria_disabled,
            input_type,
            id_attr,
            name_attr,
            for_attr,
            form_attr: attrs.get("form").cloned(),
            classes,
            text: String::new(),
            value,
            placeholder,
            href,
            src: src.clone(),
            srcset,
            alt,
            title_attr,
            select_options,
            select_option_values,
            select_option_disabled,
            rect: rect_vp,
            // What Chrome has not laid out can be hidden for good, so only the search of the whole
            // page may see it.
            clip_rect: match agg.styles_idx {
                Some(_) => walk.frame_clip,
                None => Some(Rect::default()),
            },
            style,
            interactivity,
            frame_origin: walk.frame_origin.clone(),
            shadow_scope,
            is_skipped_asset,
        });

        // Stitch nested in-process OR out-of-process (OOPIF) iframe documents underneath this `<iframe>` box!
        let mut stitched_iframe = false;
        if let Some(&child_doc_raw) = walk.content_doc_indices.get(&u) {
            if child_doc_raw >= 0 {
                let child_clip = match walk.frame_clip {
                    Some(prev) => prev.intersect(&rect_vp).or(Some(Rect::default())),
                    None => Some(rect_vp),
                };
                let iframe_fallback_url = src
                    .as_deref()
                    .map(|s| resolve_url(walk.doc_url, s))
                    .unwrap_or_else(|| walk.doc_url.to_string());
                emit_document(
                    walk.ctx,
                    walk.bundle,
                    walk.visited_docs,
                    child_doc_raw as usize,
                    Some(box_idx),
                    rect_vp.x,
                    rect_vp.y,
                    child_clip,
                    walk.frame_origin.clone(),
                    my_paint_order,
                    walk.frame_depth.saturating_add(1),
                    &iframe_fallback_url,
                    walk.frame_owner.clone(),
                );
                stitched_iframe = true;
            }
        }
        if !stitched_iframe && tag == "iframe" && !walk.ctx.oopifs.is_empty() {
            let iframe_resolved_src = src
                .as_deref()
                .map(|s| resolve_url(walk.doc_url, s))
                .unwrap_or_default();
            let described_frame_id = if backend_id > 0 {
                walk.ctx
                    .cdp
                    .send(
                        Some(&walk.bundle.session_id),
                        "DOM.describeNode",
                        json!({ "backendNodeId": backend_id, "depth": 0 }),
                        Duration::from_secs(3),
                    )
                    .ok()
                    .and_then(|v| {
                        v.get("node")
                            .and_then(|n| n.get("frameId"))
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string())
                    })
            } else {
                None
            };

            let matched_idx = described_frame_id
                .as_deref()
                .and_then(|fid| {
                    walk.ctx.oopifs.iter().enumerate().position(|(idx, o)| {
                        !walk.ctx.visited_oopifs.contains(&idx)
                            && (!o.target_id.is_empty() && o.target_id == fid
                                || !o.root_frame_id.is_empty() && o.root_frame_id == fid)
                    })
                })
                .or_else(|| {
                    if iframe_resolved_src.is_empty() {
                        None
                    } else {
                        walk.ctx.oopifs.iter().enumerate().position(|(idx, o)| {
                            !walk.ctx.visited_oopifs.contains(&idx)
                                && !o.target_url.is_empty()
                                && o.target_url == iframe_resolved_src
                        })
                    }
                });

            if let Some(oidx) = matched_idx {
                if walk.ctx.visited_oopifs.insert(oidx) {
                    let oopif_bundle = &walk.ctx.oopifs[oidx];
                    let child_clip = match walk.frame_clip {
                        Some(prev) => prev.intersect(&rect_vp).or(Some(Rect::default())),
                        None => Some(rect_vp),
                    };
                    let fallback = if !oopif_bundle.target_url.is_empty() {
                        oopif_bundle.target_url.clone()
                    } else if !iframe_resolved_src.is_empty() {
                        iframe_resolved_src
                    } else {
                        walk.doc_url.to_string()
                    };
                    let mut oopif_visited_docs = HashSet::new();
                    let frame_owner = walk.ctx.targets.get(&key).cloned().map(Arc::new);
                    emit_document(
                        walk.ctx,
                        oopif_bundle,
                        &mut oopif_visited_docs,
                        0,
                        Some(box_idx),
                        rect_vp.x,
                        rect_vp.y,
                        child_clip,
                        walk.frame_origin.clone(),
                        my_paint_order,
                        walk.frame_depth.saturating_add(1),
                        &fallback,
                        frame_owner,
                    );
                }
            }
        }

        // Descend into normal DOM + Shadow DOM children (skip `<textarea>` text child since
        // its live value is already in `value`).
        if tag != "textarea" && tag != "select" {
            for &c in &walk.dom_children[u] {
                walk_dom(
                    c,
                    depth + 1,
                    Some(box_idx),
                    &child_style_snapshot,
                    my_paint_order,
                    shadow_scope,
                    walk,
                );
            }
        }

        // Blink omits layout boxes for external/deferred `<svg><use href|xlink:href="#...">`
        // sprite references. When `<svg>` itself IS laid out and no `<use>` box was emitted,
        // synthesize a lightweight `<use>` child inheriting `<svg>`'s rect & style so `extractor`
        // can surface `#icon-...` sprite fragment clues while respecting `<svg>` hygiene.
        if tag == "svg" && !walk.ctx.boxes[box_idx + 1..].iter().any(|b| b.tag == "use") {
            if let Some((use_dom_idx, use_href, use_aria_hidden)) = find_svg_use_href(
                u,
                walk.dom_children,
                walk.node_types,
                walk.node_names,
                walk.attributes,
                &walk.bundle.strings,
            ) {
                let use_bid = walk.backend_node_ids.get(use_dom_idx).copied().unwrap_or(0);
                let use_key = make_node_key(walk.frame_hash, use_bid, use_dom_idx);
                walk.ctx.boxes.push(RawLayoutBox {
                    key: use_key,
                    parent: Some(box_idx),
                    tag: "use".to_string(),
                    aria_hidden: use_aria_hidden,
                    href: Some(use_href),
                    rect: rect_vp,
                    clip_rect: walk.frame_clip,
                    style: child_style_snapshot,
                    frame_origin: walk.frame_origin.clone(),
                    ..Default::default()
                });
            }
        }

        // Inline interactive wrappers with `font-size: 0` or block children (`<a><img ...></a>`)
        // can report a 0-height rect in Blink even when their visible child is non-degenerate.
        // Expand degenerate non-clipped interactive controls to the union of visually opaque children.
        let is_interactive_wrapper = matches!(tag.as_str(), "a" | "button")
            || matches!(
                walk.ctx.boxes[box_idx].role_attr.as_deref(),
                Some("link" | "button" | "tab" | "menuitem" | "switch")
            );
        if is_interactive_wrapper
            && walk.ctx.boxes[box_idx].rect.is_degenerate()
            && !walk.ctx.boxes[box_idx].style.overflow_hidden
        {
            let mut expanded = Rect::default();
            for i in (box_idx + 1)..walk.ctx.boxes.len() {
                let desc = &walk.ctx.boxes[i];
                if desc.rect.is_degenerate()
                    || desc.rect.right() <= -20.0
                    || desc.rect.bottom() <= -100.0
                    || (desc.style.overflow_hidden && (desc.rect.w <= 1.5 || desc.rect.h <= 1.5))
                {
                    continue;
                }
                // Verify effective opacity & visibility along ancestor chain back to `box_idx`.
                let mut eff_op = 1.0f32;
                let mut vis_ok = true;
                let mut cur = Some(i);
                while let Some(ci) = cur {
                    let cb = &walk.ctx.boxes[ci];
                    if cb.style.display == DisplayMode::None
                        || cb.style.visibility != Visibility::Visible
                    {
                        vis_ok = false;
                        break;
                    }
                    eff_op *= cb.style.opacity;
                    if ci == box_idx {
                        break;
                    }
                    cur = cb.parent;
                }
                if vis_ok && eff_op >= 0.05 {
                    expanded = union_rect(expanded, desc.rect);
                }
            }
            if !expanded.is_degenerate() {
                walk.ctx.boxes[box_idx].rect = expanded;
                if let Some(target) = walk.ctx.targets.get_mut(&key) {
                    target.rect_vp = expanded;
                }
            }
        }
    }

    let mut walk = DocWalk {
        ctx,
        bundle,
        visited_docs,
        doc_url: &doc_url,
        frame_id: &frame_id,
        frame_hash,
        frame_offset_x,
        frame_offset_y,
        scroll_x,
        scroll_y,
        frame_clip,
        frame_origin: &current_frame_origin,
        base_stacking_order,
        frame_depth,
        node_types: &node_types,
        node_names: &node_names,
        node_values: &node_values,
        backend_node_ids: &backend_node_ids,
        attributes,
        dom_children: &dom_children,
        layout_map: &layout_map,
        layout_styles,
        text_values: &text_values,
        input_values: &input_values,
        input_checked: &input_checked,
        option_selected: &option_selected,
        is_clickable: &is_clickable,
        content_doc_indices: &content_doc_indices,
        frame_owner: &frame_owner,
        has_laid_out_desc: &has_laid_out_desc,
        has_text_desc: &has_text_desc,
        next_shadow_scope: 0,
    };

    let root_style = ComputedStyleSummary {
        background_color: behind,
        ..Default::default()
    };
    for &r in &dom_roots {
        walk_dom(
            r,
            0,
            parent_box_idx,
            &root_style,
            base_stacking_order,
            0,
            &mut walk,
        );
    }
}

fn ingest_ax_tree(ax_val: &Value, out: &mut HashMap<i64, AxNodeInfo>) {
    let Some(nodes) = ax_val.get("nodes").and_then(|v| v.as_array()) else {
        return;
    };
    for node in nodes {
        let Some(bid) = node.get("backendDOMNodeId").and_then(|v| v.as_i64()) else {
            continue;
        };
        if bid <= 0 {
            continue;
        }
        let ignored = node
            .get("ignored")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let role = node
            .get("role")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let name = node
            .get("name")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let value = node
            .get("value")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut info = AxNodeInfo {
            role,
            name,
            value,
            ignored,
            ..Default::default()
        };

        if let Some(props) = node.get("properties").and_then(|v| v.as_array()) {
            for prop in props {
                let pname = prop.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let pval = prop.get("value").and_then(|v| v.get("value"));
                match pname {
                    "focused" => info.focused = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "disabled" => info.disabled = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "readonly" => info.readonly = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "required" => info.required = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "modal" => info.modal = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "expanded" => info.expanded = pval.and_then(|v| v.as_bool()),
                    "selected" => info.selected = pval.and_then(|v| v.as_bool()).unwrap_or(false),
                    "checked" => {
                        info.checked = match pval {
                            Some(Value::Bool(b)) => Some(*b),
                            Some(Value::String(s)) => match s.as_str() {
                                "true" => Some(true),
                                "false" => Some(false),
                                _ => None,
                            },
                            _ => None,
                        };
                    }
                    _ => {}
                }
            }
        }
        // Prefer non-ignored AX entries if Chrome emits multiple entries for the same backendDOMNodeId.
        match out.get(&bid) {
            Some(existing) if !existing.ignored && info.ignored => {}
            _ => {
                out.insert(bid, info);
            }
        }
    }
}

fn map_ax_role_to_aria(ax_role: &str, tag: &str) -> Option<&'static str> {
    // Let native HTML element semantics handle standard tags cleanly.
    if matches!(
        tag,
        "a" | "button"
            | "input"
            | "select"
            | "textarea"
            | "img"
            | "svg"
            | "canvas"
            | "video"
            | "iframe"
            | "nav"
            | "main"
            | "header"
            | "footer"
            | "aside"
            | "form"
            | "dialog"
            | "table"
            | "tr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    ) {
        return None;
    }
    match ax_role {
        "button" => Some("button"),
        "link" => Some("link"),
        "textbox" => Some("textbox"),
        "searchbox" => Some("searchbox"),
        "checkbox" => Some("checkbox"),
        "radio" => Some("radio"),
        "combobox" => Some("combobox"),
        "listbox" => Some("listbox"),
        "listboxoption" | "option" => Some("option"),
        "tab" => Some("tab"),
        "tablist" => Some("tablist"),
        "menuitem" | "menuitemcheckbox" | "menuitemradio" => Some("menuitem"),
        "menu" | "menubar" => Some("menu"),
        "switch" => Some("switch"),
        "dialog" => Some("dialog"),
        "alertdialog" => Some("alertdialog"),
        "alert" => Some("alert"),
        "status" => Some("status"),
        "navigation" => Some("navigation"),
        "main" => Some("main"),
        "banner" => Some("banner"),
        "contentinfo" => Some("contentinfo"),
        "complementary" => Some("complementary"),
        "form" => Some("form"),
        "search" => Some("search"),
        "toolbar" => Some("toolbar"),
        "heading" => Some("heading"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_computed_style(
    style_indices: Option<&Vec<Value>>,
    strings: &[String],
    parent: &ComputedStyleSummary,
    agg: &LayoutNodeAggregate,
    tag: &str,
    base_stacking_order: u32,
    frame_depth: u32,
    parent_paint_order: u32,
) -> (ComputedStyleSummary, f32, (bool, bool)) {
    let get = |idx: usize| -> &str {
        let Some(arr) = style_indices else {
            return "";
        };
        let Some(si) = arr.get(idx).and_then(|v| v.as_i64()) else {
            return "";
        };
        if si < 0 || (si as usize) >= strings.len() {
            ""
        } else {
            strings[si as usize].as_str()
        }
    };

    let display = match get(0) {
        "none" => DisplayMode::None,
        "block" => DisplayMode::Block,
        "inline" => DisplayMode::Inline,
        "inline-block" => DisplayMode::InlineBlock,
        "flex" | "inline-flex" => DisplayMode::Flex,
        "grid" | "inline-grid" => DisplayMode::Grid,
        "table" | "inline-table" => DisplayMode::Table,
        "table-row" => DisplayMode::TableRow,
        "table-cell" => DisplayMode::TableCell,
        "list-item" => DisplayMode::ListItem,
        "contents" => DisplayMode::Contents,
        "" => DisplayMode::Block,
        _ => DisplayMode::Other,
    };

    let visibility = match get(1) {
        "hidden" => Visibility::Hidden,
        "collapse" => Visibility::Collapse,
        _ => Visibility::Visible,
    };

    let mut opacity = get(2)
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);

    // Track CSS clip-hiding primitives (`clip-path: inset(50%)`/`circle(0px)`, `clip: rect(0px...)`)
    // separately from `visibility: hidden` so hidden text is stripped as `ClippedOut` while
    // legitimate `.sr-only` icon labels and visibly-labeled radio/checkbox controls still work.
    let clipped_zero = is_hiding_clip_path(get(15)) || is_hiding_clip(get(16));
    if is_zero_opacity_filter(get(17)) {
        opacity = 0.0;
    }

    let base_color = parse_css_color(get(3)).unwrap_or(parent.color);
    let color = parse_css_color(get(18)).unwrap_or(base_color);
    let bg_img = get(14);
    let uniform_grad = parse_uniform_gradient_color(bg_img);
    let own_bg =
        uniform_grad.unwrap_or_else(|| parse_css_color(get(4)).unwrap_or(Rgba::TRANSPARENT));
    let effective_bg = agg.blended_bg.unwrap_or_else(|| {
        // The colour of a multi-stop gradient or picture is not known, and neither is an unreadable color.
        let is_unread = !get(4).is_empty() && parse_css_color(get(4)).is_none();
        if (!matches!(bg_img, "" | "none") && uniform_grad.is_none()) || is_unread {
            Rgba::TRANSPARENT
        } else if own_bg.a > 0.01 {
            own_bg.composite_over(parent.background_color)
        } else {
            parent.background_color
        }
    });

    let font_size_px = parse_px(get(5)).unwrap_or(parent.font_size_px);
    let z_index = get(6).parse::<i32>().unwrap_or(0);

    let ov = get(7);
    let ov_x = get(8);
    let ov_y = get(9);
    let is_clip_val = |s: &str| matches!(s, "hidden" | "clip" | "scroll" | "auto");
    let is_scroll_val = |s: &str| matches!(s, "scroll" | "auto");
    // Only apply `overflow_hidden` clipping on containers (not `body`/`html`, where viewport clips).
    let is_container = tag != "body" && tag != "html";
    let clips_x = is_container && (is_clip_val(ov) || is_clip_val(ov_x));
    let clips_y = is_container && (is_clip_val(ov) || is_clip_val(ov_y));
    let overflow_hidden = clips_x || clips_y;
    let scrollable_x = tag != "html" && (is_scroll_val(ov) || is_scroll_val(ov_x));
    let scrollable_y = tag != "html" && (is_scroll_val(ov) || is_scroll_val(ov_y));

    let pos = get(10);
    let position = match pos {
        "relative" => backend_trait::CssPosition::Relative,
        "absolute" => backend_trait::CssPosition::Absolute,
        "fixed" => backend_trait::CssPosition::Fixed,
        "sticky" => backend_trait::CssPosition::Sticky,
        _ => backend_trait::CssPosition::Static,
    };
    let position_fixed_or_sticky = matches!(
        position,
        backend_trait::CssPosition::Fixed | backend_trait::CssPosition::Sticky
    );
    let cursor_pointer = get(11) == "pointer";
    let pointer_events_none = get(12) == "none";

    let stacking_order = map_paint_order(
        agg.paint_order,
        parent_paint_order,
        base_stacking_order,
        frame_depth,
    );

    let summary = ComputedStyleSummary {
        display,
        visibility,
        opacity,
        font_size_px,
        color,
        background_color: effective_bg,
        z_index,
        creates_stacking_context: agg.creates_stacking_context
            || z_index != 0
            || position_fixed_or_sticky,
        stacking_order,
        is_opaque_backdrop: false, // set by caller with modal/body logic
        overflow_hidden,
        clips_x,
        clips_y,
        clipped_zero,
        pointer_events_none,
        cursor_pointer,
        position_fixed_or_sticky,
        position,
        is_top_layer: false,
    };

    (summary, own_bg.a, (scrollable_x, scrollable_y))
}

fn map_paint_order(
    raw_paint_order: i64,
    parent_paint_order: u32,
    base_stacking_order: u32,
    frame_depth: u32,
) -> u32 {
    if raw_paint_order < 0 {
        return parent_paint_order;
    }
    let po = raw_paint_order as u32;
    match frame_depth {
        0 => po.saturating_add(1).saturating_mul(100_000),
        1 => base_stacking_order.saturating_add(po.saturating_add(1).min(999).saturating_mul(100)),
        _ => base_stacking_order.saturating_add(po.saturating_add(1).min(99)),
    }
}

fn doc_rect_to_vp(
    r: Rect,
    scroll_x: f32,
    scroll_y: f32,
    frame_offset_x: f32,
    frame_offset_y: f32,
) -> Rect {
    Rect::new(
        r.x - scroll_x + frame_offset_x,
        r.y - scroll_y + frame_offset_y,
        r.w,
        r.h,
    )
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    if a.area() <= 0.0 {
        return b;
    }
    if b.area() <= 0.0 {
        return a;
    }
    let x1 = a.x.min(b.x);
    let y1 = a.y.min(b.y);
    let x2 = a.right().max(b.right());
    let y2 = a.bottom().max(b.bottom());
    Rect::new(x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
}

fn parse_rect_4(val: Option<&Value>) -> Rect {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Rect::default();
    };
    if arr.len() < 4 {
        return Rect::default();
    }
    let x = arr[0].as_f64().unwrap_or(0.0) as f32;
    let y = arr[1].as_f64().unwrap_or(0.0) as f32;
    let w = arr[2].as_f64().unwrap_or(0.0) as f32;
    let h = arr[3].as_f64().unwrap_or(0.0) as f32;
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
        return Rect::default();
    }
    Rect::new(x, y, w.max(0.0), h.max(0.0))
}

#[allow(clippy::too_many_arguments)]
fn collect_select_options(
    u: usize,
    dom_children: &[Vec<usize>],
    node_types: &[i64],
    node_names: &[i64],
    node_values: &[i64],
    backend_node_ids: &[i64],
    attributes: &[Value],
    option_selected: &HashSet<usize>,
    strings: &[String],
    parent_disabled: bool,
    out: &mut Vec<SelectOptionInfo>,
) {
    for &c in &dom_children[u] {
        let cname = str_at(strings, node_names.get(c).copied()).to_ascii_lowercase();
        let attrs = parse_attrs(attributes.get(c), strings);
        let disabled = parent_disabled || attrs.contains_key("disabled");
        if cname == "option" {
            let txt = collect_raw_dom_text(c, dom_children, node_types, node_values, strings);
            let value = attrs.get("value").cloned();
            out.push(SelectOptionInfo {
                backend_node_id: backend_node_ids.get(c).copied().unwrap_or(0),
                text: if txt.is_empty() {
                    value.clone().unwrap_or_default()
                } else {
                    txt
                },
                value,
                selected: option_selected.contains(&c),
                disabled,
            });
        } else if cname == "optgroup" {
            collect_select_options(
                c,
                dom_children,
                node_types,
                node_names,
                node_values,
                backend_node_ids,
                attributes,
                option_selected,
                strings,
                disabled,
                out,
            );
        }
    }
}

fn find_svg_use_href(
    svg_u: usize,
    dom_children: &[Vec<usize>],
    node_types: &[i64],
    node_names: &[i64],
    attributes: &[Value],
    strings: &[String],
) -> Option<(usize, String, bool)> {
    fn inline_style_hides(style: &str) -> bool {
        style.split(';').any(|decl| {
            let Some((k, v)) = decl.split_once(':') else {
                return false;
            };
            let prop = k.trim();
            let val = v.split_whitespace().next().unwrap_or("");
            (prop.eq_ignore_ascii_case("display") && val.eq_ignore_ascii_case("none"))
                || (prop.eq_ignore_ascii_case("visibility")
                    && (val.eq_ignore_ascii_case("hidden") || val.eq_ignore_ascii_case("collapse")))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn rec(
        u: usize,
        depth: usize,
        inherited_aria_hidden: bool,
        dom_children: &[Vec<usize>],
        node_types: &[i64],
        node_names: &[i64],
        attributes: &[Value],
        strings: &[String],
    ) -> Option<(usize, String, bool)> {
        if depth > 16 {
            return None;
        }
        for &c in &dom_children[u] {
            if node_types.get(c).copied() != Some(1) {
                continue;
            }
            let cname = str_at(strings, node_names.get(c).copied()).to_ascii_lowercase();
            if cname == "defs" || cname == "symbol" {
                continue;
            }
            let attrs = parse_attrs(attributes.get(c), strings);
            if attrs.contains_key("hidden")
                || attrs.get("style").is_some_and(|s| inline_style_hides(s))
            {
                continue;
            }
            let aria_hidden = inherited_aria_hidden
                || attrs
                    .get("aria-hidden")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            if cname == "use" {
                if let Some(href) = attrs.get("href").or_else(|| attrs.get("xlink:href")) {
                    if !href.trim().is_empty() {
                        return Some((c, href.clone(), aria_hidden));
                    }
                }
            }
            if let Some(found) = rec(
                c,
                depth + 1,
                aria_hidden,
                dom_children,
                node_types,
                node_names,
                attributes,
                strings,
            ) {
                return Some(found);
            }
        }
        None
    }

    rec(
        svg_u,
        0,
        false,
        dom_children,
        node_types,
        node_names,
        attributes,
        strings,
    )
}

fn collect_raw_dom_text(
    u: usize,
    dom_children: &[Vec<usize>],
    node_types: &[i64],
    node_values: &[i64],
    strings: &[String],
) -> String {
    let mut parts = Vec::new();
    fn rec(
        u: usize,
        depth: usize,
        ch: &[Vec<usize>],
        nts: &[i64],
        nvs: &[i64],
        strings: &[String],
        parts: &mut Vec<String>,
    ) {
        if depth > MAX_DOM_DEPTH || u >= ch.len() || parts.len() >= 1024 {
            return;
        }
        if nts.get(u).copied() == Some(3) {
            let s = str_at(strings, nvs.get(u).copied());
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
            return;
        }
        for &c in &ch[u] {
            rec(c, depth + 1, ch, nts, nvs, strings, parts);
        }
    }
    rec(
        u,
        0,
        dom_children,
        node_types,
        node_values,
        strings,
        &mut parts,
    );
    parts.join(" ")
}

fn parse_attrs(val: Option<&Value>, strings: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return out;
    };
    let mut i = 0;
    while i + 1 < arr.len() {
        let k = str_at(strings, arr[i].as_i64()).to_ascii_lowercase();
        let v = str_at(strings, arr[i + 1].as_i64());
        if !k.is_empty() {
            out.insert(k, v);
        }
        i += 2;
    }
    out
}

fn str_at(strings: &[String], idx: Option<i64>) -> String {
    match idx {
        Some(i) if i >= 0 && (i as usize) < strings.len() => strings[i as usize].clone(),
        _ => String::new(),
    }
}

fn i64_array(val: Option<&Value>) -> Vec<i64> {
    val.and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(|x| x.as_i64().unwrap_or(-1)).collect())
        .unwrap_or_default()
}

fn parse_rare_bool(val: Option<&Value>) -> HashSet<usize> {
    let mut set = HashSet::new();
    if let Some(arr) = val.and_then(|v| v.get("index")).and_then(|v| v.as_array()) {
        for x in arr {
            if let Some(i) = x.as_u64() {
                set.insert(i as usize);
            }
        }
    }
    set
}

fn parse_rare_string(val: Option<&Value>, strings: &[String]) -> HashMap<usize, String> {
    let mut map = HashMap::new();
    let Some(obj) = val else {
        return map;
    };
    let indices = i64_array(obj.get("index"));
    let values = i64_array(obj.get("value"));
    for (&i, &si) in indices.iter().zip(values.iter()) {
        if i >= 0 {
            map.insert(i as usize, str_at(strings, Some(si)));
        }
    }
    map
}

fn parse_rare_int(val: Option<&Value>) -> HashMap<usize, i64> {
    let mut map = HashMap::new();
    let Some(obj) = val else {
        return map;
    };
    let indices = i64_array(obj.get("index"));
    let values = i64_array(obj.get("value"));
    for (&i, &v) in indices.iter().zip(values.iter()) {
        if i >= 0 {
            map.insert(i as usize, v);
        }
    }
    map
}

fn parse_opt_bool(v: Option<&String>) -> Option<bool> {
    match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

fn parse_px(s: &str) -> Option<f32> {
    let t = s.trim();
    if let Some(num) = t.strip_suffix("px") {
        num.trim().parse::<f32>().ok().filter(|v| v.is_finite())
    } else {
        t.parse::<f32>().ok().filter(|v| v.is_finite())
    }
}

/// Extracts a solid color when `background-image` is a single-color `linear-gradient(c, c)`
/// (used by camouflage prompt-injection payloads to bypass background contrast checks).
fn parse_uniform_gradient_color(bg_image: &str) -> Option<Rgba> {
    let s = bg_image.trim();
    let lower = s.to_ascii_lowercase();
    let inner = if lower.starts_with("linear-gradient(") {
        s.get("linear-gradient(".len()..s.len().saturating_sub(1))?
    } else if lower.starts_with("repeating-linear-gradient(") {
        s.get("repeating-linear-gradient(".len()..s.len().saturating_sub(1))?
    } else {
        return None;
    };
    if !s.ends_with(')') {
        return None;
    }
    // Split top-level comma-separated arguments (respecting nested `rgb(...)` parens).
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(inner[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    args.push(inner[start..].trim());
    if args.len() < 2 {
        return None;
    }
    // Skip an optional leading direction/angle argument (`to bottom`, `90deg`, `0.5turn`, etc.).
    let first_lower = args[0].to_ascii_lowercase();
    let stops = if first_lower.starts_with("to ")
        || first_lower.ends_with("deg")
        || first_lower.ends_with("rad")
        || first_lower.ends_with("grad")
        || first_lower.ends_with("turn")
    {
        &args[1..]
    } else {
        &args[..]
    };
    if stops.len() < 2 {
        return None;
    }
    let mut expected: Option<Rgba> = None;
    for stop in stops {
        // Strip trailing stop position tokens (`rgb(255, 255, 255) 0%` or `white 100%`).
        let color_part = if let Some(close) = stop.find(')') {
            &stop[..=close]
        } else {
            stop.split_whitespace().next().unwrap_or("")
        };
        let parsed = parse_css_color(color_part).or_else(|| {
            match color_part.to_ascii_lowercase().as_str() {
                "white" => Some(Rgba::WHITE),
                "black" => Some(Rgba::BLACK),
                _ => None,
            }
        })?;
        match expected {
            None => expected = Some(parsed),
            Some(prev) if prev == parsed => {}
            Some(_) => return None,
        }
    }
    expected
}

/// Parses Blink computed CSS colors (`rgb(...)`, `rgba(...)`, `rgb(r g b / a)`,
/// `color(srgb r g b / a)`, `#rrggbb`, `transparent`).
pub fn parse_css_color(input: &str) -> Option<Rgba> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if s.eq_ignore_ascii_case("transparent") {
        return Some(Rgba::TRANSPARENT);
    }
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some(Rgba::new(r, g, b, 1.0))
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Rgba::new(r, g, b, 1.0))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()? as f32 / 255.0;
                Some(Rgba::new(r, g, b, a))
            }
            _ => None,
        };
    }

    if let Some(inner) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 3 {
            let r = parse_color_channel(parts[0])?;
            let g = parse_color_channel(parts[1])?;
            let b = parse_color_channel(parts[2])?;
            let a = if parts.len() >= 4 {
                parse_alpha(parts[3]).unwrap_or(1.0)
            } else {
                1.0
            };
            return Some(Rgba::new(r, g, b, a));
        }
    }

    if let Some(inner) = s.strip_prefix("color(").and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<&str> = inner
            .split(|c: char| c == '/' || c.is_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() >= 4 {
            let space = parts[0].to_ascii_lowercase();
            let parse_c = |p: &str| match p {
                "none" => Some(0.0_f32),
                _ => {
                    if let Some(pct) = p.strip_suffix('%') {
                        pct.parse::<f32>()
                            .ok()
                            .filter(|v| v.is_finite())
                            .map(|v| v / 100.0)
                    } else {
                        p.parse::<f32>().ok().filter(|v| v.is_finite())
                    }
                }
            };
            let a = if parts.len() >= 5 {
                parse_alpha(parts[4]).unwrap_or(1.0)
            } else {
                1.0
            };
            if space == "srgb" {
                let r = (parse_c(parts[1])?.clamp(0.0, 1.0) * 255.0).round() as u8;
                let g = (parse_c(parts[2])?.clamp(0.0, 1.0) * 255.0).round() as u8;
                let b = (parse_c(parts[3])?.clamp(0.0, 1.0) * 255.0).round() as u8;
                return Some(Rgba::new(r, g, b, a));
            }
            if matches!(
                space.as_str(),
                "srgb-linear" | "display-p3" | "a98-rgb" | "rec2020"
            ) {
                let (c1, c2, c3) = (parse_c(parts[1])?, parse_c(parts[2])?, parse_c(parts[3])?);
                let srgb_linear_from = |c: f32| {
                    let sign = c.signum();
                    let abs = c.abs();
                    if abs <= 0.04045 {
                        c / 12.92
                    } else {
                        sign * ((abs + 0.055) / 1.055).powf(2.4)
                    }
                };
                let to_srgb = |c: f32| {
                    let c = c.clamp(0.0, 1.0);
                    let enc = if c <= 0.003_130_8 {
                        12.92 * c
                    } else {
                        1.055 * c.powf(1.0 / 2.4) - 0.055
                    };
                    (enc.clamp(0.0, 1.0) * 255.0).round() as u8
                };
                let times = |m: [[f32; 3]; 3], v: [f32; 3]| {
                    m.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2])
                };
                let lin_srgb = match space.as_str() {
                    "srgb-linear" => [c1, c2, c3],
                    "display-p3" => times(
                        [
                            [1.224_940_1, -0.224_940_2, 0.0],
                            [-0.042_056_9, 1.042_057, 0.0],
                            [-0.019_637_6, -0.078_636_0, 1.098_273_6],
                        ],
                        [
                            srgb_linear_from(c1),
                            srgb_linear_from(c2),
                            srgb_linear_from(c3),
                        ],
                    ),
                    "a98-rgb" => {
                        let lin = |x: f32| x.signum() * x.abs().powf(563.0 / 256.0);
                        times(
                            [
                                [1.398_355, -0.398_355, 0.0],
                                [0.0, 1.0, 0.0],
                                [0.0, -0.042_929, 1.042_929],
                            ],
                            [lin(c1), lin(c2), lin(c3)],
                        )
                    }
                    "rec2020" => {
                        let lin = |x: f32| {
                            let s = x.signum();
                            let a = x.abs();
                            if a < 0.081_242_86 {
                                x / 4.5
                            } else {
                                s * ((a + 0.099_296_82) / 1.099_296_8).powf(1.0 / 0.45)
                            }
                        };
                        times(
                            [
                                [1.660_491, -0.587_641_1, -0.072_849_9],
                                [-0.124_550_5, 1.132_899_9, -0.008_349_4],
                                [-0.018_150_8, -0.100_578_9, 1.118_729_7],
                            ],
                            [lin(c1), lin(c2), lin(c3)],
                        )
                    }
                    _ => unreachable!(),
                };
                return Some(Rgba::new(
                    to_srgb(lin_srgb[0]),
                    to_srgb(lin_srgb[1]),
                    to_srgb(lin_srgb[2]),
                    a,
                ));
            }
        }
    }

    parse_lab_color(s)
}

fn is_hiding_clip_path(val: &str) -> bool {
    let s = val.trim().to_ascii_lowercase();
    if s.is_empty() || s == "none" {
        return false;
    }
    if let Some(inner) = s.strip_prefix("inset(").and_then(|r| r.strip_suffix(')')) {
        let tokens: Vec<&str> = inner
            .split_whitespace()
            .take_while(|t| *t != "round")
            .collect();
        let pct_nums: Vec<Option<f32>> = tokens
            .iter()
            .map(|t| t.strip_suffix('%').and_then(|n| n.parse::<f32>().ok()))
            .collect();
        let px_nums: Vec<Option<f32>> = tokens
            .iter()
            .map(|t| t.strip_suffix("px").and_then(|n| n.parse::<f32>().ok()))
            .collect();
        // Resolve CSS 1/2/3/4-arg shorthand (`top [right [bottom [left]]]`) for percentages.
        if !pct_nums.is_empty() && pct_nums.iter().all(Option::is_some) {
            let v: Vec<f32> = pct_nums.into_iter().flatten().collect();
            let (top, right, bottom, left) = match v.len() {
                1 => (v[0], v[0], v[0], v[0]),
                2 => (v[0], v[1], v[0], v[1]),
                3 => (v[0], v[1], v[2], v[1]),
                _ => (v[0], v[1], v[2], v[3]),
            };
            if top + bottom >= 100.0 || left + right >= 100.0 {
                return true;
            }
        }
        // Catch large pixel inset collapses (e.g. `inset(1000px)`).
        if px_nums.iter().flatten().any(|&p| p >= 500.0) {
            return true;
        }
    }
    if let Some(inner) = s.strip_prefix("circle(").and_then(|r| r.strip_suffix(')')) {
        if let Some(first) = inner.split_whitespace().next() {
            let trimmed = first.trim_end_matches("px").trim_end_matches('%');
            if trimmed.parse::<f32>().ok().is_some_and(|r| r <= 0.5) {
                return true;
            }
        }
    }
    if let Some(inner) = s.strip_prefix("ellipse(").and_then(|r| r.strip_suffix(')')) {
        let radii: Vec<f32> = inner
            .split_whitespace()
            .take_while(|t| *t != "at")
            .filter_map(|t| {
                t.trim_end_matches("px")
                    .trim_end_matches('%')
                    .parse::<f32>()
                    .ok()
            })
            .collect();
        if !radii.is_empty() && radii.iter().any(|&r| r <= 0.5) {
            return true;
        }
    }
    if let Some(inner) = s.strip_prefix("xywh(").and_then(|r| r.strip_suffix(')')) {
        let nums: Vec<f32> = inner
            .split_whitespace()
            .take_while(|t| *t != "round")
            .filter_map(|t| {
                t.trim_end_matches("px")
                    .trim_end_matches('%')
                    .parse::<f32>()
                    .ok()
            })
            .collect();
        if nums.len() >= 4 && (nums[2] <= 1.0 || nums[3] <= 1.0) {
            return true;
        }
    }
    if let Some(inner) = s.strip_prefix("rect(").and_then(|r| r.strip_suffix(')')) {
        let nums: Vec<f32> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .take_while(|t| *t != "round")
            .filter(|t| !t.is_empty())
            .filter_map(|t| {
                t.trim_end_matches("px")
                    .trim_end_matches('%')
                    .parse::<f32>()
                    .ok()
            })
            .collect();
        if nums.len() == 4 && (nums[2] - nums[0] <= 1.5 || nums[1] - nums[3] <= 1.5) {
            return true;
        }
    }
    if let Some(inner) = s.strip_prefix("path(").and_then(|r| r.strip_suffix(')')) {
        let stripped = inner.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        if stripped.is_empty() {
            return true;
        }
    }
    if let Some(inner) = s.strip_prefix("polygon(").and_then(|r| r.strip_suffix(')')) {
        let pts: Vec<(f32, f32)> = inner
            .split(',')
            .filter_map(|p| {
                let mut coords = p.split_whitespace().filter_map(|coord| {
                    coord
                        .trim_end_matches("px")
                        .trim_end_matches('%')
                        .parse::<f32>()
                        .ok()
                });
                Some((coords.next()?, coords.next()?))
            })
            .collect();
        if pts.len() < 3 {
            return true;
        }
        // Shoelace area catches both origin-collapsed and arbitrary point-collapsed polygons
        // like `polygon(50% 50%, 50% 50%, 50% 50%)`.
        let mut area2 = 0.0f32;
        for i in 0..pts.len() {
            let (x1, y1) = pts[i];
            let (x2, y2) = pts[(i + 1) % pts.len()];
            area2 += x1 * y2 - x2 * y1;
        }
        if (area2.abs() * 0.5) <= 0.5 {
            return true;
        }
    }
    false
}

fn is_hiding_clip(val: &str) -> bool {
    let s = val.trim().to_ascii_lowercase();
    if let Some(inner) = s.strip_prefix("rect(").and_then(|r| r.strip_suffix(')')) {
        let nums: Vec<f32> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.trim_end_matches("px").parse::<f32>().ok())
            .collect();
        if nums.len() == 4 {
            let h = nums[2] - nums[0];
            let w = nums[1] - nums[3];
            return h <= 1.5 || w <= 1.5;
        }
    }
    false
}

fn is_zero_opacity_filter(val: &str) -> bool {
    let s = val.trim().to_ascii_lowercase();
    // Scan EVERY filter function in the chain (so `opacity(0.8) opacity(0)` or `contrast(0)` cannot bypass).
    let mut rest = s.as_str();
    while let Some(open) = rest.find('(') {
        let name = rest[..open]
            .rsplit(|c: char| c.is_whitespace() || c == ')')
            .next()
            .unwrap_or("");
        let after = &rest[open + 1..];
        let Some((arg, tail)) = after.split_once(')') else {
            break;
        };
        let arg = arg.trim();
        let parsed_frac = if let Some(pct) = arg.strip_suffix('%') {
            pct.trim().parse::<f32>().ok().map(|v| v / 100.0)
        } else {
            arg.parse::<f32>().ok()
        };
        if matches!(name, "opacity" | "contrast" | "brightness")
            && parsed_frac.is_some_and(|v| v.is_finite() && v < 0.05)
        {
            return true;
        }
        if name == "blur" {
            if let Some(px) = arg
                .strip_suffix("px")
                .and_then(|n| n.trim().parse::<f32>().ok())
            {
                if px >= 12.0 {
                    return true;
                }
            }
        }
        rest = tail;
    }
    false
}

fn parse_srcset_urls(base_url: &str, srcset: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for candidate in srcset.split(',') {
        let trimmed = candidate.trim();
        if let Some(raw_url) = trimmed.split_whitespace().next() {
            if !raw_url.is_empty() {
                let abs = resolve_url(base_url, raw_url);
                if !urls.contains(&abs) {
                    urls.push(abs);
                }
            }
        }
    }
    urls
}

/// `oklab()`, `oklch()`, `lab()` and `lch()`, which Chrome does not turn into `rgb()`.
fn parse_lab_color(s: &str) -> Option<Rgba> {
    let (name, rest) = s.split_once('(')?;
    let parts: Vec<&str> = rest
        .strip_suffix(')')?
        .split(|c: char| c == '/' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    let number = |i: usize| match *parts.get(i)? {
        "none" => Some(0.0),
        part => part.parse::<f32>().ok().filter(|v| v.is_finite()),
    };
    let (l, mut a, mut b) = (number(0)?, number(1)?, number(2)?);
    if name.ends_with("lch") {
        let (sin, cos) = b.to_radians().sin_cos();
        (a, b) = (a * cos, a * sin);
    }
    let times = |m: [[f32; 3]; 3], v: [f32; 3]| m.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2]);
    let linear = match name {
        "oklab" | "oklch" => times(
            [
                [4.076_741_7, -3.307_711_6, 0.230_969_94],
                [-1.268_438, 2.609_757_4, -0.341_319_4],
                [-0.004_196_086_3, -0.703_418_6, 1.707_614_7],
            ],
            times(
                [
                    [1.0, 0.396_337_78, 0.215_803_76],
                    [1.0, -0.105_561_346, -0.063_854_17],
                    [1.0, -0.089_484_18, -1.291_485_5],
                ],
                [l, a, b],
            )
            .map(|v| v.powi(3)),
        ),
        "lab" | "lch" => {
            let y = (l + 16.0) / 116.0;
            let part = |f: f32| {
                if f > 6.0 / 29.0 {
                    f.powi(3)
                } else {
                    (f - 4.0 / 29.0) * 108.0 / 841.0
                }
            };
            // White is D50 in `lab()`.
            let (x, z) = (
                part(y + a / 500.0) * 0.964_295_7,
                part(y - b / 200.0) * 0.825_104_6,
            );
            times(
                [
                    [3.134_136, -1.617_386, -0.490_662_2],
                    [-0.978_795_5, 1.916_254_4, 0.033_442_87],
                    [0.071_955_39, -0.228_976_76, 1.405_386],
                ],
                [x, part(y), z],
            )
        }
        _ => return None,
    };
    if !linear.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [r, g, b] = linear.map(|v| {
        let v = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    });
    let alpha = parts.get(3).and_then(|p| parse_alpha(p)).unwrap_or(1.0);
    Some(Rgba::new(r, g, b, alpha))
}

fn parse_color_channel(s: &str) -> Option<u8> {
    if let Some(pct) = s.strip_suffix('%') {
        let p = pct
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())?
            .clamp(0.0, 100.0);
        Some(((p / 100.0) * 255.0).round() as u8)
    } else {
        Some(
            s.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())?
                .clamp(0.0, 255.0)
                .round() as u8,
        )
    }
}

fn parse_alpha(s: &str) -> Option<f32> {
    if let Some(pct) = s.strip_suffix('%') {
        Some((pct.parse::<f32>().ok().filter(|v| v.is_finite())? / 100.0).clamp(0.0, 1.0))
    } else {
        Some(
            s.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())?
                .clamp(0.0, 1.0),
        )
    }
}

fn make_node_key(frame_hash: u32, backend_node_id: i64, fallback_idx: usize) -> RawNodeKey {
    let low = if backend_node_id > 0 {
        backend_node_id as u32
    } else {
        0x8000_0000u32 | (fallback_idx as u32)
    };
    RawNodeKey(((frame_hash as u64) << 32) | (low as u64))
}

fn fnv1a_32(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

pub fn extract_origin(raw_url: &str) -> String {
    if let Ok(u) = url::Url::parse(raw_url) {
        let origin = u.origin().ascii_serialization();
        if origin != "null" {
            return origin;
        }
    }
    raw_url.to_string()
}

pub fn resolve_url(base_url: &str, relative_or_abs: &str) -> String {
    if let Ok(base) = url::Url::parse(base_url) {
        if let Ok(joined) = base.join(relative_or_abs) {
            return joined.to_string();
        }
    }
    relative_or_abs.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_and_classic_blink_css_colors() {
        assert_eq!(
            parse_css_color("rgb(255, 128, 0)"),
            Some(Rgba::new(255, 128, 0, 1.0))
        );
        assert_eq!(
            parse_css_color("rgba(0, 0, 0, 0)"),
            Some(Rgba::new(0, 0, 0, 0.0))
        );
        assert_eq!(
            parse_css_color("rgba(15, 23, 42, 0.5)"),
            Some(Rgba::new(15, 23, 42, 0.5))
        );
        assert_eq!(
            parse_css_color("rgb(255 255 255 / 50%)"),
            Some(Rgba::new(255, 255, 255, 0.5))
        );
        assert_eq!(
            parse_css_color("color(srgb 1 0 0.5 / 0.8)"),
            Some(Rgba::new(255, 0, 128, 0.8))
        );
        // As Chrome paints them.
        for (css, r, g, b) in [
            ("oklch(0.628 0.2577 29.23)", 255, 0, 0),
            ("oklab(1 0 0)", 255, 255, 255),
            ("oklch(0.21 0.034 264.665)", 16, 24, 40),
            ("lab(54.29 80.8 69.89)", 255, 0, 0),
            ("lch(0 none none)", 0, 0, 0),
        ] {
            let got = parse_css_color(css).unwrap();
            let near = |a: u8, b: u8| a.abs_diff(b) <= 2;
            assert!(
                near(got.r, r) && near(got.g, g) && near(got.b, b),
                "{css}: {got:?}"
            );
        }
        assert_eq!(
            parse_css_color("color(display-p3 1 1 1)"),
            Some(Rgba::new(255, 255, 255, 1.0))
        );
        assert_eq!(
            parse_css_color("color(display-p3 1 0 0)"),
            Some(Rgba::new(255, 0, 0, 1.0))
        );
        assert!(is_hiding_clip_path("inset(50%)"));
        assert!(is_hiding_clip_path("circle(0px at 50% 50%)"));
        assert!(is_hiding_clip("rect(0px, 0px, 0px, 0px)"));
        assert!(is_zero_opacity_filter("blur(1px) opacity(0)"));
        assert!(!is_zero_opacity_filter("opacity(0.8)"));
        assert_eq!(parse_css_color("transparent"), Some(Rgba::TRANSPARENT));
        assert_eq!(
            parse_css_color("#f4f4f4"),
            Some(Rgba::new(244, 244, 244, 1.0))
        );
    }

    #[test]
    fn maps_ax_listbox_option_role() {
        assert_eq!(map_ax_role_to_aria("listboxoption", "div"), Some("option"));
        assert_eq!(map_ax_role_to_aria("option", "li"), Some("option"));
        // Native HTML elements keep their own semantics rather than overriding with AX roles.
        assert_eq!(map_ax_role_to_aria("listboxoption", "button"), None);
    }

    #[test]
    fn color_parser_handles_non_ascii_hex_nan_alpha_uniform_gradients_and_nested_paint_order() {
        // Non-ASCII hex strings matching byte len 3 or 6 MUST NOT panic on UTF-8 slicing.
        assert_eq!(parse_css_color("#éa"), None);
        assert_eq!(parse_css_color("#€€"), None);

        // NaN alpha MUST NOT propagate f32::NAN into Rgba.a.
        let c = parse_css_color("oklch(0.5 0.2 0 / nan)").unwrap();
        assert!(c.a.is_finite());
        assert_eq!(c.a, 1.0);
        assert_eq!(parse_css_color("oklch(nan 0.2 0)"), None);

        // Single-color linear-gradient camouflage yields that exact Rgba; multi-stop returns None.
        assert_eq!(
            parse_uniform_gradient_color("linear-gradient(rgb(255, 255, 255), rgb(255, 255, 255))"),
            Some(Rgba::WHITE)
        );
        assert_eq!(
            parse_uniform_gradient_color("linear-gradient(90deg, white 0%, white 100%)"),
            Some(Rgba::WHITE)
        );
        assert_eq!(
            parse_uniform_gradient_color("linear-gradient(white, black)"),
            None
        );

        // Depth-2 iframe paint order stays strictly inside its parent depth-1 bucket.
        let top0 = map_paint_order(0, 0, 0, 0);
        let top1 = map_paint_order(1, 0, 0, 0);
        let d1 = map_paint_order(5, top0, top0, 1);
        let d2 = map_paint_order(50, d1, d1, 2);
        assert!(top0 < d1 && d1 < d2 && d2 < top1);
    }
}
