use crate::cdp::{CdpConnection, SessionEventState};
use crate::snapshot::NodeTargetInfo;
use backend_trait::{BackendError, PeekResult, RawNodeKey};
use base64::Engine;
use serde_json::json;
use std::io::Cursor;
use std::time::{Duration, Instant};

/// Executes a true zero-JS surgical peek on a single node:
/// 1. If the node is a deferred `<img>` blocked under `LoadingMode::Lean`, temporarily
///    allowlists ONLY that asset URL and triggers Blink's native image loader via
///    `DOM.setAttributeValue` (zero JS injected).
/// 2. Resolves the node's exact viewport bounding box (`DOM.scrollIntoViewIfNeeded` + `DOM.getBoxModel`).
/// 3. Calls `Page.captureScreenshot` with an exact `clip` rectangle for just that node.
/// 4. Downscales the cropped PNG in Rust to fit within `max_dim_px x max_dim_px`.
pub fn execute_surgical_peek(
    cdp: &CdpConnection,
    session_id: &str,
    event_state: &SessionEventState,
    key: RawNodeKey,
    info: &NodeTargetInfo,
    max_dim_px: u32,
) -> Result<PeekResult, BackendError> {
    let mut fetched_lazy_asset = false;
    let dom_sid = if info.session_id.is_empty() {
        session_id
    } else {
        info.session_id.as_str()
    };

    // 1. If this <img> was deferred under Lean mode, allowlist ONLY its URL and reload natively!
    if info.tag == "img" {
        if let Some(ref abs_src) = info.src {
            let was_deferred = {
                let mut f = event_state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                if f.deferred_image_urls.contains(abs_src) {
                    f.peek_allowlist.insert(abs_src.clone());
                    true
                } else {
                    false
                }
            };
            if was_deferred && info.backend_node_id > 0 {
                fetched_lazy_asset = true;
                let _ =
                    reload_image_natively(cdp, dom_sid, event_state, info.backend_node_id, abs_src);
                // Mark this image as no longer deferred so subsequent snapshots clear `[skipped]`
                // and repeated peeks do not re-fetch from the network.
                let mut f = event_state.fetch.lock().unwrap_or_else(|e| e.into_inner());
                f.deferred_image_urls.remove(abs_src);
            }
        }
    }

    // 2. Scroll into view and resolve live DOCUMENT-space clip rectangle (`Page.captureScreenshot`
    //    `clip` uses document coordinates, whereas `DOM.getBoxModel` returns viewport coordinates!).
    if info.backend_node_id > 0 {
        let _ = cdp.send(
            Some(dom_sid),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": info.backend_node_id }),
            Duration::from_secs(3),
        );
    }

    let (x, y, w, h) = resolve_document_clip_rect(cdp, session_id, dom_sid, info);
    let max_dim = max_dim_px.clamp(16, 1024);

    // Compute a scale factor so Chromium renders close to target resolution directly.
    let largest = w.max(h).max(1.0);
    let capture_scale = if largest > max_dim as f32 {
        (max_dim as f32 / largest).clamp(0.1, 1.0)
    } else {
        1.0
    };

    let shot = cdp.send(
        Some(session_id),
        "Page.captureScreenshot",
        json!({
            "format": "png",
            "fromSurface": true,
            "clip": {
                "x": x.max(0.0),
                "y": y.max(0.0),
                "width": w.max(1.0),
                "height": h.max(1.0),
                "scale": capture_scale
            }
        }),
        Duration::from_secs(10),
    )?;

    let b64 = shot.get("data").and_then(|v| v.as_str()).ok_or_else(|| {
        BackendError::PeekFailed("Page.captureScreenshot returned no data".into())
    })?;
    let raw_png = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| BackendError::PeekFailed(format!("invalid screenshot base64: {e}")))?;

    let (final_png, out_w, out_h) = downscale_png_if_needed(&raw_png, max_dim)?;

    Ok(PeekResult {
        target: key,
        width_px: out_w,
        height_px: out_h,
        mime_type: "image/png".to_string(),
        png_bytes: final_png,
        fetched_lazy_asset,
    })
}

fn reload_image_natively(
    cdp: &CdpConnection,
    session_id: &str,
    event_state: &SessionEventState,
    backend_node_id: i64,
    abs_src: &str,
) -> Result<(), BackendError> {
    // Ensure DOM document is pushed so `pushNodesByBackendIdsToFrontend` resolves nodeId.
    let _ = cdp.send(
        Some(session_id),
        "DOM.getDocument",
        json!({ "depth": 0 }),
        Duration::from_secs(3),
    );
    let pushed = cdp.send(
        Some(session_id),
        "DOM.pushNodesByBackendIdsToFrontend",
        json!({ "backendNodeIds": [backend_node_id] }),
        Duration::from_secs(3),
    )?;
    let node_id = pushed
        .get("nodeIds")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if node_id <= 0 {
        return Ok(());
    }

    // Clear and restore `src` via native CDP DOM attribute mutation (ZERO JS injected!).
    let _ = cdp.send(
        Some(session_id),
        "DOM.setAttributeValue",
        json!({ "nodeId": node_id, "name": "src", "value": "" }),
        Duration::from_secs(3),
    );
    let _ = cdp.send(
        Some(session_id),
        "DOM.setAttributeValue",
        json!({ "nodeId": node_id, "name": "src", "value": abs_src }),
        Duration::from_secs(3),
    );

    // Wait up to 1.5s for the image URL to finish loading.
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        let done = event_state
            .loaded_urls
            .lock()
            .map(|s| s.contains(abs_src))
            .unwrap_or(false);
        if done {
            // Brief frame settle so image decodes before capture.
            std::thread::sleep(Duration::from_millis(40));
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

fn resolve_document_clip_rect(
    cdp: &CdpConnection,
    main_session_id: &str,
    dom_session_id: &str,
    info: &NodeTargetInfo,
) -> (f32, f32, f32, f32) {
    let (scroll_x, scroll_y) = cdp
        .send(
            Some(main_session_id),
            "Page.getLayoutMetrics",
            json!({}),
            Duration::from_secs(3),
        )
        .ok()
        .map(|m| {
            let vp = m
                .get("cssVisualViewport")
                .or_else(|| m.get("cssLayoutViewport"))
                .or_else(|| m.get("layoutViewport"));
            let sx = vp
                .and_then(|v| v.get("pageX"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as f32;
            let sy = vp
                .and_then(|v| v.get("pageY"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as f32;
            (sx.max(0.0), sy.max(0.0))
        })
        .unwrap_or((0.0, 0.0));

    let is_oopif = dom_session_id != main_session_id;
    if info.backend_node_id > 0 {
        if let Ok(model) = cdp.send(
            Some(dom_session_id),
            "DOM.getBoxModel",
            json!({ "backendNodeId": info.backend_node_id }),
            Duration::from_secs(3),
        ) {
            if let Some(quad) = model
                .get("model")
                .and_then(|m| m.get("border").or_else(|| m.get("content")))
                .and_then(|q| q.as_array())
            {
                if quad.len() >= 8 {
                    let xs = [
                        quad[0].as_f64().unwrap_or(0.0) as f32,
                        quad[2].as_f64().unwrap_or(0.0) as f32,
                        quad[4].as_f64().unwrap_or(0.0) as f32,
                        quad[6].as_f64().unwrap_or(0.0) as f32,
                    ];
                    let ys = [
                        quad[1].as_f64().unwrap_or(0.0) as f32,
                        quad[3].as_f64().unwrap_or(0.0) as f32,
                        quad[5].as_f64().unwrap_or(0.0) as f32,
                        quad[7].as_f64().unwrap_or(0.0) as f32,
                    ];
                    let mut min_x = xs.into_iter().fold(f32::INFINITY, f32::min);
                    let mut max_x = xs.into_iter().fold(f32::NEG_INFINITY, f32::max);
                    let mut min_y = ys.into_iter().fold(f32::INFINITY, f32::min);
                    let mut max_y = ys.into_iter().fold(f32::NEG_INFINITY, f32::max);
                    if is_oopif {
                        min_x += info.frame_offset_x;
                        max_x += info.frame_offset_x;
                        min_y += info.frame_offset_y;
                        max_y += info.frame_offset_y;
                    }
                    let w = (max_x - min_x).max(1.0);
                    let h = (max_y - min_y).max(1.0);
                    if min_x.is_finite() && min_y.is_finite() && w > 1.0 && h > 1.0 {
                        return (
                            (min_x + scroll_x).max(0.0),
                            (min_y + scroll_y).max(0.0),
                            w,
                            h,
                        );
                    }
                }
            }
        }
    }
    (
        (info.rect_vp.x + scroll_x).max(0.0),
        (info.rect_vp.y + scroll_y).max(0.0),
        info.rect_vp.w.max(16.0),
        info.rect_vp.h.max(16.0),
    )
}

fn downscale_png_if_needed(
    raw_png: &[u8],
    max_dim: u32,
) -> Result<(Vec<u8>, u32, u32), BackendError> {
    let mut decoder = png::Decoder::new(Cursor::new(raw_png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| BackendError::PeekFailed(format!("PNG decode error: {e}")))?;
    let info = reader.info();
    let src_w = info.width;
    let src_h = info.height;
    let color_type = info.color_type;

    if src_w <= max_dim && src_h <= max_dim {
        return Ok((raw_png.to_vec(), src_w, src_h));
    }

    let mut buf = vec![
        0u8;
        reader
            .output_buffer_size()
            .unwrap_or((src_w * src_h * 4) as usize)
    ];
    let frame_info = reader
        .next_frame(&mut buf)
        .map_err(|e| BackendError::PeekFailed(format!("PNG frame read error: {e}")))?;
    let bytes = &buf[..frame_info.buffer_size()];
    let bpp = match color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Grayscale => 1usize,
        _ => return Ok((raw_png.to_vec(), src_w, src_h)),
    };

    let scale = (max_dim as f32 / src_w.max(src_h).max(1) as f32).min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).clamp(1, max_dim);
    let dst_h = ((src_h as f32 * scale).round() as u32).clamp(1, max_dim);

    let mut rgba = vec![0u8; (dst_w * dst_h * 4) as usize];
    for dy in 0..dst_h {
        let sy = ((dy as u64 * src_h as u64) / dst_h as u64).min((src_h - 1) as u64) as usize;
        for dx in 0..dst_w {
            let sx = ((dx as u64 * src_w as u64) / dst_w as u64).min((src_w - 1) as u64) as usize;
            let src_off = (sy * src_w as usize + sx) * bpp;
            let dst_off = (dy as usize * dst_w as usize + dx as usize) * 4;
            let (r, g, b, a) = match bpp {
                4 => (
                    bytes[src_off],
                    bytes[src_off + 1],
                    bytes[src_off + 2],
                    bytes[src_off + 3],
                ),
                3 => (bytes[src_off], bytes[src_off + 1], bytes[src_off + 2], 255),
                2 => (
                    bytes[src_off],
                    bytes[src_off],
                    bytes[src_off],
                    bytes[src_off + 1],
                ),
                1 => (bytes[src_off], bytes[src_off], bytes[src_off], 255),
                _ => (0, 0, 0, 255),
            };
            rgba[dst_off] = r;
            rgba[dst_off + 1] = g;
            rgba[dst_off + 2] = b;
            rgba[dst_off + 3] = a;
        }
    }

    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, dst_w, dst_h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc
            .write_header()
            .map_err(|e| BackendError::PeekFailed(format!("PNG encode header error: {e}")))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| BackendError::PeekFailed(format!("PNG encode data error: {e}")))?;
    }
    Ok((out, dst_w, dst_h))
}
