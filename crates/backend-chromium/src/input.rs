use crate::cdp::{CdpConnection, PendingReply};
use crate::snapshot::{NodeTargetInfo, SelectOptionInfo};
use backend_trait::BackendError;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::time::Duration;

const INPUT_TIMEOUT: Duration = Duration::from_secs(5);

/// A position in the viewport of `session`.
struct Spot<'a> {
    session: &'a str,
    x: f64,
    y: f64,
    /// The `<iframe>` that is there, if the control is in one that has a process of its own.
    frame: Option<i64>,
}

fn corners(quad: &Value) -> Option<[(f64, f64); 4]> {
    let at = |i: usize| Some((quad.get(2 * i)?.as_f64()?, quad.get(2 * i + 1)?.as_f64()?));
    Some([at(0)?, at(1)?, at(2)?, at(3)?])
}

/// Where on a control to click. `Start` and `End` are a few pixels inside its upper left and its
/// lower right corner, `Top` and `Left` are on its edges.
#[derive(Clone, Copy)]
enum Place {
    Middle,
    Start,
    End,
    Top,
    Left,
}

/// A place on a control: as its own process sees it, then as each process around that sees it.
/// The last one is the position in the tab.
fn find_spot<'a>(
    cdp: &CdpConnection,
    info: &'a NodeTargetInfo,
    place: Place,
) -> Option<Vec<Spot<'a>>> {
    let ask = |info: &NodeTargetInfo, method: &str| {
        let node = json!({ "backendNodeId": info.backend_node_id });
        cdp.send(Some(&info.session_id), method, node, INPUT_TIMEOUT)
            .ok()
    };
    // A link over two lines has two quads, and the middle between them can be outside of it. What
    // is positioned inside of it, like a tooltip, also has one, also if it is hidden.
    let quads = ask(info, "DOM.getContentQuads")?;
    let middle = |[a, _, c, _]: &[(f64, f64); 4]| ((a.0 + c.0) / 2.0, (a.1 + c.1) / 2.0);
    let own = ask(info, "DOM.getBoxModel").and_then(|b| corners(&b["model"]["border"]));
    let away = |quad: &[(f64, f64); 4]| {
        let ((x, y), [a, b, _, d]) = (middle(quad), *quad);
        let own = own.as_ref().map_or((x, y), middle);
        // Use cross-product quad area so 45-degree rotated controls are not falsely rejected as empty.
        let area = ((b.0 - a.0) * (d.1 - a.1) - (b.1 - a.1) * (d.0 - a.0)).abs();
        let empty = !area.is_finite() || area < 0.25;
        (empty, (x - own.0).hypot(y - own.1))
    };
    let mut quads = quads["quads"].as_array()?.iter().filter_map(corners);
    let [a, b, _, d] = match place {
        // Of a title that is cut off after some lines, the first one is in sight.
        Place::Start | Place::End => quads.find(|quad| !away(quad).0),
        _ => quads.min_by(|p, q| away(p).partial_cmp(&away(q)).unwrap_or(Ordering::Equal)),
    }?;
    let inset = |p: (f64, f64)| (8.0 / (p.0 - a.0).hypot(p.1 - a.1)).min(0.5);
    let (right, down) = match place {
        Place::Middle => (0.5, 0.5),
        Place::Start => (inset(b), inset(d)),
        Place::End => (1.0 - inset(b), 1.0 - inset(d)),
        Place::Top => (0.5, 0.0),
        Place::Left => (0.0, 0.5),
    };
    let (mut x, mut y) = (
        a.0 + (b.0 - a.0) * right + (d.0 - a.0) * down,
        a.1 + (b.1 - a.1) * right + (d.1 - a.1) * down,
    );
    let mut spots = vec![Spot {
        session: &info.session_id,
        x,
        y,
        frame: None,
    }];
    let mut inner = info;
    while let Some(owner) = inner.frame_owner.as_deref() {
        let model = &ask(owner, "DOM.getBoxModel")?["model"];
        let (start, [a, b, _, d]) = (corners(&model["content"])?[0], corners(&model["border"])?);
        // What one pixel of the frame is here, because a transform can scale or turn the frame.
        let (w, h) = (model["width"].as_f64()?, model["height"].as_f64()?);
        (x, y) = (
            start.0 + x * (b.0 - a.0) / w + y * (d.0 - a.0) / h,
            start.1 + x * (b.1 - a.1) / w + y * (d.1 - a.1) / h,
        );
        spots.push(Spot {
            session: &owner.session_id,
            x,
            y,
            frame: Some(owner.backend_node_id),
        });
        inner = owner;
    }
    spots
        .iter()
        .all(|s| s.x.is_finite() && s.y.is_finite())
        .then_some(spots)
}

fn in_tab(spots: &[Spot]) -> (f32, f32) {
    spots
        .last()
        .map_or((0.0, 0.0), |s| (s.x as f32, s.y as f32))
}

/// Asks each process which node is at a place, rejecting off-viewport spots where Chromium's
/// `Input.dispatchMouseEvent` would be dropped even though `DOM.getNodeForLocation` hits in document space.
fn start_hits(
    cdp: &CdpConnection,
    spots: &[Spot],
) -> Result<Vec<Option<PendingReply>>, BackendError> {
    let mut hits = Vec::with_capacity(spots.len());
    for spot in spots {
        // `DOM.getNodeForLocation` takes a position on the page, not in the viewport.
        // `cssLayoutViewport` would be wrong on a page that scrolls to the left.
        let metrics = cdp.send(
            Some(spot.session),
            "Page.getLayoutMetrics",
            json!({}),
            INPUT_TIMEOUT,
        )?;
        let vp = &metrics["cssVisualViewport"];
        let cw = vp["clientWidth"].as_f64().unwrap_or(0.0);
        let ch = vp["clientHeight"].as_f64().unwrap_or(0.0);
        if (cw > 0.0 && (spot.x < 0.0 || spot.x >= cw))
            || (ch > 0.0 && (spot.y < 0.0 || spot.y >= ch))
        {
            hits.push(None);
            continue;
        }
        let scrolled = |axis: &str| vp[axis].as_f64().unwrap_or(0.0);
        hits.push(Some(cdp.start(
            Some(spot.session),
            "DOM.getNodeForLocation",
            json!({
                "x": (spot.x + scrolled("pageX")).round() as i64,
                "y": (spot.y + scrolled("pageY")).round() as i64
            }),
        )?));
    }
    Ok(hits)
}

/// The node at a place, if every spot lies inside its viewport and nothing is in front of the frames it is in.
fn node_hit(hits: Vec<Option<PendingReply>>, spots: &[Spot]) -> Option<i64> {
    if hits.is_empty() || hits.iter().any(Option::is_none) {
        return None;
    }
    let nodes: Vec<Option<i64>> = hits
        .into_iter()
        .map(|hit| hit?.wait(INPUT_TIMEOUT).ok()?["backendNodeId"].as_i64())
        .collect();
    let in_front = |(spot, hit): (&Spot, &Option<i64>)| spot.frame.is_some() && spot.frame != *hit;
    (!spots.iter().zip(&nodes).any(in_front)).then_some(nodes[0])?
}

/// RAII guard ensuring `mouseReleased` is always sent (off-page at `(-1, -1)`) if any `?`
/// early return or panic happens after `mousePressed`.
struct MouseDownGuard<'a> {
    cdp: &'a CdpConnection,
    session_id: &'a str,
    armed: bool,
}

impl<'a> MouseDownGuard<'a> {
    fn arm(cdp: &'a CdpConnection, session_id: &'a str) -> Self {
        Self {
            cdp,
            session_id,
            armed: true,
        }
    }

    fn release(mut self, x: f32, y: f32) -> Result<(), BackendError> {
        self.armed = false;
        dispatch_mouse(self.cdp, self.session_id, "mouseReleased", x, y)?.wait(INPUT_TIMEOUT)?;
        Ok(())
    }
}

impl Drop for MouseDownGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = dispatch_mouse(self.cdp, self.session_id, "mouseReleased", -1.0, -1.0)
                .and_then(|r| r.wait(INPUT_TIMEOUT));
        }
    }
}

fn refuse<T>(info: &NodeTargetInfo, reason: impl Into<String>) -> Result<T, BackendError> {
    Err(BackendError::InvalidAction {
        key: info.key,
        reason: reason.into(),
    })
}

/// The page drew a control anew. One that was found by name is looked for again.
fn redrawn(info: &NodeTargetInfo, expected: Option<&Expected>) -> Result<bool, BackendError> {
    match expected {
        Some(_) => Ok(false),
        None => Err(BackendError::NodeNotFound(info.key)),
    }
}

/// Scrolls a control into view and returns its middle in the tab's viewport. If Chrome cannot
/// tell, that is where the last snapshot had it.
pub fn resolve_target_center(
    cdp: &CdpConnection,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    scroll_to(cdp, info, viewport_w, viewport_h);
    match find_spot(cdp, info, Place::Middle).as_deref() {
        Some([.., spot]) if spot.x > 0.0 || spot.y > 0.0 => (spot.x as f32, spot.y as f32),
        _ => info.rect_vp.center(),
    }
}

fn scroll_to(cdp: &CdpConnection, info: &NodeTargetInfo, viewport_w: f32, viewport_h: f32) {
    let already_in_view = if let Some(spots) = find_spot(cdp, info, Place::Middle) {
        let (x, y) = in_tab(&spots);
        x >= 0.0 && y >= 4.0 && x <= viewport_w && y <= viewport_h - 4.0
    } else {
        info.rect_vp.x >= 0.0
            && info.rect_vp.y >= 4.0
            && info.rect_vp.right() <= viewport_w
            && info.rect_vp.bottom() <= viewport_h - 4.0
    };
    if !already_in_view {
        let _ = cdp.send(
            Some(&info.session_id),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": info.backend_node_id }),
            INPUT_TIMEOUT,
        );
    }
}

fn dispatch_mouse(
    cdp: &CdpConnection,
    session_id: &str,
    kind: &str,
    x: f32,
    y: f32,
) -> Result<PendingReply, BackendError> {
    let mut event = json!({ "type": kind, "x": x, "y": y, "button": "none", "buttons": 0 });
    if kind != "mouseMoved" {
        event["button"] = json!("left");
        event["buttons"] = json!(i32::from(kind == "mousePressed"));
        event["clickCount"] = json!(1);
    }
    cdp.start(Some(session_id), "Input.dispatchMouseEvent", event)
}

pub fn dispatch_click_at(
    cdp: &CdpConnection,
    session_id: &str,
    x: f32,
    y: f32,
) -> Result<(), BackendError> {
    for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
        dispatch_mouse(cdp, session_id, kind, x, y)?.wait(INPUT_TIMEOUT)?;
    }
    Ok(())
}

/// Clicks a control. Like the other ops here, with `expected` it does so only if the control is
/// still what was found, and tells whether it was.
pub fn dispatch_click_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    if let Some(expected) = expected {
        return expected.click(cdp, session_id, viewport_w, viewport_h);
    }
    let (x, y) = resolve_target_center(cdp, info, viewport_w, viewport_h);
    dispatch_mouse(cdp, session_id, "mouseMoved", x, y)?.wait(INPUT_TIMEOUT)?;
    dispatch_mouse(cdp, session_id, "mousePressed", x, y)?.wait(INPUT_TIMEOUT)?;
    let guard = MouseDownGuard::arm(cdp, session_id);
    // A field that loses the focus by that can show a message, which moves the control.
    // Release off-page if the control vanished so a replacement button at `(x, y)` is never clicked.
    let now = find_spot(cdp, info, Place::Middle);
    let is_left = now.is_some();
    let (rx, ry) = now.map_or((-1.0, -1.0), |spots| in_tab(&spots));
    guard.release(rx, ry)?;
    Ok(is_left)
}

pub fn dispatch_focus_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    scroll_to(cdp, info, viewport_w, viewport_h);
    // To focus a date field again would go back from the year to its first part.
    if has_focus(cdp, info)? {
        return expected.map_or(Ok(true), |e| e.holds(cdp));
    }
    let focused = cdp.send(
        Some(&info.session_id),
        "DOM.focus",
        json!({ "backendNodeId": info.backend_node_id }),
        INPUT_TIMEOUT,
    );
    match (focused, expected) {
        (Ok(_), Some(_)) => keys_go_to(cdp, info, expected),
        (Err(_), _) if !is_drawn(cdp, info) => redrawn(info, expected),
        (Err(e), Some(_)) => Err(e),
        (Ok(_), None) => Ok(true),
        (Err(_), None) => {
            dispatch_click_target(cdp, session_id, info, viewport_w, viewport_h, None)?;
            Ok(true)
        }
    }
}

/// What Chrome tells screen readers of a control and of all that is in it. Nothing if it is gone.
fn ax_nodes(cdp: &CdpConnection, info: &NodeTargetInfo) -> Result<Vec<Value>, BackendError> {
    let node = json!({ "backendNodeId": info.backend_node_id });
    let session = Some(info.session_id.as_str());
    match cdp.send(session, "Accessibility.queryAXTree", node, INPUT_TIMEOUT) {
        Err(e) if is_gone(&e) => Ok(Vec::new()),
        tree => Ok(parts(&tree?, "nodes").to_vec()),
    }
}

fn ax_property<'a>(node: &'a Value, name: &str) -> &'a Value {
    let found = parts(node, "properties").iter().find(|p| p["name"] == name);
    found.map_or(&Value::Null, |p| &p["value"]["value"])
}

/// The control itself among its `ax_nodes`.
fn own<'a>(nodes: &'a [Value], info: &NodeTargetInfo) -> Option<&'a Value> {
    let id = info.backend_node_id;
    nodes.iter().find(|n| n["backendDOMNodeId"] == id)
}

/// Whether keys go to the control or to a part of it.
fn has_focus(cdp: &CdpConnection, info: &NodeTargetInfo) -> Result<bool, BackendError> {
    let nodes = ax_nodes(cdp, info)?;
    Ok(nodes.iter().any(|n| ax_property(n, "focused") == true))
}

/// Chrome still knows a node for a while that a redraw took out of the page.
fn is_drawn(cdp: &CdpConnection, info: &NodeTargetInfo) -> bool {
    find_spot(cdp, info, Place::Middle).is_some()
}

/// Makes sure that keys go to the control. `false` if it is not what was `expected` any more.
fn keys_go_to(
    cdp: &CdpConnection,
    info: &NodeTargetInfo,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    let focused = has_focus(cdp, info)?;
    if !expected.map_or(Ok(true), |e| e.holds(cdp))? {
        return Ok(false);
    }
    if focused {
        return Ok(true);
    }
    if !is_drawn(cdp, info) {
        return redrawn(info, expected);
    }
    refuse(info, "something else took the focus, so nothing was typed")
}

/// The text field that has the focus, wherever it is on the page.
fn focused_field(
    cdp: &CdpConnection,
    info: &NodeTargetInfo,
) -> Result<Option<NodeTargetInfo>, BackendError> {
    let ask = |method: &str, params: Value| {
        cdp.send(Some(&info.session_id), method, params, INPUT_TIMEOUT)
    };
    // Without it, Chrome does not search.
    ask("DOM.getDocument", json!({ "depth": 0 }))?;
    // This also looks in frames and web components, and for the words themselves. No style sheet
    // has them with `:not(p)`.
    let query = json!({ "query": "input:focus:not(p), textarea:focus:not(p)" });
    let search = ask("DOM.performSearch", query)?;
    let search_id = search["searchId"].as_str().map(String::from);
    let result = if search["resultCount"] == 0 {
        Ok(None)
    } else {
        let first = json!({ "searchId": search["searchId"], "fromIndex": 0, "toIndex": 1 });
        ask("DOM.getSearchResults", first).and_then(|res| {
            let found = &res["nodeIds"][0];
            let field = &ask("DOM.describeNode", json!({ "nodeId": found }))?["node"];
            let id = field["backendNodeId"].as_i64();
            Ok(id.map(|backend_node_id| NodeTargetInfo {
                backend_node_id,
                tag: "input".into(),
                input_type: attribute(field, "type").map(Into::into),
                ..info.clone()
            }))
        })
    };
    if let Some(sid) = search_id {
        let _ = ask("DOM.discardSearchResults", json!({ "searchId": sid }));
    }
    result
}

/// Fills an `<input>`, `<textarea>`, or contenteditable element natively with ZERO JS:
/// Focuses the control, selects any existing text via Blink's native `"selectAll"` editing
/// command, then calls `Input.insertText` so React/Vue/HTML `input` events fire.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_fill_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    value: &str,
    viewport_w: f32,
    viewport_h: f32,
    expected: Option<&Expected>,
    redact: bool,
) -> Result<bool, BackendError> {
    // The box around a field cannot have the focus itself. After the click, `keys_go_to` looks again.
    let _ = dispatch_focus_target(cdp, session_id, info, viewport_w, viewport_h, expected);
    // The page can put something else in the place of a field that gets the focus: a login form, or
    // the field of another record.
    if !is_drawn(cdp, info) {
        return redrawn(info, expected);
    }
    // Whether a control that takes no text has the focus itself.
    let is_list = || -> Result<bool, BackendError> {
        let is_it =
            |n: &Value| ax_property(n, "focused") == true && ax_property(n, "editable").is_null();
        Ok(own(&ax_nodes(cdp, info)?, info).is_some_and(is_it))
    };
    let was_list = is_list()?;
    // Click inside too so custom inputs / focus listeners activate reliably. A field with something
    // drawn over it is not clicked, but it has the focus already; propagate transport/fatal errors.
    match dispatch_click_target(cdp, session_id, info, viewport_w, viewport_h, expected) {
        Ok(_) | Err(BackendError::InvalidAction { .. }) | Err(BackendError::NodeNotFound(_)) => {}
        Err(e) => return Err(e),
    }
    // The click on a list can open a field to search in it, like that of Select2, which can take a
    // moment to get the focus.
    for _ in 0..10 {
        if !was_list || !is_list()? {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let search = if was_list && !has_focus(cdp, info)? {
        focused_field(cdp, info)?
    } else {
        None
    };
    let info = search.as_ref().unwrap_or(info);
    let kind = info.input_type.as_deref().unwrap_or_default();
    if !keys_go_to(cdp, info, expected)? {
        return Ok(false);
    }

    // Select all using CDP's native `commands: ["selectAll"]`, as the shortcut for it, because some
    // fields only let digits and shortcuts through. Masks like imask note the selection as a key
    // goes down, so in a field a second one tells them that all of it is selected.
    let keys = ["rawKeyDown", "keyUp", "rawKeyDown", "keyUp"];
    let select_all_mod = if cdp.is_macos_browser() { 4 } else { 2 };
    for kind in keys
        .into_iter()
        .take(if is_field(&info.tag) { 4 } else { 2 })
    {
        let mut key = json!({
            "type": kind,
            "modifiers": select_all_mod,
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65
        });
        if kind == "rawKeyDown" {
            key["commands"] = json!(["selectAll"]);
        }
        let session = Some(session_id);
        cdp.send(session, "Input.dispatchKeyEvent", key, INPUT_TIMEOUT)?;
    }
    let mut before = None;
    if !value.is_empty() {
        cdp.send(
            Some(session_id),
            "Input.insertText",
            json!({ "text": value }),
            INPUT_TIMEOUT,
        )?;
    } else {
        before = held(cdp, info)?.filter(|text| !text.is_empty());
        if before.is_some() {
            // In an empty field, some pages remove what is before it.
            dispatch_key_press(cdp, session_id, "Backspace")?;
        }
    }

    let text = match held(cdp, info)? {
        Some(text) if kind != "password" => text,
        _ => return Ok(true),
    };
    let solid = |s: &str| s.split_whitespace().collect::<String>();
    let has_digit = |s: &str| s.contains(char::is_numeric);
    let is_rest = match (is_field(&info.tag), before) {
        // An emptied mask can keep its sign or its template: `$ `, `(___) ___-____`.
        (true, Some(was)) => has_digit(&was) && !has_digit(&text),
        (true, None) => false,
        // An emptied editor can show a hint, and one for long texts only draws the lines around the
        // cursor, which is at the end (require a substantial trailing match, never a 1-char suffix).
        (false, Some(was)) => {
            let st = solid(&text);
            st.is_empty() || (!solid(&was).is_empty() && !solid(&was).contains(&st))
        }
        (false, None) => {
            let st = solid(&text);
            let sv = solid(value);
            !st.is_empty() && sv.ends_with(&st) && st.chars().count() >= sv.chars().count().min(10)
        }
    };
    if is_rest || is_same(&text, value) {
        return Ok(true);
    }
    if redact {
        return refuse(info, "the field did not accept the secret value");
    }
    let text: String = text.chars().take(80).collect();
    refuse(info, format!("it holds `{text}` now"))
}

/// Whether a field that shows `text` holds `value`. A field can add signs, zeros and a unit, but
/// `12.50` is not `1250`, `1,000` is not `1`, and `aliceexamplecom` is not `alice@example.com`.
pub fn is_same(text: &str, value: &str) -> bool {
    let letters = |s: &str| {
        let s = s.chars().filter(|c| c.is_alphabetic());
        s.flat_map(char::to_lowercase).collect::<String>()
    };
    let text_sig = |s: &str| {
        s.chars()
            .filter(|c| {
                c.is_alphabetic()
                    || matches!(
                        c,
                        '@' | '.' | '/' | ':' | '_' | '+' | '?' | '=' | '&' | '#' | '%' | '-'
                    )
            })
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let has_structural_punct =
        |s: &str| s.chars().any(|c| matches!(c, '@' | '/' | '?' | '=' | '&')) || s.contains("://");
    let runs = |s: &str| -> Vec<String> {
        let runs = s.split(|c: char| !c.is_numeric()).filter(|r| !r.is_empty());
        runs.map(String::from).collect()
    };
    // Zeros can come in front (after any leading `-`), but not go away.
    let padded = |shown: &String, asked: &String| {
        if shown == asked {
            return true;
        }
        let (s_neg, s_rest) = shown
            .strip_prefix('-')
            .map_or((false, shown.as_str()), |r| (true, r));
        let (a_neg, a_rest) = asked
            .strip_prefix('-')
            .map_or((false, asked.as_str()), |r| (true, r));
        s_neg == a_neg
            && s_rest
                .strip_suffix(a_rest)
                .is_some_and(|zeros| zeros.bytes().all(|b| b == b'0'))
    };
    let (word, shown, asked) = (letters(value), runs(text), runs(value));
    if text.trim() == value.trim() {
        return true;
    }
    if word.is_empty() && asked.is_empty() || !word.is_empty() && word != letters(text) {
        return false;
    }
    // Preserve structural punctuation on non-numeric text AND alphanumeric emails/URLs/paths.
    if ((asked.is_empty() && shown.is_empty()) || (!word.is_empty() && has_structural_punct(value)))
        && text_sig(value) != text_sig(text)
    {
        return false;
    }
    let allow_ambiguous_decimal = value.contains('.') || value.contains(',');
    if let ([number, ..], can_be @ [_, ..]) = (
        &numbers(value, true)[..],
        &numbers(text, allow_ambiguous_decimal)[..],
    ) {
        return can_be.iter().any(|shown| padded(shown, number));
    }
    let mut pairs = shown.iter().zip(&asked);
    // A phone number or a code can be divided in another way, but `5-10` is not 510, and a date has
    // the same parts.
    let is_long = |runs: &[String]| runs.iter().any(|run| run.len() > 6);
    let digits = value.trim_matches(|c: char| !c.is_numeric());
    let is_code = digits.contains(char::is_alphabetic);
    let any_parts = asked.len() == 1 || is_code || is_long(&asked) || is_long(&shown);
    shown.len() == asked.len() && pairs.all(|(shown, asked)| padded(shown, asked))
        || any_parts && shown.concat() == asked.concat()
}

/// The numbers that `s` can be, without zeros at the end: first as in English, then with `,` as the
/// point. None if there is something else between the digits.
fn numbers(s: &str, allow_ambiguous_3digit_decimal: bool) -> Vec<String> {
    let is_digit = |c: char| c.is_ascii_digit();
    let (Some(mut start), Some(end)) = (s.find(is_digit), s.rfind(is_digit)) else {
        return Vec::new();
    };
    // `-5` and `.5`, but not `A-5` or `Rs.5`.
    let after_word = |before: &str| before.ends_with(char::is_alphabetic);
    let minus = s[..start].rsplit_once(['-', '−']);
    let is_minus = minus.is_some_and(|(before, _)| !after_word(before));
    let sign = if is_minus { "-" } else { "" };
    let point = s[..start].strip_suffix(['.', ',']);
    if point.is_some_and(|before| !after_word(before)) {
        start -= 1;
    }
    let mut digits = s[start..=end].to_string();
    digits.retain(|c| !c.is_whitespace() && !"'’".contains(c));
    let read = |group: char, point: char| {
        let (whole, rest) = digits.split_once(point).unwrap_or((&digits, ""));
        let had_group = whole.contains(group);
        // `0,125` and `1234,567` have no groups. In India, those before the last have two digits.
        let groups_fit = match whole.split(group).collect::<Vec<_>>()[..] {
            [first, ref middle @ .., last] => {
                matches!(first.len(), 1..=3)
                    && !first.starts_with('0')
                    && middle.iter().all(|g| matches!(g.len(), 2 | 3))
                    && last.len() == 3
            }
            _ => true,
        };
        let whole = whole.replace(group, "");
        let is_number = groups_fit && whole.chars().chain(rest.chars()).all(is_digit);
        is_number.then(|| {
            (
                format!("{sign}{whole}.{}", rest.trim_end_matches('0')),
                had_group,
                rest.len(),
            )
        })
    };
    let us = read(',', '.');
    let eu = read('.', ',');
    let mut out = Vec::new();
    if let Some((val, _, rest_len)) = us.as_ref() {
        // When `1.000` is a valid EU thousands group and the asked value had no separator (e.g. `1`),
        // do not let the 3-digit decimal reading match bare `1` (1000x mismatch).
        let skip = !allow_ambiguous_3digit_decimal
            && *rest_len == 3
            && eu.as_ref().is_some_and(|(_, had_g, _)| *had_g);
        if !skip {
            out.push(val.clone());
        }
    }
    if let Some((val, _, rest_len)) = eu.as_ref() {
        // When `1,000` is a valid US thousands group and the asked value had no separator (e.g. `1`),
        // do not let the EU 3-digit decimal reading `1.` match bare `1` (1000x mismatch).
        let skip = !allow_ambiguous_3digit_decimal
            && *rest_len == 3
            && us.as_ref().is_some_and(|(_, had_g, _)| *had_g);
        if !skip {
            out.push(val.clone());
        }
    }
    out
}

/// The text in a field. `None` if the control is gone or not a field itself.
fn held(cdp: &CdpConnection, info: &NodeTargetInfo) -> Result<Option<String>, BackendError> {
    let nodes = ax_nodes(cdp, info)?;
    // The field can be inside the control. In a row of fields for one digit each, the next one has
    // the focus by now.
    let field = nodes.iter().find(|n| ax_property(n, "focused") == true);
    let Some(field) = field.or(own(&nodes, info).filter(|_| is_field(&info.tag))) else {
        return Ok(None);
    };
    match &field["value"]["value"] {
        // Also of a number field in which `5-10` is written: the page gets nothing from it.
        Value::Null => return Ok(Some(String::new())),
        Value::String(text) => return Ok(Some(text.clone())),
        _ => {}
    }
    // Chrome rounds a number, and that of a `role=spinbutton` is its `aria-valuenow`.
    let field = NodeTargetInfo {
        backend_node_id: field["backendDOMNodeId"].as_i64().unwrap_or_default(),
        ..info.clone()
    };
    let nodes = ax_nodes(cdp, &field)?;
    let texts = nodes.iter().filter(|n| n["role"]["value"] == "StaticText");
    Ok(Some(
        texts.filter_map(|n| n["name"]["value"].as_str()).collect(),
    ))
}

/// The option of a `<select>` whose text, or else its value, is `desired`. Case only counts if there
/// is one in the same case.
fn find_option<'a>(
    info: &'a NodeTargetInfo,
    desired: &str,
) -> Result<&'a SelectOptionInfo, BackendError> {
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = |o: &SelectOptionInfo| words(&o.text);
    let value = |o: &SelectOptionInfo| words(o.value.as_ref().unwrap_or(&o.text));
    let (exact, folded) = (words(desired), words(desired).to_lowercase());
    // The page map shows the first 40 letters of a long text.
    let start = exact.strip_suffix('…');
    let start = start.filter(|s| s.chars().count() > 38);
    let tests: [&dyn Fn(&SelectOptionInfo) -> bool; 5] = [
        &|o| text(o) == exact,
        &|o| text(o).to_lowercase() == folded,
        &|o| value(o) == exact,
        &|o| value(o).to_lowercase() == folded,
        &|o| start.is_some_and(|start| text(o).starts_with(start)),
    ];
    let enabled = || info.select_options.iter().filter(|o| !o.disabled);
    let found = tests.map(|test| enabled().filter(|o| test(o)).collect::<Vec<_>>());
    let found = found.into_iter().find(|found| !found.is_empty());
    let found = found.unwrap_or_default();
    // For every value that is an object, Vue and Svelte write `[object Object]` and Knockout nothing.
    let is_alike = |a, b| value(a) == value(b) && !matches!(&value(a)[..], "" | "[object Object]");
    match found[..] {
        [option] => Ok(option),
        // Long lists often have the options that are used most twice.
        [option, ..] if found.iter().all(|o| is_alike(o, option)) => Ok(option),
        [] => refuse(info, format!("it has no enabled option `{desired}`")),
        _ => {
            let values: Vec<String> = found.iter().map(|o| format!("`{}`", value(o))).collect();
            let (n, values) = (values.len(), values.join(", "));
            refuse(
                info,
                format!("{n} options say `{desired}`, give one of their values: {values}"),
            )
        }
    }
}

/// Whether `state` stops being false within half a second. Some pages ask their server first.
fn comes_true(
    state: impl Fn() -> Result<Option<bool>, BackendError>,
) -> Result<bool, BackendError> {
    for _ in 0..20 {
        if state()? != Some(false) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(false)
}

/// Selects an option inside a native `<select>` with a trusted click on it (ZERO JS!).
///
/// The menu of a closed `<select>` is not part of the page, and keys only find an option by its first
/// letters or step through all before it. In a list box, a click selects exactly one option and
/// fires one `change`. So for that moment the control gets `size=2`, which makes it a list box.
fn read_live_select_options(
    cdp: &CdpConnection,
    info: &NodeTargetInfo,
) -> Option<Vec<SelectOptionInfo>> {
    fn collect_node_text(node: &Value, out: &mut String) {
        if node["nodeType"].as_i64() == Some(3) {
            if let Some(v) = node["nodeValue"].as_str() {
                out.push_str(v);
            }
        }
        if let Some(children) = node["children"].as_array() {
            for c in children {
                collect_node_text(c, out);
            }
        }
    }
    fn walk_options(node: &Value, group_disabled: bool, out: &mut Vec<SelectOptionInfo>) {
        let name = node["nodeName"].as_str().unwrap_or("").to_ascii_lowercase();
        if name == "option" {
            let bid = node["backendNodeId"].as_i64().unwrap_or(0);
            if bid > 0 {
                let mut text = String::new();
                collect_node_text(node, &mut text);
                let text = text.trim().to_string();
                let value = attribute(node, "value").map(String::from);
                let disabled = group_disabled || attribute(node, "disabled").is_some();
                let selected = attribute(node, "selected").is_some();
                let label = if text.is_empty() {
                    value.clone().unwrap_or_default()
                } else {
                    text
                };
                out.push(SelectOptionInfo {
                    backend_node_id: bid,
                    text: label,
                    value,
                    selected,
                    disabled,
                });
            }
            return;
        }
        let next_group_disabled =
            group_disabled || (name == "optgroup" && attribute(node, "disabled").is_some());
        if let Some(children) = node["children"].as_array() {
            for c in children {
                walk_options(c, next_group_disabled, out);
            }
        }
    }
    let res = cdp
        .send(
            Some(&info.session_id),
            "DOM.describeNode",
            json!({ "backendNodeId": info.backend_node_id, "depth": 3 }),
            INPUT_TIMEOUT,
        )
        .ok()?;
    let mut out = Vec::new();
    walk_options(&res["node"], false, &mut out);
    (!out.is_empty()).then_some(out)
}

/// RAII guard restoring `<select size=...>` cleanly even on error or panic, re-resolving
/// `node_id` fresh so DOM updates during option selection never leave a stale `nodeId`.
struct SelectSizeGuard<'a> {
    cdp: &'a CdpConnection,
    session_id: &'a str,
    backend_node_id: i64,
    before: Option<String>,
    mutated: bool,
}

impl Drop for SelectSizeGuard<'_> {
    fn drop(&mut self) {
        if !self.mutated {
            return;
        }
        let ask = |method: &str, params: Value| {
            self.cdp
                .send(Some(self.session_id), method, params, INPUT_TIMEOUT)
        };
        let cur = ask(
            "DOM.describeNode",
            json!({ "backendNodeId": self.backend_node_id }),
        )
        .ok()
        .and_then(|res| attribute(&res["node"], "size").map(String::from));
        if cur.as_deref() == Some("2") {
            if let Ok(fresh_id) = self.cdp.node_id(self.session_id, self.backend_node_id) {
                match self.before.as_deref() {
                    Some(sz) => {
                        let _ = ask(
                            "DOM.setAttributeValue",
                            json!({ "nodeId": fresh_id, "name": "size", "value": sz }),
                        );
                    }
                    None => {
                        let _ = ask(
                            "DOM.removeAttribute",
                            json!({ "nodeId": fresh_id, "name": "size" }),
                        );
                    }
                }
            }
        }
    }
}

pub fn dispatch_select_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    desired: &str,
    viewport_w: f32,
    viewport_h: f32,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    let mut live_info_holder: Option<NodeTargetInfo> = None;
    let mut already_focused = false;
    let matched_opt_bid = match find_option(info, desired) {
        Ok(opt) => opt.backend_node_id,
        Err(first_err) => {
            // Focus first in case the page lazily populates `<option>` elements on focus.
            if !dispatch_focus_target(cdp, session_id, info, viewport_w, viewport_h, expected)? {
                return Ok(false);
            }
            already_focused = true;
            std::thread::sleep(Duration::from_millis(60));
            if let Some(live_opts) = read_live_select_options(cdp, info) {
                let mut refreshed = info.clone();
                refreshed.select_options = live_opts;
                let bid = find_option(&refreshed, desired)?.backend_node_id;
                live_info_holder = Some(refreshed);
                bid
            } else {
                return Err(first_err);
            }
        }
    };
    let info = live_info_holder.as_ref().unwrap_or(info);
    let option = NodeTargetInfo {
        backend_node_id: matched_opt_bid,
        ..info.clone()
    };
    let is_selected = || -> Result<Option<bool>, BackendError> {
        let nodes = ax_nodes(cdp, &option)?;
        Ok(own(&nodes, &option).map(|n| ax_property(n, "selected") == true))
    };
    // A list of several can have others selected as well (check live AX tree rather than stale snapshot).
    let is_other = |o: &SelectOptionInfo| o.backend_node_id != option.backend_node_id;
    let described = cdp
        .send(
            Some(&info.session_id),
            "DOM.describeNode",
            json!({ "backendNodeId": info.backend_node_id }),
            INPUT_TIMEOUT,
        )
        .ok();
    let is_multiple = described
        .as_ref()
        .is_some_and(|res| attribute(&res["node"], "multiple").is_some());
    let others = if is_multiple {
        ax_nodes(cdp, info).ok().is_some_and(|nodes| {
            nodes.iter().any(|n| {
                n["backendDOMNodeId"].as_i64() != Some(option.backend_node_id)
                    && ax_property(n, "selected") == true
            })
        })
    } else {
        info.select_options
            .iter()
            .any(|o| o.selected && is_other(o))
    };
    if !others && is_selected()? == Some(true) {
        return expected.map_or(Ok(true), |e| e.holds(cdp));
    }
    if !already_focused
        && !dispatch_focus_target(cdp, session_id, info, viewport_w, viewport_h, expected)?
    {
        return Ok(false);
    }

    let ask = |method: &str, params: Value| {
        cdp.send(Some(&info.session_id), method, params, INPUT_TIMEOUT)
    };
    let before = {
        let node = &ask(
            "DOM.describeNode",
            json!({ "backendNodeId": info.backend_node_id }),
        )?["node"];
        attribute(node, "size").map(String::from)
    };
    let existing_size = before
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1);
    // Only temporarily set `size="2"` on single closed dropdowns; never clobber `<select multiple>`
    // or listboxes that already render with `size > 1`.
    let mut size_guard = SelectSizeGuard {
        cdp,
        session_id: &info.session_id,
        backend_node_id: info.backend_node_id,
        before,
        mutated: false,
    };
    if !is_multiple && existing_size <= 1 {
        let id = cdp.node_id(&info.session_id, info.backend_node_id)?;
        ask(
            "DOM.setAttributeValue",
            json!({ "nodeId": id, "name": "size", "value": "2" }),
        )?;
        size_guard.mutated = true;
    }
    let clicked = click_option(cdp, session_id, &option, info, expected);
    drop(size_guard);
    if !clicked? {
        return Ok(false);
    }
    if !comes_true(is_selected)? {
        return refuse(
            info,
            format!("`{desired}` was clicked, but is not selected"),
        );
    }
    Ok(true)
}

fn click_option(
    cdp: &CdpConnection,
    session_id: &str,
    option: &NodeTargetInfo,
    list: &NodeTargetInfo,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    let node = json!({ "backendNodeId": option.backend_node_id });
    let session = Some(option.session_id.as_str());
    match cdp.send(session, "DOM.scrollIntoViewIfNeeded", node, INPUT_TIMEOUT) {
        Err(e) if is_gone(&e) => return redrawn(option, expected),
        Err(e) if e.to_string().contains("does not have a layout object") => {
            return refuse(list, "it has that option, but does not show it");
        }
        scrolled => scrolled?,
    };
    // The scroll bar can cover the middle and one side of a narrow list.
    for place in [Place::Start, Place::End] {
        let Some(spots) = find_spot(cdp, option, place) else {
            return redrawn(option, expected);
        };
        let (x, y) = in_tab(&spots);
        dispatch_mouse(cdp, session_id, "mouseMoved", x, y)?.wait(INPUT_TIMEOUT)?;
        if node_hit(start_hits(cdp, &spots)?, &spots) != Some(option.backend_node_id) {
            continue;
        }
        // Released on the edge of the list, it is a click on the `<select>`, like that of a person. A
        // table can open the record on a click on anything else in its row.
        let (mut end_x, mut end_y) = (x, y);
        for place in [Place::Top, Place::Left] {
            let Some(mut edge) = find_spot(cdp, list, place) else {
                break;
            };
            let at = in_tab(&edge);
            // Chrome is asked for a whole pixel, and the next one can be on an option.
            (edge[0].x, edge[0].y) = (edge[0].x.floor(), edge[0].y.floor());
            if node_hit(start_hits(cdp, &edge)?, &edge) == Some(list.backend_node_id) {
                (end_x, end_y) = at;
                break;
            }
        }
        // The control itself reads differently as a list box.
        if let Some(expected) = expected {
            let now = read_live(cdp, expected.boxes)?;
            if !now.is_some_and(|now| all_same(&now.texts[1..], &expected.texts[1..])) {
                return Ok(false);
            }
        }
        // Both are under way before the page can run anything in between, guarded by RAII release.
        let pressed = dispatch_mouse(cdp, session_id, "mousePressed", x, y)?;
        let guard = MouseDownGuard::arm(cdp, session_id);
        let released = dispatch_mouse(cdp, session_id, "mouseReleased", end_x, end_y)?;
        pressed.wait(INPUT_TIMEOUT)?;
        released.wait(INPUT_TIMEOUT)?;
        // Release already succeeded; disarm RAII fallback.
        let mut guard = guard;
        guard.armed = false;
        return Ok(true);
    }
    refuse(option, "something is in front of its options")
}

pub fn dispatch_check_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    desired: bool,
    viewport_w: f32,
    viewport_h: f32,
    expected: Option<&Expected>,
) -> Result<bool, BackendError> {
    // `None` only when the control itself is gone from the DOM; if present without the desired
    // `checked` state (including mixed/missing), report `Some(false)` so `comes_true` never falsely succeeds.
    let is_right = || -> Result<Option<bool>, BackendError> {
        let nodes = ax_nodes(cdp, info)?;
        let Some(me) = own(&nodes, info) else {
            return Ok(None);
        };
        let checked = ax_property(me, "checked").as_str();
        Ok(Some(
            checked == Some(if desired { "true" } else { "false" }),
        ))
    };
    if is_right()? == Some(true) {
        return expected.map_or(Ok(true), |e| e.holds(cdp));
    }
    // As another field is left, the page can draw its list again, and this box is gone before the click.
    if !dispatch_click_target(cdp, session_id, info, viewport_w, viewport_h, expected)? {
        return redrawn(info, expected);
    }
    if comes_true(is_right)? {
        return Ok(true);
    }
    let not = if desired { "not " } else { "" };
    refuse(info, format!("it was clicked, but is still {not}checked"))
}

pub fn dispatch_scroll(
    cdp: &CdpConnection,
    session_id: &str,
    target_info: Option<&NodeTargetInfo>,
    viewport_w: f32,
    viewport_h: f32,
    dx_px: f32,
    dy_px: f32,
) -> Result<(), BackendError> {
    let (cx, cy) = match target_info {
        Some(info) => resolve_target_center(cdp, info, viewport_w, viewport_h),
        None => (viewport_w * 0.5, viewport_h * 0.5),
    };

    // Use Chromium's native `Input.synthesizeScrollGesture` with `preventFling: true` so the
    // compositor completes `GestureScrollBegin -> Update -> End` synchronously before CDP returns,
    // eliminating lingering wheel-latching momentum drift on subsequent clicks!
    // Note: CDP `xDistance`/`yDistance` are content drag vectors (negative = scroll down/right).
    let synth_res = cdp.send(
        Some(session_id),
        "Input.synthesizeScrollGesture",
        json!({
            "x": cx.clamp(1.0, (viewport_w - 1.0).max(1.0)),
            "y": cy.clamp(1.0, (viewport_h - 1.0).max(1.0)),
            "xDistance": -dx_px,
            "yDistance": -dy_px,
            "speed": 18000,
            "gestureSourceType": "mouse",
            "preventFling": true
        }),
        INPUT_TIMEOUT,
    );

    if synth_res.is_ok() {
        // Brief settle tick for any JS `scroll` listeners (e.g., infinite scroll loaders) to commit DOM.
        std::thread::sleep(Duration::from_millis(50));
        return Ok(());
    }

    // Fallback to direct `mouseWheel` if a target rejects synthetic gestures.
    cdp.send(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseWheel",
            "x": cx,
            "y": cy,
            "deltaX": dx_px,
            "deltaY": dy_px
        }),
        INPUT_TIMEOUT,
    )?;
    std::thread::sleep(Duration::from_millis(120));
    Ok(())
}

pub fn dispatch_key_press(
    cdp: &CdpConnection,
    session_id: &str,
    key: &str,
) -> Result<(), BackendError> {
    let (dom_key, code, vk, text) = map_key_spec(key);
    let mut down = json!({
        "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
        "key": dom_key,
        "code": code,
        "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk,
    });
    if let Some(t) = text {
        down["text"] = Value::String(t.clone());
        down["unmodifiedText"] = Value::String(t);
    }
    cdp.send(
        Some(session_id),
        "Input.dispatchKeyEvent",
        down,
        INPUT_TIMEOUT,
    )?;
    cdp.send(
        Some(session_id),
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": dom_key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
        INPUT_TIMEOUT,
    )?;
    Ok(())
}

pub fn map_key_spec(key: &str) -> (String, String, u32, Option<String>) {
    match key {
        "Enter" | "Return" => ("Enter".into(), "Enter".into(), 13, Some("\r".into())),
        "Tab" => ("Tab".into(), "Tab".into(), 9, None),
        "Escape" | "Esc" => ("Escape".into(), "Escape".into(), 27, None),
        "Backspace" => ("Backspace".into(), "Backspace".into(), 8, None),
        "Delete" => ("Delete".into(), "Delete".into(), 46, None),
        "Insert" => ("Insert".into(), "Insert".into(), 45, None),
        "ArrowUp" | "Up" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "ArrowDown" | "Down" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "ArrowLeft" | "Left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "ArrowRight" | "Right" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        "Home" => ("Home".into(), "Home".into(), 36, None),
        "End" => ("End".into(), "End".into(), 35, None),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, None),
        "PageDown" => ("PageDown".into(), "PageDown".into(), 34, None),
        "Space" | " " => (" ".into(), "Space".into(), 32, Some(" ".into())),
        "Shift" | "ShiftLeft" => ("Shift".into(), "ShiftLeft".into(), 16, None),
        "ShiftRight" => ("Shift".into(), "ShiftRight".into(), 16, None),
        "Control" | "ControlLeft" => ("Control".into(), "ControlLeft".into(), 17, None),
        "ControlRight" => ("Control".into(), "ControlRight".into(), 17, None),
        "Alt" | "AltLeft" => ("Alt".into(), "AltLeft".into(), 18, None),
        "AltRight" => ("Alt".into(), "AltRight".into(), 18, None),
        "Meta" | "MetaLeft" => ("Meta".into(), "MetaLeft".into(), 91, None),
        "MetaRight" => ("Meta".into(), "MetaRight".into(), 92, None),
        "CapsLock" => ("CapsLock".into(), "CapsLock".into(), 20, None),
        "Pause" => ("Pause".into(), "Pause".into(), 19, None),
        "PrintScreen" => ("PrintScreen".into(), "PrintScreen".into(), 44, None),
        "ContextMenu" => ("ContextMenu".into(), "ContextMenu".into(), 93, None),
        "NumLock" => ("NumLock".into(), "NumLock".into(), 144, None),
        "ScrollLock" => ("ScrollLock".into(), "ScrollLock".into(), 145, None),
        other => {
            let mut chars = other.chars();
            let first = chars.next();
            let is_single_printable =
                first.is_some_and(|c| !c.is_control()) && chars.next().is_none();
            let function = other
                .strip_prefix('F')
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|&n| (1..=24).contains(&n));
            let vk = match function {
                Some(n) => 111 + u32::from(n),
                // Only compute alphanumeric VK for single printable characters so named keys
                // never alias letter keys (e.g. `Control` -> `VK_C`).
                None if is_single_printable => first
                    .filter(char::is_ascii_alphanumeric)
                    .map_or(0, |c| c.to_ascii_uppercase() as u32),
                None => 0,
            };
            let code = if let Some(c) = first.filter(|_| is_single_printable) {
                if c.is_ascii_alphabetic() {
                    format!("Key{}", c.to_ascii_uppercase())
                } else if c.is_ascii_digit() {
                    format!("Digit{c}")
                } else {
                    other.to_string()
                }
            } else {
                other.to_string()
            };
            let text = is_single_printable.then(|| other.to_string());
            (other.to_string(), code, vk, text)
        }
    }
}

fn is_field(tag: &str) -> bool {
    matches!(tag, "input" | "textarea")
}

fn is_gone(e: &BackendError) -> bool {
    let e = e.to_string();
    let gone = [
        "No node",
        "Could not find node",
        "Node is detached",
        "Document is not active",
        "Session with given id not found",
    ];
    gone.iter().any(|reason| e.contains(reason))
}

/// What was read from a node and everything in it.
#[derive(Default)]
struct Reading {
    text: String,
    /// Without those of `inner`.
    nodes: Vec<i64>,
    /// Nodes of the page that a web component shows in its slots.
    slotted: Vec<i64>,
    /// Each `::before` and the like, and the element that has it.
    drawn: Vec<(i64, i64)>,
    /// The controls in it, on which a click does something else.
    inner: Vec<Reading>,
    is_field: bool,
    is_link: bool,
}

impl Reading {
    fn of(node: &Value) -> Self {
        let name = node["localName"].as_str().unwrap_or_default();
        let mut read = Self {
            is_field: is_field(name),
            is_link: name == "a",
            ..Self::default()
        };
        read.add(node);
        read
    }

    fn add(&mut self, node: &Value) {
        self.nodes.extend(node["backendNodeId"].as_i64());
        let mut say = |name: &str, s: Option<&str>| {
            if let Some(s) = s.filter(|s| !s.trim().is_empty()) {
                self.text.push_str(&format!("{name}={s}\n"));
            }
        };
        if node["nodeType"].as_i64() == Some(3) {
            say("", node["nodeValue"].as_str());
        }
        for [name, value] in parts(node, "attributes").as_chunks::<2>().0 {
            let name = name.as_str().unwrap_or_default();
            // What a field or a button shows of its `value` is a text in it.
            if matches!(name, "aria-label" | "title" | "alt" | "placeholder") {
                say(name, value.as_str());
            }
        }
        for shown in parts(node, "distributedNodes") {
            self.slotted.extend(shown["backendNodeId"].as_i64());
        }
        for part in ["children", "shadowRoots", "pseudoElements"] {
            for child in parts(node, part) {
                if part == "pseudoElements" {
                    let id = |node: &Value| node["backendNodeId"].as_i64();
                    self.drawn.extend(id(child).zip(id(node)));
                }
                if is_control(child) {
                    let mut inner = Self::of(child);
                    self.text.push_str(&inner.text);
                    self.slotted.append(&mut inner.slotted);
                    self.drawn.append(&mut inner.drawn);
                    self.inner.append(&mut inner.inner);
                    self.inner.push(inner);
                } else {
                    self.add(child);
                }
            }
        }
    }
}

fn attribute<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
    let mut attributes = parts(node, "attributes").as_chunks::<2>().0.iter();
    attributes.find(|[key, _]| key == name)?[1].as_str()
}

fn is_control(node: &Value) -> bool {
    let name = node["localName"].as_str().unwrap_or_default();
    matches!(name, "a" | "button" | "input" | "select" | "textarea")
        || matches!(
            attribute(node, "role"),
            Some("button" | "link" | "checkbox" | "radio" | "switch" | "tab" | "menuitem")
        )
}

/// The different things that a text of `Reading` says, whether by an attribute or not.
fn said(text: &str) -> BTreeSet<&str> {
    let value = |line| str::split_once(line, '=').map_or(line, |(_, value)| value);
    text.lines()
        .map(|line| value(line).trim())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parts<'a>(node: &'a Value, name: &str) -> &'a [Value] {
    node[name].as_array().map_or(&[], Vec::as_slice)
}

/// What each of some boxes says now, and the nodes on which a click goes to the first of them.
pub struct Live {
    pub texts: Vec<String>,
    /// How many of these the control says that it is: open, selected, pressed, checked.
    states: usize,
    control: Vec<i64>,
    drawn: Vec<(i64, i64)>,
    /// Each other control inside of it: how many places have to be on it for a click to count as one
    /// on the control, and its nodes.
    inner: Vec<(usize, Vec<i64>)>,
}

/// Reads all `infos`. `None` if one of them is gone.
pub fn read_live(
    cdp: &CdpConnection,
    infos: &[NodeTargetInfo],
) -> Result<Option<Live>, BackendError> {
    let mut texts = vec![String::new(); infos.len()];
    let (mut states, mut is_item) = (0, false);
    let (mut control, mut drawn) = (Vec::new(), Vec::new());
    let mut inner = Vec::new();
    let mut todo: Vec<(usize, i64)> = infos
        .iter()
        .map(|i| i.backend_node_id)
        .enumerate()
        .collect();
    while !todo.is_empty() {
        let mut replies = Vec::new();
        for (i, node) in todo.drain(..) {
            let node = json!({ "backendNodeId": node, "depth": -1, "pierce": true });
            let session = Some(infos[i].session_id.as_str());
            replies.push((i, cdp.start(session, "DOM.describeNode", node)?));
        }
        for (i, reply) in replies {
            let reply = match reply.wait(INPUT_TIMEOUT) {
                Err(e) if is_gone(&e) => return Ok(None),
                reply => reply?,
            };
            let read = Reading::of(&reply["node"]);
            // What the control says is read from itself. In its label or its cell, a `<select>` says
            // something else as a list box.
            let is_it = |r: &&Reading| i > 0 && r.nodes[0] == infos[0].backend_node_id;
            match read.inner.iter().find(is_it) {
                Some(control) => texts[i].push_str(&read.text.replacen(&control.text, "", 1)),
                None => texts[i].push_str(&read.text),
            }
            todo.extend(read.slotted.into_iter().map(|node| (i, node)));
            if i == 0 || infos[i].tag == "label" {
                control.extend(read.nodes);
                drawn.extend(read.drawn);
            }
            if i == 0 {
                let is = |state: &&str| attribute(&reply["node"], state) == Some("true");
                let all = [
                    "aria-expanded",
                    "aria-selected",
                    "aria-pressed",
                    "aria-checked",
                ];
                states += all.into_iter().filter(is).count();
                is_item |= matches!(attribute(&reply["node"], "role"), Some("tab" | "menuitem"));
                inner.extend(read.inner);
            }
        }
    }
    // `<a><button>Sign in</button></a>` is one control.
    let all = texts.first().map(|text| said(text)).unwrap_or_default();
    let (same, other): (Vec<_>, Vec<_>) = inner.into_iter().partition(|r| said(&r.text) == all);
    control.extend(same.into_iter().flat_map(|r| r.nodes));
    // Beside the field in a date picker there can be a small button, and in a tab one after its link.
    let main = other.iter().position(|r| r.is_link).unwrap_or(0);
    let places = |(i, r): (usize, Reading)| {
        let few = r.is_field || is_item && i == main;
        (if few { 2 } else { 3 }, r.nodes)
    };
    let inner = other.into_iter().enumerate().map(places).collect();
    Ok(Some(Live {
        texts,
        states,
        control,
        drawn,
        inner,
    }))
}

/// Whether the control shows a text of `component` in a slot. Chrome reports a click on such a
/// text as one on the component.
fn shows_text_of(
    cdp: &CdpConnection,
    session: &str,
    component: i64,
    control: &[i64],
) -> Result<bool, BackendError> {
    let node = json!({ "backendNodeId": component, "depth": 1 });
    let reply = cdp.send(Some(session), "DOM.describeNode", node, INPUT_TIMEOUT)?;
    Ok(parts(&reply["node"], "children").iter().any(|child| {
        let id = child["backendNodeId"].as_i64();
        child["nodeType"] == 3 && id.is_some_and(|id| control.contains(&id))
    }))
}

/// Scripts that draw their own tooltips take the `title` away while the mouse is there.
fn same_text(now: &str, was: &str) -> bool {
    now == was
        || now
            .lines()
            .eq(was.lines().filter(|l| !l.starts_with("title=")))
}

fn all_same(now: &[String], was: &[String]) -> bool {
    now.len() == was.len() && now.iter().zip(was).all(|(now, was)| same_text(now, was))
}

/// Whether all that was said still is. As the mouse goes down, a menu or a message can come to it,
/// and a field can take its placeholder away.
fn still_says(now: &str, was: &str) -> bool {
    let hint = was.lines().find_map(|l| l.strip_prefix("placeholder="));
    let is_hint = |l: &&str| hint.is_some() && l.split_once('=').map(|(_, said)| said) == hint;
    let mut left = now.lines();
    let mut lines = was.lines().filter(|l| !is_hint(l));
    same_text(now, was) || lines.all(|was| left.any(|now| now == was))
}

/// What a control found by name said when it was found. After it come the boxes it was found by:
/// cells of its row, its heading and its label.
pub struct Expected<'a> {
    pub boxes: &'a [NodeTargetInfo],
    pub texts: &'a [String],
}

impl Expected<'_> {
    /// Whether all of it still says the same.
    pub fn holds(&self, cdp: &CdpConnection) -> Result<bool, BackendError> {
        Ok(read_live(cdp, self.boxes)?.is_some_and(|now| all_same(&now.texts, self.texts)))
    }

    /// Clicks the control if, with the mouse there, the click goes to it and all of it still says
    /// the same.
    fn click(
        &self,
        cdp: &CdpConnection,
        session_id: &str,
        viewport_w: f32,
        viewport_h: f32,
    ) -> Result<bool, BackendError> {
        // The box behind a drawn one cannot be clicked, but its label can. Of a link that is cut
        // off with `…`, only one end is in sight.
        let Some(control) = self.boxes.first() else {
            return Ok(false);
        };
        scroll_to(cdp, control, viewport_w, viewport_h);
        let labels = self.boxes[1..].iter().filter(|b| b.tag == "label");
        let places = [(control, Place::Middle)]
            .into_iter()
            .chain(labels.map(|label| (label, Place::Middle)))
            .chain([(control, Place::Start), (control, Place::End)]);
        let mut in_front = Vec::new();
        for (at, place) in places {
            let Some(spots) = find_spot(cdp, at, place) else {
                continue;
            };
            let Some(first_spot) = spots.first() else {
                continue;
            };
            let (x, y) = in_tab(&spots);
            if x < 0.0 || y < 0.0 || x >= viewport_w || y >= viewport_h {
                continue;
            }
            dispatch_mouse(cdp, session_id, "mouseMoved", x, y)?.wait(INPUT_TIMEOUT)?;
            // What is still coming in from the side has moved on by now.
            let near = |(a, b): (&Spot, &Spot)| (a.x - b.x).hypot(a.y - b.y) < 4.0;
            let now = find_spot(cdp, at, place);
            if !now.is_some_and(|now| now.len() == spots.len() && now.iter().zip(&spots).all(near))
            {
                return Ok(false);
            }
            let Some(hit) = node_hit(start_hits(cdp, &spots)?, &spots) else {
                continue;
            };
            // Chrome takes this id away from a node that the page takes out, also if it puts it in
            // again.
            let mut id = cdp.node_id(first_spot.session, hit)?;
            // The texts are read last, because they are what a redraw changes.
            let Some(now) = read_live(cdp, self.boxes)? else {
                return Ok(false);
            };
            let states = now.states;
            let mut same = all_same(&now.texts, self.texts);
            let mut lands = now.control.contains(&hit);
            if let Some((places, nodes)) = now.inner.iter().find(|(_, nodes)| nodes.contains(&hit))
            {
                // It is no other control if it is all there is to click.
                if let Some(&first_inner) = nodes.first() {
                    in_front.push(first_inner);
                    lands = in_front.iter().filter(|n| **n == first_inner).count() == *places;
                }
            } else if !lands && shows_text_of(cdp, first_spot.session, hit, &now.control)? {
                // That took a moment, so the texts are read again.
                same = self.holds(cdp)?;
                lands = true;
            }
            if !same {
                return Ok(false);
            }
            if !lands {
                continue;
            }
            // A click on a `::before`, which can go away while the button is pressed, is one on the
            // element that has it.
            if let Some((_, element)) = now.drawn.iter().find(|(drawn, _)| *drawn == hit) {
                id = cdp.node_id(first_spot.session, *element)?;
            }

            dispatch_mouse(cdp, session_id, "mousePressed", x, y)?.wait(INPUT_TIMEOUT)?;
            let mouse_guard = MouseDownGuard::arm(cdp, session_id);

            let now = find_spot(cdp, at, place);
            let live = match now {
                Some(_) => read_live(cdp, self.boxes)?,
                None => None,
            };
            // A cell that was empty and now has a text still says all that it said.
            let same =
                now.is_none()
                    || live.as_ref().is_some_and(|live| {
                        live.texts.len() == self.texts.len()
                            && live.texts.iter().zip(self.texts).enumerate().all(
                                |(i, (now, was))| {
                                    still_says(now, was)
                                        && (i == 0 || !was.is_empty() || now.is_empty())
                                },
                            )
                    });
            // Some lists open or close as the mouse goes down, and some tabs are chosen. More than
            // that is not to be done.
            let done = live.as_ref().is_some_and(|live| live.states != states);
            // It can be out of the window or under a footer now. If it did not move, what is in front
            // of it is a list that it opened.
            let lost = match &now {
                Some(to)
                    if same
                        && !done
                        && !(to.len() == spots.len() && to.iter().zip(&spots).all(near)) =>
                {
                    let own = live.map(|live| live.control).unwrap_or_default();
                    let at = node_hit(start_hits(cdp, to)?, to);
                    !at.is_some_and(|at| at == hit || own.contains(&at))
                }
                _ => false,
            };
            // Chrome sends no click if the page took out what the mouse went down on.
            let node = json!({ "nodeId": id });
            let node = cdp.send(
                Some(first_spot.session),
                "DOM.describeNode",
                node,
                INPUT_TIMEOUT,
            );
            let taken_out = id != 0 && node.is_err_and(|e| is_gone(&e));

            let (rx, ry) = match &now {
                Some(spots) if same && !lost => in_tab(spots),
                Some(_) | None => (-1.0, -1.0),
            };
            mouse_guard.release(rx, ry)?;
            if now.is_none() || same && !done && taken_out {
                return Err(BackendError::NodeNotFound(control.key));
            }
            if !same {
                let reason = "it changed as the mouse went down, so it was not clicked";
                return refuse(control, reason);
            }
            return Ok(!lost);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::is_same;

    #[test]
    fn a_field_can_write_a_value_its_own_way_but_not_change_it() {
        for (shown, asked) in [
            ("1,234", "1234"),
            ("1.234", "1234"),
            ("1,23,456", "123456"),
            ("$1,234.00", "1234"),
            ("Rs.500", "500"),
            ("-$5.00", "-5"),
            ("-0.5", "-.5"),
            ("1.234,50", "1,234.50"),
            ("1\u{a0}234,5", "1234.50"),
            ("0.5", ".5"),
            ("15 kg", "15"),
            ("05", "5"),
            ("04/07/2026", "4/7/2026"),
            ("12/31/2026", "12312026"),
            ("09:30", "9:30"),
            ("4242 4242 4242 4242", "4242424242424242"),
            ("(555) 123-4567", "5551234567"),
            ("(555) 123-4567", "555-123-4567"),
            ("5551234567", "555-123-4567"),
            ("ABC 123", "abc-123"),
            ("12.5 EUR", "12.50 eur"),
            ("1,23,456.50", "123456.5"),
            ("0,125", "0.125"),
            ("NL91 ABNA 0417 1643 00", "NL91ABNA0417164300"),
            ("NL91ABNA0417164300", "NL91 ABNA 0417 1643 00"),
            ("12.345.678-9", "12345678-9"),
            ("+1 (555) 123-4567", "+1 5551234567"),
            ("00:1A:2B:3C:4D:5E", "001A2B3C4D5E"),
        ] {
            assert!(is_same(shown, asked), "{shown} is {asked}");
        }
        for (shown, asked) in [
            ("1250", "12.50"),
            ("1.250", "12.50"),
            ("1250 EUR", "12.50 EUR"),
            ("12.50 USD", "12.50 EUR"),
            ("12.34", "1234"),
            ("125", "0.125"),
            ("5", ".5"),
            ("5", "-5"),
            ("-5", "5"),
            ("510", "5-10"),
            ("2134", "02134"),
            ("123", "1234"),
            ("20/26/1231", "2026-12-31"),
            ("31/12/2026", "12/31/2026"),
            ("", "+"),
            ("5", ""),
            ("0125", "0,125"),
            ("1234567", "1234,567"),
            ("0.250", "250"),
            ("0,012 kg", "12"),
            ("1,000", "1"),
            ("10,000", "10"),
            ("1.000", "1"),
            ("aliceexamplecom", "alice@example.com"),
            ("https://evilcom", "https://evil.com"),
        ] {
            assert!(!is_same(shown, asked), "{shown} is not {asked}");
        }
    }

    #[test]
    fn map_key_spec_handles_modifiers_and_function_key_bounds() {
        use super::map_key_spec;
        assert_eq!(map_key_spec("Control").2, 17);
        assert_eq!(map_key_spec("Alt").2, 18);
        assert_eq!(map_key_spec("Shift").2, 16);
        assert_eq!(map_key_spec("Meta").2, 91);
        assert_eq!(map_key_spec("CapsLock").2, 20);
        assert_eq!(map_key_spec("Control").3, None);
        assert_eq!(map_key_spec("F1").2, 112);
        assert_eq!(map_key_spec("F12").2, 123);
        assert_eq!(map_key_spec("F24").2, 135);
        assert_eq!(map_key_spec("F0").2, 0);
        assert_eq!(map_key_spec("F25").2, 0);
        assert_eq!(map_key_spec("UnknownKey").2, 0);
    }
}
