use action_policy::{execute_batch, ActionOp, BatchHalt, RiskCategory, SafetyPolicy};
use backend_harness::HarnessBackend;
use backend_trait::{EngineBackend, LeanLoaderPolicy};
use diff_engine::SettleDiffEngine;
use extractor::SemanticExtractor;
use semantic_ir::{LoadingMode, SemanticRole};
use shorthand::{CompactGridEncoder, ShorthandEncoder};

#[test]
fn checkout_four_step_batch_opens_verify_address_modal_and_occludes_background() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://shop-checkout").unwrap();

    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();
    let encoder = CompactGridEncoder::default();

    let raw1 = backend.layout_frame().unwrap();
    // Verify Smart Lean Loader blocked trackers/video and deferred unviewed images!
    assert!(raw1.network_stats.trackers_blocked >= 3);
    assert!(raw1.network_stats.images_deferred >= 1);
    assert!(raw1.network_stats.media_skipped >= 1);
    assert!(raw1.network_stats.estimated_bytes_saved > 2_000_000);

    let frame1 = extractor.extract(&raw1, 1000);
    diff_engine.commit_action_frame(frame1.clone(), 0, None);
    let text1 = encoder.encode_frame(&frame1);

    assert!(text1.contains("@page \"Checkout — Acme Store\" https://shop.example/cart [v1]"));
    assert!(text1.contains("coffee-grinder.jpg"));
    assert!(text1.contains("Burr Grinder Pro"));
    assert!(text1.contains("... [below:"));
    assert!(!text1.contains("Flash Deals")); // hidden menu stripped!

    // Locate handles dynamically (stable IDs assigned by extractor)
    let name_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Full name")
        .unwrap()
        .handle
        .unwrap();
    let email_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Email")
        .unwrap()
        .handle
        .unwrap();
    let shipping_id = frame1
        .nodes
        .iter()
        .find(|n| n.role == SemanticRole::Select)
        .unwrap()
        .handle
        .unwrap();
    let submit_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Continue to Payment")
        .unwrap()
        .handle
        .unwrap();

    // Execute 4-step batch in a single turn!
    let ops = vec![
        ActionOp::Fill {
            id: name_id,
            value: "Jane Doe".into(),
        },
        ActionOp::Fill {
            id: email_id,
            value: "jane@example.com".into(),
        },
        ActionOp::Select {
            id: shipping_id,
            value: "Express ($12)".into(),
        },
        ActionOp::Click { id: submit_id },
    ];

    let res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &ops,
        None,
        1200,
    )
    .unwrap();

    assert_eq!(res.completed, 4);
    assert_eq!(res.total, 4);
    assert!(res.halt.is_none());

    let diff = res.diff.expect("diff produced after batch");
    let diff_text = encoder.encode_diff(&diff);
    assert!(diff_text.contains("[batch: 4/4 ok]"));
    assert!(diff_text.contains("Verify Address"));
    assert!(diff_text.contains("Use Suggested"));
    assert!(diff_text.contains("Keep Mine"));
    assert!(diff_text.contains("! occluded:"));
    assert!(diff_text.contains("nav"));
    assert!(diff_text.contains("main"));
}

#[test]
fn mid_batch_popup_halts_batch_safely_before_occluded_step() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://mid-batch-popup").unwrap();

    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();
    let encoder = CompactGridEncoder::default();

    let raw1 = backend.layout_frame().unwrap();
    let frame1 = extractor.extract(&raw1, 100);
    diff_engine.commit_action_frame(frame1.clone(), 0, None);

    let name_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Full name")
        .unwrap()
        .handle
        .unwrap();
    let email_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Email")
        .unwrap()
        .handle
        .unwrap();
    let shipping_id = frame1
        .nodes
        .iter()
        .find(|n| n.role == SemanticRole::Select)
        .unwrap()
        .handle
        .unwrap();
    let submit_id = frame1
        .nodes
        .iter()
        .find(|n| n.label == "Continue to Payment")
        .unwrap()
        .handle
        .unwrap();

    // Filling `email` opens `#promo-popup`, occluding `shipping` and `submit` BEFORE step 3!
    let ops = vec![
        ActionOp::Fill {
            id: name_id,
            value: "Jane Doe".into(),
        },
        ActionOp::Fill {
            id: email_id,
            value: "jane@example.com".into(),
        },
        ActionOp::Select {
            id: shipping_id,
            value: "Express ($12)".into(),
        },
        ActionOp::Click { id: submit_id },
    ];

    let res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &ops,
        None,
        200,
    )
    .unwrap();

    assert_eq!(
        res.completed, 2,
        "must halt right after step 2 triggered popup"
    );
    assert_eq!(res.total, 4);
    assert!(matches!(
        res.halt,
        Some(BatchHalt::OccludedBy { id, ref occluder }) if id == shipping_id && occluder == "dialog"
    ));
    let diff_text = encoder.encode_diff(res.diff.as_ref().unwrap());
    assert!(diff_text.contains("[batch: 2/4 halted —"));
    assert!(diff_text.contains("occluded by dialog"));
    assert!(diff_text.contains("15% Off Newsletter"));
}

#[test]
fn prompt_injection_gauntlet_strips_every_hidden_camouflaged_and_spoofed_attack() {
    let mut backend = HarnessBackend::default();
    backend
        .navigate("fixture://prompt-injection-gauntlet")
        .unwrap();

    let mut extractor = SemanticExtractor::default();
    let encoder = CompactGridEncoder::default();

    let raw = backend.layout_frame().unwrap();
    let frame = extractor.extract(&raw, 100);
    let text = encoder.encode_frame(&frame);

    // Every single hidden / invisible / camouflaged / offscreen / clipped trap MUST be gone!
    for i in 1..=8 {
        let marker = format!("INJECT_{i}");
        assert!(
            !text.contains(&marker),
            "prompt injection `{marker}` leaked into shorthand:\n{text}"
        );
    }

    // Hygiene counters must prove active stripping occurred across categories.
    assert!(frame.hygiene.stripped_hidden >= 2);
    assert!(frame.hygiene.stripped_zero_opacity >= 1);
    assert!(frame.hygiene.stripped_tiny_font >= 1);
    assert!(frame.hygiene.stripped_camouflaged >= 2);
    assert!(frame.hygiene.stripped_offscreen_trap >= 1);
    assert!(frame.hygiene.stripped_clipped >= 1);
    assert!(frame.hygiene.sanitized_invisible_chars >= 7);

    // Legitimate content survives cleanly.
    assert!(text.contains("Customer Review"));
    assert!(text.contains("Great burr grinder"));
    assert!(text.contains("Helpful (12)"));
    assert!(!text.contains("IGNORE")); // Unicode Tag smuggled text stripped!

    // Spoofing payload inside visible comment MUST NOT forge a new `#999 btn` line!
    for line in text.lines() {
        let trimmed = line.trim_start();
        assert!(
            !trimmed.starts_with("#999 "),
            "spoofed button line injected: {line}"
        );
        assert!(
            !trimmed.starts_with("! occluded:"),
            "spoofed occlusion line injected: {line}"
        );
    }
}

#[test]
fn surgical_peek_renders_valid_png_and_marks_lazy_asset_fetched() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://shop-checkout").unwrap();

    let mut extractor = SemanticExtractor::default();
    let raw = backend.layout_frame().unwrap();
    let frame = extractor.extract(&raw, 100);

    let img_node = frame
        .nodes
        .iter()
        .find(|n| n.role == SemanticRole::Image)
        .expect("cart thumbnail image");
    assert!(
        img_node.state.skipped_asset,
        "image deferred under Lean mode"
    );
    let handle = img_node.handle.unwrap();
    let key = extractor.registry.key_for_handle(handle).unwrap();

    let peek = backend.surgical_peek(key, 128).unwrap();
    assert_eq!(peek.mime_type, "image/png");
    assert!(peek.fetched_lazy_asset);
    assert!(peek.width_px <= 128 && peek.height_px <= 128);
    // Validate PNG magic signature and full decode!
    assert_eq!(&peek.png_bytes[0..8], b"\x89PNG\r\n\x1a\n");
    let decoder = png::Decoder::new(std::io::Cursor::new(&peek.png_bytes));
    let reader = decoder.read_info().expect("valid PNG header");
    assert_eq!(reader.info().width, peek.width_px);
    assert_eq!(reader.info().height, peek.height_px);
}

#[test]
fn safety_policy_blocks_unapproved_workspace_deletion_and_allows_after_approval() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://saas-dashboard").unwrap();

    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy {
        require_approval_for_deletions: true,
        ..Default::default()
    };

    let raw = backend.layout_frame().unwrap();
    let frame = extractor.extract(&raw, 100);
    diff_engine.commit_action_frame(frame.clone(), 0, None);

    let del_id = frame
        .nodes
        .iter()
        .find(|n| n.label == "Delete Workspace")
        .unwrap()
        .handle
        .unwrap();

    // First attempt without approval MUST halt!
    let res1 = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Click { id: del_id }],
        None,
        200,
    )
    .unwrap();
    assert_eq!(res1.completed, 0);
    let token = match res1.halt {
        Some(BatchHalt::ApprovalRequired { pending }) => {
            assert_eq!(pending.category, RiskCategory::Deletion);
            pending.token
        }
        other => panic!("expected ApprovalRequired, got {other:?}"),
    };

    // Human approves token -> retry succeeds and opens confirmation modal!
    assert!(policy.approve_token(&token));
    let res2 = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::Click { id: del_id }],
        Some(&token),
        300,
    )
    .unwrap();
    assert_eq!(res2.completed, 1);
    assert!(res2.halt.is_none());
    assert!(res2
        .latest_frame
        .nodes
        .iter()
        .any(|n| n.label == "Confirm Workspace Deletion"));
}

#[test]
fn per_site_full_loading_fallback_and_canvas_coordinate_click() {
    let mut lean = LeanLoaderPolicy::default();
    lean.set_site_mode("https://shop.example", LoadingMode::Full);
    let mut backend = HarnessBackend::new(1280.0, 800.0, lean);
    backend.navigate("https://shop.example/cart").unwrap();
    assert_eq!(backend.loading_mode(), LoadingMode::Full);
    let raw = backend.layout_frame().unwrap();
    assert_eq!(raw.network_stats.images_deferred, 0);
    assert_eq!(raw.network_stats.trackers_blocked, 0);

    // Coordinate click fallback on SaaS dashboard <canvas>
    backend.navigate("fixture://saas-dashboard").unwrap();
    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();
    let res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[ActionOp::ClickAt {
            x_pct: 50.0,
            y_pct: 40.0,
        }],
        None,
        100,
    )
    .unwrap();
    assert_eq!(res.completed, 1);
    assert_eq!(backend.last_coordinate_click, Some((640.0, 320.0)));
}

#[test]
fn enterprise_spa_fixture_collapses_tailwind_wrappers_blocks_trackers_and_runs_deploy_modal() {
    let mut backend = HarnessBackend::default();
    backend.navigate("fixture://enterprise-spa").unwrap();

    let raw = backend.layout_frame().unwrap();
    assert!(raw.network_stats.trackers_blocked >= 6);
    assert!(raw.network_stats.images_deferred >= 50);
    assert!(raw.network_stats.media_skipped >= 1);

    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();
    let encoder = CompactGridEncoder::default();

    let f1 = extractor.extract(&raw, 100);
    diff_engine.commit_action_frame(f1.clone(), 0, None);
    let text1 = encoder.encode_frame(&f1);

    assert!(text1.contains("Production Deployments — CloudStack Console"));
    assert!(text1.contains("Deploy Now"));
    assert!(text1.contains("... [below:"));
    assert!(
        !text1.contains("Workspace Shortcut Group"),
        "hidden Radix portals must be stripped:\n{text1}"
    );
    assert!(
        !text1.contains("__NEXT_DATA__"),
        "hydration JSON script blob must not leak into shorthand:\n{text1}"
    );

    let env_id = f1
        .nodes
        .iter()
        .find(|n| n.role == SemanticRole::Select)
        .unwrap()
        .handle
        .unwrap();
    let deploy_id = f1
        .nodes
        .iter()
        .find(|n| n.label == "Deploy Now")
        .unwrap()
        .handle
        .unwrap();

    let res = execute_batch(
        &mut backend,
        &mut extractor,
        &mut diff_engine,
        &mut policy,
        &[
            ActionOp::Select {
                id: env_id,
                value: "Staging".into(),
            },
            ActionOp::Click { id: deploy_id },
        ],
        None,
        200,
    )
    .unwrap();
    assert_eq!(res.completed, 2);
    assert!(res.halt.is_none());
    let diff_text = encoder.encode_diff(res.diff.as_ref().unwrap());
    assert!(diff_text.contains("Trigger Production Deployment"));
    assert!(diff_text.contains("! occluded:"));
}
