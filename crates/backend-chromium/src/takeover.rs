use crate::cdp::{now_ms, CdpConnection, SessionEventState};
use crate::input::map_key_spec;
use backend_trait::{BackendError, RawNodeKey, TakeoverBridge, TakeoverFrame, TakeoverInputEvent};
use serde_json::json;
use std::sync::{atomic::Ordering, Arc};
use std::time::Duration;
use tokio::sync::broadcast;

const MAX_TAKEOVER_INSERT_TEXT_BYTES: usize = 64 * 1024;
const MAX_TAKEOVER_COORD: f32 = 100_000.0;

/// Thread-safe live takeover handle forwarding human mouse/keyboard/scroll/navigation input
/// directly into a single Chromium tab over CDP while streaming `Page.screencastFrame` frames.
pub struct ChromiumTakeoverBridge {
    cdp: Arc<CdpConnection>,
    session_id: String,
    event_state: Arc<SessionEventState>,
}

impl ChromiumTakeoverBridge {
    pub fn new(
        cdp: Arc<CdpConnection>,
        session_id: String,
        event_state: Arc<SessionEventState>,
    ) -> Self {
        Self {
            cdp,
            session_id,
            event_state,
        }
    }

    /// Captures one immediate JPEG frame so a newly connected human takeover viewer sees the
    /// current tab immediately even before Chrome emits a compositor-driven screencast frame.
    pub fn prime_initial_frame(&self) {
        let (vw, vh) = self.viewport_size();
        if let Ok(res) = self.cdp.send(
            Some(&self.session_id),
            "Page.captureScreenshot",
            json!({
                "format": "jpeg",
                "quality": 75,
                "fromSurface": true
            }),
            Duration::from_secs(5),
        ) {
            if let Some(data) = res.get("data").and_then(|v| v.as_str()) {
                if !data.is_empty() {
                    let frame = TakeoverFrame {
                        data_base64: data.to_string(),
                        mime_type: "image/jpeg".to_string(),
                        width_px: vw,
                        height_px: vh,
                        timestamp_ms: now_ms(),
                    };
                    if let Ok(mut latest) = self.event_state.latest_frame.lock() {
                        *latest = Some(frame.clone());
                    }
                    let _ = self.event_state.screencast_tx.send(frame);
                }
            }
        }
    }
}

impl TakeoverBridge for ChromiumTakeoverBridge {
    fn subscribe_frames(&self) -> broadcast::Receiver<TakeoverFrame> {
        self.event_state.screencast_tx.subscribe()
    }

    fn latest_frame(&self) -> Option<TakeoverFrame> {
        self.event_state
            .latest_frame
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn viewport_size(&self) -> (u32, u32) {
        *self
            .event_state
            .viewport
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn acquire_screencast_viewer(&self) {
        let prev = self
            .event_state
            .screencast_viewers
            .fetch_add(1, Ordering::SeqCst);
        if prev == 0 && self.event_state.takeover_active.load(Ordering::SeqCst) {
            let (vw, vh) = self.viewport_size();
            let _ = self.cdp.send_fire_and_forget(
                Some(&self.session_id),
                "Page.startScreencast",
                json!({
                    "format": "jpeg",
                    "quality": 75,
                    "maxWidth": vw,
                    "maxHeight": vh,
                    "everyNthFrame": 1
                }),
            );
            self.prime_initial_frame();
        }
    }

    fn release_screencast_viewer(&self) {
        let mut cur = self.event_state.screencast_viewers.load(Ordering::SeqCst);
        let prev = loop {
            if cur == 0 {
                break 0;
            }
            match self.event_state.screencast_viewers.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(old) => break old,
                Err(next) => cur = next,
            }
        };
        if prev == 1 {
            let _ = self.cdp.send_fire_and_forget(
                Some(&self.session_id),
                "Page.stopScreencast",
                json!({}),
            );
        }
    }

    fn send_input(&self, event: TakeoverInputEvent) -> Result<(), BackendError> {
        if !self.event_state.takeover_active.load(Ordering::SeqCst) {
            return Err(BackendError::Unavailable(
                "takeover session is no longer active".into(),
            ));
        }
        match event {
            TakeoverInputEvent::MouseMove { x, y } => {
                if !x.is_finite() || !y.is_finite() {
                    return Ok(());
                }
                let x = x.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let y = y.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseMoved",
                        "x": x,
                        "y": y,
                        "button": "none",
                        "buttons": 0
                    }),
                )
            }
            TakeoverInputEvent::MouseDown {
                x,
                y,
                button,
                click_count,
            } => {
                if !x.is_finite() || !y.is_finite() {
                    return Ok(());
                }
                let x = x.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let y = y.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let btn = normalize_mouse_button(&button);
                let buttons_mask = mouse_button_mask(btn);
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mousePressed",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "buttons": buttons_mask,
                        "clickCount": click_count.clamp(1, 5)
                    }),
                )
            }
            TakeoverInputEvent::MouseUp {
                x,
                y,
                button,
                click_count,
            } => {
                if !x.is_finite() || !y.is_finite() {
                    return Ok(());
                }
                let x = x.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let y = y.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let btn = normalize_mouse_button(&button);
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseReleased",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "buttons": 0,
                        "clickCount": click_count.clamp(1, 5)
                    }),
                )
            }
            TakeoverInputEvent::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                if !x.is_finite() || !y.is_finite() || !delta_x.is_finite() || !delta_y.is_finite()
                {
                    return Ok(());
                }
                let x = x.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let y = y.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let delta_x = delta_x.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                let delta_y = delta_y.clamp(-MAX_TAKEOVER_COORD, MAX_TAKEOVER_COORD);
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": "mouseWheel",
                        "x": x,
                        "y": y,
                        "deltaX": delta_x,
                        "deltaY": delta_y
                    }),
                )
            }
            TakeoverInputEvent::KeyDown {
                key,
                code,
                text,
                modifiers,
            } => {
                let modifiers = modifiers & 0x0f;
                let (dom_key, def_code, vk, def_text) = map_key_spec(&key);
                let final_code = code.unwrap_or(def_code);
                // CDP modifiers: Alt=1, Ctrl=2, Meta=4, Shift=8. Shift (8) MUST still produce
                // printable characters (uppercase letters, `@`, `!`, `$`, etc.) when `text` is None!
                let non_shift_mods = modifiers & 0b0111;
                let final_text = text.or_else(|| {
                    if non_shift_mods == 0 {
                        def_text.or_else(|| {
                            if key.chars().count() == 1 {
                                Some(key.clone())
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    }
                });
                let mut payload = json!({
                    "type": if final_text.is_some() { "keyDown" } else { "rawKeyDown" },
                    "key": dom_key,
                    "code": final_code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                    "modifiers": modifiers
                });
                if let Some(t) = final_text {
                    payload["text"] = json!(t);
                    payload["unmodifiedText"] = json!(t);
                }
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchKeyEvent",
                    payload,
                )
            }
            TakeoverInputEvent::KeyUp {
                key,
                code,
                modifiers,
            } => {
                let modifiers = modifiers & 0x0f;
                let (dom_key, def_code, vk, _) = map_key_spec(&key);
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyUp",
                        "key": dom_key,
                        "code": code.unwrap_or(def_code),
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers
                    }),
                )
            }
            TakeoverInputEvent::InsertText { text } => {
                if text.len() > MAX_TAKEOVER_INSERT_TEXT_BYTES {
                    return Err(BackendError::InvalidAction {
                        key: RawNodeKey(0),
                        reason: format!(
                            "takeover insert_text exceeds {MAX_TAKEOVER_INSERT_TEXT_BYTES} bytes"
                        ),
                    });
                }
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Input.insertText",
                    json!({ "text": text }),
                )
            }
            TakeoverInputEvent::Navigate { url } => {
                let parsed = url::Url::parse(&url).map_err(|_| BackendError::NavigationFailed {
                    url: url.clone(),
                    reason: "invalid takeover navigation URL".into(),
                })?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(BackendError::NavigationFailed {
                        url,
                        reason: "only http/https URLs permitted during takeover".into(),
                    });
                }
                self.cdp.send_fire_and_forget(
                    Some(&self.session_id),
                    "Page.navigate",
                    json!({ "url": parsed.as_str() }),
                )
            }
            TakeoverInputEvent::GoBack => {
                if let Ok(hist) = self.cdp.send(
                    Some(&self.session_id),
                    "Page.getNavigationHistory",
                    json!({}),
                    Duration::from_secs(3),
                ) {
                    let cur = hist
                        .get("currentIndex")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as usize;
                    if cur > 0 {
                        if let Some(entry_id) = hist
                            .get("entries")
                            .and_then(|e| e.as_array())
                            .and_then(|a| a.get(cur - 1))
                            .and_then(|e| e.get("id"))
                            .and_then(|v| v.as_i64())
                        {
                            let _ = self.cdp.send_fire_and_forget(
                                Some(&self.session_id),
                                "Page.navigateToHistoryEntry",
                                json!({ "entryId": entry_id }),
                            );
                        }
                    }
                }
                Ok(())
            }
            TakeoverInputEvent::Reload => {
                self.cdp
                    .send_fire_and_forget(Some(&self.session_id), "Page.reload", json!({}))
            }
        }
    }
}

fn normalize_mouse_button(b: &str) -> &'static str {
    match b {
        "right" => "right",
        "middle" => "middle",
        _ => "left",
    }
}

fn mouse_button_mask(btn: &str) -> u32 {
    match btn {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    }
}
