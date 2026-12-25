pub mod wire;

use serde::{Deserialize, Serialize};

/// Exact CSS-pixel rectangle in viewport coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Compact 0–100 viewport grid coordinates emitted in text shorthand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GridRect {
    pub x: u8,
    pub y: u8,
    pub w: u8,
    pub h: u8,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    #[inline]
    pub fn area(&self) -> f32 {
        if !self.w.is_finite() || !self.h.is_finite() || self.w <= 0.0 || self.h <= 0.0 {
            0.0
        } else {
            self.w * self.h
        }
    }

    #[inline]
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    #[inline]
    pub fn is_degenerate(&self) -> bool {
        !self.x.is_finite()
            || !self.y.is_finite()
            || !self.w.is_finite()
            || !self.h.is_finite()
            || self.w < 1.0
            || self.h < 1.0
    }

    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.w.is_finite()
            || !self.h.is_finite()
            || !other.x.is_finite()
            || !other.y.is_finite()
            || !other.w.is_finite()
            || !other.h.is_finite()
        {
            return None;
        }
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        let w = x2 - x1;
        let h = y2 - y1;
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            Some(Rect::new(x1, y1, w, h))
        } else {
            None
        }
    }

    #[inline]
    pub fn contains_point(&self, px: f32, py: f32) -> bool {
        px.is_finite()
            && py.is_finite()
            && self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && px >= self.x
            && px <= self.right()
            && py >= self.y
            && py <= self.bottom()
    }

    pub fn quantize_grid(&self, viewport_w: f32, viewport_h: f32) -> GridRect {
        let vw = viewport_w.max(1.0);
        let vh = viewport_h.max(1.0);
        let x1 = (self.x / vw * 100.0).clamp(0.0, 100.0);
        let y1 = (self.y / vh * 100.0).clamp(0.0, 100.0);
        let x2 = (self.right() / vw * 100.0).clamp(x1, 100.0);
        let y2 = (self.bottom() / vh * 100.0).clamp(y1, 100.0);
        let x = x1.round() as u8;
        let y = y1.round() as u8;
        let w = (x2 - x1).round().clamp(0.0, (100 - x) as f32) as u8;
        let h = (y2 - y1).round().clamp(0.0, (100 - y) as f32) as u8;
        GridRect { x, y, w, h }
    }
}

/// RGBA color used for contrast / camouflage prompt-injection detection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f32,
}

impl Default for Rgba {
    fn default() -> Self {
        Self::BLACK
    }
}

impl Rgba {
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 1.0,
    };
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 1.0,
    };
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0.0,
    };

    pub const fn new(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Alpha-composite `self` (foreground) over `bg` using exact unpremultiplied Porter-Duff source-over.
    pub fn composite_over(&self, bg: Rgba) -> Rgba {
        let sa = self.a.clamp(0.0, 1.0);
        let ba = bg.a.clamp(0.0, 1.0);
        let inv = 1.0 - sa;
        let out_a = (sa + ba * inv).clamp(0.0, 1.0);
        if out_a <= 1e-6 {
            return Rgba::TRANSPARENT;
        }
        let r = ((self.r as f32 * sa + bg.r as f32 * ba * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        let g = ((self.g as f32 * sa + bg.g as f32 * ba * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        let b = ((self.b as f32 * sa + bg.b as f32 * ba * inv) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8;
        Rgba::new(r, g, b, out_a)
    }

    /// WCAG 2.1 relative luminance in `[0.0, 1.0]`.
    pub fn relative_luminance(&self) -> f32 {
        fn channel(c: u8) -> f32 {
            let s = (c as f32) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    /// WCAG 2.1 contrast ratio in `[1.0, 21.0]`.
    pub fn contrast_ratio(&self, other: Rgba) -> f32 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// Euclidean RGB distance in `[0.0, ~441.67]`.
    pub fn rgb_distance(&self, other: Rgba) -> f32 {
        let dr = self.r as f32 - other.r as f32;
        let dg = self.g as f32 - other.g as f32;
        let db = self.b as f32 - other.b as f32;
        (dr * dr + dg * dg + db * db).sqrt()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ViewportMetrics {
    pub width_px: f32,
    pub height_px: f32,
    pub scroll_x_px: f32,
    pub scroll_y_px: f32,
    pub doc_width_px: f32,
    pub doc_height_px: f32,
}

impl Default for ViewportMetrics {
    fn default() -> Self {
        Self {
            width_px: 1280.0,
            height_px: 800.0,
            scroll_x_px: 0.0,
            scroll_y_px: 0.0,
            doc_width_px: 1280.0,
            doc_height_px: 800.0,
        }
    }
}

impl ViewportMetrics {
    /// Returns `(current_scroll_pct, total_doc_pct)` relative to viewport height,
    /// e.g. `(0, 240)` when at top of a page that is 2.4x viewport height.
    pub fn scroll_percentages(&self) -> (u32, u32) {
        let vh = self.height_px.max(1.0);
        let cur = ((self.scroll_y_px.max(0.0) / vh) * 100.0).round() as u32;
        let total = ((self.doc_height_px.max(vh) / vh) * 100.0).round() as u32;
        (cur, total)
    }

    pub fn viewport_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width_px, self.height_px)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadingMode {
    /// Default: skip ads, trackers, videos, and unviewed images (lazy fetch on peek).
    #[default]
    Lean,
    /// Per-site fallback or human takeover: load all assets normally.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    Nav,
    Main,
    Header,
    Footer,
    Aside,
    Form,
    Dialog,
    Alert,
    Search,
    Section,
    List,
    Table,
    Card,
    Row,
    Toolbar,
    TabList,
    Menu,
}

impl RegionKind {
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Nav => "nav",
            Self::Main => "main",
            Self::Header => "header",
            Self::Footer => "footer",
            Self::Aside => "aside",
            Self::Form => "form",
            Self::Dialog => "dialog",
            Self::Alert => "alert",
            Self::Search => "search",
            Self::Section => "sec",
            Self::List => "list",
            Self::Table => "tbl",
            Self::Card => "card",
            Self::Row => "row",
            Self::Toolbar => "bar",
            Self::TabList => "tabs",
            Self::Menu => "menu",
        }
    }

    pub fn is_landmark(self) -> bool {
        matches!(
            self,
            Self::Nav
                | Self::Main
                | Self::Header
                | Self::Footer
                | Self::Aside
                | Self::Form
                | Self::Dialog
                | Self::Alert
                | Self::Search
                | Self::Section
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Text,
    Search,
    Email,
    Password,
    Number,
    Tel,
    Url,
    Date,
    Checkbox,
    Radio,
    Range,
    File,
    Textarea,
    Other,
}

impl InputKind {
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Search => "search",
            Self::Email => "email",
            Self::Password => "pass",
            Self::Number => "num",
            Self::Tel => "tel",
            Self::Url => "url",
            Self::Date => "date",
            Self::Checkbox => "chk",
            Self::Radio => "rad",
            Self::Range => "rng",
            Self::File => "file",
            Self::Textarea => "area",
            Self::Other => "text",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "sub", rename_all = "snake_case")]
pub enum SemanticRole {
    Region(RegionKind),
    Heading(u8),
    Text,
    Link,
    Button,
    Input(InputKind),
    Select,
    Tab,
    MenuItem,
    Switch,
    Image,
    Icon,
    Canvas,
    Video,
    Iframe,
}

impl SemanticRole {
    pub fn is_interactive(self) -> bool {
        matches!(
            self,
            Self::Link
                | Self::Button
                | Self::Input(_)
                | Self::Select
                | Self::Tab
                | Self::MenuItem
                | Self::Switch
        )
    }

    pub fn is_peekable_visual(self) -> bool {
        matches!(self, Self::Image | Self::Icon | Self::Canvas | Self::Video)
    }

    pub fn is_container(self) -> bool {
        matches!(self, Self::Region(_) | Self::Iframe)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeState {
    #[serde(default, skip_serializing_if = "is_false")]
    pub focused: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub selected: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub readonly: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub primary: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub modal: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub scrollable: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_js_listener: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skipped_asset: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticNode {
    /// Arena index inside `SemanticFrame::nodes`.
    pub ir_id: u32,
    /// Persistent DOM/layout key across frames for stable IDs & diffing.
    pub stable_key: u64,
    /// Compact address handle (`#1`, `#2`, ...) assigned to interactive, peekable, or scrollable nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<u32>,
    pub role: SemanticRole,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Zero-paint clues for images, SVGs, canvases, and unlabeled icons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clues: Vec<String>,
    /// Exact pixel rectangle in viewport coordinates (Layer 1 Binary IR).
    pub rect_px: Rect,
    pub z_index: i32,
    pub stacking_layer: u32,
    #[serde(default)]
    pub state: NodeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcclusionNotice {
    pub region: String,
    pub occluded_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_stable_key: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OffscreenSummary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub above: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub below: Vec<String>,
    pub above_count: u32,
    pub below_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HygieneReport {
    pub stripped_hidden: u32,
    pub stripped_zero_opacity: u32,
    pub stripped_tiny_font: u32,
    pub stripped_camouflaged: u32,
    pub stripped_offscreen_trap: u32,
    pub stripped_clipped: u32,
    pub sanitized_invisible_chars: u32,
    pub occluded_nodes: u32,
}

impl HygieneReport {
    pub fn total_stripped_traps(&self) -> u32 {
        self.stripped_zero_opacity
            + self.stripped_tiny_font
            + self.stripped_camouflaged
            + self.stripped_offscreen_trap
            + self.stripped_clipped
    }
}

/// Layer 1 — Canonical Binary IR frame emitted after layout + semantic extraction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticFrame {
    pub version: u64,
    pub timestamp_ms: u64,
    pub url: String,
    pub title: String,
    pub origin: String,
    pub viewport: ViewportMetrics,
    pub loading_mode: LoadingMode,
    /// Flat node arena; root nodes have `parent == None`.
    pub nodes: Vec<SemanticNode>,
    /// Top-level root node indices into `nodes`.
    pub roots: Vec<u32>,
    /// Regions partially or fully blocked by higher-stacking modals/overlays.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occluded_regions: Vec<OcclusionNotice>,
    /// Compact placeholders for content above/below current viewport.
    #[serde(default)]
    pub offscreen: OffscreenSummary,
    /// Counters for stripped hidden/camouflaged prompt-injection nodes & occluded items.
    #[serde(default)]
    pub hygiene: HygieneReport,
}

impl SemanticFrame {
    pub fn node_by_handle(&self, handle: u32) -> Option<&SemanticNode> {
        self.nodes.iter().find(|n| n.handle == Some(handle))
    }

    pub fn node_by_key(&self, stable_key: u64) -> Option<&SemanticNode> {
        self.nodes.iter().find(|n| n.stable_key == stable_key)
    }

    pub fn node(&self, ir_id: u32) -> Option<&SemanticNode> {
        self.nodes.get(ir_id as usize)
    }

    /// Human-readable semantic path for diffs (e.g. `region main/form "Shipping"`).
    pub fn semantic_path(&self, ir_id: u32) -> String {
        let mut segments = Vec::new();
        let mut cursor = Some(ir_id);
        let mut guard = 0usize;
        while let Some(id) = cursor {
            if guard > 64 {
                break;
            }
            guard += 1;
            if let Some(node) = self.node(id) {
                let seg = match node.role {
                    SemanticRole::Region(kind) => {
                        if node.label.is_empty() {
                            kind.short_name().to_string()
                        } else {
                            format!("{} \"{}\"", kind.short_name(), node.label)
                        }
                    }
                    _ => {
                        if let Some(h) = node.handle {
                            format!("#{h}")
                        } else if !node.label.is_empty() {
                            let short: String = node.label.chars().take(24).collect();
                            format!("\"{short}\"")
                        } else {
                            format!("node:{}", node.ir_id)
                        }
                    }
                };
                segments.push(seg);
                cursor = node.parent;
            } else {
                break;
            }
        }
        segments.reverse();
        if segments.is_empty() {
            format!("node:{ir_id}")
        } else {
            format!("region {}", segments.join("/"))
        }
    }
}

/// Summary of an executed action batch attached to a settled diff header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSummary {
    pub completed: u32,
    pub total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halted_reason: Option<String>,
}

/// Fine-grained field updates on an existing node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum NodeFieldDelta {
    Value { new: Option<String> },
    Label { new: String },
    Role { new: SemanticRole },
    Href { new: Option<String> },
    Placeholder { new: Option<String> },
    Clues { new: Vec<String> },
    Checked { new: Option<bool> },
    Disabled { new: bool },
    Readonly { new: bool },
    Focused { new: bool },
    Required { new: bool },
    SkippedAsset { new: bool },
    Expanded { new: Option<bool> },
    Selected { new: bool },
    Options { new: Vec<String> },
    Reparented { new_parent_path: Option<String> },
    Moved { new_rect_px: Rect },
}

/// Compact subtree representation carried in `DiffOp::Added`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSubtree {
    pub nodes: Vec<SemanticNode>,
    pub root_index: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DiffOp {
    Added {
        parent_path: Option<String>,
        subtree: NodeSubtree,
    },
    Removed {
        handle: Option<u32>,
        stable_key: u64,
        path: String,
    },
    Updated {
        handle: Option<u32>,
        stable_key: u64,
        path: String,
        deltas: Vec<NodeFieldDelta>,
    },
    OcclusionChanged {
        occluded: Vec<OcclusionNotice>,
    },
    ViewportChanged {
        url: Option<String>,
        title: Option<String>,
        scroll: Option<(u32, u32)>,
    },
}

/// Settled delta emitted after an action or asynchronous page update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticDiff {
    pub from_version: u64,
    pub to_version: u64,
    pub settled_ms: u64,
    pub viewport: ViewportMetrics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchSummary>,
    pub ops: Vec<DiffOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<SemanticAlert>,
    pub suppressed_noise_events: u32,
}

impl SemanticDiff {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty() && self.alerts.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    ModalOpened,
    UnexpectedNavigation,
    ErrorBanner,
    RegionsOccluded,
    LayoutShift,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticAlert {
    pub kind: AlertKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_handle: Option<u32>,
}

/// Layer 1 surgical peek image payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeekImageFrame {
    pub handle: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub mime_type: String,
    pub fetched_lazy_asset: bool,
    pub image_bytes: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_intersection_and_grid_quantization() {
        let a = Rect::new(0.0, 0.0, 100.0, 100.0);
        let b = Rect::new(50.0, 50.0, 100.0, 100.0);
        assert_eq!(a.intersect(&b), Some(Rect::new(50.0, 50.0, 50.0, 50.0)));

        let disjoint = Rect::new(200.0, 200.0, 20.0, 20.0);
        assert_eq!(a.intersect(&disjoint), None);

        let g = Rect::new(640.0, 400.0, 320.0, 80.0).quantize_grid(1280.0, 800.0);
        assert_eq!(
            g,
            GridRect {
                x: 50,
                y: 50,
                w: 25,
                h: 10
            }
        );
    }

    #[test]
    fn rgba_contrast_detects_camouflage() {
        assert!((Rgba::WHITE.contrast_ratio(Rgba::WHITE) - 1.0).abs() < 1e-4);
        assert!(Rgba::BLACK.contrast_ratio(Rgba::WHITE) > 20.9);
        let nearly_white = Rgba::new(252, 252, 252, 1.0);
        assert!(nearly_white.contrast_ratio(Rgba::WHITE) < 1.05);
        let translucent = Rgba::new(0, 0, 0, 0.02).composite_over(Rgba::WHITE);
        assert!(translucent.contrast_ratio(Rgba::WHITE) < 1.10);

        // Compositing semi-transparent white over transparent preserves white RGB (Porter-Duff).
        let over_transparent = Rgba::new(255, 255, 255, 0.5).composite_over(Rgba::TRANSPARENT);
        assert_eq!(over_transparent.r, 255);
        assert_eq!(over_transparent.g, 255);
        assert_eq!(over_transparent.b, 255);
        assert!((over_transparent.a - 0.5).abs() < 1e-4);
    }

    #[test]
    fn viewport_scroll_percentages_match_blueprint_example() {
        let vp = ViewportMetrics {
            width_px: 1280.0,
            height_px: 800.0,
            scroll_x_px: 0.0,
            scroll_y_px: 0.0,
            doc_width_px: 1280.0,
            doc_height_px: 1920.0,
        };
        assert_eq!(vp.scroll_percentages(), (0, 240));
    }
}
