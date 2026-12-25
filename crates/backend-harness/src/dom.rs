use crate::css::Stylesheet;
use backend_trait::{
    LeanLoaderPolicy, LeanNetworkStats, RawNodeKey, ResourceDecision, ResourceKind,
};
use html5ever::parse_document;
use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use semantic_ir::LoadingMode;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct DomNode {
    pub key: RawNodeKey,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Lowercase tag name, or `"#text"` for text nodes, or `"#document"` for root.
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub classes: Vec<String>,
    pub text: String,
    /// Runtime mutable state overrides (input value, select value, checkbox state, focused).
    pub runtime_value: Option<String>,
    pub runtime_checked: Option<bool>,
    pub focused: bool,
    pub removed: bool,
    /// Per-container scroll offsets for scrollable regions (`overflow: auto|scroll`).
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// Marked true when `LeanLoaderPolicy` deferred fetching this image/media.
    pub is_skipped_asset: bool,
    pub select_options: Vec<String>,
    pub select_option_values: Vec<String>,
    pub select_option_disabled: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct DomDocument {
    pub url: String,
    pub title: String,
    pub nodes: Vec<DomNode>,
    pub root: usize,
    pub stylesheet: Stylesheet,
    pub next_key: u64,
    pub network_stats: LeanNetworkStats,
}

impl DomDocument {
    /// Parses a real HTML5 document using Servo's `html5ever` parser and builds our
    /// mutable arena DOM with persistent `RawNodeKey`s and Lean Loader accounting.
    pub fn parse_html(
        url: &str,
        html: &str,
        loading_mode: LoadingMode,
        lean_policy: &LeanLoaderPolicy,
    ) -> Self {
        Self::parse_html_with_key_base(url, html, loading_mode, lean_policy, 0)
    }

    pub fn parse_html_with_key_base(
        url: &str,
        html: &str,
        loading_mode: LoadingMode,
        lean_policy: &LeanLoaderPolicy,
        doc_gen: u64,
    ) -> Self {
        let rc_dom = parse_document(RcDom::default(), Default::default())
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .expect("reading HTML from memory slice cannot fail");

        // Pack doc_gen into upper bits (staying inside 0b00 << 62 DOM key namespace) so keys
        // never collide across navigations.
        let key_prefix = (doc_gen & 0x3FFF_FFFF) << 32;
        let mut doc = Self {
            url: url.to_string(),
            title: String::new(),
            nodes: Vec::new(),
            root: 0,
            stylesheet: Stylesheet::default(),
            next_key: key_prefix | 1,
            network_stats: LeanNetworkStats {
                requests_allowed: 1, // main document
                ..Default::default()
            },
        };

        let root_idx = doc.ingest_handle(&rc_dom.document, None, loading_mode, lean_policy);
        doc.root = root_idx;
        doc.populate_select_options();
        doc
    }

    fn alloc_key(&mut self) -> RawNodeKey {
        let k = RawNodeKey(self.next_key);
        self.next_key += 1;
        k
    }

    fn ingest_handle(
        &mut self,
        handle: &Handle,
        parent: Option<usize>,
        loading_mode: LoadingMode,
        lean_policy: &LeanLoaderPolicy,
    ) -> usize {
        let idx = self.nodes.len();
        let key = self.alloc_key();

        match &handle.data {
            NodeData::Document => {
                self.nodes.push(DomNode {
                    key,
                    parent,
                    children: Vec::new(),
                    tag: "#document".into(),
                    attrs: HashMap::new(),
                    classes: Vec::new(),
                    text: String::new(),
                    runtime_value: None,
                    runtime_checked: None,
                    focused: false,
                    removed: false,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    is_skipped_asset: false,
                    select_options: Vec::new(),
                    select_option_values: Vec::new(),
                    select_option_disabled: Vec::new(),
                });
            }
            NodeData::Text { contents } => {
                let s = contents.borrow().to_string();
                self.nodes.push(DomNode {
                    key,
                    parent,
                    children: Vec::new(),
                    tag: "#text".into(),
                    attrs: HashMap::new(),
                    classes: Vec::new(),
                    text: s,
                    runtime_value: None,
                    runtime_checked: None,
                    focused: false,
                    removed: false,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    is_skipped_asset: false,
                    select_options: Vec::new(),
                    select_option_values: Vec::new(),
                    select_option_disabled: Vec::new(),
                });
                return idx;
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.to_string().to_ascii_lowercase();
                let mut attr_map = HashMap::new();
                for a in attrs.borrow().iter() {
                    let k = a.name.local.to_string().to_ascii_lowercase();
                    let v = a.value.to_string();
                    attr_map.insert(k, v);
                }
                let classes: Vec<String> = attr_map
                    .get("class")
                    .map(|c| c.split_whitespace().map(|s| s.to_string()).collect())
                    .unwrap_or_default();

                // Account Smart Lean Loader decisions on external subresources.
                let mut is_skipped_asset = false;
                match tag.as_str() {
                    "script" => {
                        if let Some(src) = attr_map.get("src") {
                            match lean_policy.decide(loading_mode, src, ResourceKind::Script) {
                                ResourceDecision::Allow => self.network_stats.requests_allowed += 1,
                                ResourceDecision::Block => {
                                    self.network_stats.trackers_blocked += 1;
                                    self.network_stats.estimated_bytes_saved += 48_000;
                                }
                                ResourceDecision::DeferForPeek => {}
                            }
                        }
                    }
                    "link" => {
                        if attr_map.get("rel").map(|r| r.as_str()) == Some("stylesheet") {
                            self.network_stats.requests_allowed += 1;
                        }
                    }
                    "img" => {
                        if let Some(src) = attr_map.get("src") {
                            match lean_policy.decide(loading_mode, src, ResourceKind::Image) {
                                ResourceDecision::Allow => self.network_stats.requests_allowed += 1,
                                ResourceDecision::DeferForPeek => {
                                    is_skipped_asset = true;
                                    self.network_stats.images_deferred += 1;
                                    self.network_stats.estimated_bytes_saved += 180_000;
                                }
                                ResourceDecision::Block => {
                                    is_skipped_asset = true;
                                    self.network_stats.trackers_blocked += 1;
                                    self.network_stats.estimated_bytes_saved += 60_000;
                                }
                            }
                        }
                    }
                    "video" | "audio" => {
                        let kind = if tag == "video" {
                            ResourceKind::Video
                        } else {
                            ResourceKind::Audio
                        };
                        let src = attr_map.get("src").map(|s| s.as_str()).unwrap_or("");
                        match lean_policy.decide(loading_mode, src, kind) {
                            ResourceDecision::Allow => self.network_stats.requests_allowed += 1,
                            ResourceDecision::Block | ResourceDecision::DeferForPeek => {
                                is_skipped_asset = true;
                                self.network_stats.media_skipped += 1;
                                self.network_stats.estimated_bytes_saved += 2_400_000;
                            }
                        }
                    }
                    _ => {}
                }

                let runtime_value = attr_map.get("value").cloned();
                let runtime_checked = if tag == "input"
                    && matches!(
                        attr_map.get("type").map(|s| s.as_str()),
                        Some("checkbox" | "radio")
                    ) {
                    Some(attr_map.contains_key("checked"))
                } else {
                    None
                };

                self.nodes.push(DomNode {
                    key,
                    parent,
                    children: Vec::new(),
                    tag: tag.clone(),
                    attrs: attr_map,
                    classes,
                    text: String::new(),
                    runtime_value,
                    runtime_checked,
                    focused: false,
                    removed: false,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    is_skipped_asset,
                    select_options: Vec::new(),
                    select_option_values: Vec::new(),
                    select_option_disabled: Vec::new(),
                });

                // Collect <title> and <style> inner text directly.
                if tag == "title" {
                    let t = collect_rcdom_text(handle);
                    if self.title.is_empty() && !t.trim().is_empty() {
                        self.title = t.trim().to_string();
                    }
                } else if tag == "style" {
                    let css = collect_rcdom_text(handle);
                    self.stylesheet.extend(Stylesheet::parse(&css));
                }
            }
            _ => {
                // Comments, doctypes, processing instructions -> ignore placeholder
                self.nodes.push(DomNode {
                    key,
                    parent,
                    children: Vec::new(),
                    tag: "#comment".into(),
                    attrs: HashMap::new(),
                    classes: Vec::new(),
                    text: String::new(),
                    runtime_value: None,
                    runtime_checked: None,
                    focused: false,
                    removed: true,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    is_skipped_asset: false,
                    select_options: Vec::new(),
                    select_option_values: Vec::new(),
                    select_option_disabled: Vec::new(),
                });
                return idx;
            }
        }

        let mut child_indices = Vec::new();
        for child in handle.children.borrow().iter() {
            let c_idx = self.ingest_handle(child, Some(idx), loading_mode, lean_policy);
            if !self.nodes[c_idx].removed {
                child_indices.push(c_idx);
            }
        }
        self.nodes[idx].children = child_indices;

        // If <textarea>, initialize runtime_value from inner text.
        if self.nodes[idx].tag == "textarea" {
            let inner = self.collect_subtree_text(idx);
            if !inner.is_empty() {
                self.nodes[idx].runtime_value = Some(inner);
            }
        }
        idx
    }

    fn populate_select_options(&mut self) {
        for i in 0..self.nodes.len() {
            if self.nodes[i].tag == "select" {
                let mut opts = Vec::new();
                let mut opt_values = Vec::new();
                let mut opt_disabled = Vec::new();
                let mut selected_val = None;
                let kids = self.nodes[i].children.clone();
                let mut option_nodes = Vec::new();
                for &c in &kids {
                    if self.nodes[c].tag == "option" {
                        option_nodes.push((c, false));
                    } else if self.nodes[c].tag == "optgroup" {
                        let group_disabled = self.nodes[c].attrs.contains_key("disabled");
                        for &gc in &self.nodes[c].children {
                            if self.nodes[gc].tag == "option" {
                                option_nodes.push((gc, group_disabled));
                            }
                        }
                    }
                }
                for (c, group_disabled) in option_nodes {
                    let txt = self.collect_subtree_text(c);
                    let attr_val = self.nodes[c].attrs.get("value").cloned();
                    let is_disabled =
                        group_disabled || self.nodes[c].attrs.contains_key("disabled");
                    let label = if txt.is_empty() {
                        attr_val.clone().unwrap_or_default()
                    } else {
                        txt
                    };
                    if self.nodes[c].attrs.contains_key("selected") {
                        selected_val = Some(label.clone());
                    }
                    if let Some(v) = attr_val.filter(|v| !v.is_empty()) {
                        opt_values.push(v);
                    } else {
                        opt_values.push(label.clone());
                    }
                    opt_disabled.push(is_disabled);
                    opts.push(label);
                }
                if selected_val.is_none() {
                    selected_val = opts.first().cloned();
                }
                self.nodes[i].select_options = opts;
                self.nodes[i].select_option_values = opt_values;
                self.nodes[i].select_option_disabled = opt_disabled;
                if self.nodes[i].runtime_value.is_none() {
                    self.nodes[i].runtime_value = selected_val;
                }
            }
        }
    }

    pub fn collect_subtree_text(&self, idx: usize) -> String {
        let node = &self.nodes[idx];
        if node.removed {
            return String::new();
        }
        if node.tag == "#text" {
            return node.text.trim().to_string();
        }
        let mut parts = Vec::new();
        for &c in &node.children {
            let t = self.collect_subtree_text(c);
            if !t.is_empty() {
                parts.push(t);
            }
        }
        parts.join(" ")
    }

    pub fn find_by_key(&self, key: RawNodeKey) -> Option<usize> {
        self.nodes.iter().position(|n| !n.removed && n.key == key)
    }

    pub fn find_by_id(&self, id: &str) -> Option<usize> {
        self.nodes
            .iter()
            .position(|n| !n.removed && n.attrs.get("id").map(|s| s.as_str()) == Some(id))
    }

    pub fn set_attr(&mut self, idx: usize, name: &str, value: &str) {
        if let Some(n) = self.nodes.get_mut(idx) {
            n.attrs.insert(name.to_string(), value.to_string());
            if name == "class" {
                n.classes = value.split_whitespace().map(|s| s.to_string()).collect();
            }
        }
    }

    pub fn remove_attr(&mut self, idx: usize, name: &str) {
        if let Some(n) = self.nodes.get_mut(idx) {
            n.attrs.remove(name);
        }
    }

    pub fn set_text_content(&mut self, idx: usize, new_text: &str) {
        if idx >= self.nodes.len() {
            return;
        }
        // Remove old children and attach a single fresh text child.
        if let Some(old_kids) = self.nodes.get(idx).map(|n| n.children.clone()) {
            for c in old_kids {
                self.mark_removed_recursive(c);
            }
        }
        let key = self.alloc_key();
        let text_idx = self.nodes.len();
        self.nodes.push(DomNode {
            key,
            parent: Some(idx),
            children: Vec::new(),
            tag: "#text".into(),
            attrs: HashMap::new(),
            classes: Vec::new(),
            text: new_text.to_string(),
            runtime_value: None,
            runtime_checked: None,
            focused: false,
            removed: false,
            scroll_x: 0.0,
            scroll_y: 0.0,
            is_skipped_asset: false,
            select_options: Vec::new(),
            select_option_values: Vec::new(),
            select_option_disabled: Vec::new(),
        });
        self.nodes[idx].children = vec![text_idx];
    }

    pub fn mark_removed_recursive(&mut self, idx: usize) {
        if idx >= self.nodes.len() {
            return;
        }
        self.nodes[idx].removed = true;
        let kids = self.nodes[idx].children.clone();
        for c in kids {
            self.mark_removed_recursive(c);
        }
    }

    /// Re-serializes current live DOM state (for Live Takeover HTML view).
    pub fn serialize_html(&self) -> String {
        let mut out = String::new();
        self.serialize_node(self.root, false, None, &mut out);
        out
    }

    fn serialize_node(
        &self,
        idx: usize,
        raw_text_parent: bool,
        active_select_value: Option<&str>,
        out: &mut String,
    ) {
        let n = &self.nodes[idx];
        if n.removed || n.tag == "#comment" {
            return;
        }
        if n.tag == "#document" {
            for &c in &n.children {
                self.serialize_node(c, false, None, out);
            }
            return;
        }
        if n.tag == "#text" {
            if raw_text_parent {
                out.push_str(&n.text);
            } else {
                out.push_str(&escape_html(&n.text));
            }
            return;
        }
        out.push('<');
        out.push_str(&n.tag);
        for (k, v) in &n.attrs {
            if k.is_empty()
                || k.chars().any(|c| {
                    c.is_control()
                        || c.is_whitespace()
                        || matches!(c, '=' | '>' | '<' | '/' | '"' | '\'' | '`')
                })
            {
                continue;
            }
            if k == "value" && n.runtime_value.is_some() && n.tag == "input" {
                continue;
            }
            if k == "checked" && n.runtime_checked.is_some() {
                continue;
            }
            if k == "selected" && n.tag == "option" && active_select_value.is_some() {
                continue;
            }
            out.push(' ');
            out.push_str(k);
            out.push_str("=\"");
            out.push_str(&escape_html(v));
            out.push('"');
        }
        if let Some(ref rv) = n.runtime_value {
            if n.tag == "input" {
                out.push_str(" value=\"");
                out.push_str(&escape_html(rv));
                out.push('"');
            }
        }
        if n.runtime_checked == Some(true) {
            out.push_str(" checked");
        }
        if n.tag == "option" {
            if let Some(sel) = active_select_value {
                let txt = self.collect_subtree_text(idx);
                let opt_label = if txt.is_empty() {
                    n.attrs.get("value").map(|s| s.as_str()).unwrap_or("")
                } else {
                    txt.as_str()
                };
                if opt_label == sel {
                    out.push_str(" selected");
                }
            }
        }
        out.push('>');
        let is_void = matches!(
            n.tag.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "source"
                | "track"
                | "wbr"
        );
        if !is_void {
            if n.tag == "textarea" {
                if let Some(ref rv) = n.runtime_value {
                    out.push_str(&escape_html(rv));
                } else {
                    for &c in &n.children {
                        self.serialize_node(c, false, None, out);
                    }
                }
            } else {
                let child_raw = matches!(n.tag.as_str(), "style" | "script");
                let child_sel = if n.tag == "select" {
                    n.runtime_value.as_deref()
                } else {
                    active_select_value
                };
                for &c in &n.children {
                    self.serialize_node(c, child_raw, child_sel, out);
                }
            }
            out.push_str("</");
            out.push_str(&n.tag);
            out.push('>');
        }
    }
}

fn collect_rcdom_text(handle: &Handle) -> String {
    let mut out = String::new();
    match &handle.data {
        NodeData::Text { contents } => out.push_str(&contents.borrow()),
        _ => {
            for c in handle.children.borrow().iter() {
                out.push_str(&collect_rcdom_text(c));
            }
        }
    }
    out
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
