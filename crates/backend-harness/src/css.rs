use backend_trait::{DisplayMode, Visibility};
use semantic_ir::Rgba;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum LengthVal {
    #[default]
    Auto,
    Px(f32),
    Percent(f32),
    Vw(f32),
    Vh(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PositionMode {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlexDir {
    #[default]
    Row,
    Column,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComputedCss {
    pub display: DisplayMode,
    pub visibility: Visibility,
    pub opacity: f32,
    pub font_size_px: f32,
    pub color: Rgba,
    /// Own declared background color (`a == 0.0` means transparent / inherit effective bg).
    pub background_color: Rgba,
    pub width: LengthVal,
    pub height: LengthVal,
    pub min_width: LengthVal,
    pub min_height: LengthVal,
    pub max_width: LengthVal,
    pub padding: [f32; 4], // top, right, bottom, left
    pub margin: [f32; 4],  // top, right, bottom, left
    pub flex_dir: FlexDir,
    pub flex_grow: f32,
    pub gap_px: f32,
    pub grid_cols: usize,
    pub position: PositionMode,
    pub top: Option<LengthVal>,
    pub left: Option<LengthVal>,
    pub right: Option<LengthVal>,
    pub bottom: Option<LengthVal>,
    pub z_index: i32,
    pub overflow_hidden: bool,
    pub overflow_scroll_y: bool,
    pub overflow_scroll_x: bool,
    pub pointer_events_none: bool,
    pub cursor_pointer: bool,
}

impl Default for ComputedCss {
    fn default() -> Self {
        Self {
            display: DisplayMode::Block,
            visibility: Visibility::Visible,
            opacity: 1.0,
            font_size_px: 16.0,
            color: Rgba::BLACK,
            background_color: Rgba::TRANSPARENT,
            width: LengthVal::Auto,
            height: LengthVal::Auto,
            min_width: LengthVal::Auto,
            min_height: LengthVal::Auto,
            max_width: LengthVal::Auto,
            padding: [0.0; 4],
            margin: [0.0; 4],
            flex_dir: FlexDir::Row,
            flex_grow: 0.0,
            gap_px: 0.0,
            grid_cols: 0,
            position: PositionMode::Static,
            top: None,
            left: None,
            right: None,
            bottom: None,
            z_index: 0,
            overflow_hidden: false,
            overflow_scroll_y: false,
            overflow_scroll_x: false,
            pointer_events_none: false,
            cursor_pointer: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CssRule {
    pub selector: String,
    pub specificity: (u32, u32, u32),
    pub declarations: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

impl Stylesheet {
    pub fn parse(css_text: &str) -> Self {
        let stripped = strip_css_comments(css_text);
        let mut rules = Vec::new();
        let mut rest = stripped.as_str();
        while let Some(open) = rest.find('{') {
            let sel_part = rest[..open].trim();
            let after_open = &rest[open + 1..];
            // Skip nested @media / @keyframes cleanly by matching braces
            if sel_part.starts_with('@') {
                let mut depth = 1usize;
                let mut idx = 0usize;
                for (i, ch) in after_open.char_indices() {
                    if ch == '{' {
                        depth += 1;
                    } else if ch == '}' {
                        depth -= 1;
                        if depth == 0 {
                            idx = i + 1;
                            break;
                        }
                    }
                }
                if idx == 0 {
                    break;
                }
                rest = &after_open[idx..];
                continue;
            }
            let Some(close) = after_open.find('}') else {
                break;
            };
            let decl_part = &after_open[..close];
            let decls = parse_declarations(decl_part);
            if !decls.is_empty() {
                for single_sel in sel_part.split(',') {
                    let s = single_sel.trim();
                    if !s.is_empty() {
                        rules.push(CssRule {
                            selector: s.to_string(),
                            specificity: compute_specificity(s),
                            declarations: decls.clone(),
                        });
                    }
                }
            }
            rest = &after_open[close + 1..];
        }
        Self { rules }
    }

    pub fn extend(&mut self, other: Stylesheet) {
        self.rules.extend(other.rules);
    }
}

fn strip_css_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("*/") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub fn parse_declarations(decl_block: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in decl_block.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let prop = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_end_matches("!important").trim().to_string();
            if !prop.is_empty() && !val.is_empty() {
                out.push((prop, val));
            }
        }
    }
    out
}

fn compute_specificity(sel: &str) -> (u32, u32, u32) {
    let mut ids = 0u32;
    let mut classes = 0u32;
    let mut tags = 0u32;
    for part in sel.split_whitespace() {
        if part == ">" || part == "+" || part == "~" {
            continue;
        }
        let mut chars = part.chars().peekable();
        if let Some(&c) = chars.peek() {
            if c.is_ascii_alphabetic() {
                tags += 1;
            }
        }
        for c in part.chars() {
            match c {
                '#' => ids += 1,
                '.' | '[' | ':' => classes += 1,
                _ => {}
            }
        }
    }
    (ids, classes, tags)
}

pub struct MatchElement<'a> {
    pub tag: &'a str,
    pub id: Option<&'a str>,
    pub classes: &'a [String],
    pub attrs: &'a HashMap<String, String>,
}

/// Checks if a compound CSS selector (including descendant chains like `main form button.primary`) matches.
pub fn selector_matches(selector: &str, ancestors_and_self: &[MatchElement<'_>]) -> bool {
    let tokens: Vec<&str> = selector
        .split_whitespace()
        .filter(|t| *t != ">" && *t != "+" && *t != "~")
        .collect();
    if tokens.is_empty() || ancestors_and_self.is_empty() {
        return false;
    }
    // Rightmost token MUST match `self` (the last element in `ancestors_and_self`).
    let self_el = &ancestors_and_self[ancestors_and_self.len() - 1];
    if !simple_selector_matches(tokens[tokens.len() - 1], self_el) {
        return false;
    }
    if tokens.len() == 1 {
        return true;
    }
    // Match remaining tokens walking backwards through ancestors.
    let mut tok_idx = tokens.len() - 2;
    for anc in ancestors_and_self[..ancestors_and_self.len() - 1]
        .iter()
        .rev()
    {
        if simple_selector_matches(tokens[tok_idx], anc) {
            if tok_idx == 0 {
                return true;
            }
            tok_idx -= 1;
        }
    }
    false
}

fn simple_selector_matches(simple: &str, el: &MatchElement<'_>) -> bool {
    if simple == "*" {
        return true;
    }
    // Strip pseudo-classes like :hover / :focus that don't match resting state
    if simple.contains(":hover")
        || simple.contains(":active")
        || simple.contains("::before")
        || simple.contains("::after")
    {
        return false;
    }
    let clean = simple.split(':').next().unwrap_or(simple);

    // Handle attribute selector `[open]`, `[type="submit"]`, etc.
    let (base, attr_cond) = if let Some(b_start) = clean.find('[') {
        if let Some(b_end) = clean[b_start..].find(']') {
            (
                &clean[..b_start],
                Some(&clean[b_start + 1..b_start + b_end]),
            )
        } else {
            (clean, None)
        }
    } else {
        (clean, None)
    };

    if let Some(cond) = attr_cond {
        if let Some((k, v)) = cond.split_once('=') {
            let expected = v.trim().trim_matches('"').trim_matches('\'');
            match el.attrs.get(k.trim()) {
                Some(actual) if actual == expected => {}
                _ => return false,
            }
        } else if !el.attrs.contains_key(cond.trim()) {
            return false;
        }
    }

    // Parse optional tag, #id, and .class tokens from `base`.
    let mut tag_part = String::new();
    let mut id_part = String::new();
    let mut class_parts: Vec<String> = Vec::new();
    let mut mode = 0u8; // 0=tag, 1=id, 2=class
    for ch in base.chars() {
        match ch {
            '#' => {
                mode = 1;
                id_part.clear();
            }
            '.' => {
                mode = 2;
                class_parts.push(String::new());
            }
            _ => match mode {
                0 => tag_part.push(ch),
                1 => id_part.push(ch),
                _ => {
                    if let Some(last) = class_parts.last_mut() {
                        last.push(ch);
                    }
                }
            },
        }
    }

    if !tag_part.is_empty() && !tag_part.eq_ignore_ascii_case(el.tag) {
        return false;
    }
    if !id_part.is_empty() && el.id != Some(id_part.as_str()) {
        return false;
    }
    for cls in &class_parts {
        if !cls.is_empty() && !el.classes.iter().any(|c| c == cls) {
            return false;
        }
    }
    true
}

/// Applies UA default style for an HTML tag, inheriting font_size, color, visibility from parent.
pub fn ua_default_style(
    tag: &str,
    attrs: &HashMap<String, String>,
    parent: Option<&ComputedCss>,
) -> ComputedCss {
    let mut s = ComputedCss::default();
    if let Some(p) = parent {
        s.font_size_px = p.font_size_px;
        s.color = p.color;
        s.visibility = p.visibility;
    }

    match tag {
        "head" | "script" | "style" | "meta" | "link" | "title" | "noscript" | "template" => {
            s.display = DisplayMode::None;
        }
        "dialog" => {
            if attrs.contains_key("open") {
                s.display = DisplayMode::Flex;
                s.flex_dir = FlexDir::Column;
                s.position = PositionMode::Fixed;
                s.z_index = 1000;
                s.background_color = Rgba::WHITE;
                s.padding = [20.0; 4];
                s.gap_px = 12.0;
                s.top = Some(LengthVal::Percent(25.0));
                s.left = Some(LengthVal::Percent(20.0));
                s.width = LengthVal::Percent(60.0);
                s.min_height = LengthVal::Px(220.0);
            } else {
                s.display = DisplayMode::None;
            }
        }
        "nav" | "header" => {
            s.display = DisplayMode::Flex;
            s.flex_dir = FlexDir::Row;
            s.gap_px = 16.0;
            s.padding = [12.0, 20.0, 12.0, 20.0];
        }
        "main" | "section" | "article" | "aside" | "footer" | "form" | "div" | "ul" | "ol"
        | "li" | "p" | "body" | "html" | "table" | "tbody" | "thead" => {
            s.display = DisplayMode::Flex;
            s.flex_dir = FlexDir::Column;
            if tag == "form" {
                s.gap_px = 10.0;
            }
        }
        "tr" => {
            s.display = DisplayMode::Flex;
            s.flex_dir = FlexDir::Row;
            s.gap_px = 12.0;
            s.padding = [8.0, 4.0, 8.0, 4.0];
        }
        "h1" => {
            s.font_size_px = 28.0;
            s.margin = [8.0, 0.0, 8.0, 0.0];
        }
        "h2" => {
            s.font_size_px = 22.0;
            s.margin = [6.0, 0.0, 6.0, 0.0];
        }
        "h3" => {
            s.font_size_px = 18.0;
            s.margin = [4.0, 0.0, 4.0, 0.0];
        }
        "span" | "strong" | "em" | "small" | "b" | "i" | "code" | "label" | "a" | "td" | "th" => {
            s.display = DisplayMode::InlineBlock;
        }
        "button" => {
            s.display = DisplayMode::InlineBlock;
            s.padding = [8.0, 14.0, 8.0, 14.0];
            s.min_height = LengthVal::Px(34.0);
            s.cursor_pointer = true;
        }
        "input" => {
            if attrs.get("type").map(|t| t.as_str()) == Some("hidden") {
                s.display = DisplayMode::None;
            } else {
                s.display = DisplayMode::InlineBlock;
                s.min_height = LengthVal::Px(36.0);
                s.min_width = LengthVal::Px(140.0);
                s.padding = [6.0, 10.0, 6.0, 10.0];
            }
        }
        "textarea" => {
            s.display = DisplayMode::Block;
            s.min_height = LengthVal::Px(80.0);
            s.min_width = LengthVal::Px(280.0);
            s.padding = [8.0, 10.0, 8.0, 10.0];
        }
        "select" => {
            s.display = DisplayMode::InlineBlock;
            s.min_height = LengthVal::Px(36.0);
            s.min_width = LengthVal::Px(180.0);
            s.padding = [6.0, 10.0, 6.0, 10.0];
        }
        "img" | "svg" | "canvas" | "video" => {
            s.display = DisplayMode::InlineBlock;
            let w = attrs
                .get("width")
                .and_then(|v| v.trim_end_matches("px").parse::<f32>().ok())
                .unwrap_or(if tag == "svg" {
                    24.0
                } else if tag == "canvas" {
                    480.0
                } else {
                    96.0
                });
            let h = attrs
                .get("height")
                .and_then(|v| v.trim_end_matches("px").parse::<f32>().ok())
                .unwrap_or(if tag == "svg" {
                    24.0
                } else if tag == "canvas" {
                    240.0
                } else {
                    72.0
                });
            s.width = LengthVal::Px(w);
            s.height = LengthVal::Px(h);
        }
        _ => {}
    }

    if attrs.contains_key("hidden") {
        s.display = DisplayMode::None;
    }

    s
}

pub fn apply_declaration(style: &mut ComputedCss, prop: &str, val: &str) {
    let v = val.trim().to_ascii_lowercase();
    match prop {
        "display" => {
            style.display = match v.as_str() {
                "none" => DisplayMode::None,
                "block" => DisplayMode::Block,
                "inline" => DisplayMode::Inline,
                "inline-block" => DisplayMode::InlineBlock,
                "flex" | "inline-flex" => DisplayMode::Flex,
                "grid" | "inline-grid" => DisplayMode::Grid,
                "table" => DisplayMode::Table,
                "table-row" => DisplayMode::TableRow,
                "table-cell" => DisplayMode::TableCell,
                "list-item" => DisplayMode::ListItem,
                "contents" => DisplayMode::Contents,
                _ => DisplayMode::Block,
            };
        }
        "visibility" => {
            style.visibility = match v.as_str() {
                "hidden" => Visibility::Hidden,
                "collapse" => Visibility::Collapse,
                _ => Visibility::Visible,
            };
        }
        "opacity" => {
            if let Ok(op) = v.parse::<f32>() {
                style.opacity = op.clamp(0.0, 1.0);
            }
        }
        "font-size" => {
            if let Some(px) = parse_px(&v, 16.0) {
                style.font_size_px = px.max(0.0);
            }
        }
        "color" => {
            if let Some(c) = parse_color(&v) {
                style.color = c;
            }
        }
        "background" | "background-color" => {
            // Take first color token if shorthand like `#fff url(...)`
            for tok in v.split_whitespace() {
                if let Some(c) = parse_color(tok) {
                    style.background_color = c;
                    break;
                }
            }
            if let Some(c) = parse_color(&v) {
                style.background_color = c;
            }
        }
        "width" => style.width = parse_length(&v),
        "height" => style.height = parse_length(&v),
        "min-width" => style.min_width = parse_length(&v),
        "min-height" => style.min_height = parse_length(&v),
        "max-width" => style.max_width = parse_length(&v),
        "padding" => style.padding = parse_box_shorthand(&v),
        "padding-top" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.padding[0] = px;
            }
        }
        "padding-right" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.padding[1] = px;
            }
        }
        "padding-bottom" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.padding[2] = px;
            }
        }
        "padding-left" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.padding[3] = px;
            }
        }
        "margin" => style.margin = parse_box_shorthand(&v),
        "margin-top" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.margin[0] = px;
            }
        }
        "margin-right" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.margin[1] = px;
            }
        }
        "margin-bottom" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.margin[2] = px;
            }
        }
        "margin-left" => {
            if let Some(px) = parse_px(&v, 0.0) {
                style.margin[3] = px;
            }
        }
        "flex-direction" => {
            style.flex_dir = if v.starts_with("col") {
                FlexDir::Column
            } else {
                FlexDir::Row
            };
        }
        "flex" | "flex-grow" => {
            if let Some(first) = v.split_whitespace().next() {
                if let Ok(g) = first.parse::<f32>() {
                    style.flex_grow = g.max(0.0);
                }
            }
        }
        "gap" | "row-gap" | "column-gap" => {
            if let Some(first) = v.split_whitespace().next() {
                if let Some(px) = parse_px(first, 0.0) {
                    style.gap_px = px.max(0.0);
                }
            }
        }
        "grid-template-columns" => {
            if let Some(rest) = v.strip_prefix("repeat(") {
                if let Some(cnt_str) = rest.split(',').next() {
                    if let Ok(cnt) = cnt_str.trim().parse::<usize>() {
                        style.grid_cols = cnt.clamp(1, 12);
                    }
                }
            } else {
                style.grid_cols = v.split_whitespace().count().clamp(1, 12);
            }
        }
        "position" => {
            style.position = match v.as_str() {
                "relative" => PositionMode::Relative,
                "absolute" => PositionMode::Absolute,
                "fixed" => PositionMode::Fixed,
                "sticky" => PositionMode::Sticky,
                _ => PositionMode::Static,
            };
        }
        "top" => style.top = Some(parse_length(&v)),
        "left" => style.left = Some(parse_length(&v)),
        "right" => style.right = Some(parse_length(&v)),
        "bottom" => style.bottom = Some(parse_length(&v)),
        "z-index" => {
            if let Ok(z) = v.parse::<i32>() {
                style.z_index = z;
            }
        }
        "overflow" => {
            style.overflow_hidden = v == "hidden" || v == "clip";
            style.overflow_scroll_x = v == "scroll" || v == "auto";
            style.overflow_scroll_y = v == "scroll" || v == "auto";
        }
        "overflow-x" => {
            if v == "hidden" || v == "clip" {
                style.overflow_hidden = true;
            }
            style.overflow_scroll_x = v == "scroll" || v == "auto";
        }
        "overflow-y" => {
            if v == "hidden" || v == "clip" {
                style.overflow_hidden = true;
            }
            style.overflow_scroll_y = v == "scroll" || v == "auto";
        }
        "pointer-events" => {
            style.pointer_events_none = v == "none";
        }
        "cursor" => {
            style.cursor_pointer = v == "pointer";
        }
        _ => {}
    }
}

pub fn parse_length(v: &str) -> LengthVal {
    let s = v.trim();
    if s == "auto" || s.is_empty() {
        return LengthVal::Auto;
    }
    if let Some(num) = s.strip_suffix("px") {
        if let Ok(n) = num.trim().parse::<f32>() {
            return LengthVal::Px(n);
        }
    }
    if let Some(num) = s.strip_suffix('%') {
        if let Ok(n) = num.trim().parse::<f32>() {
            return LengthVal::Percent(n);
        }
    }
    if let Some(num) = s.strip_suffix("vw") {
        if let Ok(n) = num.trim().parse::<f32>() {
            return LengthVal::Vw(n);
        }
    }
    if let Some(num) = s.strip_suffix("vh") {
        if let Ok(n) = num.trim().parse::<f32>() {
            return LengthVal::Vh(n);
        }
    }
    if let Some(num) = s.strip_suffix("rem").or_else(|| s.strip_suffix("em")) {
        if let Ok(n) = num.trim().parse::<f32>() {
            return LengthVal::Px(n * 16.0);
        }
    }
    if s == "0" {
        return LengthVal::Px(0.0);
    }
    LengthVal::Auto
}

pub fn parse_px(v: &str, base: f32) -> Option<f32> {
    let s = v.trim();
    if s == "0" {
        return Some(0.0);
    }
    if let Some(n) = s.strip_suffix("px") {
        return n.trim().parse::<f32>().ok();
    }
    if let Some(n) = s.strip_suffix("rem").or_else(|| s.strip_suffix("em")) {
        return n.trim().parse::<f32>().ok().map(|x| x * base);
    }
    if let Some(n) = s.strip_suffix("pt") {
        return n.trim().parse::<f32>().ok().map(|x| x * 1.3333);
    }
    None
}

fn parse_box_shorthand(v: &str) -> [f32; 4] {
    let vals: Vec<f32> = v
        .split_whitespace()
        .filter_map(|tok| parse_px(tok, 16.0))
        .collect();
    match vals.len() {
        1 => [vals[0], vals[0], vals[0], vals[0]],
        2 => [vals[0], vals[1], vals[0], vals[1]],
        3 => [vals[0], vals[1], vals[2], vals[1]],
        4 => [vals[0], vals[1], vals[2], vals[3]],
        _ => [0.0; 4],
    }
}

pub fn parse_color(raw: &str) -> Option<Rgba> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "transparent" => return Some(Rgba::TRANSPARENT),
        "white" => return Some(Rgba::WHITE),
        "black" => return Some(Rgba::BLACK),
        "red" => return Some(Rgba::new(255, 0, 0, 1.0)),
        "green" => return Some(Rgba::new(0, 128, 0, 1.0)),
        "blue" => return Some(Rgba::new(0, 0, 255, 1.0)),
        "gray" | "grey" => return Some(Rgba::new(128, 128, 128, 1.0)),
        "lightgray" | "lightgrey" => return Some(Rgba::new(211, 211, 211, 1.0)),
        "darkgray" | "darkgrey" => return Some(Rgba::new(169, 169, 169, 1.0)),
        "navy" => return Some(Rgba::new(0, 0, 128, 1.0)),
        "yellow" => return Some(Rgba::new(255, 255, 0, 1.0)),
        "orange" => return Some(Rgba::new(255, 165, 0, 1.0)),
        _ => {}
    }
    if let Some(hex) = s.strip_prefix('#') {
        match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                return Some(Rgba::new(r, g, b, 1.0));
            }
            4 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                let a = (u8::from_str_radix(&hex[3..4], 16).ok()? * 17) as f32 / 255.0;
                return Some(Rgba::new(r, g, b, a));
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                return Some(Rgba::new(r, g, b, 1.0));
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()? as f32 / 255.0;
                return Some(Rgba::new(r, g, b, a));
            }
            _ => return None,
        }
    }
    if let Some(inner) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|x| x.strip_suffix(')'))
    {
        // Support both legacy comma syntax `rgba(r, g, b, a)` and CSS Color 4 `rgb(r g b / a)`.
        let (rgb_tokens, alpha_token): (Vec<&str>, Option<&str>) = if inner.contains(',') {
            let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
            if parts.len() == 3 {
                (parts, None)
            } else if parts.len() == 4 {
                (parts[..3].to_vec(), Some(parts[3]))
            } else {
                return None;
            }
        } else if let Some((left, right)) = inner.split_once('/') {
            let parts: Vec<&str> = left.split_whitespace().collect();
            if parts.len() == 3 {
                (parts, Some(right.trim()))
            } else {
                return None;
            }
        } else {
            let parts: Vec<&str> = inner.split_whitespace().collect();
            if parts.len() == 3 {
                (parts, None)
            } else if parts.len() == 4 {
                (parts[..3].to_vec(), Some(parts[3]))
            } else {
                return None;
            }
        };

        let parse_chan = |tok: &str| -> Option<u8> {
            if let Some(pct) = tok.strip_suffix('%') {
                let p = pct.trim().parse::<f32>().ok()?.clamp(0.0, 100.0);
                Some((p * 2.55).round().clamp(0.0, 255.0) as u8)
            } else {
                Some(tok.parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8)
            }
        };
        let parse_alpha = |tok: &str| -> Option<f32> {
            if let Some(pct) = tok.strip_suffix('%') {
                Some((pct.trim().parse::<f32>().ok()? / 100.0).clamp(0.0, 1.0))
            } else {
                Some(tok.parse::<f32>().ok()?.clamp(0.0, 1.0))
            }
        };

        let r = parse_chan(rgb_tokens[0])?;
        let g = parse_chan(rgb_tokens[1])?;
        let b = parse_chan(rgb_tokens[2])?;
        let a = match alpha_token {
            Some(at) => parse_alpha(at)?,
            None => 1.0,
        };
        return Some(Rgba::new(r, g, b, a));
    }
    None
}
