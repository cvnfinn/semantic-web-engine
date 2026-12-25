use crate::css::{
    apply_declaration, parse_declarations, selector_matches, ua_default_style, ComputedCss,
    FlexDir, LengthVal, MatchElement, PositionMode,
};
use crate::dom::DomDocument;
use backend_trait::{
    ComputedStyleSummary, DisplayMode, InteractivitySignals, RawLayoutBox, RawLayoutFrame,
};
use semantic_ir::{LoadingMode, Rect, Rgba, ViewportMetrics};
use taffy::prelude::*;

/// Computes a paint-free `RawLayoutFrame` using CSS cascade resolution + real `taffy` layout
/// (Flexbox / Grid / Block) + CSS stacking context ordering.
pub fn compute_layout_frame(
    doc: &DomDocument,
    viewport_w: f32,
    viewport_h: f32,
    scroll_x: f32,
    scroll_y: f32,
    loading_mode: LoadingMode,
    last_mutation_ms: u64,
) -> RawLayoutFrame {
    let n = doc.nodes.len();
    let mut computed: Vec<ComputedCss> = vec![ComputedCss::default(); n];
    let mut eff_bg: Vec<Rgba> = vec![Rgba::WHITE; n];

    // 1. Resolve CSS cascade & inheritance top-down.
    fn resolve_css_rec(
        idx: usize,
        doc: &DomDocument,
        ancestors: &mut Vec<usize>,
        parent_css: Option<&ComputedCss>,
        parent_bg: Rgba,
        computed: &mut [ComputedCss],
        eff_bg: &mut [Rgba],
    ) {
        let node = &doc.nodes[idx];
        if node.removed {
            return;
        }
        let mut style = if node.tag == "#document" || node.tag == "#text" {
            let mut s = ua_default_style(&node.tag, &node.attrs, parent_css);
            if node.tag == "#text" {
                s.display = DisplayMode::Inline;
            }
            s
        } else {
            let mut s = ua_default_style(&node.tag, &node.attrs, parent_css);
            ancestors.push(idx);
            let chain: Vec<MatchElement<'_>> = ancestors
                .iter()
                .map(|&a| {
                    let an = &doc.nodes[a];
                    MatchElement {
                        tag: &an.tag,
                        id: an.attrs.get("id").map(|x| x.as_str()),
                        classes: &an.classes,
                        attrs: &an.attrs,
                    }
                })
                .collect();

            // Collect matching stylesheet rules sorted by (specificity, rule_order).
            let mut matched: Vec<((u32, u32, u32), usize)> = doc
                .stylesheet
                .rules
                .iter()
                .enumerate()
                .filter(|(_, rule)| selector_matches(&rule.selector, &chain))
                .map(|(i, rule)| (rule.specificity, i))
                .collect();
            matched.sort_by_key(|&(spec, i)| (spec, i));
            for (_, rule_idx) in matched {
                for (prop, val) in &doc.stylesheet.rules[rule_idx].declarations {
                    apply_declaration(&mut s, prop, val);
                }
            }
            // Inline `style="..."` wins over stylesheet rules.
            if let Some(inline) = node.attrs.get("style") {
                for (prop, val) in parse_declarations(inline) {
                    apply_declaration(&mut s, &prop, &val);
                }
            }
            if node.attrs.contains_key("hidden") {
                s.display = DisplayMode::None;
            }
            ancestors.pop();
            s
        };

        // Ensure `<dialog open>` always forms an opaque backdrop overlay even if CSS didn't specify bg.
        if node.tag == "dialog" && node.attrs.contains_key("open") && style.background_color.a < 0.1
        {
            style.background_color = Rgba::WHITE;
        }

        let bg = if style.background_color.a > 0.05 {
            style.background_color.composite_over(parent_bg)
        } else {
            parent_bg
        };
        eff_bg[idx] = bg;
        computed[idx] = style.clone();

        if node.tag != "#document" && node.tag != "#text" {
            ancestors.push(idx);
        }
        for &c in &node.children {
            resolve_css_rec(c, doc, ancestors, Some(&style), bg, computed, eff_bg);
        }
        if node.tag != "#document" && node.tag != "#text" {
            ancestors.pop();
        }
    }

    let mut anc = Vec::new();
    resolve_css_rec(
        doc.root,
        doc,
        &mut anc,
        None,
        Rgba::WHITE,
        &mut computed,
        &mut eff_bg,
    );

    // 2. Build real `taffy::TaffyTree` for Flexbox / Grid / Block box layout!
    let mut taffy: TaffyTree<()> = TaffyTree::new();
    let mut dom_to_taffy: Vec<Option<NodeId>> = vec![None; n];

    fn build_taffy_rec(
        idx: usize,
        doc: &DomDocument,
        computed: &[ComputedCss],
        viewport_w: f32,
        viewport_h: f32,
        taffy: &mut TaffyTree<()>,
        dom_to_taffy: &mut [Option<NodeId>],
    ) -> Option<NodeId> {
        let node = &doc.nodes[idx];
        if node.removed || node.tag == "#comment" {
            return None;
        }
        let css = &computed[idx];
        if css.display == DisplayMode::None {
            return None;
        }
        // Ignore pure whitespace text nodes in layout tree so flex gaps stay clean.
        if node.tag == "#text" && node.text.trim().is_empty() {
            return None;
        }
        // Ignore <option> inside <select> for visual layout boxes.
        if node.tag == "option" {
            return None;
        }

        let mut taffy_children = Vec::new();
        for &c in &node.children {
            if let Some(cid) = build_taffy_rec(
                c,
                doc,
                computed,
                viewport_w,
                viewport_h,
                taffy,
                dom_to_taffy,
            ) {
                taffy_children.push(cid);
            }
        }

        let tstyle = to_taffy_style(
            node,
            css,
            !taffy_children.is_empty(),
            viewport_w,
            viewport_h,
        );
        let tid = if taffy_children.is_empty() {
            taffy.new_leaf(tstyle).ok()?
        } else {
            taffy.new_with_children(tstyle, &taffy_children).ok()?
        };
        dom_to_taffy[idx] = Some(tid);
        Some(tid)
    }

    if let Some(root_tid) = build_taffy_rec(
        doc.root,
        doc,
        &computed,
        viewport_w,
        viewport_h,
        &mut taffy,
        &mut dom_to_taffy,
    ) {
        let _ = taffy.compute_layout(
            root_tid,
            Size {
                width: AvailableSpace::Definite(viewport_w),
                height: AvailableSpace::MaxContent,
            },
        );
    }

    // 3. Walk DOM tree extracting absolute document rects, fixed rects, clip rects, and stacking keys.
    let mut raw_rects: Vec<Rect> = vec![Rect::default(); n];
    let mut raw_clips: Vec<Option<Rect>> = vec![None; n];
    let mut is_fixed_tree: Vec<bool> = vec![false; n];
    let mut doc_height_px = viewport_h;
    let mut doc_width_px = viewport_w;

    #[allow(clippy::too_many_arguments)]
    fn extract_rects_rec(
        idx: usize,
        doc: &DomDocument,
        computed: &[ComputedCss],
        taffy: &TaffyTree<()>,
        dom_to_taffy: &[Option<NodeId>],
        parent_origin_x: f32,
        parent_origin_y: f32,
        parent_fixed: bool,
        parent_sticky: bool,
        parent_clip: Option<Rect>,
        viewport_w: f32,
        viewport_h: f32,
        scroll_x: f32,
        scroll_y: f32,
        raw_rects: &mut [Rect],
        raw_clips: &mut [Option<Rect>],
        is_fixed_tree: &mut [bool],
        doc_w: &mut f32,
        doc_h: &mut f32,
    ) {
        let node = &doc.nodes[idx];
        if node.removed || node.tag == "#comment" {
            return;
        }
        let css = &computed[idx];
        let is_fixed = parent_fixed || css.position == PositionMode::Fixed;
        let is_sticky = parent_sticky || css.position == PositionMode::Sticky;
        is_fixed_tree[idx] = is_fixed;

        let (abs_x, abs_y, w, h) = if let Some(tid) = dom_to_taffy[idx] {
            if let Ok(lay) = taffy.layout(tid) {
                if css.position == PositionMode::Fixed {
                    let fx = resolve_inset_opt(css.left, viewport_w)
                        .or_else(|| {
                            resolve_inset_opt(css.right, viewport_w)
                                .map(|r| viewport_w - r - lay.size.width)
                        })
                        .unwrap_or(lay.location.x);
                    let fy = resolve_inset_opt(css.top, viewport_h)
                        .or_else(|| {
                            resolve_inset_opt(css.bottom, viewport_h)
                                .map(|b| viewport_h - b - lay.size.height)
                        })
                        .unwrap_or(lay.location.y);
                    (fx, fy, lay.size.width, lay.size.height)
                } else {
                    (
                        parent_origin_x + lay.location.x,
                        parent_origin_y + lay.location.y,
                        lay.size.width,
                        lay.size.height,
                    )
                }
            } else {
                (parent_origin_x, parent_origin_y, 0.0, 0.0)
            }
        } else {
            (parent_origin_x, parent_origin_y, 0.0, 0.0)
        };

        if !is_fixed
            && !parent_sticky
            && css.display != DisplayMode::None
            && abs_x >= -10.0
            && abs_y >= -10.0
        {
            *doc_w = doc_w.max(abs_x + w);
            *doc_h = doc_h.max(abs_y + h);
        }

        // Convert to viewport coordinates (fixed elements ignore scroll; sticky clamps at top >= inset
        // and propagates its sticky delta to all descendants!).
        let (vp_x, vp_y, sticky_dx, sticky_dy) = if is_fixed {
            (abs_x, abs_y, 0.0, 0.0)
        } else if css.position == PositionMode::Sticky {
            let top_stick = resolve_inset_opt(css.top, viewport_h).unwrap_or(0.0);
            let raw_vy = abs_y - scroll_y;
            let stuck_vy = raw_vy.max(top_stick);
            (abs_x - scroll_x, stuck_vy, 0.0, stuck_vy - raw_vy)
        } else {
            (abs_x - scroll_x, abs_y - scroll_y, 0.0, 0.0)
        };

        let my_rect = Rect::new(vp_x, vp_y, w, h);
        raw_rects[idx] = my_rect;
        raw_clips[idx] = parent_clip;

        let child_clip = if css.overflow_hidden || css.overflow_scroll_y || css.overflow_scroll_x {
            match parent_clip {
                Some(prev) => prev
                    .intersect(&my_rect)
                    .or(Some(Rect::new(0.0, 0.0, 0.0, 0.0))),
                None => Some(my_rect),
            }
        } else {
            parent_clip
        };

        let child_origin_x = abs_x + sticky_dx - node.scroll_x;
        let child_origin_y = abs_y + sticky_dy - node.scroll_y;

        for &c in &node.children {
            extract_rects_rec(
                c,
                doc,
                computed,
                taffy,
                dom_to_taffy,
                child_origin_x,
                child_origin_y,
                is_fixed,
                is_sticky,
                child_clip,
                viewport_w,
                viewport_h,
                scroll_x,
                scroll_y,
                raw_rects,
                raw_clips,
                is_fixed_tree,
                doc_w,
                doc_h,
            );
        }
    }

    extract_rects_rec(
        doc.root,
        doc,
        &computed,
        &taffy,
        &dom_to_taffy,
        0.0,
        0.0,
        false,
        false,
        None,
        viewport_w,
        viewport_h,
        scroll_x,
        scroll_y,
        &mut raw_rects,
        &mut raw_clips,
        &mut is_fixed_tree,
        &mut doc_width_px,
        &mut doc_height_px,
    );

    // 4. Compute CSS 2.1 Appendix E stacking context paint order:
    //    `(top_layer, paint_band, z_index, doc_order)` where:
    //    - top_layer = 1 ONLY for HTML top-layer modals (`<dialog open>` / `aria-modal="true"`), else 0
    //    - paint_band = -1 for negative z-index (paints behind normal flow & opaque `<body>`),
    //                    0 for normal static in-flow elements,
    //                    1 for positioned (relative/absolute/fixed/sticky) with z-index 0 or opacity < 1,
    //                    2 for positive z-index.
    type StackTuple = (u8, i8, i32, usize);
    let mut stacking_keys: Vec<Vec<StackTuple>> = vec![Vec::new(); n];
    fn compute_stacking_rec(
        idx: usize,
        doc: &DomDocument,
        computed: &[ComputedCss],
        current_ctx: &[StackTuple],
        order_counter: &mut usize,
        out_keys: &mut [Vec<StackTuple>],
    ) {
        let node = &doc.nodes[idx];
        if node.removed {
            return;
        }
        *order_counter += 1;
        let my_order = *order_counter;
        let css = &computed[idx];
        let is_modal_top = (node.tag == "dialog" && node.attrs.contains_key("open"))
            || node
                .attrs
                .get("aria-modal")
                .map(|v| v == "true")
                .unwrap_or(false);
        let is_positioned = css.position != PositionMode::Static;
        let creates_ctx = is_modal_top
            || css.z_index != 0
            || matches!(css.position, PositionMode::Fixed | PositionMode::Sticky)
            || css.opacity < 1.0;

        let mut my_key = current_ctx.to_vec();
        if is_modal_top {
            my_key.push((1, 0, css.z_index, my_order));
        } else if css.z_index < 0 {
            my_key.push((0, -1, css.z_index, my_order));
        } else if css.z_index > 0 {
            my_key.push((0, 2, css.z_index, my_order));
        } else if is_positioned || css.opacity < 1.0 {
            my_key.push((0, 1, 0, my_order));
        } else {
            my_key.push((0, 0, 0, my_order));
        }
        out_keys[idx] = my_key.clone();

        let child_base = if creates_ctx {
            my_key.as_slice()
        } else {
            current_ctx
        };
        for &c in &node.children {
            compute_stacking_rec(c, doc, computed, child_base, order_counter, out_keys);
        }
    }
    let mut ord = 0usize;
    compute_stacking_rec(doc.root, doc, &computed, &[], &mut ord, &mut stacking_keys);

    let mut order_indices: Vec<usize> = (0..n).collect();
    order_indices.sort_by(|&a, &b| stacking_keys[a].cmp(&stacking_keys[b]));
    let mut stacking_order = vec![0u32; n];
    for (rank, &node_idx) in order_indices.iter().enumerate() {
        stacking_order[node_idx] = (rank + 1) as u32;
    }

    // 5. Emit `RawLayoutBox` arena (skipping `#document`, `html`, `head`, `script`, `style`, `<option>`, `#comment`).
    //    `body` IS emitted as a non-semantic opaque viewport canvas box so negative `z-index` traps
    //    behind the page background are naturally occluded by exact 2D stacking order!
    let mut dom_to_box: Vec<Option<usize>> = vec![None; n];
    let mut boxes: Vec<RawLayoutBox> = Vec::with_capacity(n);

    #[allow(clippy::too_many_arguments)]
    fn emit_boxes_rec(
        idx: usize,
        parent_box: Option<usize>,
        doc: &DomDocument,
        computed: &[ComputedCss],
        eff_bg: &[Rgba],
        raw_rects: &[Rect],
        raw_clips: &[Option<Rect>],
        stacking_order: &[u32],
        viewport_w: f32,
        viewport_h: f32,
        dom_to_box: &mut [Option<usize>],
        boxes: &mut Vec<RawLayoutBox>,
    ) {
        let node = &doc.nodes[idx];
        if node.removed
            || matches!(
                node.tag.as_str(),
                "#comment"
                    | "head"
                    | "script"
                    | "style"
                    | "meta"
                    | "link"
                    | "title"
                    | "noscript"
                    | "option"
            )
        {
            return;
        }
        if node.tag == "#text" && node.text.trim().is_empty() {
            return;
        }
        if matches!(node.tag.as_str(), "#document" | "html") {
            for &c in &node.children {
                emit_boxes_rec(
                    c,
                    parent_box,
                    doc,
                    computed,
                    eff_bg,
                    raw_rects,
                    raw_clips,
                    stacking_order,
                    viewport_w,
                    viewport_h,
                    dom_to_box,
                    boxes,
                );
            }
            return;
        }

        let css = &computed[idx];
        let is_body = node.tag == "body";
        let is_modal = node
            .attrs
            .get("aria-modal")
            .map(|v| v == "true")
            .unwrap_or(false)
            || (node.tag == "dialog" && node.attrs.contains_key("open"));
        let is_opaque_backdrop =
            is_modal || css.background_color.a >= 0.85 || (is_body && eff_bg[idx].a >= 0.85);
        let creates_ctx = is_modal
            || css.z_index != 0
            || matches!(css.position, PositionMode::Fixed | PositionMode::Sticky)
            || css.opacity < 1.0;

        let has_click = node.attrs.contains_key("onclick")
            || node.attrs.contains_key("data-action")
            || css.cursor_pointer
            || matches!(node.tag.as_str(), "button" | "a");
        let is_focusable = matches!(
            node.tag.as_str(),
            "a" | "button" | "input" | "select" | "textarea"
        ) || node.attrs.contains_key("tabindex");

        let box_idx = boxes.len();
        dom_to_box[idx] = Some(box_idx);

        let emitted_rect = if is_body {
            Rect::new(
                0.0,
                0.0,
                viewport_w.max(raw_rects[idx].w),
                viewport_h.max(raw_rects[idx].h),
            )
        } else {
            raw_rects[idx]
        };

        boxes.push(RawLayoutBox {
            key: node.key,
            parent: parent_box,
            tag: node.tag.clone(),
            role_attr: node.attrs.get("role").cloned(),
            aria_label: node.attrs.get("aria-label").cloned(),
            ax_name: None,
            aria_labelledby: node.attrs.get("aria-labelledby").cloned(),
            aria_controls: match (node.attrs.get("aria-controls"), node.attrs.get("aria-owns")) {
                (Some(c), Some(o)) if c != o => Some(format!("{c} {o}")),
                (Some(c), _) => Some(c.clone()),
                (None, Some(o)) => Some(o.clone()),
                (None, None) => None,
            },
            aria_hidden: node
                .attrs
                .get("aria-hidden")
                .map(|v| v == "true")
                .unwrap_or(false),
            aria_modal: is_modal,
            aria_expanded: node.attrs.get("aria-expanded").map(|v| v == "true"),
            aria_checked: node.attrs.get("aria-checked").map(|v| v == "true"),
            aria_disabled: node
                .attrs
                .get("aria-disabled")
                .map(|v| v == "true")
                .unwrap_or(false),
            input_type: node.attrs.get("type").cloned(),
            id_attr: node.attrs.get("id").cloned(),
            name_attr: node.attrs.get("name").cloned(),
            for_attr: node.attrs.get("for").cloned(),
            form_attr: node.attrs.get("form").cloned(),
            classes: node.classes.clone(),
            text: if node.tag == "#text" {
                node.text.clone()
            } else {
                String::new()
            },
            value: if node.tag == "input"
                && node
                    .attrs
                    .get("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("password"))
            {
                node.runtime_value
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|_| "[redacted]".to_string())
            } else {
                node.runtime_value.clone()
            },
            placeholder: node.attrs.get("placeholder").cloned(),
            href: node
                .attrs
                .get("href")
                .or_else(|| node.attrs.get("xlink:href"))
                .cloned(),
            src: node.attrs.get("src").cloned(),
            srcset: node.attrs.get("srcset").cloned(),
            alt: node.attrs.get("alt").cloned(),
            title_attr: node.attrs.get("title").cloned(),
            select_options: node.select_options.clone(),
            select_option_values: node.select_option_values.clone(),
            select_option_disabled: node.select_option_disabled.clone(),
            rect: emitted_rect,
            clip_rect: raw_clips[idx],
            style: ComputedStyleSummary {
                display: css.display,
                visibility: css.visibility,
                opacity: css.opacity,
                font_size_px: css.font_size_px,
                color: css.color,
                background_color: eff_bg[idx],
                z_index: css.z_index,
                creates_stacking_context: creates_ctx,
                stacking_order: stacking_order[idx],
                is_opaque_backdrop,
                overflow_hidden: css.overflow_hidden,
                clips_x: css.overflow_hidden,
                clips_y: css.overflow_hidden,
                clipped_zero: false,
                pointer_events_none: css.pointer_events_none,
                cursor_pointer: css.cursor_pointer,
                position_fixed_or_sticky: matches!(
                    css.position,
                    PositionMode::Fixed | PositionMode::Sticky
                ),
                position: match css.position {
                    PositionMode::Static => backend_trait::CssPosition::Static,
                    PositionMode::Relative => backend_trait::CssPosition::Relative,
                    PositionMode::Absolute => backend_trait::CssPosition::Absolute,
                    PositionMode::Fixed => backend_trait::CssPosition::Fixed,
                    PositionMode::Sticky => backend_trait::CssPosition::Sticky,
                },
                is_top_layer: node.tag == "dialog"
                    && node.attrs.contains_key("open")
                    && node.attrs.get("aria-modal").is_none_or(|v| v != "false"),
            },
            interactivity: InteractivitySignals {
                is_focusable,
                is_focused: node.focused,
                has_click_listener: has_click,
                has_dom_click_listener: node.attrs.contains_key("onclick")
                    || node.attrs.contains_key("data-onclick"),
                has_input_listener: matches!(node.tag.as_str(), "input" | "textarea" | "select")
                    || node.attrs.contains_key("data-oninput"),
                disabled: node.attrs.contains_key("disabled"),
                readonly: node.attrs.contains_key("readonly"),
                required: node.attrs.contains_key("required"),
                checked: node.runtime_checked,
                selected: node
                    .attrs
                    .get("aria-selected")
                    .map(|v| v == "true")
                    .unwrap_or(false),
                scrollable_x: css.overflow_scroll_x,
                scrollable_y: css.overflow_scroll_y,
            },
            frame_origin: None,
            shadow_scope: 0,
            is_skipped_asset: node.is_skipped_asset,
        });

        for &c in &node.children {
            emit_boxes_rec(
                c,
                Some(box_idx),
                doc,
                computed,
                eff_bg,
                raw_rects,
                raw_clips,
                stacking_order,
                viewport_w,
                viewport_h,
                dom_to_box,
                boxes,
            );
        }
    }

    emit_boxes_rec(
        doc.root,
        None,
        doc,
        &computed,
        &eff_bg,
        &raw_rects,
        &raw_clips,
        &stacking_order,
        viewport_w,
        viewport_h,
        &mut dom_to_box,
        &mut boxes,
    );

    let origin = url::Url::parse(&doc.url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| doc.url.clone());

    RawLayoutFrame {
        url: doc.url.clone(),
        title: doc.title.clone(),
        origin,
        viewport: ViewportMetrics {
            width_px: viewport_w,
            height_px: viewport_h,
            scroll_x_px: scroll_x,
            scroll_y_px: scroll_y,
            doc_width_px,
            doc_height_px,
        },
        loading_mode,
        boxes,
        network_stats: doc.network_stats.clone(),
        pending_mutations: 0,
        active_animations: 0,
        last_mutation_ms,
        document_id: None,
    }
}

fn to_taffy_style(
    node: &crate::dom::DomNode,
    css: &ComputedCss,
    has_children: bool,
    vp_w: f32,
    vp_h: f32,
) -> Style {
    let mut s = Style {
        display: match css.display {
            DisplayMode::None => Display::None,
            DisplayMode::Grid => Display::Grid,
            DisplayMode::Flex => Display::Flex,
            _ => Display::Flex,
        },
        flex_direction: match css.display {
            DisplayMode::Flex => match css.flex_dir {
                FlexDir::Row => FlexDirection::Row,
                FlexDir::Column => FlexDirection::Column,
            },
            DisplayMode::Inline | DisplayMode::InlineBlock => FlexDirection::Row,
            _ => match css.flex_dir {
                FlexDir::Row => FlexDirection::Row,
                FlexDir::Column => FlexDirection::Column,
            },
        },
        ..Default::default()
    };

    if css.display == DisplayMode::Grid && css.grid_cols > 0 {
        s.grid_template_columns = vec![fr(1.0); css.grid_cols];
    }

    s.flex_grow = css.flex_grow;
    s.flex_shrink = 0.0;
    s.overflow = taffy::Point {
        x: if css.overflow_scroll_x {
            taffy::Overflow::Scroll
        } else if css.overflow_hidden {
            taffy::Overflow::Hidden
        } else {
            taffy::Overflow::Visible
        },
        y: if css.overflow_scroll_y {
            taffy::Overflow::Scroll
        } else if css.overflow_hidden {
            taffy::Overflow::Hidden
        } else {
            taffy::Overflow::Visible
        },
    };
    s.gap = Size {
        width: length(css.gap_px),
        height: length(css.gap_px),
    };
    s.padding = taffy::Rect {
        top: length(css.padding[0]),
        right: length(css.padding[1]),
        bottom: length(css.padding[2]),
        left: length(css.padding[3]),
    };
    s.margin = taffy::Rect {
        top: length(css.margin[0]),
        right: length(css.margin[1]),
        bottom: length(css.margin[2]),
        left: length(css.margin[3]),
    };

    if matches!(css.position, PositionMode::Absolute | PositionMode::Fixed) {
        s.position = Position::Absolute;
        s.inset = taffy::Rect {
            left: to_lpa(css.left, vp_w),
            right: to_lpa(css.right, vp_w),
            top: to_lpa(css.top, vp_h),
            bottom: to_lpa(css.bottom, vp_h),
        };
    }

    // Intrinsic text/leaf measurement when width/height are auto.
    let mut width_dim = to_dim(css.width, vp_w);
    let mut height_dim = to_dim(css.height, vp_h);

    if !has_children {
        if node.tag == "#text" {
            let trimmed = node.text.trim();
            let char_w = (css.font_size_px * 0.56).max(1.0);
            let max_line_w = (vp_w * 0.85).max(120.0);
            let raw_w = trimmed.chars().count() as f32 * char_w;
            let lines = (raw_w / max_line_w).ceil().max(1.0);
            let est_w = raw_w.min(max_line_w).max(4.0);
            let est_h = lines * (css.font_size_px * 1.35).max(1.0);
            if matches!(css.width, LengthVal::Auto) {
                width_dim = length(est_w);
            }
            if matches!(css.height, LengthVal::Auto) {
                height_dim = length(est_h);
            }
        } else if matches!(node.tag.as_str(), "input" | "select" | "textarea") {
            if matches!(css.width, LengthVal::Auto) {
                width_dim = length(if node.tag == "textarea" { 320.0 } else { 220.0 });
            }
            if matches!(css.height, LengthVal::Auto) {
                height_dim = length(if node.tag == "textarea" { 84.0 } else { 36.0 });
            }
        } else if node.tag == "button" {
            if matches!(css.width, LengthVal::Auto) {
                width_dim = length(110.0);
            }
            if matches!(css.height, LengthVal::Auto) {
                height_dim = length(36.0);
            }
        }
    }

    s.size = Size {
        width: width_dim,
        height: height_dim,
    };
    s.min_size = Size {
        width: to_lpa(Some(css.min_width), vp_w),
        height: to_lpa(Some(css.min_height), vp_h),
    };
    s.max_size = Size {
        width: to_lpa(Some(css.max_width), vp_w),
        height: auto(),
    };
    s
}

fn to_dim(v: LengthVal, vp_axis: f32) -> Dimension {
    match v {
        LengthVal::Auto => auto(),
        LengthVal::Px(px) => length(px),
        LengthVal::Percent(p) => percent(p / 100.0),
        LengthVal::Vw(p) | LengthVal::Vh(p) => length(vp_axis * (p / 100.0)),
    }
}

fn to_lpa(v: Option<LengthVal>, vp_axis: f32) -> LengthPercentageAuto {
    match v {
        None | Some(LengthVal::Auto) => auto(),
        Some(LengthVal::Px(px)) => length(px),
        Some(LengthVal::Percent(p)) => percent(p / 100.0),
        Some(LengthVal::Vw(p) | LengthVal::Vh(p)) => length(vp_axis * (p / 100.0)),
    }
}

fn resolve_inset_opt(v: Option<LengthVal>, vp_axis: f32) -> Option<f32> {
    match v? {
        LengthVal::Auto => None,
        LengthVal::Px(px) => Some(px),
        LengthVal::Percent(p) | LengthVal::Vw(p) | LengthVal::Vh(p) => Some(vp_axis * (p / 100.0)),
    }
}
