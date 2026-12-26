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

    // Benchmark A: Idle Hybrid Shield Footprint (< 100 KiB Rust core, 0 B lazy mobile renderer)
    assert!(report.idle_hybrid_shield.under_100_kib_budget);
    assert!(report.idle_hybrid_shield.total_rust_idle_core_bytes < 100 * 1024);
    assert_eq!(report.idle_hybrid_shield.mobile_renderer_idle_bytes, 0);
    assert!(report.idle_hybrid_shield.idle_process_vm_rss_mb > 0.0);

    // Benchmark B: YouTube & Reddit Zero-Breakage Shield Suite (100% accuracy, 0 false blocks)
    assert_eq!(report.youtube_reddit_shield.false_blocks, 0);
    assert_eq!(report.youtube_reddit_shield.missed_blocks, 0);
    assert!((report.youtube_reddit_shield.accuracy_pct - 100.0).abs() < 1e-6);
    assert!(report.youtube_reddit_shield.cosmetic_safe_zero_breakage);
    assert!(report.youtube_reddit_shield.youtube_cosmetic_css_bytes > 0);
    assert!(report.youtube_reddit_shield.reddit_cosmetic_css_bytes > 0);
    assert_eq!(
        report.youtube_reddit_shield.tracking_cases_passed,
        report.youtube_reddit_shield.tracking_cases_total
    );
    assert!(report.youtube_reddit_shield.total_tracking_params_stripped >= 8);

    // Benchmark C: Zero-Copy Mobile Software Render @ 1.5x DPR + aggressive trim back to 0 B
    assert_eq!(report.zero_copy_mobile_render.uncapped_physical, "1080x2400");
    assert_eq!(report.zero_copy_mobile_render.capped_physical, "540x1200");
    assert_eq!(report.zero_copy_mobile_render.uncapped_framebuffer_bytes, 10_368_000);
    assert_eq!(report.zero_copy_mobile_render.capped_framebuffer_bytes, 2_592_000);
    assert!((report.zero_copy_mobile_render.framebuffer_reduction_x - 4.0).abs() < 1e-6);
    assert_eq!(report.zero_copy_mobile_render.post_trim_renderer_bytes, 0);
    assert!(report.zero_copy_mobile_render.non_background_pixels > 10_000);

    // Benchmark D1 & D2: Updated Arena DOM (auto shrink_to_fit) + EnginePage::hibernate_js()
    assert_eq!(report.arena_dom.dom_node_struct_bytes, 64);
    assert!(report.arena_dom.node_count >= 10_000);
    assert_eq!(report.arena_dom.spare_node_capacity, 0);
    assert!(report.arena_dom.bytes_per_node < 110.0);
    assert!(report.js_hibernation.has_active_js_before);
    assert!(!report.js_hibernation.has_active_js_after);
    assert!(report.js_hibernation.dom_and_display_list_preserved);
    assert!(report.js_hibernation.bytes_reclaimed_by_hibernate >= 32 * 1024);

    // Benchmark E: kestrel-js vs boa_engine head-to-head
    assert!(report.kestrel_js_vs_boa.kestrel_idle_bytes < 160 * 1024);
    assert!(report.kestrel_js_vs_boa.kestrel_ic_hit_rate_pct > 90.0);
    assert!(report.kestrel_js_vs_boa.kestrel_shapes_for_5k_objs < 32);
    assert!(report.kestrel_js_vs_boa.page_ram_reduction_vs_boa_x > 5.0);

    // Existing benchmarks preserved
    assert_eq!(report.adblock.total_lookups, 100_000);
    assert!(report.adblock.blocked_count > 40_000);
    assert!(report.mobile_render.culled_commands > 0);
    assert!(report.search_engine.indexed_docs >= 200);
    assert!(json_path.is_file());

    let raw = std::fs::read_to_string(&json_path).expect("read bench.json");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
    assert_eq!(parsed["arena_dom"]["dom_node_struct_bytes"], 64);
    assert_eq!(parsed["arena_dom"]["spare_node_capacity"], 0);
    assert_eq!(parsed["idle_hybrid_shield"]["mobile_renderer_idle_bytes"], 0);
    assert_eq!(parsed["youtube_reddit_shield"]["false_blocks"], 0);
    assert_eq!(parsed["zero_copy_mobile_render"]["post_trim_renderer_bytes"], 0);
    assert_eq!(parsed["js_hibernation"]["has_active_js_after"], false);
    assert!(parsed["kestrel_js_vs_boa"]["kestrel_idle_bytes"].as_u64().unwrap_or(u64::MAX) < 160 * 1024);

    let _ = std::fs::remove_dir_all(&dir);
}
