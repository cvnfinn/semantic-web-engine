use crate::cdp::CdpConnection;
use crate::snapshot::NodeTargetInfo;
use backend_trait::{BackendError, RawNodeKey};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const INPUT_TIMEOUT: Duration = Duration::from_secs(5);
static LAST_SELECT_TS_SECS: AtomicU64 = AtomicU64::new(0);

fn next_select_typeahead_timestamp() -> f64 {
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);
    let mut prev = LAST_SELECT_TS_SECS.load(Ordering::SeqCst);
    loop {
        // Advance by at least +2s past any previous select so Blink's 1.0s TypeAheadFind
        // session buffer always starts fresh without sleeping or firing spurious blur events.
        let next = now_s.max(prev.saturating_add(2));
        match LAST_SELECT_TS_SECS.compare_exchange_weak(
            prev,
            next,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return next as f64,
            Err(cur) => prev = cur,
        }
    }
}

/// Resolves the live viewport center `(cx, cy)` of a target node natively via
/// `DOM.scrollIntoViewIfNeeded` + `DOM.getBoxModel`, falling back to the cached snapshot rect.
/// For cross-site OOPIF targets (`info.session_id != main_session_id`), DOM queries target the
/// child OOPIF session and add `(info.frame_offset_x, info.frame_offset_y)` to map into top-level
/// viewport coordinates.
pub fn resolve_target_center(
    cdp: &CdpConnection,
    main_session_id: &str,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let dom_sid = if info.session_id.is_empty() {
        main_session_id
    } else {
        info.session_id.as_str()
    };
    let is_oopif = dom_sid != main_session_id;
    if info.backend_node_id > 0 {
        let already_in_view = info.rect_vp.x >= 0.0
            && info.rect_vp.y >= 4.0
            && info.rect_vp.right() <= viewport_w
            && info.rect_vp.bottom() <= viewport_h - 4.0;
        if !already_in_view {
            let _ = cdp.send(
                Some(dom_sid),
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": info.backend_node_id }),
                INPUT_TIMEOUT,
            );
        }
        if let Ok(model) = cdp.send(
            Some(dom_sid),
            "DOM.getBoxModel",
            json!({ "backendNodeId": info.backend_node_id }),
            INPUT_TIMEOUT,
        ) {
            if let Some(quad) = model
                .get("model")
                .and_then(|m| m.get("border").or_else(|| m.get("content")))
                .and_then(|q| q.as_array())
            {
                if quad.len() >= 8 {
                    let xs = [
                        quad[0].as_f64().unwrap_or(0.0),
                        quad[2].as_f64().unwrap_or(0.0),
                        quad[4].as_f64().unwrap_or(0.0),
                        quad[6].as_f64().unwrap_or(0.0),
                    ];
                    let ys = [
                        quad[1].as_f64().unwrap_or(0.0),
                        quad[3].as_f64().unwrap_or(0.0),
                        quad[5].as_f64().unwrap_or(0.0),
                        quad[7].as_f64().unwrap_or(0.0),
                    ];
                    // Blink `DOM.getBoxModel` returns top-level viewport coords for same-process
                    // iframes, and child-frame viewport coords for cross-site OOPIFs.
                    let mut cx = (xs.iter().sum::<f64>() / 4.0) as f32;
                    let mut cy = (ys.iter().sum::<f64>() / 4.0) as f32;
                    if is_oopif {
                        cx += info.frame_offset_x;
                        cy += info.frame_offset_y;
                    }
                    if cx.is_finite() && cy.is_finite() && (cx > 0.0 || cy > 0.0) {
                        return (cx, cy);
                    }
                }
            }
        }
    }
    info.rect_vp.center()
}

pub fn dispatch_click_at(
    cdp: &CdpConnection,
    session_id: &str,
    x: f32,
    y: f32,
) -> Result<(), BackendError> {
    cdp.send(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseMoved",
            "x": x,
            "y": y,
            "button": "none",
            "buttons": 0
        }),
        INPUT_TIMEOUT,
    )?;
    cdp.send(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mousePressed",
            "x": x,
            "y": y,
            "button": "left",
            "buttons": 1,
            "clickCount": 1
        }),
        INPUT_TIMEOUT,
    )?;
    cdp.send(
        Some(session_id),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseReleased",
            "x": x,
            "y": y,
            "button": "left",
            "buttons": 0,
            "clickCount": 1
        }),
        INPUT_TIMEOUT,
    )?;
    Ok(())
}

pub fn dispatch_click_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), BackendError> {
    let (cx, cy) = resolve_target_center(cdp, session_id, info, viewport_w, viewport_h);
    dispatch_click_at(cdp, session_id, cx, cy)
}

pub fn dispatch_focus_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), BackendError> {
    let dom_sid = if info.session_id.is_empty() {
        session_id
    } else {
        info.session_id.as_str()
    };
    if info.backend_node_id > 0 {
        let already_in_view = info.rect_vp.x >= 0.0
            && info.rect_vp.y >= 4.0
            && info.rect_vp.right() <= viewport_w
            && info.rect_vp.bottom() <= viewport_h - 4.0;
        if !already_in_view {
            let _ = cdp.send(
                Some(dom_sid),
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": info.backend_node_id }),
                INPUT_TIMEOUT,
            );
        }
        if cdp
            .send(
                Some(dom_sid),
                "DOM.focus",
                json!({ "backendNodeId": info.backend_node_id }),
                INPUT_TIMEOUT,
            )
            .is_ok()
        {
            return Ok(());
        }
    }
    dispatch_click_target(cdp, session_id, info, viewport_w, viewport_h)
}

/// Fills an `<input>`, `<textarea>`, or contenteditable element natively with ZERO JS:
/// Focuses the control, clears any existing text via Blink's native `"selectAll"` editing
/// command + `Backspace`, then calls `Input.insertText` so React/Vue/HTML `input` events fire.
pub fn dispatch_fill_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    value: &str,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), BackendError> {
    dispatch_focus_target(cdp, session_id, info, viewport_w, viewport_h)?;
    // Click inside too so custom inputs / focus listeners activate reliably.
    let (cx, cy) = resolve_target_center(cdp, session_id, info, viewport_w, viewport_h);
    let _ = dispatch_click_at(cdp, session_id, cx, cy);

    // Select all using CDP's native `commands: ["selectAll"]` (works identically on macOS & Linux).
    cdp.send(
        Some(session_id),
        "Input.dispatchKeyEvent",
        json!({
            "type": "rawKeyDown",
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65,
            "commands": ["selectAll"]
        }),
        INPUT_TIMEOUT,
    )?;
    cdp.send(
        Some(session_id),
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65
        }),
        INPUT_TIMEOUT,
    )?;
    dispatch_key_press(cdp, session_id, "Backspace")?;

    if !value.is_empty() {
        cdp.send(
            Some(session_id),
            "Input.insertText",
            json!({ "text": value }),
            INPUT_TIMEOUT,
        )?;
    }
    Ok(())
}

/// Selects an option inside a native `<select>` via trusted CDP keyboard navigation (ZERO JS!).
/// Matches option by exact text, exact value, or case-insensitive substring.
pub fn dispatch_select_target(
    cdp: &CdpConnection,
    session_id: &str,
    key: RawNodeKey,
    info: &NodeTargetInfo,
    desired: &str,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), BackendError> {
    if info.select_options.is_empty() {
        return Err(BackendError::InvalidAction {
            key,
            reason: "target has no <option> entries".into(),
        });
    }
    let desired_lc = desired.trim().to_ascii_lowercase();
    let target_idx = info
        .select_options
        .iter()
        .position(|o| {
            !o.disabled
                && (o.text.trim().eq_ignore_ascii_case(&desired_lc)
                    || o.value
                        .as_deref()
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case(&desired_lc)))
        })
        .or_else(|| {
            info.select_options.iter().position(|o| {
                !o.disabled
                    && (o.text.to_ascii_lowercase().contains(&desired_lc)
                        || o.value
                            .as_deref()
                            .is_some_and(|v| v.to_ascii_lowercase().contains(&desired_lc)))
            })
        })
        .ok_or_else(|| BackendError::InvalidAction {
            key,
            reason: format!("enabled option `{desired}` not found in select"),
        })?;

    let current_idx = info.selected_option_index.unwrap_or(0);
    if target_idx == current_idx {
        return Ok(());
    }

    dispatch_focus_target(cdp, session_id, info, viewport_w, viewport_h)?;

    // On macOS Chromium headless, native `<select>` popups (`ExternalPopupMenu`) do not consume
    // renderer CDP Arrow keys, whereas Blink's native `HTMLSelectElement::TypeAheadFind` handles
    // `keyDown`/`char` events directly on the focused closed `<select>` and dispatches trusted
    // `input` + `change` events with zero JS injected!
    // On Linux/Windows Chromium, direct ArrowDown/ArrowUp on a focused closed `<select>` updates
    // `selectedIndex` directly without opening an OS popup (skipping any disabled `<option>`).
    if cfg!(target_os = "macos") {
        let ts = next_select_typeahead_timestamp();
        let prefix = shortest_unique_prefix(&info.select_options, target_idx);
        for (ci, ch) in prefix.chars().enumerate() {
            let s = ch.to_string();
            let vk = ch.to_ascii_uppercase() as u32;
            let char_ts = ts + (ci as f64) * 0.01;
            cdp.send(
                Some(session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "key": s,
                    "text": s,
                    "unmodifiedText": s,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                    "timestamp": char_ts
                }),
                INPUT_TIMEOUT,
            )?;
            cdp.send(
                Some(session_id),
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": s,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                    "timestamp": char_ts + 0.005
                }),
                INPUT_TIMEOUT,
            )?;
        }
    } else if target_idx > current_idx {
        let steps = info.select_options[(current_idx + 1)..=target_idx]
            .iter()
            .filter(|o| !o.disabled)
            .count();
        for _ in 0..steps {
            dispatch_key_press(cdp, session_id, "ArrowDown")?;
        }
    } else {
        let steps = info.select_options[target_idx..current_idx]
            .iter()
            .filter(|o| !o.disabled)
            .count();
        for _ in 0..steps {
            dispatch_key_press(cdp, session_id, "ArrowUp")?;
        }
    }
    Ok(())
}

fn shortest_unique_prefix(
    options: &[crate::snapshot::SelectOptionInfo],
    target_idx: usize,
) -> String {
    let target = options[target_idx].text.trim();
    let target_chars: Vec<char> = target.chars().collect();
    let target_lc: Vec<char> = target.to_ascii_lowercase().chars().collect();
    let others_lc: Vec<Vec<char>> = options
        .iter()
        .enumerate()
        .filter(|(i, o)| *i != target_idx && !o.disabled)
        .map(|(_, o)| o.text.trim().to_ascii_lowercase().chars().collect())
        .collect();

    for len in 1..=target_chars.len().min(32) {
        let pref = &target_lc[..len];
        let unique = others_lc.iter().all(|o| o.len() < len || &o[..len] != pref);
        if unique {
            return target_chars[..len].iter().collect();
        }
    }
    target_chars.iter().take(32).collect()
}

pub fn dispatch_check_target(
    cdp: &CdpConnection,
    session_id: &str,
    info: &NodeTargetInfo,
    desired: bool,
    viewport_w: f32,
    viewport_h: f32,
) -> Result<(), BackendError> {
    if info.checked == Some(desired) {
        return Ok(());
    }
    dispatch_click_target(cdp, session_id, info, viewport_w, viewport_h)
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
        Some(info) => resolve_target_center(cdp, session_id, info, viewport_w, viewport_h),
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
        "ArrowUp" | "Up" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "ArrowDown" | "Down" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "ArrowLeft" | "Left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "ArrowRight" | "Right" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        "Home" => ("Home".into(), "Home".into(), 36, None),
        "End" => ("End".into(), "End".into(), 35, None),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, None),
        "PageDown" => ("PageDown".into(), "PageDown".into(), 34, None),
        "Space" | " " => (" ".into(), "Space".into(), 32, Some(" ".into())),
        other => {
            let mut chars = other.chars();
            let first = chars.next();
            let is_single_printable =
                first.is_some_and(|c| !c.is_control()) && chars.next().is_none();
            let vk = first.map(|c| c.to_ascii_uppercase() as u32).unwrap_or(0);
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
