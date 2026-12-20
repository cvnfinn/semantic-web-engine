use action_policy::{execute_batch, ActionOp, SafetyPolicy};
use backend_harness::{fixtures, HarnessBackend};
use backend_trait::{EngineBackend, RawLayoutFrame};
use daemon::TabManager;
use diff_engine::SettleDiffEngine;
use extractor::SemanticExtractor;
use semantic_ir::{
    wire::{encode_frame, WireMessage},
    SemanticRole,
};
use serde::Serialize;
use shorthand::{CompactGridEncoder, ShorthandEncoder};
use std::time::Instant;
use tiktoken_rs::{cl100k_base, o200k_base};

/// OpenAI high-detail vision token formula for a 1280x800 screenshot (768x480 scaled -> 2x1 or 3x2 tiles):
/// 85 base + 170 * 6 tiles = 1,105 tokens (standard 1280x800 desktop viewport).
const SCREENSHOT_VISION_TOKENS_1280X800: usize = 1105;

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadBenchmark {
    pub name: String,
    pub fixture_url: String,
    pub raw_html_bytes: usize,
    pub raw_html_o200k_tokens: usize,
    pub raw_html_cl100k_tokens: usize,
    pub cleaned_html_bytes: usize,
    pub cleaned_html_o200k_tokens: usize,
    pub ax_tree_json_bytes: usize,
    pub ax_tree_o200k_tokens: usize,
    pub screenshot_est_tokens: usize,
    pub binary_ir_bytes: usize,
    pub shorthand_bytes: usize,
    pub shorthand_o200k_tokens: usize,
    pub shorthand_cl100k_tokens: usize,
    pub settled_diff_o200k_tokens: usize,
    pub settled_diff_bytes: usize,
    pub reduction_vs_raw_html_pct: f64,
    pub reduction_vs_cleaned_html_pct: f64,
    pub reduction_vs_ax_tree_pct: f64,
    pub reduction_vs_screenshot_pct: f64,
    pub extract_p50_ms: f64,
    pub extract_p95_ms: f64,
    pub layout_and_extract_p50_ms: f64,
    pub lean_bytes_saved: u64,
    pub trackers_blocked: u32,
    pub images_deferred: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkSuiteReport {
    pub iterations: usize,
    pub workloads: Vec<WorkloadBenchmark>,
    pub hundred_tab_open_total_ms: f64,
    pub hundred_tab_open_avg_ms: f64,
    pub hundred_tab_rss_delta_kb: Option<u64>,
    pub hundred_tab_rss_total_kb: Option<u64>,
}

pub fn run_benchmarks(iterations: usize) -> BenchmarkSuiteReport {
    let iters = iterations.max(10);
    let bpe_o200k = o200k_base().expect("o200k_base tokenizer");
    let bpe_cl100k = cl100k_base().expect("cl100k_base tokenizer");
    let encoder = CompactGridEncoder::default();

    let targets = [
        ("E-Commerce Checkout", "fixture://shop-checkout"),
        ("GitHub Pull Request", "fixture://github-pr"),
        ("SaaS Analytics Dashboard", "fixture://saas-dashboard"),
        ("Flight Booking Search", "fixture://flight-booking"),
        ("Production SPA Console", "fixture://enterprise-spa"),
    ];

    let mut results = Vec::new();

    for (name, fixture_url) in targets {
        let (_canonical, raw_html) = fixtures::load_fixture(fixture_url).expect("built-in fixture");
        let cleaned_html = clean_html_baseline(&raw_html);

        let mut backend = HarnessBackend::default();
        backend.navigate(fixture_url).unwrap();
        let raw_frame = backend.layout_frame().unwrap();
        let ax_tree_json = build_full_ax_tree_json(&raw_frame);

        let mut extractor = SemanticExtractor::default();
        let frame = extractor.extract(&raw_frame, 1000);
        let shorthand_text = encoder.encode_frame(&frame);
        let binary_ir_bytes = encode_frame(&WireMessage::Snapshot(frame.clone()))
            .unwrap()
            .len();

        // Measure pure extraction + shorthand latency over `iters` runs
        let mut extract_times_ms = Vec::with_capacity(iters);
        let mut full_times_ms = Vec::with_capacity(iters);
        for i in 0..iters {
            let t0 = Instant::now();
            let f = extractor.extract(&raw_frame, 2000 + i as u64);
            let _s = encoder.encode_frame(&f);
            extract_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let t1 = Instant::now();
            let rf = backend.layout_frame().unwrap();
            let f2 = extractor.extract(&rf, 3000 + i as u64);
            let _s2 = encoder.encode_frame(&f2);
            full_times_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        }
        extract_times_ms.sort_by(|a, b| a.total_cmp(b));
        full_times_ms.sort_by(|a, b| a.total_cmp(b));
        let extract_p50_ms = extract_times_ms[iters / 2];
        let extract_p95_ms = extract_times_ms[((iters as f64) * 0.95) as usize % iters];
        let layout_and_extract_p50_ms = full_times_ms[iters / 2];

        // Measure a realistic interactive post-action settled diff for this workload!
        let diff_text = run_sample_action_diff(fixture_url);

        let raw_o200k = bpe_o200k.encode_with_special_tokens(&raw_html).len();
        let raw_cl100k = bpe_cl100k.encode_with_special_tokens(&raw_html).len();
        let clean_o200k = bpe_o200k.encode_with_special_tokens(&cleaned_html).len();
        let ax_o200k = bpe_o200k.encode_with_special_tokens(&ax_tree_json).len();
        let short_o200k = bpe_o200k.encode_with_special_tokens(&shorthand_text).len();
        let short_cl100k = bpe_cl100k.encode_with_special_tokens(&shorthand_text).len();
        let diff_o200k = bpe_o200k.encode_with_special_tokens(&diff_text).len();

        let pct = |base: usize, ours: usize| -> f64 {
            if base == 0 {
                0.0
            } else {
                (1.0 - (ours as f64 / base as f64)) * 100.0
            }
        };

        results.push(WorkloadBenchmark {
            name: name.to_string(),
            fixture_url: fixture_url.to_string(),
            raw_html_bytes: raw_html.len(),
            raw_html_o200k_tokens: raw_o200k,
            raw_html_cl100k_tokens: raw_cl100k,
            cleaned_html_bytes: cleaned_html.len(),
            cleaned_html_o200k_tokens: clean_o200k,
            ax_tree_json_bytes: ax_tree_json.len(),
            ax_tree_o200k_tokens: ax_o200k,
            screenshot_est_tokens: SCREENSHOT_VISION_TOKENS_1280X800,
            binary_ir_bytes,
            shorthand_bytes: shorthand_text.len(),
            shorthand_o200k_tokens: short_o200k,
            shorthand_cl100k_tokens: short_cl100k,
            settled_diff_o200k_tokens: diff_o200k,
            settled_diff_bytes: diff_text.len(),
            reduction_vs_raw_html_pct: pct(raw_o200k, short_o200k),
            reduction_vs_cleaned_html_pct: pct(clean_o200k, short_o200k),
            reduction_vs_ax_tree_pct: pct(ax_o200k, short_o200k),
            reduction_vs_screenshot_pct: pct(SCREENSHOT_VISION_TOKENS_1280X800, short_o200k),
            extract_p50_ms,
            extract_p95_ms,
            layout_and_extract_p50_ms,
            lean_bytes_saved: raw_frame.network_stats.estimated_bytes_saved,
            trackers_blocked: raw_frame.network_stats.trackers_blocked,
            images_deferred: raw_frame.network_stats.images_deferred,
        });
    }

    // Benchmark 100 live tabs creation, extraction & real process RSS memory delta
    let tmp_dir = std::env::temp_dir().join("swe_bench_profiles");
    let rss_before_kb = read_process_rss_kb();
    let mut mgr = TabManager::new(&tmp_dir, 100);
    let t_tabs = Instant::now();
    for i in 0..100 {
        let url = targets[i % targets.len()].1;
        let _ = mgr.open_tab(Some(url), None, None, None, false).unwrap();
    }
    let total_tabs_ms = t_tabs.elapsed().as_secs_f64() * 1000.0;
    let rss_after_kb = read_process_rss_kb();
    let rss_delta_kb = match (rss_before_kb, rss_after_kb) {
        (Some(before), Some(after)) => Some(after.saturating_sub(before)),
        _ => None,
    };
    // Keep `mgr` alive until after RSS measurement!
    assert_eq!(mgr.tab_count(), 100);
    drop(mgr);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    BenchmarkSuiteReport {
        iterations: iters,
        workloads: results,
        hundred_tab_open_total_ms: total_tabs_ms,
        hundred_tab_open_avg_ms: total_tabs_ms / 100.0,
        hundred_tab_rss_delta_kb: rss_delta_kb,
        hundred_tab_rss_total_kb: rss_after_kb,
    }
}

fn read_process_rss_kb() -> Option<u64> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

fn run_sample_action_diff(fixture_url: &str) -> String {
    let mut backend = HarnessBackend::default();
    backend.navigate(fixture_url).unwrap();
    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy::default();
    let encoder = CompactGridEncoder::default();

    let raw = backend.layout_frame().unwrap();
    let frame = extractor.extract(&raw, 100);
    diff_engine.commit_action_frame(frame.clone(), 0, None);

    let ops: Vec<ActionOp> = match fixture_url {
        "fixture://shop-checkout" => {
            let name_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Full name")
                .unwrap()
                .handle
                .unwrap();
            let email_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Email")
                .unwrap()
                .handle
                .unwrap();
            let ship_id = frame
                .nodes
                .iter()
                .find(|n| n.role == SemanticRole::Select)
                .unwrap()
                .handle
                .unwrap();
            let submit_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Continue to Payment")
                .unwrap()
                .handle
                .unwrap();
            vec![
                ActionOp::Fill {
                    id: name_id,
                    value: "Jane Doe".into(),
                },
                ActionOp::Fill {
                    id: email_id,
                    value: "jane@example.com".into(),
                },
                ActionOp::Select {
                    id: ship_id,
                    value: "Express ($12)".into(),
                },
                ActionOp::Click { id: submit_id },
            ]
        }
        "fixture://github-pr" => {
            let ta_id = frame
                .nodes
                .iter()
                .find(|n| matches!(n.role, SemanticRole::Input(_)) && n.label.contains("comment"))
                .unwrap()
                .handle
                .unwrap();
            let submit_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Submit review")
                .unwrap()
                .handle
                .unwrap();
            vec![
                ActionOp::Fill {
                    id: ta_id,
                    value: "LGTM, occlusion tests look solid!".into(),
                },
                ActionOp::Click { id: submit_id },
            ]
        }
        "fixture://saas-dashboard" => {
            let sel_id = frame
                .nodes
                .iter()
                .find(|n| n.role == SemanticRole::Select)
                .unwrap()
                .handle
                .unwrap();
            vec![ActionOp::Select {
                id: sel_id,
                value: "Last 90 days".into(),
            }]
        }
        "fixture://flight-booking" => {
            let btn_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Select Flight")
                .unwrap()
                .handle
                .unwrap();
            vec![ActionOp::Click { id: btn_id }]
        }
        "fixture://enterprise-spa" => {
            let env_id = frame
                .nodes
                .iter()
                .find(|n| n.role == SemanticRole::Select)
                .unwrap()
                .handle
                .unwrap();
            let deploy_id = frame
                .nodes
                .iter()
                .find(|n| n.label == "Deploy Now")
                .unwrap()
                .handle
                .unwrap();
            vec![
                ActionOp::Select {
                    id: env_id,
                    value: "Staging".into(),
                },
                ActionOp::Click { id: deploy_id },
            ]
        }
        _ => vec![],
    };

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
    res.diff
        .as_ref()
        .map(|d| encoder.encode_diff(d))
        .unwrap_or_default()
}

/// Realistic cleaned-HTML baseline (strips `<script>`, `<style>`, `<head>` and compacts whitespace).
fn clean_html_baseline(html: &str) -> String {
    let mut s = html.to_string();
    for tag in ["script", "style", "head"] {
        loop {
            let open = format!("<{tag}");
            let close = format!("</{tag}>");
            let Some(start) = s.find(&open) else { break };
            let Some(rel_end) = s[start..].find(&close) else {
                break;
            };
            s.replace_range(start..start + rel_end + close.len(), "");
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Realistic full CDP/Playwright Accessibility Tree JSON baseline over the full document boxes.
fn build_full_ax_tree_json(raw: &RawLayoutFrame) -> String {
    let entries: Vec<serde_json::Value> = raw
        .boxes
        .iter()
        .enumerate()
        .map(|(i, b)| {
            serde_json::json!({
                "nodeId": i.to_string(),
                "parentId": b.parent.map(|p| p.to_string()),
                "role": b.role_attr.as_deref().unwrap_or(&b.tag),
                "name": b.aria_label.as_deref().or(b.alt.as_deref()).unwrap_or(b.text.trim()),
                "value": b.value,
                "bounds": { "x": b.rect.x.round(), "y": b.rect.y.round(), "w": b.rect.w.round(), "h": b.rect.h.round() },
                "properties": {
                    "focusable": b.interactivity.is_focusable,
                    "disabled": b.interactivity.disabled,
                    "hidden": b.aria_hidden,
                    "modal": b.aria_modal
                }
            })
        })
        .collect();
    serde_json::to_string(&serde_json::json!({
        "url": raw.url,
        "title": raw.title,
        "nodes": entries
    }))
    .unwrap_or_default()
}

pub fn format_markdown_report(report: &BenchmarkSuiteReport) -> String {
    let mut out = String::new();
    out.push_str("# Semantic Web Engine — Phase 1 Benchmark Results\n\n");
    out.push_str("Token counts measured with real BPE tokenizers (`tiktoken-rs`: `o200k_base` & `cl100k_base`). Screenshot baseline uses standard 1280×800 high-detail tile formula (1,105 tokens).\n\n");
    out.push_str("| Workload | Raw HTML (o200k) | Cleaned HTML (o200k) | Full AXTree JSON (o200k) | Screenshot Est. | **Shorthand (o200k)** | **Settled Diff (o200k)** | **vs Raw HTML** | **vs AXTree** | **Binary IR (B)** | **Extract p50 / p95** |\n");
    out.push_str(
        "| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
    );
    for w in &report.workloads {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | **{}** | **{}** | **-{:.1}%** | **-{:.1}%** | {} B | {:.2} / {:.2} ms |\n",
            w.name,
            w.raw_html_o200k_tokens,
            w.cleaned_html_o200k_tokens,
            w.ax_tree_o200k_tokens,
            w.screenshot_est_tokens,
            w.shorthand_o200k_tokens,
            w.settled_diff_o200k_tokens,
            w.reduction_vs_raw_html_pct,
            w.reduction_vs_ax_tree_pct,
            w.binary_ir_bytes,
            w.extract_p50_ms,
            w.extract_p95_ms
        ));
    }
    out.push_str(&format!(
        "\n- **100 Concurrent Live Tabs**: opened + laid out + extracted in **{:.1} ms** total (**{:.2} ms/tab** average).",
        report.hundred_tab_open_total_ms, report.hundred_tab_open_avg_ms
    ));
    if let (Some(delta_kb), Some(total_kb)) = (
        report.hundred_tab_rss_delta_kb,
        report.hundred_tab_rss_total_kb,
    ) {
        out.push_str(&format!(
            "\n- **100-Tab Process RSS Memory**: **+{:.1} MB** delta (**{:.0} KB/tab**), **{:.1} MB** total process RSS.\n",
            delta_kb as f64 / 1024.0,
            delta_kb as f64 / 100.0,
            total_kb as f64 / 1024.0
        ));
    } else {
        out.push('\n');
    }
    out
}
