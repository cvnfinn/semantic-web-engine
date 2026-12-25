pub mod css;
pub mod dom;
pub mod fixtures;
pub mod layout;
pub mod peek;

use backend_trait::{
    BackendError, EngineBackend, EngineCommand, LeanLoaderPolicy, PeekResult, RawLayoutFrame,
    RawNodeKey,
};
use dom::DomDocument;
use semantic_ir::{LoadingMode, Rect};
use std::time::{SystemTime, UNIX_EPOCH};

/// Phase 1 fast paint-free layout backend powered by `html5ever` + CSS cascade + `taffy` layout.
/// Implements `EngineBackend` so all downstream crates work identically when Phase 2 Servo drops in.
pub struct HarnessBackend {
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub lean_policy: LeanLoaderPolicy,
    loading_mode: LoadingMode,
    takeover_active: bool,
    doc: DomDocument,
    doc_generation: u64,
    inline_html: bool,
    url_guard: Option<backend_trait::UrlGuard>,
    last_mutation_ms: u64,
    /// Security guardrail: `file://` navigation is disabled by default so daemon/MCP callers
    /// cannot read arbitrary local files off disk unless explicitly opted in.
    pub allow_file_urls: bool,
    /// Records last canvas/coordinate click for verification and interactive tests.
    pub last_coordinate_click: Option<(f32, f32)>,
}

impl Default for HarnessBackend {
    fn default() -> Self {
        Self::new(1280.0, 800.0, LeanLoaderPolicy::default())
    }
}

impl HarnessBackend {
    pub fn new(viewport_w: f32, viewport_h: f32, lean_policy: LeanLoaderPolicy) -> Self {
        let mode = lean_policy.default_mode;
        let doc = DomDocument::parse_html(
            "about:blank",
            "<!DOCTYPE html><html><head><title>Blank</title></head><body></body></html>",
            mode,
            &lean_policy,
        );
        Self {
            viewport_w,
            viewport_h,
            scroll_x: 0.0,
            scroll_y: 0.0,
            lean_policy,
            loading_mode: mode,
            takeover_active: false,
            doc,
            doc_generation: 1,
            inline_html: false,
            url_guard: None,
            last_mutation_ms: now_ms(),
            allow_file_urls: false,
            last_coordinate_click: None,
        }
    }

    pub fn document(&self) -> &DomDocument {
        &self.doc
    }

    fn run_declarative_action(&mut self, action_spec: &str) {
        let parts: Vec<&str> = action_spec.split(':').collect();
        match parts.as_slice() {
            ["open-dialog", dialog_id] => {
                if let Some(d_idx) = self.doc.find_by_id(dialog_id) {
                    self.doc.set_attr(d_idx, "open", "");
                }
            }
            ["close-dialog", dialog_id] => {
                if let Some(d_idx) = self.doc.find_by_id(dialog_id) {
                    self.doc.remove_attr(d_idx, "open");
                }
            }
            ["remove-target", target_id] => {
                if let Some(t_idx) = self.doc.find_by_id(target_id) {
                    self.doc.mark_removed_recursive(t_idx);
                }
            }
            ["submit-shipping", dialog_id, form_id] => {
                if let Some(f_idx) = self.doc.find_by_id(form_id) {
                    self.doc.mark_removed_recursive(f_idx);
                }
                if let Some(d_idx) = self.doc.find_by_id(dialog_id) {
                    self.doc.set_attr(d_idx, "open", "");
                }
            }
            ["submit-comment", input_id, banner_id] => {
                let text = self
                    .doc
                    .find_by_id(input_id)
                    .and_then(|i| self.doc.nodes[i].runtime_value.clone())
                    .unwrap_or_else(|| "LGTM".into());
                if let Some(b_idx) = self.doc.find_by_id(banner_id) {
                    self.doc.set_attr(
                        b_idx,
                        "style",
                        "display:block;padding:10px;background-color:#dcfce7;",
                    );
                    self.doc
                        .set_text_content(b_idx, &format!("Review posted: {text}"));
                }
            }
            ["set-text", target_id, rest @ ..] => {
                if let Some(t_idx) = self.doc.find_by_id(target_id) {
                    self.doc.set_attr(
                        t_idx,
                        "style",
                        "display:block;padding:10px;background-color:#dcfce7;",
                    );
                    self.doc.set_text_content(t_idx, &rest.join(":"));
                }
            }
            ["show-block", target_id, height_px] => {
                if let Some(t_idx) = self.doc.find_by_id(target_id) {
                    self.doc.set_attr(
                        t_idx,
                        "style",
                        &format!("display:flex;height:{height_px}px;padding:12px;background-color:#fef3c7;"),
                    );
                }
            }
            _ => {}
        }
    }
}

impl EngineBackend for HarnessBackend {
    fn backend_name(&self) -> &'static str {
        "harness-html5ever-taffy"
    }

    fn navigate(&mut self, url: &str) -> Result<(), BackendError> {
        let trimmed = url.trim();
        if let Some(ref guard) = self.url_guard {
            if let Err(reason) = guard(trimmed) {
                return Err(BackendError::NavigationFailed {
                    url: trimmed.to_string(),
                    reason,
                });
            }
        }

        if let Some((canonical, html)) = fixtures::load_fixture(trimmed) {
            let mode = if self.takeover_active {
                LoadingMode::Full
            } else if self.lean_policy.has_site_override(canonical) {
                self.lean_policy.mode_for_page_url(canonical)
            } else {
                self.lean_policy.mode_for_page_url(trimmed)
            };
            self.loading_mode = mode;
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
            self.doc_generation = self.doc_generation.saturating_add(1);
            self.inline_html = false;
            self.doc = DomDocument::parse_html_with_key_base(
                canonical,
                &html,
                mode,
                &self.lean_policy,
                self.doc_generation,
            );
            self.last_mutation_ms = now_ms();
            return Ok(());
        }

        let mode = if self.takeover_active {
            LoadingMode::Full
        } else {
            self.lean_policy.mode_for_page_url(trimmed)
        };
        self.loading_mode = mode;

        if let Some(path) = trimmed.strip_prefix("file://") {
            if !self.allow_file_urls {
                return Err(BackendError::NavigationFailed {
                    url: trimmed.to_string(),
                    reason: "file:// URLs are blocked by default for local filesystem safety"
                        .into(),
                });
            }
            let html =
                std::fs::read_to_string(path).map_err(|e| BackendError::NavigationFailed {
                    url: trimmed.to_string(),
                    reason: e.to_string(),
                })?;
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
            self.doc_generation = self.doc_generation.saturating_add(1);
            self.inline_html = false;
            self.doc = DomDocument::parse_html_with_key_base(
                trimmed,
                &html,
                mode,
                &self.lean_policy,
                self.doc_generation,
            );
            self.last_mutation_ms = now_ms();
            return Ok(());
        }
        if trimmed == "about:blank" {
            self.scroll_x = 0.0;
            self.scroll_y = 0.0;
            self.doc_generation = self.doc_generation.saturating_add(1);
            self.inline_html = false;
            self.doc = DomDocument::parse_html_with_key_base(
                "about:blank",
                "<!DOCTYPE html><html><head><title>Blank</title></head><body></body></html>",
                mode,
                &self.lean_policy,
                self.doc_generation,
            );
            self.last_mutation_ms = now_ms();
            return Ok(());
        }

        Err(BackendError::NavigationFailed {
            url: trimmed.to_string(),
            reason: "Phase 1 harness supports fixture://, file://, and load_html(); plug in Phase 2 Servo backend for live remote HTTP/JS navigation".into(),
        })
    }

    fn load_html(&mut self, url: &str, html: &str) -> Result<(), BackendError> {
        let mode = if self.takeover_active {
            LoadingMode::Full
        } else {
            self.lean_policy.mode_for_page_url(url)
        };
        self.loading_mode = mode;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
        self.doc_generation = self.doc_generation.saturating_add(1);
        self.inline_html = true;
        self.doc = DomDocument::parse_html_with_key_base(
            url,
            html,
            mode,
            &self.lean_policy,
            self.doc_generation,
        );
        self.last_mutation_ms = now_ms();
        Ok(())
    }

    fn layout_frame(&mut self) -> Result<RawLayoutFrame, BackendError> {
        let mut frame = layout::compute_layout_frame(
            &self.doc,
            self.viewport_w,
            self.viewport_h,
            self.scroll_x,
            self.scroll_y,
            self.loading_mode,
            self.last_mutation_ms,
        );
        frame.document_id = self.document_id();
        Ok(frame)
    }

    fn document_id(&self) -> Option<String> {
        Some(format!("harness-doc-{}", self.doc_generation))
    }

    fn set_url_guard(&mut self, guard: Option<backend_trait::UrlGuard>) {
        self.url_guard = guard;
    }

    fn is_inline_html(&self) -> bool {
        self.inline_html
    }

    // Nothing changes a page here between two commands.
    fn live_texts(&mut self, _boxes: &[RawNodeKey]) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }

    fn execute_if_same(
        &mut self,
        cmd: EngineCommand,
        _boxes: &[RawNodeKey],
        _texts: &[String],
    ) -> Result<bool, BackendError> {
        self.execute(cmd).map(|()| true)
    }

    fn execute(&mut self, cmd: EngineCommand) -> Result<(), BackendError> {
        match cmd {
            EngineCommand::Navigate { url } => self.navigate(&url)?,
            EngineCommand::Click { target } => {
                let idx = self
                    .doc
                    .find_by_key(target)
                    .ok_or(BackendError::NodeNotFound(target))?;
                // Toggle checkbox/radio natively
                if self.doc.nodes[idx].tag == "input" {
                    if let Some(cur) = self.doc.nodes[idx].runtime_checked {
                        self.doc.nodes[idx].runtime_checked = Some(!cur);
                    }
                }
                let action = self.doc.nodes[idx].attrs.get("data-action").cloned();
                let href = self.doc.nodes[idx].attrs.get("href").cloned();
                if let Some(act) = action {
                    self.run_declarative_action(&act);
                } else if let Some(h) = href {
                    if (h.starts_with("fixture://") || h.starts_with("https://"))
                        && fixtures::load_fixture(&h).is_some()
                    {
                        self.navigate(&h)?;
                    }
                }
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::ClickAt { x_px, y_px } => {
                self.last_coordinate_click = Some((x_px, y_px));
                // Hit-test in true CSS stacking order (highest stacking_order visible box wins),
                // preventing click-through behind an active modal backdrop!
                let frame = self.layout_frame()?;
                let modal_min_order = frame
                    .boxes
                    .iter()
                    .filter(|b| {
                        b.aria_modal
                            && b.style.display != backend_trait::DisplayMode::None
                            && b.style.visibility == backend_trait::Visibility::Visible
                    })
                    .map(|b| b.style.stacking_order)
                    .max();
                let hit = frame
                    .boxes
                    .iter()
                    .filter(|b| {
                        b.style.display != backend_trait::DisplayMode::None
                            && b.style.visibility == backend_trait::Visibility::Visible
                            && b.style.opacity >= 0.05
                            && !b.style.pointer_events_none
                            && modal_min_order.is_none_or(|m| b.style.stacking_order >= m)
                            && b.rect.contains_point(x_px, y_px)
                    })
                    .max_by_key(|b| b.style.stacking_order)
                    .filter(|b| {
                        !b.interactivity.disabled
                            && (b.interactivity.has_click_listener
                                || matches!(b.tag.as_str(), "button" | "a" | "canvas"))
                    })
                    .map(|b| (b.key, b.tag.clone()));
                if let Some((key, tag)) = hit {
                    if tag != "canvas" {
                        let _ = self.execute(EngineCommand::Click { target: key });
                    }
                }
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::Fill { target, value, .. } => {
                let idx = self
                    .doc
                    .find_by_key(target)
                    .ok_or(BackendError::NodeNotFound(target))?;
                let tag = self.doc.nodes[idx].tag.clone();
                if !matches!(tag.as_str(), "input" | "textarea") {
                    return Err(BackendError::InvalidAction {
                        key: target,
                        reason: format!("cannot fill non-input element <{tag}>"),
                    });
                }
                for n in &mut self.doc.nodes {
                    n.focused = false;
                }
                self.doc.nodes[idx].focused = true;
                self.doc.nodes[idx].runtime_value = Some(value);
                if let Some(oninput) = self.doc.nodes[idx].attrs.get("data-oninput").cloned() {
                    self.run_declarative_action(&oninput);
                }
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::Select { target, value } => {
                let idx = self
                    .doc
                    .find_by_key(target)
                    .ok_or(BackendError::NodeNotFound(target))?;
                if self.doc.nodes[idx].tag != "select" {
                    return Err(BackendError::InvalidAction {
                        key: target,
                        reason: format!("cannot select on <{}>", self.doc.nodes[idx].tag),
                    });
                }
                // Match exact option text, option value, or case-insensitive substring (ignoring disabled options)
                let is_disabled = |i: usize| {
                    self.doc.nodes[idx]
                        .select_option_disabled
                        .get(i)
                        .copied()
                        .unwrap_or(false)
                };
                let matched = self.doc.nodes[idx]
                    .select_options
                    .iter()
                    .enumerate()
                    .find(|(i, o)| !is_disabled(*i) && o.eq_ignore_ascii_case(&value))
                    .map(|(_, o)| o.clone())
                    .or_else(|| {
                        self.doc.nodes[idx]
                            .select_option_values
                            .iter()
                            .enumerate()
                            .find(|(i, v)| !is_disabled(*i) && v.eq_ignore_ascii_case(&value))
                            .and_then(|(i, _)| self.doc.nodes[idx].select_options.get(i).cloned())
                    })
                    .or_else(|| {
                        if value.is_empty() {
                            return None;
                        }
                        let lv = value.to_ascii_lowercase();
                        self.doc.nodes[idx]
                            .select_options
                            .iter()
                            .enumerate()
                            .find(|(i, o)| !is_disabled(*i) && o.to_ascii_lowercase().contains(&lv))
                            .map(|(_, o)| o.clone())
                    });
                let chosen = matched.ok_or_else(|| BackendError::InvalidAction {
                    key: target,
                    reason: format!(
                        "option `{value}` not found in {:?}",
                        self.doc.nodes[idx].select_options
                    ),
                })?;
                self.doc.nodes[idx].runtime_value = Some(chosen);
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::Check { target, checked } => {
                let idx = self
                    .doc
                    .find_by_key(target)
                    .ok_or(BackendError::NodeNotFound(target))?;
                self.doc.nodes[idx].runtime_checked = Some(checked);
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::KeyPress { target, key } => {
                if let Some(t) = target {
                    if let Some(idx) = self.doc.find_by_key(t) {
                        for n in &mut self.doc.nodes {
                            n.focused = false;
                        }
                        self.doc.nodes[idx].focused = true;
                        if key.eq_ignore_ascii_case("enter") {
                            if let Some(act) = self.doc.nodes[idx].attrs.get("data-action").cloned()
                            {
                                self.run_declarative_action(&act);
                            }
                        }
                    }
                }
                if key.eq_ignore_ascii_case("escape") {
                    // Close any open modal dialogs
                    for n in &mut self.doc.nodes {
                        if n.tag == "dialog" && n.attrs.contains_key("open") {
                            n.attrs.remove("open");
                        }
                    }
                }
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::Scroll {
                target,
                dx_px,
                dy_px,
            } => {
                if !dx_px.is_finite() || !dy_px.is_finite() {
                    return Err(BackendError::InvalidAction {
                        key: target.unwrap_or(backend_trait::RawNodeKey(0)),
                        reason: "scroll deltas must be finite".into(),
                    });
                }
                if let Some(target_key) = target {
                    let idx = self
                        .doc
                        .find_by_key(target_key)
                        .ok_or(BackendError::NodeNotFound(target_key))?;
                    let frame = self.layout_frame()?;
                    // Estimate container content extent from its direct/descendant boxes.
                    let container_rect = frame
                        .boxes
                        .iter()
                        .find(|b| b.key == target_key)
                        .map(|b| b.rect)
                        .unwrap_or_default();
                    let cur_sx = self.doc.nodes[idx].scroll_x;
                    let cur_sy = self.doc.nodes[idx].scroll_y;
                    let mut max_child_right = container_rect.right();
                    let mut max_child_bottom = container_rect.bottom();
                    if let Some(c_box_idx) = frame.boxes.iter().position(|b| b.key == target_key) {
                        for b in &frame.boxes {
                            let mut cur = b.parent;
                            let mut is_desc = false;
                            while let Some(p) = cur {
                                if p == c_box_idx {
                                    is_desc = true;
                                    break;
                                }
                                cur = frame.boxes[p].parent;
                            }
                            if is_desc {
                                max_child_right = max_child_right.max(b.rect.right() + cur_sx);
                                max_child_bottom = max_child_bottom.max(b.rect.bottom() + cur_sy);
                            }
                        }
                    }
                    let max_sx = (max_child_right - container_rect.right()).max(0.0);
                    let max_sy = (max_child_bottom - container_rect.bottom()).max(0.0);
                    self.doc.nodes[idx].scroll_x = (cur_sx + dx_px).clamp(0.0, max_sx);
                    self.doc.nodes[idx].scroll_y = (cur_sy + dy_px).clamp(0.0, max_sy);
                } else {
                    let frame = self.layout_frame()?;
                    let max_x = (frame.viewport.doc_width_px - self.viewport_w).max(0.0);
                    let max_y = (frame.viewport.doc_height_px - self.viewport_h).max(0.0);
                    self.scroll_x = (self.scroll_x + dx_px).clamp(0.0, max_x);
                    self.scroll_y = (self.scroll_y + dy_px).clamp(0.0, max_y);
                }
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::ScrollIntoView { target, area } => {
                // shortcut: scrolls the page only, extend if a fixture needs a container scrolled
                let frame = self.layout_frame()?;
                let rect = frame
                    .boxes
                    .iter()
                    .find(|b| b.key == target)
                    .ok_or(BackendError::NodeNotFound(target))?
                    .rect;
                self.execute(EngineCommand::Scroll {
                    target: None,
                    dx_px: 0.0,
                    dy_px: rect.y + area.center().1 - self.viewport_h * 0.5,
                })?;
            }
            EngineCommand::Focus { target } => {
                let idx = self
                    .doc
                    .find_by_key(target)
                    .ok_or(BackendError::NodeNotFound(target))?;
                for n in &mut self.doc.nodes {
                    n.focused = false;
                }
                self.doc.nodes[idx].focused = true;
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::SetViewport {
                width_px,
                height_px,
            } => {
                self.viewport_w = width_px.max(320.0);
                self.viewport_h = height_px.max(240.0);
                self.last_mutation_ms = now_ms();
            }
            EngineCommand::SetLoadingMode { mode } => {
                self.set_loading_mode(mode);
            }
        }
        Ok(())
    }

    fn surgical_peek(
        &mut self,
        target: RawNodeKey,
        max_dim_px: u32,
    ) -> Result<PeekResult, BackendError> {
        let idx = self
            .doc
            .find_by_key(target)
            .ok_or(BackendError::NodeNotFound(target))?;
        let frame = self.layout_frame()?;
        let rect = frame
            .boxes
            .iter()
            .find(|b| b.key == target)
            .map(|b| b.rect)
            .unwrap_or(Rect::new(0.0, 0.0, 96.0, 96.0));
        let fetched_lazy = self.doc.nodes[idx].is_skipped_asset;
        // Mark asset as fetched once lazily downloaded on peek!
        if fetched_lazy {
            self.doc.nodes[idx].is_skipped_asset = false;
            self.doc.network_stats.requests_allowed += 1;
        }
        peek::render_surgical_peek_png(&self.doc.nodes[idx], rect, max_dim_px, fetched_lazy)
    }

    fn loading_mode(&self) -> LoadingMode {
        self.loading_mode
    }

    fn set_loading_mode(&mut self, mode: LoadingMode) {
        self.loading_mode = mode;
        if mode == LoadingMode::Full {
            for n in &mut self.doc.nodes {
                n.is_skipped_asset = false;
            }
        }
    }

    fn set_site_loading_mode(&mut self, host_or_url: &str, mode: LoadingMode) {
        self.lean_policy.set_site_mode(host_or_url, mode);
        if !self.takeover_active {
            let target_host = LeanLoaderPolicy::extract_host(host_or_url);
            let current_host = LeanLoaderPolicy::extract_host(&self.doc.url);
            if !target_host.is_empty() && target_host == current_host {
                self.set_loading_mode(mode);
            }
        }
    }

    fn set_takeover_active(&mut self, active: bool) {
        self.takeover_active = active;
        if active {
            self.set_loading_mode(LoadingMode::Full);
        } else {
            let restored = self.lean_policy.mode_for_page_url(&self.doc.url);
            self.set_loading_mode(restored);
        }
    }

    fn is_takeover_active(&self) -> bool {
        self.takeover_active
    }

    fn current_html(&self) -> Option<String> {
        Some(self.doc.serialize_html())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
