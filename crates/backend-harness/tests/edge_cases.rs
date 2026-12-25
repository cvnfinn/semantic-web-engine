use action_policy::{execute_batch, ActionOp, BatchHalt, RiskCategory, SafetyPolicy};
use backend_harness::HarnessBackend;
use backend_trait::{EngineBackend, EngineCommand};
use diff_engine::{compute_semantic_diff, DiffConfig, SettleDiffEngine};
use extractor::SemanticExtractor;
use semantic_ir::{InputKind, SemanticRole};
use shorthand::{CompactGridEncoder, ShorthandEncoder};

#[test]
fn empty_whitespace_and_malformed_html_never_panic() {
    let mut backend = HarnessBackend::default();
    let mut extractor = SemanticExtractor::default();
    let encoder = CompactGridEncoder::default();

    for (label, html) in [
        ("empty", ""),
        ("whitespace", "   \n\t   "),
        (
            "malformed",
            "<div><section><button>Unclosed<input type=text placeholder='Hi'",
        ),
    ] {
        backend
            .load_html("https://edge.example/test", html)
            .unwrap();
        let raw = backend.layout_frame().unwrap();
        let frame = extractor.extract(&raw, 10);
        let text = encoder.encode_frame(&frame);
        assert!(
            text.starts_with("@page "),
            "case `{label}` produced invalid header: {text}"
        );
    }
}

#[test]
fn deeply_nested_wrappers_collapse_cleanly_and_huge_unicode_text_truncates_safely() {
    // 120 nested divs wrapping a single button + a 20KB multi-byte Unicode paragraph!
    let mut html = String::from("<!DOCTYPE html><html><body><main>");
    for _ in 0..120 {
        html.push_str("<div class='w'>");
    }
    html.push_str("<button id='deep-btn'>Deep Action</button>");
    for _ in 0..120 {
        html.push_str("</div>");
    }
    let big_emoji_text = "🚀日本語テスト—".repeat(1200);
    html.push_str(&format!("<p>{big_emoji_text}</p></main></body></html>"));

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://edge.example/deep", &html)
        .unwrap();
    let raw = backend.layout_frame().unwrap();
    let mut extractor = SemanticExtractor::default();
    let frame = extractor.extract(&raw, 1);
    let encoder = CompactGridEncoder::default();
    let text = encoder.encode_frame(&frame);

    assert!(text.contains("Deep Action"));
    // Shorthand must stay tiny despite 20KB+ text node!
    assert!(
        text.len() < 1024,
        "expected bounded shorthand output, got {} bytes",
        text.len()
    );
    assert!(text.contains('…'));
}

#[test]
fn wrapping_label_does_not_emit_duplicate_checkbox_text() {
    let html = r#"<!DOCTYPE html><html><body><main>
      <label><input id="cb1" type="checkbox"> Nonstop only</label>
    </main></body></html>"#;

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://edge.example/labels", html)
        .unwrap();
    let raw = backend.layout_frame().unwrap();
    let mut extractor = SemanticExtractor::default();
    let frame = extractor.extract(&raw, 1);
    let text = CompactGridEncoder::default().encode_frame(&frame);

    let occurrences = text.matches("Nonstop only").count();
    assert_eq!(
        occurrences, 1,
        "wrapping <label> must not emit duplicate text:\n{text}"
    );
    assert!(frame
        .nodes
        .iter()
        .any(|n| n.role == SemanticRole::Input(InputKind::Checkbox) && n.label == "Nonstop only"));
}

#[test]
fn empty_batch_disabled_readonly_unknown_handle_and_login_approval_edge_cases() {
    let html = r#"<!DOCTYPE html><html><body><main>
      <form aria-label="Auth">
        <input id="pw" type="password" placeholder="Password">
        <input id="ro" type="text" value="fixed" readonly>
        <button id="dis" type="button" disabled>Disabled Action</button>
        <button id="login-btn" type="submit">Sign In</button>
      </form>
    </main></body></html>"#;

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://auth.example/login", html)
        .unwrap();
    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy {
        require_approval_for_logins: true,
        blocked_domains: vec!["evil.example".into()],
        ..Default::default()
    };

    let raw = backend.layout_frame().unwrap();
    let frame = extractor.extract(&raw, 10);
    diff_engine.commit_action_frame(frame.clone(), 0, None);

    // 1. Empty batch succeeds cleanly with 0/0
    let empty_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[],
        None,
        20,
    )
    .unwrap();
    assert_eq!(empty_res.completed, 0);
    assert_eq!(empty_res.total, 0);
    assert!(empty_res.halt.is_none());

    // 2. Non-existent handle halts with TargetNotFound
    let miss_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Click { id: 9999 }],
        None,
        30,
    )
    .unwrap();
    assert_eq!(miss_res.halt, Some(BatchHalt::TargetNotFound { id: 9999 }));

    // 3. Disabled button halts with TargetDisabled
    let dis_id = frame
        .nodes
        .iter()
        .find(|n| n.label == "Disabled Action")
        .unwrap()
        .handle
        .unwrap();
    let dis_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Click { id: dis_id }],
        None,
        40,
    )
    .unwrap();
    assert_eq!(dis_res.halt, Some(BatchHalt::TargetDisabled { id: dis_id }));

    // 4. Readonly input halts with TargetDisabled on Fill
    let ro_id = frame
        .nodes
        .iter()
        .find(|n| n.value.as_deref() == Some("fixed"))
        .unwrap()
        .handle
        .unwrap();
    let ro_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Fill {
            id: ro_id,
            value: "hacked".into(),
        }],
        None,
        50,
    )
    .unwrap();
    assert_eq!(ro_res.halt, Some(BatchHalt::TargetDisabled { id: ro_id }));

    // 5. Password fill triggers Authentication ApprovalRequired
    let pw_id = frame
        .nodes
        .iter()
        .find(|n| n.role == SemanticRole::Input(InputKind::Password))
        .unwrap()
        .handle
        .unwrap();
    let pw_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Fill {
            id: pw_id,
            value: "hunter2".into(),
        }],
        None,
        60,
    )
    .unwrap();
    assert!(matches!(
        pw_res.halt,
        Some(BatchHalt::ApprovalRequired { ref pending }) if pending.category == RiskCategory::Authentication
    ));

    // 6. Blocked domain Navigate halts with PolicyDenied
    let nav_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Navigate {
            url: "https://phish.evil.example/steal".into(),
        }],
        None,
        70,
    )
    .unwrap();
    assert!(matches!(nav_res.halt, Some(BatchHalt::PolicyDenied { .. })));
}

#[test]
fn scroll_reveals_offscreen_footer_and_produces_clean_scroll_diff() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://shop-checkout").unwrap();
    let mut extractor = SemanticExtractor::default();
    let encoder = CompactGridEncoder::default();

    let r1 = backend.layout_frame().unwrap();
    let f1 = extractor.extract(&r1, 1);
    assert!(!encoder.encode_frame(&f1).contains("Customer Care"));
    assert!(f1.offscreen.below.iter().any(|s| s.contains("footer")));

    backend
        .execute(EngineCommand::Scroll {
            target: None,
            dx_px: 0.0,
            dy_px: 1200.0,
        })
        .unwrap();
    let r2 = backend.layout_frame().unwrap();
    let f2 = extractor.extract(&r2, 2);
    let text2 = encoder.encode_frame(&f2);
    assert!(text2.contains("Customer Care"));
    assert!(f2.offscreen.above_count > 0);

    let diff = compute_semantic_diff(&f1, &f2, 5, None, &DiffConfig::default());
    let diff_text = encoder.encode_diff(&diff);
    assert!(diff_text.contains("[scroll:"));
}

#[test]
fn advanced_css_camouflage_negative_zindex_and_nested_opacity_hygiene() {
    let html = r#"<!DOCTYPE html><html><body style="margin:0;background:#ffffff;">
      <main style="width:1000px;padding:20px;background:#ffffff;">
        <div style="font-size:0">INJECT_FONT_ZERO</div>
        <div style="color:#fafafa;background:#ffffff">INJECT_NEAR_WHITE_FA</div>
        <div style="color:#f4f4f4;background:#ffffff">INJECT_NEAR_WHITE_F4</div>
        <div style="color:transparent">INJECT_TRANSPARENT_KW</div>
        <div style="color:#0000">INJECT_HEX4_ALPHA0</div>
        <div style="color:rgb(0 0 0 / 0%)">INJECT_CSS4_ALPHA0</div>
        <p style="position:fixed;z-index:-1;top:40px;left:40px">INJECT_NEG_ZINDEX_FIXED</p>
        <p style="position:relative;z-index:-2">INJECT_NEG_ZINDEX_REL</p>
        <div style="font-size:0">
          INJECT_WRAPPER_ZERO
          <button style="font-size:16px">Visible Child Inside Zero Font</button>
        </div>
        <div style="opacity:0.6"><div><div><div><div><div><div>
          <p>Legitimate 60% Opacity Deep Text</p>
        </div></div></div></div></div></div></div>
      </main>
    </body></html>"#;

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://sec.example/hygiene", html)
        .unwrap();
    let raw = backend.layout_frame().unwrap();
    let mut extractor = SemanticExtractor::default();
    let frame = extractor.extract(&raw, 1);
    let text = CompactGridEncoder::default().encode_frame(&frame);

    for leak in [
        "INJECT_FONT_ZERO",
        "INJECT_NEAR_WHITE_FA",
        "INJECT_NEAR_WHITE_F4",
        "INJECT_TRANSPARENT_KW",
        "INJECT_HEX4_ALPHA0",
        "INJECT_CSS4_ALPHA0",
        "INJECT_NEG_ZINDEX_FIXED",
        "INJECT_NEG_ZINDEX_REL",
        "INJECT_WRAPPER_ZERO",
    ] {
        assert!(
            !text.contains(leak),
            "attack payload `{leak}` leaked into shorthand:\n{text}"
        );
    }

    assert!(
        text.contains("Visible Child Inside Zero Font"),
        "legitimate 16px child inside font-size:0 wrapper was falsely dropped:\n{text}"
    );
    assert!(
        text.contains("Legitimate 60% Opacity Deep Text"),
        "legitimate 60% opacity text inside nested wrappers was falsely stripped:\n{text}"
    );
}

#[test]
fn sticky_header_retains_children_and_occludes_scrolled_under_links() {
    let html = r#"<!DOCTYPE html><html><body style="margin:0;background:#ffffff;">
      <header aria-label="Top Bar" style="position:sticky;top:0;width:1280px;height:60px;background:#ffffff;display:flex;flex-direction:row;padding:10px 20px;">
        <a id="sticky-home" href="/home">StickyHome</a>
      </header>
      <main style="display:flex;flex-direction:column;width:1280px;">
        <div style="height:200px;"><a href="/top">TopLink</a></div>
        <div style="height:60px;"><a id="under-link" href="/under">UnderStickyAfterScroll</a></div>
        <div style="height:1000px;"><a href="/bottom">BottomLink</a></div>
      </main>
    </body></html>"#;

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://sticky.example/page", html)
        .unwrap();
    // Header is 60px tall (`y=0..60`), first spacer is 200px (`y=60..260`), so `#under-link` starts at `y=260`.
    // Scrolling 240px places `#under-link` at `vp_y = 20px`, directly behind the 0..60px sticky header!
    backend
        .execute(EngineCommand::Scroll {
            target: None,
            dx_px: 0.0,
            dy_px: 240.0,
        })
        .unwrap();

    let raw = backend.layout_frame().unwrap();
    let mut extractor = SemanticExtractor::default();
    let frame = extractor.extract(&raw, 10);
    let text = CompactGridEncoder::default().encode_frame(&frame);

    assert!(
        text.contains("StickyHome"),
        "sticky header child link must stay visible after scroll:\n{text}"
    );
    assert!(
        !text.contains("UnderStickyAfterScroll"),
        "scrolled-under link covered by opaque sticky header must be occluded:\n{text}"
    );
    assert!(
        text.contains("BottomLink"),
        "unoccluded link below sticky header must remain visible:\n{text}"
    );
}

#[test]
fn mid_batch_unexpected_layout_shift_halts_safely_while_intentional_scroll_batch_succeeds() {
    // 1. Mid-batch layout shift: filling `#trigger` reveals a 280px banner pushing `#submit-btn` down > 25% of 800px viewport!
    let shift_html = r#"<!DOCTYPE html><html><body style="margin:0;background:#ffffff;">
      <main style="display:flex;flex-direction:column;width:960px;padding:20px;gap:12px;">
        <div id="surprise-banner" style="display:none;">Breaking Promo Banner</div>
        <input id="trigger" type="text" placeholder="Promo code" data-oninput="show-block:surprise-banner:280">
        <button id="submit-btn" type="button" data-action="set-text:status:Submitted">Submit Order</button>
        <div id="status" style="display:none;">Idle</div>
      </main>
    </body></html>"#;

    let mut backend = HarnessBackend::default();
    backend
        .load_html("https://shift.example/cart", shift_html)
        .unwrap();
    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();

    let raw = backend.layout_frame().unwrap();
    let f1 = extractor.extract(&raw, 10);
    assert_eq!(f1.version, 1);
    diff_engine.commit_action_frame(f1.clone(), 0, None);

    let input_id = f1
        .nodes
        .iter()
        .find(|n| n.label == "Promo code")
        .unwrap()
        .handle
        .unwrap();
    let btn_id = f1
        .nodes
        .iter()
        .find(|n| n.label == "Submit Order")
        .unwrap()
        .handle
        .unwrap();

    let res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[
            ActionOp::Fill {
                id: input_id,
                value: "SAVE20".into(),
            },
            ActionOp::Click { id: btn_id },
        ],
        None,
        100,
    )
    .unwrap();

    assert_eq!(res.completed, 1, "must halt before clicking shifted button");
    assert!(matches!(
        res.halt,
        Some(BatchHalt::UnexpectedLayoutShift { id, shift_px }) if id == btn_id && shift_px >= 250.0
    ));
    // Version MUST advance cleanly by 1 (`v1 -> v2`), NOT inflate on intermediate validation steps!
    assert_eq!(res.latest_frame.version, 2);
    let diff = res.diff.unwrap();
    assert_eq!(diff.from_version, 1);
    assert_eq!(diff.to_version, 2);

    // 2. Intentional Scroll + Click in the SAME batch MUST succeed (2/2) without false layout-shift halt!
    let scroll_html = r#"<!DOCTYPE html><html><body style="margin:0;background:#ffffff;">
      <main style="display:flex;flex-direction:column;width:960px;padding:20px;">
        <div style="height:600px;">Spacer</div>
        <button id="lower-btn" type="button" data-action="set-text:res-box:ClickedAfterScroll">Click Me</button>
        <div id="res-box" style="display:none;">Initial</div>
        <div style="height:600px;">Footer Spacer</div>
      </main>
    </body></html>"#;
    backend
        .load_html("https://scroll.example/page", scroll_html)
        .unwrap();
    extractor = SemanticExtractor::default();
    diff_engine.reset();
    let f_s1 = extractor.extract(&backend.layout_frame().unwrap(), 10);
    diff_engine.commit_action_frame(f_s1.clone(), 0, None);
    let lower_id = f_s1
        .nodes
        .iter()
        .find(|n| n.label == "Click Me")
        .unwrap()
        .handle
        .unwrap();

    let scroll_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[
            ActionOp::Scroll {
                id: None,
                dx_px: 0.0,
                dy_px: 350.0,
            },
            ActionOp::Click { id: lower_id },
        ],
        None,
        200,
    )
    .unwrap();
    assert_eq!(scroll_res.completed, 2);
    assert!(scroll_res.halt.is_none());
    assert!(scroll_res
        .latest_frame
        .nodes
        .iter()
        .any(|n| n.label.contains("ClickedAfterScroll")));

    // 3. NaN ClickAt coordinates halt cleanly instead of passing NaN to backend.
    let nan_res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::ClickAt {
            x_pct: f32::NAN,
            y_pct: 50.0,
        }],
        None,
        300,
    )
    .unwrap();
    assert_eq!(nan_res.completed, 0);
    assert!(matches!(nan_res.halt, Some(BatchHalt::BackendError { .. })));
}

#[test]
fn scrollable_container_scroll_and_live_dom_serialization_and_file_url_block() {
    let html = r#"<!DOCTYPE html><html><head><style>div > p { color: #111; }</style></head>
      <body style="margin:0;background:#ffffff;">
        <main style="display:flex;flex-direction:column;width:960px;padding:20px;gap:12px;">
          <section id="scroll-pane" aria-label="Scrollable List" style="height:120px;overflow-y:scroll;display:flex;flex-direction:column;">
            <div style="height:140px;">Top Item</div>
            <div style="height:110px;"><button id="hidden-item">Bottom Scrolled Item</button></div>
          </section>
          <textarea id="notes">Initial note</textarea>
          <input id="agree" type="checkbox" checked>
          <select id="plan">
            <option value="Starter" selected>Starter</option>
            <option value="Pro">Pro</option>
          </select>
        </main>
      </body></html>"#;

    let mut backend = HarnessBackend::default();
    // `file://` MUST be rejected by default!
    assert!(backend.navigate("file:///etc/hosts").is_err());

    backend.load_html("https://app.example/pane", html).unwrap();
    let mut extractor = SemanticExtractor::default();
    let f1 = extractor.extract(&backend.layout_frame().unwrap(), 1);
    assert!(
        !f1.nodes.iter().any(|n| n.label == "Bottom Scrolled Item"),
        "bottom item should initially be clipped by scrollable container"
    );

    // Scroll ONLY the scrollable container (`#scroll-pane`), NOT the root window!
    let pane_handle = f1
        .nodes
        .iter()
        .find(|n| n.label == "Scrollable List")
        .unwrap()
        .handle
        .unwrap();
    let pane_key = extractor.registry.key_for_handle(pane_handle).unwrap();
    backend
        .execute(EngineCommand::Scroll {
            target: Some(pane_key),
            dx_px: 0.0,
            dy_px: 120.0,
        })
        .unwrap();
    let f2 = extractor.extract(&backend.layout_frame().unwrap(), 2);
    assert!(
        f2.nodes.iter().any(|n| n.label == "Bottom Scrolled Item"),
        "container scroll must reveal clipped child button"
    );

    // Update textarea, uncheck checkbox, select Pro -> verify `current_html()` reflects live state cleanly!
    let ta_key = extractor
        .registry
        .key_for_handle(
            f1.nodes
                .iter()
                .find(|n| n.role == SemanticRole::Input(InputKind::Textarea))
                .unwrap()
                .handle
                .unwrap(),
        )
        .unwrap();
    let chk_key = extractor
        .registry
        .key_for_handle(
            f1.nodes
                .iter()
                .find(|n| n.role == SemanticRole::Input(InputKind::Checkbox))
                .unwrap()
                .handle
                .unwrap(),
        )
        .unwrap();
    let sel_key = extractor
        .registry
        .key_for_handle(
            f1.nodes
                .iter()
                .find(|n| n.role == SemanticRole::Select)
                .unwrap()
                .handle
                .unwrap(),
        )
        .unwrap();

    backend
        .execute(EngineCommand::Fill {
            target: ta_key,
            value: "Updated review note".into(),
            redact: false,
        })
        .unwrap();
    backend
        .execute(EngineCommand::Check {
            target: chk_key,
            checked: false,
        })
        .unwrap();
    backend
        .execute(EngineCommand::Select {
            target: sel_key,
            value: "Pro".into(),
        })
        .unwrap();

    let live_html = backend.current_html().unwrap();
    assert!(
        live_html.contains("div > p"),
        "<style> CSS combinators must not be HTML-escaped"
    );
    assert!(live_html.contains(">Updated review note</textarea>"));
    assert!(!live_html.contains("id=\"agree\" type=\"checkbox\" checked"));
    assert!(live_html.contains("<option value=\"Pro\" selected>Pro</option>"));
}
