//! Finds the control an op names by role and label, over the whole page instead of the viewport.

use crate::{
    classify_role, normalize_ws, sanitize_invisible_unicode, ExtractorConfig, SemanticExtractor,
};
use backend_trait::{DisplayMode, RawLayoutBox, RawLayoutFrame, RawNodeKey, Visibility};
use semantic_ir::{InputKind, Rect, RegionKind, SemanticFrame, SemanticRole};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{hash_map::Entry, BTreeMap, HashMap, HashSet};

/// Most controls listed when a target does not match exactly one.
pub const MAX_CANDIDATES: usize = 8;

/// Longest cell text used to describe a row.
const MAX_CELL_CHARS: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetRole {
    Button,
    Link,
    Input,
    Select,
    Tab,
    MenuItem,
    Switch,
}

impl TargetRole {
    pub fn of(role: SemanticRole) -> Option<Self> {
        Some(match role {
            SemanticRole::Button => Self::Button,
            SemanticRole::Link => Self::Link,
            SemanticRole::Input(_) => Self::Input,
            SemanticRole::Select => Self::Select,
            SemanticRole::Tab => Self::Tab,
            SemanticRole::MenuItem => Self::MenuItem,
            SemanticRole::Switch => Self::Switch,
            _ => return None,
        })
    }
}

/// One control, named the way a person would name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub role: TargetRole,
    /// The whole label. Case and spaces are ignored.
    pub label: String,
    /// Column header to whole cell text, for a control inside a table row. A column without a
    /// header is named by its position, starting at "1". Empty for a control outside such rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<BTreeMap<String, String>>,
    /// Text of the last heading before the control, or of the next one if the control comes before
    /// the title of its own card. Empty if there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub under: Option<String>,
}

#[derive(Debug)]
pub struct TargetSearch {
    /// The controls that fit, and rows that fit `row` as well as the row of the only such control.
    pub matches: Vec<RawNodeKey>,
    /// When one control matches: that control, then every box whose text it was matched by.
    pub matched_by: Vec<RawNodeKey>,
    /// The controls that match, described in full and in the order of `matches`, or else some that
    /// the caller may have meant.
    pub candidates: Vec<Target>,
    /// What the page says, see `page_texts`.
    pub texts: Vec<String>,
}

/// Each text of a `whole_page`: headings, then other texts, then what controls are called.
pub fn page_texts(page: &SemanticFrame) -> Vec<String> {
    let rank = |role| match role {
        SemanticRole::Heading(_) => 0,
        role if TargetRole::of(role).is_some() => 2,
        _ => 1,
    };
    let mut nodes: Vec<_> = page.nodes.iter().filter(|n| !n.label.is_empty()).collect();
    nodes.sort_by_key(|n| rank(n.role));
    nodes.iter().map(|n| n.label.clone()).collect()
}

/// All the text of the table row that a control is in. Empty if it is in none.
pub fn row_text(raw: &RawLayoutFrame, control: RawNodeKey) -> String {
    let boxes = &raw.boxes;
    let at = boxes.iter().position(|b| b.key == control);
    let Some(row) = at.and_then(|i| closest(boxes, i, is_row)) else {
        return String::new();
    };
    let inside = (row..boxes.len()).filter(|&i| common(boxes, i, row) == Some(row));
    let mut out = String::new();
    for i in inside {
        if !boxes[i].text.is_empty() {
            if !out.is_empty() {
                out.push('\u{1f}');
            }
            out.push_str(&boxes[i].text);
        }
    }
    out
}

/// Text as it is compared. Without spaces, because a page may build `INV-2` from several texts.
fn squash(s: &str) -> String {
    sanitize_invisible_unicode(s).0.split_whitespace().collect()
}

/// Whether two texts are the same apart from case and spaces.
pub fn same(a: &str, b: &str) -> bool {
    squash(a).to_lowercase() == squash(b).to_lowercase()
}

/// The rows of every table, and what is needed to name their cells.
struct Tables<'a> {
    boxes: &'a [RawLayoutBox],
    /// Rows by table, in page order.
    rows: HashMap<Option<usize>, Vec<usize>>,
    /// Cells by row, with those that reach into it from rows above.
    cells: HashMap<usize, Vec<usize>>,
    /// For each row that is not a header: the rows of the header above it.
    headers: HashMap<usize, Vec<usize>>,
    texts: HashMap<usize, String>,
    /// Cells whose text is only what stands in the fields in them.
    fields_only: HashSet<usize>,
    /// Cells whose text is only what the buttons in them say.
    buttons_only: HashSet<usize>,
}

impl<'a> Tables<'a> {
    /// `said` is each visible node's box, role and label, in page order.
    fn new(boxes: &'a [RawLayoutBox], said: &[(usize, SemanticRole, &str)]) -> Self {
        let (mut rows, mut cells) = (HashMap::<_, Vec<_>>::new(), HashMap::<_, Vec<_>>::new());
        for i in 0..boxes.len() {
            if is_row(&boxes[i]) {
                rows.entry(table_scope(boxes, i)).or_default().push(i);
            }
            if is_cell(&boxes[i]) && boxes[i].style.display != DisplayMode::None {
                if let Some(row) = closest(boxes, i, is_row) {
                    cells.entry(row).or_default().push(i);
                }
            }
        }
        for rows in rows.values_mut() {
            rows.retain(|row| cells.contains_key(row));
        }
        let mut tables = Self {
            boxes,
            rows,
            cells,
            headers: HashMap::new(),
            texts: HashMap::new(),
            fields_only: HashSet::new(),
            buttons_only: HashSet::new(),
        };
        tables.join_parts();
        tables.read(said);
        // Ant Design has a row that only measures, and virtual lists have rows that only fill.
        for rows in tables.rows.values_mut() {
            let has_text = |c: &usize| tables.texts.contains_key(c);
            rows.retain(|row| tables.cells[row].iter().any(has_text));
        }
        tables.find_headers();
        tables
    }

    /// A grid with pinned columns has a part for them, with a row beside each row of the others.
    fn join_parts(&mut self) {
        let boxes = self.boxes;
        // The rows of each part, by place.
        let mut parts: HashMap<(Option<usize>, Option<usize>), BTreeMap<_, usize>> = HashMap::new();
        // Rows that are not laid out yet all have the same place.
        let is_drawn = |row: &&usize| boxes[**row].clip_rect != Some(Rect::default());
        for (&table, rows) in &self.rows {
            for &row in rows.iter().filter(is_drawn) {
                let at = boxes[row].rect;
                let place = (at.y.round() as i32, at.h.round() as i32, self.is_head(row));
                let part = parts.entry((table, boxes[row].parent)).or_default();
                part.insert(place, row);
            }
        }
        // A header or group row that stays in view can lie exactly over one row of another part, so
        // all of them have to be beside each other.
        let mut beside: HashMap<_, Vec<Vec<usize>>> = HashMap::new();
        for ((table, _), rows) in parts {
            let (places, rows): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
            beside.entry((table, places)).or_default().push(rows);
        }
        for parts in beside.into_values().filter(|parts| parts.len() > 1) {
            for n in 0..parts[0].len() {
                let cells = parts.iter().flat_map(|rows| &self.cells[&rows[n]]).copied();
                let mut cells: Vec<usize> = cells.collect();
                // A column can be scrolled exactly under a pinned one. The parts of the header and of the
                // rows do not come in the same order.
                cells.sort_by(|&a, &b| {
                    let by_place = boxes[a].rect.x.total_cmp(&boxes[b].rect.x);
                    by_place.then(a.cmp(&b))
                });
                for rows in &parts {
                    self.cells.insert(rows[n], cells.clone());
                }
            }
        }
    }

    fn is_head(&self, row: usize) -> bool {
        self.cells[&row].iter().all(|&c| is_header(&self.boxes[c]))
            || closest(self.boxes, row, |b| b.tag == "thead").is_some()
    }

    fn read(&mut self, said: &[(usize, SemanticRole, &str)]) {
        let boxes = self.boxes;
        // Texts, then what stands in fields, then what buttons say.
        let mut parts: [HashMap<usize, Vec<&str>>; 3] = Default::default();
        for &(i, role, label) in said {
            let value = boxes[i].value.as_deref().unwrap_or_default();
            let (kind, text) = match role {
                SemanticRole::Text | SemanticRole::Link | SemanticRole::Heading(_) => (0, label),
                SemanticRole::Input(
                    InputKind::Password | InputKind::Checkbox | InputKind::Radio | InputKind::File,
                ) => continue,
                SemanticRole::Input(_) | SemanticRole::Select => (1, value),
                SemanticRole::Button => (2, label),
                _ => continue,
            };
            let Some(cell) = closest(boxes, i, is_cell).filter(|_| !text.trim().is_empty()) else {
                continue;
            };
            // Its text is already in the label of the link or heading around it.
            let around = |b: &RawLayoutBox| is_cell(b) || holds_text(b);
            let within = boxes[i].parent.and_then(|p| closest(boxes, p, around));
            if i == cell || within == Some(cell) {
                parts[kind].entry(cell).or_default().push(text);
            }
        }
        for (kind, parts) in parts.into_iter().enumerate() {
            for (cell, parts) in parts {
                if let Entry::Vacant(empty) = self.texts.entry(cell) {
                    empty.insert(normalize_ws(&parts.join(" ")));
                    match kind {
                        1 => self.fields_only.insert(cell),
                        2 => self.buttons_only.insert(cell),
                        _ => true,
                    };
                }
            }
        }
    }

    fn find_headers(&mut self) {
        let boxes = self.boxes;
        for rows in self.rows.values() {
            // The parts of a grid with pinned columns come one after the other, and long lists use
            // their rows again.
            let mut rows = rows.clone();
            for part in rows.chunk_by_mut(|a, b| self.is_head(*a) == self.is_head(*b)) {
                part.sort_by(|&a, &b| boxes[a].rect.y.total_cmp(&boxes[b].rect.y));
            }
            let widest = rows.iter().map(|row| self.cells[row].len()).max();
            let mut header: Vec<usize> = Vec::new();
            let mut in_header = false;
            let mut tall: Vec<usize> = Vec::new();
            let mut above: Vec<usize> = Vec::new();
            for (n, row) in rows.iter().enumerate() {
                let own = self.cells[row].clone();
                let is_head = self.is_head(*row);
                // A cell with a `rowspan` is taller than its row. To end further down is not enough:
                // rows that stay in view or are used again are not in the order of the screen.
                let height = if boxes[*row].style.display == DisplayMode::Contents {
                    let heights = own.iter().map(|&c| boxes[c].rect.h);
                    heights.fold(f32::MAX, f32::min)
                } else {
                    boxes[*row].rect.h
                };
                let is_tall = |c: &&usize| boxes[**c].rect.h > height + 1.0;
                if is_head {
                    // `<th colspan=3>Overdue</th>` names a group of rows, not a column. Nor does
                    // `<th colspan=2>Subtotal</th><th>30</th>`, which has fewer cells than the
                    // rows after it.
                    let texts = own.iter().map(|c| self.text(*c)).filter(|t| !t.is_empty());
                    let has_number = texts.clone().any(|text| text.contains(char::is_numeric));
                    // The name of the next group can stand between a subtotal and its rows.
                    let after = rows[n + 1..].iter().find(|row| {
                        !self.is_head(**row) && !(has_number && self.cells[*row].len() == 1)
                    });
                    // The header of another section has its cells where the first one has them, or
                    // as many of them, with names and no number.
                    let has_names = !has_number && texts.count() > 1;
                    let left = |c: &usize| boxes[*c].rect.x.round() as i32;
                    let places = |cells: &[usize]| cells.iter().map(left).collect::<Vec<_>>();
                    let names = header.iter().rev().max_by_key(|h| self.cells[h].len());
                    let is_header = names.is_some_and(|h| {
                        let names = &self.cells[h];
                        places(names) == places(&own) || has_names && names.len() == own.len()
                    });
                    let subtotal = !in_header
                        && !header.is_empty()
                        && !is_header
                        && !own.iter().any(|c| is_tall(&c))
                        && after.is_none_or(|row| self.cells[row].len() > own.len());
                    if own.len() == 1 && widest > Some(1) || subtotal {
                        continue;
                    }
                }
                if is_head != in_header {
                    tall.clear();
                }
                let middle = boxes[*row].rect.center().1;
                tall.retain(|&c| boxes[c].rect.bottom() > middle);
                if !tall.is_empty() {
                    // By the widths of the row above. The place on the screen does not tell, because
                    // a column can be scrolled exactly under one that stays.
                    let (mut all, mut room) = (Vec::new(), 0.0);
                    let mut rest = own.iter().filter(|c| !tall.contains(c)).peekable();
                    for c in &above {
                        if tall.contains(c) {
                            all.push(*c);
                            continue;
                        }
                        room += boxes[*c].rect.w;
                        while let Some(&c) = rest.next_if(|c| boxes[**c].rect.w / 2.0 < room) {
                            room -= boxes[c].rect.w;
                            all.push(c);
                        }
                    }
                    all.extend(rest);
                    self.cells.insert(*row, all);
                }
                above.clone_from(&self.cells[row]);
                tall.extend(own.iter().filter(is_tall));
                if is_head && !in_header {
                    header.clear();
                }
                in_header = is_head;
                if is_head {
                    header.push(*row);
                } else {
                    self.headers.insert(*row, header.clone());
                }
            }
        }

        // A header that stays while the rows scroll is often in a table of its own before them.
        let mut tables: Vec<&Vec<usize>> = self.rows.values().filter(|t| !t.is_empty()).collect();
        tables.sort_by_key(|rows| rows[0]);
        let mut before: Option<&Vec<usize>> = None;
        for rows in tables {
            let body = rows.iter().filter(|row| self.headers.contains_key(row));
            let Some(first) = body.clone().next() else {
                before = Some(rows);
                continue;
            };
            let cells_of = |rows: &[usize]| -> Vec<usize> {
                rows.iter()
                    .flat_map(|row| &self.cells[row])
                    .copied()
                    .collect()
            };
            let named = body.clone().flat_map(|row| cells_of(&self.headers[row]));
            let named = named.into_iter().any(|h| self.texts.contains_key(&h));
            let Some(above) = before.take().filter(|_| !named) else {
                continue;
            };
            let left = |c: usize| boxes[c].rect.x;
            let heads = cells_of(above);
            let has_head = |&c: &usize| heads.iter().any(|&h| (left(h) - left(c)).abs() < 1.0);
            if self.cells[first].iter().all(has_head) {
                let body: Vec<usize> = body.copied().collect();
                self.headers
                    .extend(body.into_iter().map(|row| (row, above.clone())));
            }
        }
    }

    fn text(&self, cell: usize) -> &str {
        self.texts.get(&cell).map_or("", String::as_str)
    }

    /// What a cell says. `None` if it has no text but shows something, like an icon, a checkbox or
    /// the choice of a custom list.
    fn says(&self, cell: usize) -> Option<&str> {
        let shows = |b: &RawLayoutBox| {
            // An icon from a font is a `::before` in the line. Lines and shadows are placed blocks.
            // Words and `td:empty::before { content: "—" }` say that there is nothing.
            let is_sign = |c: char| c > '\u{2030}' && !c.is_alphanumeric();
            let drawn = b.placeholder.as_ref();
            let is_blank = drawn.is_some_and(|text| !text.contains(is_sign));
            let in_line = matches!(
                b.style.display,
                DisplayMode::Inline | DisplayMode::InlineBlock
            );
            let is_picture = matches!(b.tag.as_str(), "img" | "svg" | "i")
                || b.role_attr.as_deref() == Some("img")
                || b.tag == "::before" && in_line && b.rect.w >= 1.0 && !is_blank;
            let is_ticked = b.aria_checked.is_some()
                || matches!(b.input_type.as_deref(), Some("checkbox" | "radio"));
            is_picture || is_ticked || !squash(&b.text).is_empty()
        };
        let mut inside =
            (cell..self.boxes.len()).take_while(|&i| common(self.boxes, i, cell) == Some(cell));
        let text = self.text(cell);
        let shows = |i: usize| {
            // Many libraries draw the checkbox themselves, over an `<input>` with `opacity: 0`.
            let is_input = self.boxes[i].tag == "input";
            let around = self.boxes[i].parent.filter(|_| is_input).unwrap_or(i);
            shows(&self.boxes[i])
                && self.boxes[around].style.visibility == Visibility::Visible
                && closest(self.boxes, around, is_ancestor_hidden).is_none()
        };
        (!text.is_empty() || !inside.any(shows)).then_some(text)
    }

    /// The header cell that names cell `n` of `cells`. `above` is the header, lowest row first.
    fn header_of(&self, n: usize, cells: &[usize], above: &[&Vec<usize>]) -> Option<usize> {
        let at = self.boxes[cells[n]].rect;
        let over = |h: usize| self.boxes[h].rect;
        // A header lies exactly over its column, even if the page has the columns in another order.
        let exact = |h: &usize| {
            (over(*h).x - at.x).abs() < 1.0 && (over(*h).right() - at.right()).abs() < 1.0
        };
        let all = || above.iter().copied().flatten().copied();
        let same_place = above.iter().filter(|row| row.len() == cells.len());
        let same_place = same_place.map(|row| row[n]);
        // Below the names there can be a row of fields and buttons that filter the column.
        let is_valid = |h: &usize| self.texts.contains_key(h) && !self.fields_only.contains(h);
        // One that stays in view while others scroll away can lie exactly over them too.
        let mut names: Vec<usize> = same_place.clone().filter(exact).filter(is_valid).collect();
        if names.is_empty() {
            names = all().filter(exact).filter(is_valid).collect();
        }
        if names.is_empty() {
            names = same_place.filter(is_valid).collect();
        }
        if names.is_empty() {
            // The narrowest one, so a group header never names a column.
            let over_middle = |h: &usize| (over(*h).x..over(*h).right()).contains(&at.center().0);
            let narrowest = all().filter(over_middle).filter(is_valid);
            let narrowest = narrowest.min_by(|&a, &b| over(a).w.total_cmp(&over(b).w));
            names.extend(narrowest);
        }
        let plain = names.iter().find(|h| !self.buttons_only.contains(h));
        plain.or(names.first()).copied()
    }

    /// Column name and box of each cell in `row`. Of two columns with one name, only the first is
    /// listed.
    fn named_cells(&self, row: usize) -> Vec<(String, usize)> {
        let (Some(cells), Some(headers)) = (self.cells.get(&row), self.headers.get(&row)) else {
            return Vec::new();
        };
        let above: Vec<_> = headers.iter().rev().map(|h| &self.cells[h]).collect();
        let mut taken = HashMap::new();
        let mut named: Vec<(String, usize)> = Vec::new();
        for (n, &c) in cells.iter().enumerate() {
            let header = self.header_of(n, cells, &above);
            let name = header.map_or_else(|| (n + 1).to_string(), |h| self.text(h).to_string());
            match taken.entry(squash(&name).to_lowercase()) {
                Entry::Vacant(first) => {
                    first.insert((named.len(), header));
                    named.push((name, c));
                }
                // `<th colspan=2>User</th>` is over a picture and a name.
                Entry::Occupied(first) => {
                    let &(at, over) = first.get();
                    if over == header && self.text(named[at].1).is_empty() {
                        named[at].1 = c;
                    }
                }
            }
        }
        named
    }

    /// The row that box `i` is in, and its named cells. Where the controls of a row have a table
    /// of their own, that is the row around it.
    fn row_of(&self, i: usize) -> (usize, Vec<(String, usize)>) {
        let own_cell = closest(self.boxes, i, is_cell);
        let mut at = closest(self.boxes, i, is_row);
        while let Some(row) = at {
            let mut cells = self.named_cells(row);
            // The control's own label does not say which record it is for.
            cells.retain(|(_, c)| Some(*c) != own_cell || !self.buttons_only.contains(c));
            if cells.iter().any(|(_, c)| self.texts.contains_key(c)) {
                return (row, cells);
            }
            at = self.boxes[row]
                .parent
                .and_then(|p| closest(self.boxes, p, is_row));
        }
        (i, Vec::new())
    }
}

/// A heading: its box, level and text.
type Heading<'a> = (usize, u8, &'a str);

/// The heading that control `i` belongs to, if the first `n` of `headings` come before it.
fn heading_of<'a>(
    boxes: &[RawLayoutBox],
    i: usize,
    headings: &[Heading<'a>],
    n: usize,
) -> Option<Heading<'a>> {
    // Keep dialog controls strictly scoped to headings inside their own dialog (never inherit
    // background page headings behind the dialog, nor let outside controls inherit dialog titles).
    let dialog = |idx: usize| closest(boxes, idx, is_dialog);
    let my_dialog = dialog(i);
    let same_dialog = |h: &&Heading<'a>| dialog(h.0) == my_dialog;
    let before = headings[..n].iter().rev().find(same_dialog);
    let Some(next) = headings[n..].iter().find(same_dialog) else {
        return before.copied();
    };
    let next_idx = headings.iter().position(|h| h.0 == next.0).unwrap_or(n);
    // A checkbox or close button often comes before the title of its card. The card is a box around
    // both that has no other title in it, among others like it.
    let shared = |h: Option<&Heading>| h.and_then(|h| common(boxes, i, h.0));
    let title = |h: &&Heading| h.1 <= next.1 && dialog(h.0) == my_dialog;
    let later = headings[next_idx + 1..].iter().find(title);
    let earlier = headings[..n].iter().rev().find(title);
    let is_alike = |h: &Heading| {
        let around = common(boxes, next.0, h.0);
        let tag = |mut at: usize| {
            while boxes[at].parent != around {
                at = boxes[at].parent?;
            }
            Some(&boxes[at].tag)
        };
        h.1 == next.1 && tag(next.0) == tag(h.0)
    };
    let is_card = match later {
        Some(_) => shared(Some(next)) > shared(later),
        None => earlier.is_some_and(is_alike),
    };
    // Tabs or a toolbar over the only part of a section that has a title are not in a card with it.
    let is_one_of_many = [later, earlier].into_iter().flatten().any(is_alike);
    let is_beside = boxes[i].rect.bottom() > boxes[next.0].rect.y;
    let own = is_card && (is_one_of_many || is_beside) && shared(Some(next)) > shared(before);
    // The headings before a dialog are on the page behind it. The next one is its title if the
    // dialog says nothing but the names of controls before that. Many have a title that is no heading.
    let is_control = |b: &RawLayoutBox| {
        matches!(
            classify_role(b),
            Some(SemanticRole::Link | SemanticRole::Button)
        )
    };
    let says =
        |k: usize| !squash(&boxes[k].text).is_empty() && closest(boxes, k, is_control).is_none();
    let first = my_dialog.is_some_and(|d| dialog(next.0) == Some(d) && !(d..next.0).any(says));
    if own || first { Some(next) } else { before }.copied()
}

/// A control: its box, role, label and heading.
type Control<'a> = (usize, TargetRole, &'a str, Option<Heading<'a>>);

impl SemanticExtractor {
    /// Every rendered node, also what is scrolled out of view or covered. Each handle in it is only
    /// a number of its own, not the `#id` that the caller knows.
    pub fn whole_page(&self, raw: &RawLayoutFrame) -> SemanticFrame {
        // A separate extractor, so that controls the caller never sees take no `#id`.
        // Keep `whole_page` unmasked because it is strictly internal (used for target matching and
        // `run` readback); all caller-facing frames, halts, and candidates are masked on output.
        let mut ex = SemanticExtractor::new(ExtractorConfig {
            hygiene: self.config.hygiene,
            enable_spatial_row_grouping: false,
            whole_page: true,
            ..Default::default()
        });
        ex.extract(&without_scrolling(raw), 0)
    }

    /// Counts every rendered control that fits `target`, including those that are scrolled out of
    /// view or covered. Hidden ones are left out. With `whole_row`, `matched_by` has all that the
    /// description of the control names.
    pub fn find_target(
        &self,
        raw: &RawLayoutFrame,
        target: &Target,
        whole_row: bool,
    ) -> TargetSearch {
        let page = self.whole_page(raw);

        let boxes = &raw.boxes;
        let index: HashMap<u64, usize> = boxes
            .iter()
            .enumerate()
            .map(|(i, b)| (b.key.0, i))
            .collect();

        let said: Vec<(usize, SemanticRole, &str)> = page
            .nodes
            .iter()
            .filter_map(|n| Some((*index.get(&n.stable_key)?, n.role, n.label.as_str())))
            .collect();
        let tables = Tables::new(boxes, &said);

        let mut headings: Vec<Heading> = Vec::new();
        let mut controls = Vec::new();
        for &(i, role, label) in said.iter().filter(|(_, _, label)| !label.is_empty()) {
            if let SemanticRole::Heading(level) = role {
                headings.push((i, level, label));
            }
            if let Some(role) = TargetRole::of(role) {
                controls.push((i, role, label, headings.len()));
            }
        }
        let controls = controls.into_iter().map(|(i, role, label, before)| {
            let heading = heading_of(boxes, i, &headings, before);
            (i, role, label, heading)
        });
        let controls: Vec<Control> = controls.collect();
        let named = |c: &&Control| c.1 == target.role && same(c.2, &target.label);
        let labelled = || controls.iter().filter(named).copied();

        // The cells that `target.row` names, if all of them are there.
        let asked_row = || target.row.iter().flatten();
        let fitting = |cells: &[(String, usize)]| -> Option<Vec<usize>> {
            let cell_for = |(column, value): (&String, &String)| {
                // Case counts here: `a1` and `A1` can be two records.
                let fits = |(name, cell): &&(String, usize)| {
                    let text = tables.says(*cell);
                    same(name, column) && text.is_some_and(|text| squash(text) == squash(value))
                };
                cells.iter().find(fits).map(|(_, cell)| *cell)
            };
            asked_row().map(cell_for).collect()
        };
        // Each match with the cells and heading it was matched by.
        let mut found: Vec<Vec<usize>> = Vec::new();
        for (i, _, _, heading) in labelled() {
            let row = tables.row_of(i).1;
            let outside = target.row.as_ref().is_some_and(BTreeMap::is_empty);
            let Some(cells) = fitting(&row).filter(|_| !outside || row.is_empty()) else {
                continue;
            };
            let heading = match (&target.under, heading) {
                (None, _) => None,
                (Some(want), None) if squash(want).is_empty() => None,
                (Some(want), Some((h, _, have))) if same(want, have) => Some(h),
                _ => continue,
            };
            found.push([i].into_iter().chain(cells).chain(heading).collect());
        }

        let mut matches: Vec<usize> = found.iter().map(|by| by[0]).collect();
        if let ([i], true) = (&matches[..], asked_row().next().is_some()) {
            // The same words in another row of the table can be another record, also if that row
            // has no such control. A row that shares the control's cell is the same record. Fields
            // with those words and no such control are there to search the table.
            let (row, own_cell) = (tables.row_of(*i).0, closest(boxes, *i, is_cell));
            let is_record = |cells: Vec<usize>| {
                let from_field = |c: &usize| tables.fields_only.contains(c);
                !cells.iter().any(from_field)
            };
            // Empty cells alone fit a row of filters too.
            let named = asked_row().any(|(_, value)| !squash(value).is_empty());
            let is_text =
                |c: &usize| !tables.text(*c).is_empty() && !tables.buttons_only.contains(c);
            let matches_under = |r: usize| match &target.under {
                None => true,
                Some(want) => {
                    let before_r = headings.partition_point(|h| h.0 < r);
                    let row_heading = heading_of(boxes, r, &headings, before_r);
                    match row_heading {
                        None => squash(want).is_empty(),
                        Some((_, _, have)) => same(want, have),
                    }
                }
            };
            let others = tables.rows[&table_scope(boxes, row)]
                .iter()
                .filter(|&&r| r != row && !tables.cells[&r].iter().any(|&c| Some(c) == own_cell))
                .filter(|&&r| matches_under(r))
                .filter(|&r| named || tables.cells[r].iter().any(is_text))
                .filter(|&&r| fitting(&tables.named_cells(r)).is_some_and(is_record));
            matches.extend(others);
        }

        let meant: Vec<Control> = if !matches.is_empty() {
            let fits = |c: &Control| matches.contains(&c.0);
            labelled().filter(fits).collect()
        } else {
            // The ones that share most with what was asked for come first. The page map ends a long
            // label with `…`.
            let asked = squash(&target.label).to_lowercase();
            let asked = asked.trim_end_matches('…');
            let alike = |label: &str| {
                let label = squash(label).to_lowercase();
                // Many words have the `x` of a close button in them.
                let within = label.contains(asked) || label.len() > 2 && asked.contains(&label);
                u8::from(!asked.is_empty() && within) + u8::from(label == asked)
            };
            let mut near = controls.clone();
            near.retain(|(_, role, label, _)| *role == target.role || alike(label) > 0);
            near.sort_by_cached_key(|(i, role, label, heading)| {
                let cells = tables.row_of(*i).1;
                let has = |(_, want): &(&String, &String)| {
                    cells.iter().any(|(_, c)| same(tables.text(*c), want))
                };
                let under = heading.is_some_and(|(_, _, have)| {
                    target.under.as_ref().is_some_and(|want| same(want, have))
                });
                let place = asked_row().filter(has).count() * 2 + usize::from(under);
                Reverse((alike(label), place, *role == target.role))
            });
            near.truncate(MAX_CANDIDATES);
            near
        };
        let any_heading = meant.iter().any(|(_, _, _, heading)| heading.is_some());
        let rows: Vec<_> = meant.iter().map(|c| tables.row_of(c.0).1).collect();
        // What a control lacks is only listed if another one has it.
        let any_row = rows.iter().any(|cells| !cells.is_empty());
        let filled = |column: &str| {
            let mut cells = rows.iter().flatten();
            cells.any(|(name, c)| same(name, column) && !tables.text(*c).is_empty())
        };
        let describe = |((_, role, label, heading), cells): (&Control, &Vec<(String, usize)>)| {
            let row: BTreeMap<_, _> = cells
                .iter()
                .filter_map(|(column, c)| Some((column.clone(), tables.says(*c)?.to_string())))
                .filter(|(column, text)| {
                    let asked = asked_row().any(|(name, _)| same(name, column));
                    // An approval has to name all of the only match.
                    let short = matches.len() == 1 || text.chars().count() <= MAX_CELL_CHARS;
                    asked || short && (!text.is_empty() || filled(column))
                })
                .collect();
            Target {
                role: *role,
                label: label.to_string(),
                row: (!row.is_empty() || any_row && cells.is_empty()).then_some(row),
                under: match heading {
                    Some((_, _, text)) => Some(text.to_string()),
                    None => any_heading.then(String::new),
                },
            }
        };
        let candidates = meant.iter().zip(&rows).map(describe).collect();

        let mut matched_by = Vec::new();
        if let ([_], [by]) = (&matches[..], &mut found[..]) {
            let control = &boxes[by[0]];
            if whole_row {
                let cells = rows[0].iter().map(|(_, cell)| *cell);
                by.extend(cells.filter(|&c| !tables.text(c).is_empty()));
                by.extend(meant[0].3.map(|heading| heading.0));
            }
            let control_frame = (
                closest(boxes, by[0], |b| b.tag == "iframe"),
                control.shadow_scope,
            );
            by.extend(closest(boxes, by[0], |b| b.tag == "label").filter(|&l| {
                (
                    closest(boxes, l, |b| b.tag == "iframe"),
                    boxes[l].shadow_scope,
                ) == control_frame
            }));
            let names_it = |i: usize| {
                let b = &boxes[i];
                let named_by = control.aria_labelledby.as_deref().unwrap_or_default();
                (closest(boxes, i, |b| b.tag == "iframe"), b.shadow_scope) == control_frame
                    && b.style.display != DisplayMode::None
                    && b.style.visibility == Visibility::Visible
                    && b.style.opacity >= 0.05
                    && (b.tag == "label" && b.for_attr.is_some() && b.for_attr == control.id_attr
                        || b.id_attr
                            .as_deref()
                            .is_some_and(|id| named_by.split_whitespace().any(|n| n == id)))
            };
            by.extend((0..boxes.len()).filter(|&i| names_it(i)));
            matched_by = by.iter().map(|&i| boxes[i].key).collect();
        }
        TargetSearch {
            matches: matches.iter().map(|&i| boxes[i].key).collect(),
            matched_by,
            candidates,
            texts: page_texts(&page),
        }
    }
}

fn is_row(b: &RawLayoutBox) -> bool {
    b.tag == "tr" || classify_role(b) == Some(SemanticRole::Region(RegionKind::Row))
}

fn is_table(b: &RawLayoutBox) -> bool {
    classify_role(b) == Some(SemanticRole::Region(RegionKind::Table))
        || b.role_attr.as_deref() == Some("treegrid")
}

/// Enclosing table scope for a row: nearest table/grid, else nearest rowgroup/list/section/dialog,
/// else the row's direct parent so unrelated table-less `role="row"` lists never merge globally.
fn table_scope(boxes: &[RawLayoutBox], row: usize) -> Option<usize> {
    closest(boxes, row, is_table)
        .or_else(|| {
            closest(boxes, row, |b| {
                b.role_attr.as_deref() == Some("rowgroup")
                    || matches!(
                        classify_role(b),
                        Some(SemanticRole::Region(
                            RegionKind::List
                                | RegionKind::Section
                                | RegionKind::Dialog
                                | RegionKind::Form
                        ))
                    )
            })
        })
        .or_else(|| boxes[row].parent)
}

/// Whether the label of `b` holds all the text in it.
fn holds_text(b: &RawLayoutBox) -> bool {
    matches!(
        classify_role(b),
        Some(SemanticRole::Heading(_) | SemanticRole::Link | SemanticRole::Button)
    )
}

fn is_dialog(b: &RawLayoutBox) -> bool {
    classify_role(b) == Some(SemanticRole::Region(RegionKind::Dialog))
}

fn is_ancestor_hidden(b: &RawLayoutBox) -> bool {
    let style = &b.style;
    style.display == DisplayMode::None || style.opacity < 0.05
}

fn is_header(b: &RawLayoutBox) -> bool {
    b.tag == "th" || b.role_attr.as_deref() == Some("columnheader")
}

fn is_cell(b: &RawLayoutBox) -> bool {
    is_header(b)
        || b.tag == "td"
        || matches!(
            b.role_attr.as_deref(),
            Some("cell" | "gridcell" | "rowheader")
        )
}

/// Box `i` itself or its nearest ancestor that `fits`.
fn closest(boxes: &[RawLayoutBox], i: usize, fits: fn(&RawLayoutBox) -> bool) -> Option<usize> {
    let mut at = Some(i);
    let mut steps = 0usize;
    while let Some(idx) = at {
        if steps >= boxes.len() {
            break;
        }
        steps += 1;
        let b = boxes.get(idx)?;
        if fits(b) {
            return Some(idx);
        }
        at = b.parent;
    }
    None
}

/// The innermost box around both `a` and `b`. A box comes after the ones around it.
fn common(boxes: &[RawLayoutBox], mut a: usize, mut b: usize) -> Option<usize> {
    let mut steps = 0usize;
    while a != b {
        if steps >= boxes.len() * 2 {
            return None;
        }
        steps += 1;
        if a > b {
            a = boxes.get(a)?.parent?;
        } else {
            b = boxes.get(b)?.parent?;
        }
    }
    (a < boxes.len()).then_some(a)
}

/// The same page with everything that is scrolled out of its container moved back inside it, so
/// that the rules for hidden boxes do not drop it.
fn without_scrolling(raw: &RawLayoutFrame) -> RawLayoutFrame {
    let mut page = raw.clone();
    let (raw, boxes) = (&raw.boxes, &mut page.boxes);
    for i in 0..raw.len() {
        // Never unclip CSS `clipped_zero` traps or extreme offscreen `-9999px` hiding traps.
        let is_offscreen_trap =
            raw[i].rect.x <= -5000.0 || raw[i].rect.y <= -5000.0 || raw[i].rect.x >= 500_000.0;
        let is_sr_label_box = |b: &RawLayoutBox| {
            b.tag == "label"
                && b.for_attr.is_some()
                && (b.style.clipped_zero
                    || (b.style.overflow_hidden && (b.rect.w <= 1.5 || b.rect.h <= 1.5))
                    || b.rect.right() + page.viewport.scroll_x_px <= -20.0)
        };
        let is_sr_listbox_box = |b: &RawLayoutBox| {
            b.role_attr
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case("listbox"))
                && b.id_attr.is_some()
                && (b.style.clipped_zero
                    || (b.style.overflow_hidden && (b.rect.w <= 1.5 || b.rect.h <= 1.5))
                    || b.rect.right() + page.viewport.scroll_x_px <= -20.0)
        };
        let mut inside_sr_listbox = is_sr_listbox_box(&raw[i]);
        let mut up = raw[i].parent;
        let mut scrolled = false;
        let mut steps = 0usize;
        while let Some(p) = up {
            if steps >= raw.len() || p >= raw.len() {
                break;
            }
            steps += 1;
            up = raw[p].parent;
            inside_sr_listbox |= is_sr_listbox_box(&raw[p]);
            let frame = raw[p].tag == "iframe";
            let mut x = raw[p].interactivity.scrollable_x || frame;
            let y = raw[p].interactivity.scrollable_y || frame;
            let (own, around) = (raw[i].rect, raw[p].rect);
            let is_sr_label = is_sr_label_box(&raw[p]) || is_sr_label_box(&raw[i]);
            if !(x || y || scrolled || is_sr_label || inside_sr_listbox)
                && raw[p].style.overflow_hidden
                && around.intersect(&own).is_none()
            {
                // The page moves a header by script when the rows below it are scrolled sideways.
                let beside = own.y < around.bottom() && around.y < own.bottom();
                x = beside && closest(raw, i, is_header).is_some();
                if !x {
                    // No scrolling brings it into view.
                    boxes[i].style.display = DisplayMode::None;
                }
            }
            scrolled |= x || y;
            if is_offscreen_trap || raw[i].style.clipped_zero || inside_sr_listbox {
                continue;
            }
            // A box comes after the ones around it, so that one is already in its place.
            let view = boxes[p].rect;
            let r = &mut boxes[i].rect;
            if y {
                r.y = r.y.min(view.bottom() - r.h).max(view.y);
            }
            if x {
                r.x = r.x.min(view.right() - r.w).max(view.x);
            }
        }
        // Clear `clip_rect` for boxes brought into view from a scrollable/iframe ancestor OR
        // Chrome `content-visibility: auto` unlaid-out sentinels (`Some(Rect::default())`),
        // never for CSS-clipped (`clipped_zero`), non-scrollable `overflow:hidden`, or offscreen traps.
        if (scrolled || raw[i].clip_rect == Some(Rect::default()))
            && !is_offscreen_trap
            && !raw[i].style.clipped_zero
            && !inside_sr_listbox
        {
            boxes[i].clip_rect = None;
        }
    }
    page
}
