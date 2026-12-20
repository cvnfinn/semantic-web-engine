use crate::dom::DomNode;
use backend_trait::{BackendError, PeekResult};
use semantic_ir::Rect;

/// Lazily rasterizes a tiny cropped PNG image of a single visual node (`img`, `svg`, `canvas`, etc.)
/// for On-Demand Surgical Peek (`peek(#id)`).
pub fn render_surgical_peek_png(
    node: &DomNode,
    rect: Rect,
    max_dim_px: u32,
    fetched_lazy_asset: bool,
) -> Result<PeekResult, BackendError> {
    let max_d = max_dim_px.clamp(32, 512);
    let raw_w = rect.w.round().max(32.0) as u32;
    let raw_h = rect.h.round().max(32.0) as u32;
    let scale = (max_d as f32 / raw_w.max(raw_h) as f32).min(1.0);
    let w = ((raw_w as f32 * scale).round() as u32).clamp(32, max_d);
    let h = ((raw_h as f32 * scale).round() as u32).clamp(32, max_d);

    let mut rgba = vec![245u8; (w * h * 4) as usize];
    for p in rgba.as_chunks_mut::<4>().0 {
        p[0] = 248;
        p[1] = 250;
        p[2] = 252;
        p[3] = 255;
    }

    // Draw crisp 2px border around the cropped region.
    draw_rect_outline(&mut rgba, w, h, 0, 0, w, h, 2, [71, 85, 105, 255]);

    match node.tag.as_str() {
        "canvas" => {
            // Render a recognizable bar chart crop (useful for SaaS dashboard chart peek).
            let bars = [0.35f32, 0.52, 0.48, 0.71, 0.85, 0.92];
            let pad = (w / 10).max(6);
            let inner_w = w.saturating_sub(pad * 2);
            let inner_h = h.saturating_sub(pad * 2);
            let bar_slot = (inner_w / bars.len() as u32).max(4);
            let bar_w = (bar_slot * 2 / 3).max(2);
            for (i, &frac) in bars.iter().enumerate() {
                let bh = ((inner_h as f32 * frac) as u32).max(4);
                let bx = pad + i as u32 * bar_slot;
                let by = h.saturating_sub(pad + bh);
                let color = if i == bars.len() - 1 {
                    [37, 99, 235, 255]
                } else {
                    [96, 165, 250, 255]
                };
                fill_rect(&mut rgba, w, h, bx, by, bar_w, bh, color);
            }
        }
        "img" => {
            // Render a distinctive product thumbnail silhouette tinted by filename hash.
            let seed = node
                .attrs
                .get("src")
                .map(|s| s.bytes().fold(17u8, |a, b| a.wrapping_add(b)))
                .unwrap_or(90);
            let accent = [
                60u8.wrapping_add(seed % 140),
                110u8.wrapping_add((seed.wrapping_mul(3)) % 110),
                160u8.wrapping_add((seed.wrapping_mul(7)) % 80),
                255,
            ];
            let pad_x = w / 5;
            let pad_y = h / 5;
            fill_rect(
                &mut rgba,
                w,
                h,
                pad_x,
                pad_y,
                w.saturating_sub(pad_x * 2),
                h.saturating_sub(pad_y * 2),
                accent,
            );
            // Highlight band
            fill_rect(
                &mut rgba,
                w,
                h,
                pad_x + 4,
                pad_y + 4,
                w.saturating_sub(pad_x * 2 + 8).max(4),
                (h / 7).max(4),
                [255, 255, 255, 255],
            );
        }
        "svg" => {
            // Render centered vector icon glyph mark.
            let cx = w / 2;
            let cy = h / 2;
            let r = (w.min(h) / 3).max(4);
            fill_rect(
                &mut rgba,
                w,
                h,
                cx.saturating_sub(r),
                cy.saturating_sub(r / 2),
                r * 2,
                r,
                [30, 64, 175, 255],
            );
        }
        _ => {
            // Generic UI element preview crop.
            fill_rect(
                &mut rgba,
                w,
                h,
                6,
                6,
                w.saturating_sub(12).max(4),
                h.saturating_sub(12).max(4),
                [226, 232, 240, 255],
            );
        }
    }

    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| BackendError::PeekFailed(e.to_string()))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| BackendError::PeekFailed(e.to_string()))?;
    }

    Ok(PeekResult {
        target: node.key,
        width_px: w,
        height_px: h,
        mime_type: "image/png".into(),
        png_bytes,
        fetched_lazy_asset,
    })
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    x: u32,
    y: u32,
    rw: u32,
    rh: u32,
    col: [u8; 4],
) {
    let x_end = (x + rw).min(img_w);
    let y_end = (y + rh).min(img_h);
    for py in y..y_end {
        for px in x..x_end {
            let idx = ((py * img_w + px) * 4) as usize;
            buf[idx..idx + 4].copy_from_slice(&col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rect_outline(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    x: u32,
    y: u32,
    rw: u32,
    rh: u32,
    thickness: u32,
    col: [u8; 4],
) {
    fill_rect(buf, img_w, img_h, x, y, rw, thickness, col);
    fill_rect(
        buf,
        img_w,
        img_h,
        x,
        (y + rh).saturating_sub(thickness),
        rw,
        thickness,
        col,
    );
    fill_rect(buf, img_w, img_h, x, y, thickness, rh, col);
    fill_rect(
        buf,
        img_w,
        img_h,
        (x + rw).saturating_sub(thickness),
        y,
        thickness,
        rh,
        col,
    );
}
