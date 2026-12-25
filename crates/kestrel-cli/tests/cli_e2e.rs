use std::path::PathBuf;

use kestrel_cli::{run_benchmarks, run_browse, run_demo_e2e, BrowseOptions};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "kestrel_cli_{label}_{}_{}",
        std::process::id(),
        nanos
    ))
}

#[tokio::test]
async fn browse_start_page_renders_valid_hidpi_png() {
    let dir = unique_temp_dir("browse");
    let out_png = dir.join("home.png");
    let report = run_browse(&BrowseOptions {
        input: "kestrel://home".to_string(),
        out_png: out_png.clone(),
        width: 390,
        height: 844,
        dpr: 2.0,
        search_url: "http://127.0.0.1:8080".to_string(),
        adblock: true,
        dark_mode: false,
        scroll_y: 0.0,
    })
    .await
    .expect("browse kestrel://home");

    assert_eq!(report.classified_as, "url");
    assert_eq!(report.status_code, 200);
    assert_eq!(report.visual.width, 780);
    assert_eq!(report.visual.height, 1688);
    assert!(report.visual.non_background_pixels > 4_000);
    assert!(out_png.is_file());

    let decoded = image::open(&out_png).expect("valid PNG").to_rgba8();
    assert_eq!(decoded.width(), 780);
    assert_eq!(decoded.height(), 1688);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn demo_e2e_full_offline_pipeline_passes_all_assertions() {
    let dir = unique_temp_dir("demo_e2e");
    let report = run_demo_e2e(&dir).await.expect("demo-e2e should pass");

    assert!(report.assertions.all_passed);
    assert!(report.assertions.robots_blocked_private_page);
    assert!(report.assertions.sitemap_page_discovered);
    assert!(report.assertions.turkish_diacritic_search_matched_top1);
    assert!(report.assertions.seo_spam_demoted_below_authority);
    assert!(report.assertions.multilingual_queries_matched);
    assert!(report.assertions.serp_tap_navigated_to_top1);
    assert!(report.assertions.adblock_blocked_trackers);
    assert!(report.assertions.external_css_and_image_loaded);
    assert!(report.assertions.boa_js_mutated_dom);
    assert!(report.assertions.screenshots_valid_non_blank);
    assert!(dir.join("serp.png").is_file());
    assert!(dir.join("page.png").is_file());
    assert!(dir.join("report.json").is_file());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn benchmark_suite_runs_and_exports_json() {
    let dir = unique_temp_dir("bench");
    let json_path = dir.join("bench.json");
    let report = run_benchmarks(250, Some(&json_path)).expect("bench should pass");

    assert_eq!(report.arena_dom.dom_node_struct_bytes, 64);
    assert!(report.arena_dom.node_count >= 10_000);
    assert!(report.arena_dom.bytes_per_node < 250.0);
    assert_eq!(report.adblock.total_lookups, 100_000);
    assert!(report.adblock.blocked_count > 40_000);
    assert!(report.mobile_render.culled_commands > 0);
    assert!(report.search_engine.indexed_docs >= 200);
    assert!(json_path.is_file());

    let raw = std::fs::read_to_string(&json_path).expect("read bench.json");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
    assert_eq!(parsed["arena_dom"]["dom_node_struct_bytes"], 64);

    let _ = std::fs::remove_dir_all(&dir);
}
