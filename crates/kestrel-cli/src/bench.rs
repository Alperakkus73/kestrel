//! Reproducible **Kestrel v2 Mobile Performance & Global Web Compatibility Benchmark Suite**
//! (`kestrel-cli bench`).
//!
//! Measures real `--release` performance across all Kestrel v2 hybrid & pure-Rust subsystems and
//! compares explicitly against documented Chrome Mobile / Chromium baselines (~180–300+ MiB active
//! tab RSS, ~400–800 bytes/DOM node):
//! - **Benchmark A — Idle Hybrid Shield Footprint**: `AdBlockEngine` + `CosmeticFilterEngine` +
//!   `KestrelRenderer::new_mobile_low_ram()` idle heap (< 100 KiB) & real process `VmRSS` before
//!   activating Lite rendering.
//! - **Benchmark B — YouTube & Reddit Zero-Breakage Shield Suite**: `AdBlockEngine::check_url_fast`
//!   accuracy (0 false blocks on core media/API) & ns/lookup, `CosmeticFilterEngine` CSS rules,
//!   and `strip_tracking_params` verification.
//! - **Benchmark C — Zero-Copy Mobile Software Render (`rasterize_into_slice` @ `1.5x` DPR)**:
//!   `360×800 @ 3x` framebuffer reduction (10.37 MB -> 2.59 MB = 4.0× smaller), zero-copy slice
//!   render latency/FPS headroom, and `trim_memory_aggressive()` dropping renderer RAM back to 0 B.
//! - **Benchmark D — Arena DOM (auto `shrink_to_fit`) & `EnginePage::hibernate_js()`** plus the
//!   existing 100k Global AdBlock, HiDPI render, live browser `VmRSS`, and 4-shard Global Search
//!   (10,000 multilingual docs) benchmarks.

use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use kestrel_engine::{
    ArenaDom, BrowserEngine, DomNode, EngineConfig, JsConfig, JsEngineKind, NodeKind,
};
use kestrel_js::JsEngine as KestrelJsVm;
use kestrel_net::{
    strip_tracking_params, AdBlockEngine, CosmeticFilterEngine, KestrelNetClient, NetClientConfig,
};
use kestrel_render::{KestrelRenderer, MOBILE_MAX_SOFTWARE_DPR};
use kestrel_search_core::{SearchEngineConfig, ShardedSearchEngine, SimHash};
use kestrel_types::{
    CrawledDocument, ImageStore, RequestFilter, ResourceType, SearchBackend, SearchQuery, Viewport,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::telemetry::{dir_size_bytes, ProcessMemory, SharedRendererMeasurer};

/// Documented Chrome Mobile / Chromium baseline references for transparent comparison.
pub const CHROME_MOBILE_RSS_LOW_MB: f64 = 180.0;
pub const CHROME_MOBILE_RSS_TYPICAL_MB: f64 = 300.0;
pub const CHROME_DOM_BYTES_PER_NODE_LOW: f64 = 400.0;
pub const CHROME_DOM_BYTES_PER_NODE_HIGH: f64 = 800.0;
/// Idle Rust hybrid core target budget (100 KiB).
pub const IDLE_RUST_CORE_BUDGET_BYTES: usize = 100 * 1024;

/// Benchmark A: Idle Hybrid Shield Footprint before activating Lite rendering or networking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdleHybridShieldBench {
    pub adblock_idle_bytes: usize,
    pub cosmetic_idle_bytes: usize,
    pub mobile_renderer_idle_bytes: usize,
    pub total_rust_idle_core_bytes: usize,
    pub total_rust_idle_core_kib: f64,
    pub under_100_kib_budget: bool,
    pub idle_process_vm_rss_mb: f64,
    pub idle_process_vm_hwm_mb: f64,
    pub old_eager_startup_baseline_mb: f64,
    pub idle_rss_reduction_vs_old_x: f64,
}

/// Benchmark B: YouTube & Reddit Zero-Breakage Shield, Cosmetic CSS, and Tracking Stripper suite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YoutubeRedditShieldBench {
    pub corpus_cases: usize,
    pub youtube_ads_blocked: usize,
    pub youtube_ads_expected: usize,
    pub youtube_media_allowed: usize,
    pub youtube_media_expected: usize,
    pub reddit_ads_blocked: usize,
    pub reddit_ads_expected: usize,
    pub reddit_media_allowed: usize,
    pub reddit_media_expected: usize,
    pub false_blocks: usize,
    pub missed_blocks: usize,
    pub accuracy_pct: f64,
    pub fast_lookup_total: usize,
    pub fast_lookup_elapsed_ms: f64,
    pub fast_lookup_ns: f64,
    pub fast_lookups_per_sec: f64,
    pub youtube_cosmetic_css_bytes: usize,
    pub youtube_cosmetic_selectors: usize,
    pub reddit_cosmetic_css_bytes: usize,
    pub reddit_cosmetic_selectors: usize,
    pub cosmetic_us_per_call: f64,
    pub cosmetic_safe_zero_breakage: bool,
    pub tracking_cases_passed: usize,
    pub tracking_cases_total: usize,
    pub total_tracking_params_stripped: usize,
    pub strip_params_ns_per_url: f64,
}

/// Benchmark C: Zero-Copy Mobile Software Render (`rasterize_into_slice` @ `max_software_dpr = 1.5`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZeroCopyMobileRenderBench {
    pub viewport_logical: String,
    pub uncapped_physical: String,
    pub capped_physical: String,
    pub max_software_dpr: f32,
    pub effective_dpr: f32,
    pub uncapped_framebuffer_bytes: usize,
    pub capped_framebuffer_bytes: usize,
    pub uncapped_framebuffer_mb: f64,
    pub capped_framebuffer_mb: f64,
    pub framebuffer_reduction_x: f64,
    pub cold_slice_ms: f64,
    pub warm_slice_avg_ms: f64,
    pub warm_slice_best_ms: f64,
    pub warm_slice_fps_headroom: f64,
    pub active_renderer_bytes: usize,
    pub post_trim_renderer_bytes: usize,
    pub non_background_pixels: usize,
}

/// Benchmark D2: `EnginePage::hibernate_js()` & `trim_memory()` RAM reclamation while keeping DOM/DisplayList intact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsHibernationBench {
    pub has_active_js_before: bool,
    pub has_active_js_after: bool,
    pub dom_nodes: usize,
    pub display_commands: usize,
    pub hitboxes: usize,
    pub mem_before_hibernate_bytes: usize,
    pub mem_after_hibernate_bytes: usize,
    pub mem_after_trim_bytes: usize,
    pub bytes_reclaimed_by_hibernate: usize,
    pub total_bytes_reclaimed: usize,
    pub hibernate_ms: f64,
    pub dom_and_display_list_preserved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaDomBench {
    pub dom_node_struct_bytes: usize,
    pub node_count: usize,
    pub nodes_capacity: usize,
    pub spare_node_capacity: usize,
    pub parse_ms: f64,
    pub estimated_memory_bytes: usize,
    pub estimated_memory_mb: f64,
    pub bytes_per_node: f64,
    pub reduction_vs_chrome_400b_x: f64,
    pub reduction_vs_chrome_800b_x: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdBlockBench {
    pub total_lookups: usize,
    pub blocked_count: usize,
    pub allowed_count: usize,
    pub elapsed_ms: f64,
    pub ns_per_lookup: f64,
    pub lookups_per_sec: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MobileRenderBench {
    pub viewport_logical: String,
    pub viewport_physical: String,
    pub dom_nodes: u32,
    pub total_display_commands: usize,
    pub drawn_commands: usize,
    pub culled_commands: usize,
    pub cold_parse_ms: f64,
    pub cold_style_ms: f64,
    pub cold_layout_ms: f64,
    pub cold_display_list_ms: f64,
    pub cold_raster_ms: f64,
    pub cold_total_ms: f64,
    pub warm_raster_avg_ms: f64,
    pub warm_raster_best_ms: f64,
    pub warm_fps_headroom: f64,
    pub engine_plus_renderer_est_mb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserRssBench {
    pub vm_rss_mb: f64,
    pub vm_hwm_mb: f64,
    pub chrome_baseline_low_mb: f64,
    pub chrome_baseline_typical_mb: f64,
    pub reduction_vs_chrome_low_x: f64,
    pub reduction_vs_chrome_typical_x: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchEngineBench {
    pub shard_count: u32,
    pub input_docs: usize,
    pub indexed_docs: u64,
    pub deduplicated_docs: u64,
    pub unique_domains: u64,
    pub ingest_and_commit_ms: f64,
    pub ingest_docs_per_sec: f64,
    pub index_disk_bytes: u64,
    pub index_disk_mb: f64,
    pub bytes_per_indexed_doc: f64,
    pub simhash_docs_per_sec: f64,
    pub simhash_ns_per_doc: f64,
    pub pagerank_iterations: u32,
    pub pagerank_ms: f64,
    pub query_count: usize,
    pub query_p50_ms: f64,
    pub query_p95_ms: f64,
    pub query_p99_ms: f64,
    pub query_qps: f64,
}

/// Benchmark E: Head-to-head `kestrel-js` vs `boa_engine` startup, RAM, Shapes, IC & throughput.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KestrelJsVsBoaBench {
    pub kestrel_idle_bytes: usize,
    pub kestrel_idle_kib: f64,
    pub kestrel_cold_start_us: f64,
    pub boa_cold_start_us: f64,
    pub startup_speedup_x: f64,
    pub kestrel_hot_loop_ms: f64,
    pub boa_hot_loop_ms: f64,
    pub kestrel_ic_hits: u64,
    pub kestrel_ic_misses: u64,
    pub kestrel_ic_hit_rate_pct: f64,
    pub kestrel_shapes_for_5k_objs: usize,
    pub kestrel_dom_page_bytes: usize,
    pub boa_dom_page_bytes: usize,
    pub page_ram_reduction_vs_boa_x: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkSuiteReport {
    pub build_profile: String,
    pub idle_hybrid_shield: IdleHybridShieldBench,
    pub youtube_reddit_shield: YoutubeRedditShieldBench,
    pub zero_copy_mobile_render: ZeroCopyMobileRenderBench,
    pub js_hibernation: JsHibernationBench,
    pub kestrel_js_vs_boa: KestrelJsVsBoaBench,
    pub arena_dom: ArenaDomBench,
    pub adblock: AdBlockBench,
    pub mobile_render: MobileRenderBench,
    pub browser_rss: BrowserRssBench,
    pub search_engine: SearchEngineBench,
    pub final_process_memory: ProcessMemory,
}

/// Runs the complete Kestrel v2 Mobile Performance & Global Web Compatibility Benchmark Suite.
pub fn run_benchmarks(
    search_doc_count: usize,
    json_out: Option<&Path>,
) -> Result<BenchmarkSuiteReport> {
    let build_profile = if cfg!(debug_assertions) {
        "debug".to_string()
    } else {
        "release".to_string()
    };

    // -------------------------------------------------------------------------
    // Benchmark A: Idle Hybrid Shield Footprint (BEFORE any Lite render/network/search)
    // -------------------------------------------------------------------------
    let adblock_engine = AdBlockEngine::new();
    let cosmetic_engine = CosmeticFilterEngine::new();
    let mut mobile_renderer = KestrelRenderer::new_mobile_low_ram();

    let adblock_idle_bytes = adblock_engine.estimated_memory_bytes();
    let cosmetic_idle_bytes = cosmetic_engine.estimated_memory_bytes();
    let mobile_renderer_idle_bytes = mobile_renderer.estimated_memory_bytes();
    let total_rust_idle_core_bytes =
        adblock_idle_bytes + cosmetic_idle_bytes + mobile_renderer_idle_bytes;
    let total_rust_idle_core_kib = total_rust_idle_core_bytes as f64 / 1024.0;
    let under_100_kib_budget = total_rust_idle_core_bytes < IDLE_RUST_CORE_BUDGET_BYTES;

    let idle_mem = ProcessMemory::current();
    let idle_process_vm_rss_mb = idle_mem.vm_rss_mb();
    let idle_process_vm_hwm_mb = idle_mem.vm_hwm_mb();

    ensure!(
        mobile_renderer_idle_bytes == 0,
        "KestrelRenderer::new_mobile_low_ram() must allocate 0 idle bytes, got {mobile_renderer_idle_bytes}"
    );
    ensure!(
        under_100_kib_budget,
        "Idle Rust hybrid core ({total_rust_idle_core_bytes} B / {total_rust_idle_core_kib:.1} KiB) exceeded 100 KiB target"
    );

    let idle_hybrid_shield = IdleHybridShieldBench {
        adblock_idle_bytes,
        cosmetic_idle_bytes,
        mobile_renderer_idle_bytes,
        total_rust_idle_core_bytes,
        total_rust_idle_core_kib,
        under_100_kib_budget,
        idle_process_vm_rss_mb,
        idle_process_vm_hwm_mb,
        old_eager_startup_baseline_mb: CHROME_MOBILE_RSS_TYPICAL_MB,
        idle_rss_reduction_vs_old_x: CHROME_MOBILE_RSS_TYPICAL_MB
            / idle_process_vm_rss_mb.max(0.1),
    };

    // -------------------------------------------------------------------------
    // Benchmark B: YouTube & Reddit Zero-Breakage Shield Suite
    // -------------------------------------------------------------------------
    let youtube_reddit_shield =
        run_youtube_reddit_shield_benchmark(&adblock_engine, &cosmetic_engine)?;

    // -------------------------------------------------------------------------
    // Benchmark 2 (Legacy): Global AdBlock Shield Throughput (100,000 URLs)
    // -------------------------------------------------------------------------
    let adblock_corpus: [(&str, ResourceType); 16] = [
        ("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", ResourceType::Script),
        ("https://www.google-analytics.com/analytics.js", ResourceType::Script),
        ("https://doubleclick.net/gampad/ads?sz=320x50", ResourceType::Image),
        ("https://connect.facebook.net/en_US/fbevents.js", ResourceType::Script),
        ("https://cdn.taboola.com/libtrc/loader.js", ResourceType::Script),
        ("https://mc.yandex.ru/metrika/tag.js", ResourceType::Script),
        ("https://bat.bing.com/bat.js", ResourceType::Script),
        ("https://static.hotjar.com/c/hotjar-1234.js", ResourceType::Script),
        ("https://news.example.org/styles/mobile.css", ResourceType::Stylesheet),
        ("https://istanbul.example.tr/makale/rust-tarayici", ResourceType::Document),
        ("https://cdn.example.org/images/hero-480.webp", ResourceType::Image),
        ("https://docs.rs/taffy/latest/taffy/index.html", ResourceType::Document),
        ("https://static.example.org/app/main.js", ResourceType::Script),
        ("https://images.example.de/muenchen/photo.jpg", ResourceType::Image),
        ("https://api.kestrel.dev/v1/search?q=rust", ResourceType::Xhr),
        ("https://fonts.example.org/noto-sans.ttf", ResourceType::Font),
    ];
    let total_lookups = 100_000usize;
    let mut blocked_count = 0usize;
    let ab_start = Instant::now();
    for i in 0..total_lookups {
        let (url, rt) = adblock_corpus[i & 15];
        let decision = black_box(adblock_engine.check(url, Some("news.example.org"), rt));
        if decision.is_blocked() {
            blocked_count += 1;
        }
    }
    let ab_elapsed = ab_start.elapsed();
    let ab_elapsed_ms = ab_elapsed.as_secs_f64() * 1000.0;
    let ns_per_lookup = ab_elapsed.as_nanos() as f64 / total_lookups as f64;
    let adblock = AdBlockBench {
        total_lookups,
        blocked_count,
        allowed_count: total_lookups - blocked_count,
        elapsed_ms: ab_elapsed_ms,
        ns_per_lookup,
        lookups_per_sec: total_lookups as f64 / ab_elapsed.as_secs_f64().max(1e-9),
    };

    // -------------------------------------------------------------------------
    // Benchmark D1 (Legacy Bench 1 upgraded): 10,000-node Arena DOM (auto shrink_to_fit)
    // -------------------------------------------------------------------------
    let large_html = generate_large_dom_html(5_000);
    let parse_start = Instant::now();
    let dom_10k = ArenaDom::parse_html(&large_html);
    let parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;
    let node_count = dom_10k.node_count();
    let nodes_capacity = dom_10k.nodes_capacity();
    let spare_node_capacity = dom_10k.spare_node_capacity();
    let est_dom_bytes = dom_10k.estimated_memory_bytes();
    let bytes_per_node = est_dom_bytes as f64 / node_count.max(1) as f64;
    ensure!(
        spare_node_capacity == 0,
        "ArenaDom::parse_html must auto shrink_to_fit() to 0 spare node capacity, got {spare_node_capacity}"
    );
    let arena_dom = ArenaDomBench {
        dom_node_struct_bytes: std::mem::size_of::<DomNode>(),
        node_count,
        nodes_capacity,
        spare_node_capacity,
        parse_ms,
        estimated_memory_bytes: est_dom_bytes,
        estimated_memory_mb: est_dom_bytes as f64 / (1024.0 * 1024.0),
        bytes_per_node,
        reduction_vs_chrome_400b_x: CHROME_DOM_BYTES_PER_NODE_LOW / bytes_per_node.max(1.0),
        reduction_vs_chrome_800b_x: CHROME_DOM_BYTES_PER_NODE_HIGH / bytes_per_node.max(1.0),
    };
    drop(dom_10k);
    drop(large_html);

    // -------------------------------------------------------------------------
    // Benchmark D2: EnginePage::hibernate_js() & trim_memory()
    // -------------------------------------------------------------------------
    let js_hibernation = run_js_hibernation_benchmark()?;

    // -------------------------------------------------------------------------
    // Benchmark C: Zero-Copy Mobile Software Render (`rasterize_into_slice` @ 1.5x DPR)
    // -------------------------------------------------------------------------
    let zero_copy_mobile_render = run_zero_copy_mobile_render_benchmark(&mut mobile_renderer)?;
    drop(mobile_renderer);

    // -------------------------------------------------------------------------
    // Benchmark 3 (Legacy): Mobile CSS Flexbox+Grid Layout + Viewport-Culled HiDPI Render
    // -------------------------------------------------------------------------
    // Keep a real KestrelNetClient alive alongside BrowserEngine + KestrelRenderer so Bench 4
    // reflects a complete, live mobile browser session's resident memory!
    let _live_net = KestrelNetClient::new(NetClientConfig::default())?;
    let viewport = Viewport::new(390, 844, 2.0); // 780x1688 physical HiDPI mobile display
    let renderer = Arc::new(Mutex::new(KestrelRenderer::new()));
    let engine = BrowserEngine::with_text_measurer(
        EngineConfig {
            enable_js: true,
            dark_mode: false,
            ..EngineConfig::default()
        },
        Arc::new(SharedRendererMeasurer::new(Arc::clone(&renderer))),
    );
    let mobile_html = generate_realistic_mobile_portal_html(240);

    let cold_page = engine.load_html(
        "https://kestrel.dev/mobile-bench",
        &mobile_html,
        &[],
        &[],
        viewport,
    );
    let cold_raster_start = Instant::now();
    let (cold_frame, cold_stats) = {
        let mut guard = renderer.lock();
        let f = guard.rasterize_frame(
            &cold_page.display_list,
            &ImageStore::new(),
            viewport,
            0.0,
            1.0,
        )?;
        let st = guard.last_frame_stats();
        (f, st)
    };
    let cold_raster_ms = cold_raster_start.elapsed().as_secs_f64() * 1000.0;

    // Steady-state scroll / repaint across 24 frames with warm LRU glyph cache.
    let warm_frames = 24usize;
    let mut warm_sum_ms = 0.0f64;
    let mut warm_best_ms = f64::INFINITY;
    {
        let mut guard = renderer.lock();
        for i in 0..warm_frames {
            let scroll_y = (i as f32) * 48.0;
            let t0 = Instant::now();
            let frame = black_box(guard.rasterize_frame(
                &cold_page.display_list,
                &ImageStore::new(),
                viewport,
                scroll_y,
                1.0,
            )?);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            warm_sum_ms += ms;
            warm_best_ms = warm_best_ms.min(ms);
            drop(frame);
        }
    }
    let warm_raster_avg_ms = warm_sum_ms / warm_frames as f64;
    let engine_plus_renderer_bytes =
        cold_page.estimated_memory_bytes() + renderer.lock().estimated_memory_bytes();

    let cold_total_ms = cold_page.metrics.parse_ms
        + cold_page.metrics.style_ms
        + cold_page.metrics.layout_ms
        + cold_page.metrics.paint_ms
        + cold_raster_ms;

    let mobile_render = MobileRenderBench {
        viewport_logical: format!("{}x{} @{:.1}x", viewport.width, viewport.height, viewport.dpr),
        viewport_physical: format!("{}x{}", cold_frame.width, cold_frame.height),
        dom_nodes: cold_page.metrics.dom_nodes,
        total_display_commands: cold_stats.total_commands,
        drawn_commands: cold_stats.drawn_commands,
        culled_commands: cold_stats.culled_commands,
        cold_parse_ms: cold_page.metrics.parse_ms,
        cold_style_ms: cold_page.metrics.style_ms,
        cold_layout_ms: cold_page.metrics.layout_ms,
        cold_display_list_ms: cold_page.metrics.paint_ms,
        cold_raster_ms,
        cold_total_ms,
        warm_raster_avg_ms,
        warm_raster_best_ms: warm_best_ms,
        warm_fps_headroom: 1000.0 / warm_raster_avg_ms.max(0.001),
        engine_plus_renderer_est_mb: engine_plus_renderer_bytes as f64 / (1024.0 * 1024.0),
    };

    // -------------------------------------------------------------------------
    // Benchmark 4 (Legacy): Process Resident RAM (`VmRSS`) with live mobile page + HiDPI frame
    // -------------------------------------------------------------------------
    // Snapshot BEFORE initializing the server-side 4-shard Tantivy search index!
    let _keep_alive = (&cold_page, &cold_frame, &renderer, &adblock_engine, &_live_net);
    let browser_mem = ProcessMemory::current();
    let vm_rss_mb = browser_mem.vm_rss_mb();
    let browser_rss = BrowserRssBench {
        vm_rss_mb,
        vm_hwm_mb: browser_mem.vm_hwm_mb(),
        chrome_baseline_low_mb: CHROME_MOBILE_RSS_LOW_MB,
        chrome_baseline_typical_mb: CHROME_MOBILE_RSS_TYPICAL_MB,
        reduction_vs_chrome_low_x: CHROME_MOBILE_RSS_LOW_MB / vm_rss_mb.max(0.1),
        reduction_vs_chrome_typical_x: CHROME_MOBILE_RSS_TYPICAL_MB / vm_rss_mb.max(0.1),
    };
    drop(cold_frame);
    drop(cold_page);
    drop(renderer);

    // -------------------------------------------------------------------------
    // Benchmark E: Head-to-Head `kestrel-js` vs `boa_engine` Startup, RAM, Shapes, IC
    // -------------------------------------------------------------------------
    let kestrel_js_vs_boa = run_kestrel_js_vs_boa_benchmark()?;

    // -------------------------------------------------------------------------
    // Benchmark 5 (D3): Sharded Global Search Engine (10,000 multilingual docs across 4 shards)
    // -------------------------------------------------------------------------
    let search_engine = run_search_benchmark(search_doc_count.max(100))?;
    let final_process_memory = ProcessMemory::current();

    let report = BenchmarkSuiteReport {
        build_profile,
        idle_hybrid_shield,
        youtube_reddit_shield,
        zero_copy_mobile_render,
        js_hibernation,
        kestrel_js_vs_boa,
        arena_dom,
        adblock,
        mobile_render,
        browser_rss,
        search_engine,
        final_process_memory,
    };

    if let Some(out_path) = json_out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(out_path, serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("failed to write benchmark JSON `{}`", out_path.display()))?;
    }

    Ok(report)
}

#[derive(Clone, Copy)]
enum SiteGroup {
    YouTube,
    Reddit,
}

fn run_youtube_reddit_shield_benchmark(
    adblock: &AdBlockEngine,
    cosmetic: &CosmeticFilterEngine,
) -> Result<YoutubeRedditShieldBench> {
    let yt_page = Some("https://m.youtube.com/watch?v=dQw4w9WgXcQ");
    let reddit_page = Some("https://www.reddit.com/r/rust/");

    // (group, url, page_url, resource_type, expected_blocked)
    let corpus: &[(SiteGroup, &str, Option<&str>, ResourceType, bool)] = &[
        // --- YouTube ads & telemetry (MUST BLOCK: 13 cases) ---
        (SiteGroup::YouTube, "https://googleads.g.doubleclick.net/pagead/id", yt_page, ResourceType::Xhr, true),
        (SiteGroup::YouTube, "https://ad.doubleclick.net/ddm/activity/src=123", yt_page, ResourceType::Image, true),
        (SiteGroup::YouTube, "https://static.doubleclick.net/instream/ad_status.js", yt_page, ResourceType::Script, true),
        (SiteGroup::YouTube, "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", yt_page, ResourceType::Script, true),
        (SiteGroup::YouTube, "https://tpc.googlesyndication.com/sodar/sodar2.js", yt_page, ResourceType::Script, true),
        (SiteGroup::YouTube, "https://fundingchoicesmessages.google.com/i/pub-12345?ers=1", yt_page, ResourceType::Script, true),
        (SiteGroup::YouTube, "https://s0.2mdn.net/ads/richmedia/studio/creative.js", yt_page, ResourceType::Script, true),
        (SiteGroup::YouTube, "https://www.youtube.com/pagead/adview?ai=xyz&sigh=1", yt_page, ResourceType::Image, true),
        (SiteGroup::YouTube, "https://m.youtube.com/api/stats/ads?adformat=15_2_1", yt_page, ResourceType::Xhr, true),
        (SiteGroup::YouTube, "https://www.youtube.com/ptracking?html5=1&video_id=dQw4w9WgXcQ", yt_page, ResourceType::Xhr, true),
        (SiteGroup::YouTube, "https://m.youtube.com/get_midroll_info?v=dQw4w9WgXcQ", yt_page, ResourceType::Xhr, true),
        (SiteGroup::YouTube, "https://m.youtube.com/youtubei/v1/log_event?alt=json", yt_page, ResourceType::Xhr, true),
        (SiteGroup::YouTube, "https://ads.youtube.com/track", yt_page, ResourceType::Other, true),
        // --- YouTube core player, video streams, thumbnails, API & login (MUST ALLOW: 13 cases) ---
        (SiteGroup::YouTube, "https://www.youtube.com/", yt_page, ResourceType::Document, false),
        (SiteGroup::YouTube, "https://m.youtube.com/watch?v=dQw4w9WgXcQ", yt_page, ResourceType::Document, false),
        (SiteGroup::YouTube, "https://rr1---sn-4g5e6nsz.googlevideo.com/videoplayback?expire=1760000000&itag=248&mime=video/webm", yt_page, ResourceType::Media, false),
        (SiteGroup::YouTube, "https://rr3---sn-uxaxjvhxbt2u-j5pe.googlevideo.com/videoplayback?itag=251&range=0-65535", yt_page, ResourceType::Xhr, false),
        (SiteGroup::YouTube, "https://ytimg.com/s/player/a1b2c3d4/base.js", yt_page, ResourceType::Script, false),
        (SiteGroup::YouTube, "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg", yt_page, ResourceType::Image, false),
        (SiteGroup::YouTube, "https://yt3.ggpht.com/ytc/AIdro_k12345=s88-c-k-c0x00ffffff-no-rj", yt_page, ResourceType::Image, false),
        (SiteGroup::YouTube, "https://m.youtube.com/youtubei/v1/player?prettyPrint=false", yt_page, ResourceType::Xhr, false),
        (SiteGroup::YouTube, "https://m.youtube.com/youtubei/v1/next?prettyPrint=false", yt_page, ResourceType::Xhr, false),
        (SiteGroup::YouTube, "https://m.youtube.com/youtubei/v1/browse?prettyPrint=false", yt_page, ResourceType::Xhr, false),
        (SiteGroup::YouTube, "https://www.youtube.com/youtubei/v1/search?prettyPrint=false", yt_page, ResourceType::Xhr, false),
        (SiteGroup::YouTube, "https://accounts.google.com/ServiceLogin?service=youtube", yt_page, ResourceType::Document, false),
        (SiteGroup::YouTube, "https://www.gstatic.com/youtube/img/branding/favicon/favicon_144x144.png", yt_page, ResourceType::Image, false),
        // --- Reddit ads & telemetry (MUST BLOCK: 11 cases) ---
        (SiteGroup::Reddit, "https://events.reddit.com/v2", reddit_page, ResourceType::Xhr, true),
        (SiteGroup::Reddit, "https://events.redditmedia.com/v2", reddit_page, ResourceType::Xhr, true),
        (SiteGroup::Reddit, "https://alb.reddit.com/rp.gif?v=1", reddit_page, ResourceType::Image, true),
        (SiteGroup::Reddit, "https://e.reddit.com/pixel", reddit_page, ResourceType::Image, true),
        (SiteGroup::Reddit, "https://out.reddit.com/t3_abc123?url=https%3A%2F%2Frust-lang.org", reddit_page, ResourceType::Other, true),
        (SiteGroup::Reddit, "https://pixel.redditmedia.com/pixel/of_destiny.png", reddit_page, ResourceType::Image, true),
        (SiteGroup::Reddit, "https://w3-reporting.reddit.com/reports", reddit_page, ResourceType::Xhr, true),
        (SiteGroup::Reddit, "https://d.reddit.com/v1/events", reddit_page, ResourceType::Xhr, true),
        (SiteGroup::Reddit, "https://ad-delivery.net/px.gif", reddit_page, ResourceType::Image, true),
        (SiteGroup::Reddit, "https://ads.reddit.com/campaign/123", reddit_page, ResourceType::Xhr, true),
        (SiteGroup::Reddit, "https://www.reddit.com/svc/shreddit/events?source=feed", reddit_page, ResourceType::Xhr, true),
        // --- Reddit feed, video/images, static assets & OAuth (MUST ALLOW: 11 cases) ---
        (SiteGroup::Reddit, "https://reddit.com/", reddit_page, ResourceType::Document, false),
        (SiteGroup::Reddit, "https://www.reddit.com/r/rust/", reddit_page, ResourceType::Document, false),
        (SiteGroup::Reddit, "https://old.reddit.com/r/rust/comments/1abcde/kestrel_browser/", reddit_page, ResourceType::Document, false),
        (SiteGroup::Reddit, "https://i.redd.it/abc123456.jpg", reddit_page, ResourceType::Image, false),
        (SiteGroup::Reddit, "https://v.redd.it/xyz987654/DASH_720.mp4", reddit_page, ResourceType::Media, false),
        (SiteGroup::Reddit, "https://preview.redd.it/img123.png?width=640&format=png", reddit_page, ResourceType::Image, false),
        (SiteGroup::Reddit, "https://external-preview.redd.it/ext999.jpg", reddit_page, ResourceType::Image, false),
        (SiteGroup::Reddit, "https://styles.redditmedia.com/t5_2s7lj/styles/communityIcon.png", reddit_page, ResourceType::Image, false),
        (SiteGroup::Reddit, "https://www.redditstatic.com/shreddit/assets/main.js", reddit_page, ResourceType::Script, false),
        (SiteGroup::Reddit, "https://oauth.reddit.com/api/v1/me", reddit_page, ResourceType::Xhr, false),
        (SiteGroup::Reddit, "https://gateway.reddit.com/desktopapi/v1/subreddits/rust", reddit_page, ResourceType::Xhr, false),
    ];

    let mut youtube_ads_blocked = 0usize;
    let mut youtube_ads_expected = 0usize;
    let mut youtube_media_allowed = 0usize;
    let mut youtube_media_expected = 0usize;
    let mut reddit_ads_blocked = 0usize;
    let mut reddit_ads_expected = 0usize;
    let mut reddit_media_allowed = 0usize;
    let mut reddit_media_expected = 0usize;
    let mut false_blocks = 0usize;
    let mut missed_blocks = 0usize;

    for &(group, url, page, rt, expected_block) in corpus {
        let is_blocked = adblock.check_url_fast(url, page, rt).is_some();
        match (group, expected_block) {
            (SiteGroup::YouTube, true) => {
                youtube_ads_expected += 1;
                if is_blocked {
                    youtube_ads_blocked += 1;
                } else {
                    missed_blocks += 1;
                }
            }
            (SiteGroup::YouTube, false) => {
                youtube_media_expected += 1;
                if !is_blocked {
                    youtube_media_allowed += 1;
                } else {
                    false_blocks += 1;
                }
            }
            (SiteGroup::Reddit, true) => {
                reddit_ads_expected += 1;
                if is_blocked {
                    reddit_ads_blocked += 1;
                } else {
                    missed_blocks += 1;
                }
            }
            (SiteGroup::Reddit, false) => {
                reddit_media_expected += 1;
                if !is_blocked {
                    reddit_media_allowed += 1;
                } else {
                    false_blocks += 1;
                }
            }
        }
    }

    let corpus_cases = corpus.len();
    let correct = corpus_cases - false_blocks - missed_blocks;
    let accuracy_pct = (correct as f64 / corpus_cases as f64) * 100.0;
    ensure!(
        false_blocks == 0 && missed_blocks == 0,
        "YouTube/Reddit shield accuracy check failed: false_blocks={false_blocks}, missed_blocks={missed_blocks}"
    );

    // Warm up then time 2,500 passes across all 48 URLs (= 120,000 `check_url_fast` calls).
    for _ in 0..100 {
        for &(_, url, page, rt, _) in corpus {
            let _ = black_box(adblock.check_url_fast(url, page, rt));
        }
    }
    let passes = 2_500usize;
    let fast_lookup_total = passes * corpus_cases;
    let mut fast_blocked_sum = 0usize;
    let fast_start = Instant::now();
    for _ in 0..passes {
        for &(_, url, page, rt, _) in corpus {
            if black_box(adblock.check_url_fast(url, page, rt)).is_some() {
                fast_blocked_sum += 1;
            }
        }
    }
    let fast_elapsed = fast_start.elapsed();
    black_box(fast_blocked_sum);
    let fast_lookup_elapsed_ms = fast_elapsed.as_secs_f64() * 1000.0;
    let fast_lookup_ns = fast_elapsed.as_nanos() as f64 / fast_lookup_total as f64;
    let fast_lookups_per_sec = fast_lookup_total as f64 / fast_elapsed.as_secs_f64().max(1e-9);

    // CosmeticFilterEngine verification (YouTube + Reddit + zero-breakage safety invariant).
    let yt_css = cosmetic.cosmetic_css_for_host("m.youtube.com");
    let reddit_css = cosmetic.cosmetic_css_for_host("www.reddit.com");
    let yt_selectors = cosmetic.selectors_for_host("m.youtube.com");
    let reddit_selectors = cosmetic.selectors_for_host("www.reddit.com");

    let mut cosmetic_safe_zero_breakage = yt_css.contains("ytd-ad-slot-renderer")
        && yt_css.contains("ytm-ad-slot-renderer")
        && reddit_css.contains("shreddit-ad-post")
        && reddit_css.contains("[data-testid=\"promoted-post\"]")
        && cosmetic.has_site_specific_rules("m.youtube.com")
        && cosmetic.has_site_specific_rules("www.reddit.com");

    for sel in yt_selectors.iter().chain(reddit_selectors.iter()) {
        if matches!(
            sel.as_str(),
            "video" | "main" | "article" | "nav" | "header" | "footer" | "body" | "html"
        ) || sel.contains("ytp-chrome-controls")
            || sel.contains("html5-main-video")
        {
            cosmetic_safe_zero_breakage = false;
        }
    }
    ensure!(
        cosmetic_safe_zero_breakage,
        "CosmeticFilterEngine failed YouTube/Reddit zero-breakage safety verification"
    );

    let cos_iters = 2_000usize;
    let cos_start = Instant::now();
    for i in 0..cos_iters {
        let host = if i % 2 == 0 {
            "m.youtube.com"
        } else {
            "www.reddit.com"
        };
        let css = black_box(cosmetic.cosmetic_css_for_host(host));
        black_box(css.len());
    }
    let cosmetic_us_per_call =
        cos_start.elapsed().as_nanos() as f64 / (cos_iters as f64 * 1_000.0);

    // Privacy URL tracking-parameter stripper verification + throughput.
    let tracking_cases: &[(&str, &str, usize)] = &[
        (
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&si=AbCdEf123456&t=42s&list=PL123&utm_source=share",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s&list=PL123",
            2,
        ),
        (
            "https://www.reddit.com/r/rust/comments/123/post/?share_id=abc123&rdt_cid=999&sort=top",
            "https://www.reddit.com/r/rust/comments/123/post/?sort=top",
            2,
        ),
        (
            "https://news.example.com/article?utm_source=twitter&utm_medium=social&fbclid=IwAR123&gclid=Cj0KCQ&page=3#comments",
            "https://news.example.com/article?page=3#comments",
            4,
        ),
        (
            "https://rr1---sn.googlevideo.com/videoplayback?expire=1760000000&sig=AB%2FCD%3D%3D&itag=248",
            "https://rr1---sn.googlevideo.com/videoplayback?expire=1760000000&sig=AB%2FCD%3D%3D&itag=248",
            0,
        ),
    ];

    let mut tracking_cases_passed = 0usize;
    let mut total_tracking_params_stripped = 0usize;
    for &(input, expected_out, expected_stripped) in tracking_cases {
        let (cleaned, stripped) = strip_tracking_params(input);
        if cleaned == expected_out && stripped == expected_stripped {
            tracking_cases_passed += 1;
        }
        total_tracking_params_stripped += stripped;
    }
    ensure!(
        tracking_cases_passed == tracking_cases.len(),
        "strip_tracking_params failed ({tracking_cases_passed}/{} passed)",
        tracking_cases.len()
    );

    let strip_iters = 5_000usize;
    let strip_total = strip_iters * tracking_cases.len();
    let strip_start = Instant::now();
    for _ in 0..strip_iters {
        for &(input, _, _) in tracking_cases {
            let res = black_box(strip_tracking_params(input));
            black_box(res.1);
        }
    }
    let strip_params_ns_per_url = strip_start.elapsed().as_nanos() as f64 / strip_total as f64;

    Ok(YoutubeRedditShieldBench {
        corpus_cases,
        youtube_ads_blocked,
        youtube_ads_expected,
        youtube_media_allowed,
        youtube_media_expected,
        reddit_ads_blocked,
        reddit_ads_expected,
        reddit_media_allowed,
        reddit_media_expected,
        false_blocks,
        missed_blocks,
        accuracy_pct,
        fast_lookup_total,
        fast_lookup_elapsed_ms,
        fast_lookup_ns,
        fast_lookups_per_sec,
        youtube_cosmetic_css_bytes: yt_css.len(),
        youtube_cosmetic_selectors: yt_selectors.len(),
        reddit_cosmetic_css_bytes: reddit_css.len(),
        reddit_cosmetic_selectors: reddit_selectors.len(),
        cosmetic_us_per_call,
        cosmetic_safe_zero_breakage,
        tracking_cases_passed,
        tracking_cases_total: tracking_cases.len(),
        total_tracking_params_stripped,
        strip_params_ns_per_url,
    })
}

fn run_zero_copy_mobile_render_benchmark(
    mobile_renderer: &mut KestrelRenderer,
) -> Result<ZeroCopyMobileRenderBench> {
    let mobile_vp = Viewport::new(360, 800, 3.0); // 1080x2400 uncapped -> 540x1200 @ 1.5x cap
    let uncapped_w = mobile_vp.physical_width();
    let uncapped_h = mobile_vp.physical_height();
    let (capped_w, capped_h) = mobile_renderer.effective_physical_size(mobile_vp);
    let effective_dpr = mobile_renderer.effective_dpr(mobile_vp.dpr);

    let uncapped_framebuffer_bytes = (uncapped_w as usize) * (uncapped_h as usize) * 4;
    let capped_framebuffer_bytes = (capped_w as usize) * (capped_h as usize) * 4;
    let framebuffer_reduction_x =
        uncapped_framebuffer_bytes as f64 / capped_framebuffer_bytes.max(1) as f64;

    ensure!(
        (effective_dpr - MOBILE_MAX_SOFTWARE_DPR).abs() < 1e-4,
        "expected effective_dpr == {MOBILE_MAX_SOFTWARE_DPR}, got {effective_dpr}"
    );
    ensure!(
        capped_w == 540 && capped_h == 1200,
        "expected capped physical size 540x1200 for 360x800@3x, got {capped_w}x{capped_h}"
    );

    let portal_html = generate_realistic_mobile_portal_html(120);
    let lite_engine = BrowserEngine::with_config(EngineConfig {
        enable_js: false,
        dark_mode: false,
        ..EngineConfig::default()
    });
    let page = lite_engine.load_html(
        "https://kestrel.dev/lite-zero-copy",
        &portal_html,
        &[],
        &[],
        mobile_vp,
    );

    // Single caller-owned slice simulating Android JNI `ByteBuffer.allocateDirect`.
    let mut direct_slice = vec![0u8; capped_framebuffer_bytes];
    let empty_images = ImageStore::new();

    let cold_start = Instant::now();
    let (out_w, out_h) = mobile_renderer.rasterize_into_slice(
        &page.display_list,
        &empty_images,
        mobile_vp,
        0.0,
        0.0,
        1.0,
        &mut direct_slice,
    )?;
    let cold_slice_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    ensure!(
        out_w == capped_w && out_h == capped_h,
        "rasterize_into_slice dimension mismatch: expected {capped_w}x{capped_h}, got {out_w}x{out_h}"
    );

    let bg = [
        direct_slice[0],
        direct_slice[1],
        direct_slice[2],
        direct_slice[3],
    ];
    let non_background_pixels = direct_slice
        .chunks_exact(4)
        .filter(|px| *px != bg)
        .count();
    ensure!(
        non_background_pixels > 10_000,
        "zero-copy mobile render appears blank ({non_background_pixels} non-bg pixels)"
    );

    // Warm 24-frame scroll pass directly into the same caller-owned slice (0 heap allocs/frame).
    let warm_frames = 24usize;
    let mut warm_sum_ms = 0.0f64;
    let mut warm_best_ms = f64::INFINITY;
    for i in 0..warm_frames {
        let scroll_y = (i as f32) * 44.0;
        let t0 = Instant::now();
        let dims = black_box(mobile_renderer.rasterize_into_slice(
            &page.display_list,
            &empty_images,
            mobile_vp,
            0.0,
            scroll_y,
            1.0,
            &mut direct_slice,
        )?);
        black_box(dims);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        warm_sum_ms += ms;
        warm_best_ms = warm_best_ms.min(ms);
    }
    let warm_slice_avg_ms = warm_sum_ms / warm_frames as f64;
    let warm_slice_fps_headroom = 1000.0 / warm_slice_avg_ms.max(0.001);
    let active_renderer_bytes = mobile_renderer.estimated_memory_bytes();

    // Aggressive trim must drop renderer RAM completely back to 0 B!
    mobile_renderer.trim_memory_aggressive();
    let post_trim_renderer_bytes = mobile_renderer.estimated_memory_bytes();
    ensure!(
        post_trim_renderer_bytes == 0,
        "trim_memory_aggressive() must drop renderer RAM to 0 bytes, got {post_trim_renderer_bytes}"
    );

    Ok(ZeroCopyMobileRenderBench {
        viewport_logical: format!(
            "{}x{} @{:.1}x",
            mobile_vp.width, mobile_vp.height, mobile_vp.dpr
        ),
        uncapped_physical: format!("{uncapped_w}x{uncapped_h}"),
        capped_physical: format!("{capped_w}x{capped_h}"),
        max_software_dpr: MOBILE_MAX_SOFTWARE_DPR,
        effective_dpr,
        uncapped_framebuffer_bytes,
        capped_framebuffer_bytes,
        uncapped_framebuffer_mb: uncapped_framebuffer_bytes as f64 / 1_000_000.0,
        capped_framebuffer_mb: capped_framebuffer_bytes as f64 / 1_000_000.0,
        framebuffer_reduction_x,
        cold_slice_ms,
        warm_slice_avg_ms,
        warm_slice_best_ms: warm_best_ms,
        warm_slice_fps_headroom,
        active_renderer_bytes,
        post_trim_renderer_bytes,
        non_background_pixels,
    })
}

fn run_js_hibernation_benchmark() -> Result<JsHibernationBench> {
    let vp = Viewport::new(360, 800, 1.5);
    let html = r#"<!DOCTYPE html>
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>Kestrel JS Hibernation Benchmark</title>
  <style>
    body { margin: 0; padding: 12px; background-color: #0f172a; color: #f8fafc; font-size: 14px; }
    .card { background-color: #1e293b; border-radius: 10px; padding: 12px; margin-bottom: 8px; }
    a { color: #38bdf8; }
  </style>
</head>
<body>
  <div class="card">
    <h1>Kestrel v2 Hybrid Engine</h1>
    <p id="status">Pending JS...</p>
    <a href="https://kestrel.dev/docs">Read Docs</a>
  </div>
  <script>
    var el = document.getElementById("status");
    if (el) { el.textContent = "Hydrated by Boa JS"; }
  </script>
</body>
</html>"#;

    let engine = BrowserEngine::with_config(EngineConfig {
        enable_js: true,
        dark_mode: true,
        ..EngineConfig::default()
    });
    let mut page = engine.load_html("https://kestrel.dev/js-hibernate", html, &[], &[], vp);

    let has_active_js_before = page.has_active_js();
    let dom_nodes_before = page.dom_node_count();
    let display_commands_before = page.display_list.commands.len();
    let hitboxes_before = page.hitboxes().len();
    let mem_before_hibernate_bytes = page.estimated_memory_bytes();

    let t0 = Instant::now();
    page.hibernate_js();
    let hibernate_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let has_active_js_after = page.has_active_js();
    let mem_after_hibernate_bytes = page.estimated_memory_bytes();
    let bytes_reclaimed_by_hibernate =
        mem_before_hibernate_bytes.saturating_sub(mem_after_hibernate_bytes);

    page.trim_memory();
    let mem_after_trim_bytes = page.estimated_memory_bytes();
    let total_bytes_reclaimed = mem_before_hibernate_bytes.saturating_sub(mem_after_trim_bytes);

    // Confirm DOM text mutated by JS, DisplayList, and hitboxes survived hibernation + trim intact!
    let status_preserved = page
        .dom()
        .get_element_by_id("status")
        .and_then(|id| page.dom().node(id).first_child())
        .map(|cid| match &page.dom().node(cid).kind {
            NodeKind::Text(t) => t.as_str() == "Hydrated by Boa JS",
            _ => false,
        })
        .unwrap_or(false);

    let dom_and_display_list_preserved = status_preserved
        && page.dom_node_count() == dom_nodes_before
        && page.display_list.commands.len() == display_commands_before
        && page.hitboxes().len() == hitboxes_before;

    ensure!(
        has_active_js_before && !has_active_js_after,
        "EnginePage::hibernate_js() failed state transition (before={has_active_js_before}, after={has_active_js_after})"
    );
    ensure!(
        dom_and_display_list_preserved,
        "EnginePage::hibernate_js() / trim_memory() did not preserve DOM/DisplayList/hitboxes"
    );
    ensure!(
        bytes_reclaimed_by_hibernate >= 32 * 1024,
        "expected >= 32 KiB reclaimed by hibernate_js(), got {bytes_reclaimed_by_hibernate} B"
    );

    Ok(JsHibernationBench {
        has_active_js_before,
        has_active_js_after,
        dom_nodes: page.dom_node_count(),
        display_commands: page.display_list.commands.len(),
        hitboxes: page.hitboxes().len(),
        mem_before_hibernate_bytes,
        mem_after_hibernate_bytes,
        mem_after_trim_bytes,
        bytes_reclaimed_by_hibernate,
        total_bytes_reclaimed,
        hibernate_ms,
        dom_and_display_list_preserved,
    })
}

fn run_kestrel_js_vs_boa_benchmark() -> Result<KestrelJsVsBoaBench> {
    // 1. Fresh idle VM footprint & cold startup latency (20 iterations each)
    let startup_iters = 20usize;
    let t_k_start = Instant::now();
    let mut kestrel_idle_bytes = 0usize;
    for _ in 0..startup_iters {
        let vm = KestrelJsVm::new();
        kestrel_idle_bytes = black_box(vm.estimated_memory_bytes());
    }
    let kestrel_cold_start_us =
        t_k_start.elapsed().as_secs_f64() * 1_000_000.0 / startup_iters as f64;

    let t_b_start = Instant::now();
    for _ in 0..startup_iters {
        let ctx = boa_engine::Context::default();
        black_box(&ctx);
    }
    let boa_cold_start_us = t_b_start.elapsed().as_secs_f64() * 1_000_000.0 / startup_iters as f64;

    // 2. 5,000-object allocation + 10,000 hot monomorphic property reads
    let script = r#"
        const items = [];
        for (let i = 0; i < 5000; i++) {
            items.push({ x: i, y: i * 2, tag: "node" });
        }
        let sum = 0;
        for (let i = 0; i < items.length; i++) {
            sum += items[i].x + items[i].y;
        }
        sum;
    "#;

    let mut kvm = KestrelJsVm::new();
    let shapes_before = kvm.heap_stats().shape_count;
    let t_k_loop = Instant::now();
    let k_out = kvm
        .eval_to_string(script)
        .map_err(|e| anyhow::anyhow!("kestrel-js bench error: {}", kvm.format_error(&e)))?;
    let kestrel_hot_loop_ms = t_k_loop.elapsed().as_secs_f64() * 1000.0;
    ensure!(k_out == "37492500", "kestrel-js checksum mismatch: {k_out}");
    let ic = kvm.ic_stats();
    let kestrel_shapes_for_5k_objs = kvm.heap_stats().shape_count.saturating_sub(shapes_before);
    let total_ic = (ic.hits + ic.misses).max(1);
    let kestrel_ic_hit_rate_pct = (ic.hits as f64 / total_ic as f64) * 100.0;

    let mut bctx = boa_engine::Context::default();
    let t_b_loop = Instant::now();
    let b_val = bctx
        .eval(boa_engine::Source::from_bytes(script))
        .map_err(|e| anyhow::anyhow!("boa bench error: {e}"))?;
    let boa_hot_loop_ms = t_b_loop.elapsed().as_secs_f64() * 1000.0;
    let b_out = b_val
        .to_string(&mut bctx)
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default();
    ensure!(b_out == "37492500", "boa checksum mismatch: {b_out}");

    // 3. Active scripted DOM page RAM comparison (`JsEngineKind::KestrelJs` vs `JsEngineKind::Boa`)
    let dom_html = r#"<!DOCTYPE html><html><body><h1 id="t">Init</h1><script>
        document.getElementById("t").textContent = "Ready";
        localStorage.setItem("k", "v");
    </script></body></html>"#;
    let vp = Viewport::new(360, 800, 1.5);
    let k_page = BrowserEngine::with_config(EngineConfig {
        js: JsConfig {
            engine: JsEngineKind::KestrelJs,
            ..JsConfig::default()
        },
        ..EngineConfig::default()
    })
    .load_html("https://bench.kestrel.dev/k", dom_html, &[], &[], vp);
    let kestrel_dom_page_bytes = k_page.estimated_memory_bytes();
    drop(k_page);

    let b_page = BrowserEngine::with_config(EngineConfig {
        js: JsConfig {
            engine: JsEngineKind::Boa,
            ..JsConfig::default()
        },
        ..EngineConfig::default()
    })
    .load_html("https://bench.kestrel.dev/b", dom_html, &[], &[], vp);
    let boa_dom_page_bytes = b_page.estimated_memory_bytes();
    drop(b_page);

    Ok(KestrelJsVsBoaBench {
        kestrel_idle_bytes,
        kestrel_idle_kib: kestrel_idle_bytes as f64 / 1024.0,
        kestrel_cold_start_us,
        boa_cold_start_us,
        startup_speedup_x: boa_cold_start_us / kestrel_cold_start_us.max(0.01),
        kestrel_hot_loop_ms,
        boa_hot_loop_ms,
        kestrel_ic_hits: ic.hits,
        kestrel_ic_misses: ic.misses,
        kestrel_ic_hit_rate_pct,
        kestrel_shapes_for_5k_objs,
        kestrel_dom_page_bytes,
        boa_dom_page_bytes,
        page_ram_reduction_vs_boa_x: boa_dom_page_bytes as f64
            / kestrel_dom_page_bytes.max(1) as f64,
    })
}

fn run_search_benchmark(doc_count: usize) -> Result<SearchEngineBench> {
    let shard_count = 4u32;
    let docs = generate_multilingual_corpus(doc_count);

    // Measure standalone SimHash throughput across the corpus.
    let sh_start = Instant::now();
    let mut sh_checksum = 0u64;
    for doc in &docs {
        let h = SimHash::compute_document(&doc.title, &doc.headings, &doc.body_text);
        sh_checksum ^= black_box(h);
    }
    black_box(sh_checksum);
    let sh_elapsed = sh_start.elapsed();
    let simhash_docs_per_sec = docs.len() as f64 / sh_elapsed.as_secs_f64().max(1e-9);
    let simhash_ns_per_doc = sh_elapsed.as_nanos() as f64 / docs.len().max(1) as f64;

    // On-disk 4-shard Tantivy + redb engine in a dedicated temporary directory.
    let tmp_dir = std::env::temp_dir().join(format!(
        "kestrel_bench_search_{}_{}",
        std::process::id(),
        xxh3_64(&doc_count.to_le_bytes()) & 0xffff
    ));
    if tmp_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    let engine = ShardedSearchEngine::open_with_config(SearchEngineConfig::on_disk(
        &tmp_dir,
        shard_count,
    ))?;

    let ingest_start = Instant::now();
    let mut total_dedup = 0u64;
    for chunk in docs.chunks(1_000) {
        let summary = engine.index_batch(chunk)?;
        total_dedup += summary.exact_duplicates + summary.near_duplicates + summary.unchanged;
    }
    engine.commit()?;
    let ingest_and_commit_ms = ingest_start.elapsed().as_secs_f64() * 1000.0;

    let pr_start = Instant::now();
    let pr_stats = engine.recompute_pagerank()?;
    let pagerank_ms = pr_start.elapsed().as_secs_f64() * 1000.0;

    let stats = engine.stats()?;
    let disk_bytes = dir_size_bytes(&tmp_dir);

    // Measure P50 / P95 / P99 query latency across 200 diverse multilingual queries.
    let probe_queries = [
        "istanbul teknoloji",
        "rust mobile browser",
        "munchen suchmaschine",
        "\"arena dom\"",
        "tantivy sharded search",
        "site:domain0.kestrel.test rust",
        "كيستريل متصفح",
        "東京 ブラウザ",
        "paris recherche moteur",
        "sanliurfa bogazici -spam",
    ];
    let query_count = 200usize;
    let mut latencies_ms = Vec::with_capacity(query_count);

    // Warm up reader caches with 10 queries before sampling latencies.
    for q in &probe_queries {
        let _ = black_box(engine.search(&SearchQuery::new(*q))?);
    }

    let query_wall_start = Instant::now();
    for i in 0..query_count {
        let q = probe_queries[i % probe_queries.len()];
        let t0 = Instant::now();
        let resp = black_box(engine.search(&SearchQuery::new(q))?);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        black_box(resp.total_hits);
        latencies_ms.push(ms);
    }
    let query_wall_secs = query_wall_start.elapsed().as_secs_f64().max(1e-9);
    latencies_ms.sort_by(|a, b| a.total_cmp(b));

    let p50 = percentile(&latencies_ms, 0.50);
    let p95 = percentile(&latencies_ms, 0.95);
    let p99 = percentile(&latencies_ms, 0.99);

    drop(engine);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    Ok(SearchEngineBench {
        shard_count,
        input_docs: doc_count,
        indexed_docs: stats.total_docs,
        deduplicated_docs: total_dedup,
        unique_domains: stats.unique_domains,
        ingest_and_commit_ms,
        ingest_docs_per_sec: doc_count as f64 / (ingest_and_commit_ms / 1000.0).max(1e-9),
        index_disk_bytes: disk_bytes,
        index_disk_mb: disk_bytes as f64 / (1024.0 * 1024.0),
        bytes_per_indexed_doc: disk_bytes as f64 / stats.total_docs.max(1) as f64,
        simhash_docs_per_sec,
        simhash_ns_per_doc,
        pagerank_iterations: pr_stats.iterations_run,
        pagerank_ms,
        query_count,
        query_p50_ms: p50,
        query_p95_ms: p95,
        query_p99_ms: p99,
        query_qps: query_count as f64 / query_wall_secs,
    })
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Prints a clean comparative benchmark table for Kestrel v2 vs Chrome Mobile / old eager baselines.
pub fn print_benchmark_report(r: &BenchmarkSuiteReport) {
    let row = |c1: &str, c2: String, c3: String| {
        println!("│ {c1:<35} │ {c2:<21} │ {c3:<21} │");
    };
    let sep = "├─────────────────────────────────────┼───────────────────────┼───────────────────────┤";

    println!("┌─────────────────────────────────────────────────────────────────────────────────────┐");
    println!(
        "│ {:<83} │",
        format!(
            "KESTREL v2 MOBILE PERFORMANCE & GLOBAL WEB BENCHMARK SUITE (profile: {})",
            r.build_profile
        )
    );
    println!("{sep}");
    println!(
        "│ {:<35} │ {:<21} │ {:<21} │",
        "Metric", "Kestrel Measured", "Baseline / Target"
    );
    println!("{sep}");
    row(
        "A. Idle Hybrid Rust Core",
        format!("{:.1} KiB", r.idle_hybrid_shield.total_rust_idle_core_kib),
        "< 100 KiB (PASS)".to_string(),
    );
    row(
        "   AdBlock / Cosmetic / Lite Render",
        format!(
            "{:.1}K / {}B / {}B",
            r.idle_hybrid_shield.adblock_idle_bytes as f64 / 1024.0,
            r.idle_hybrid_shield.cosmetic_idle_bytes,
            r.idle_hybrid_shield.mobile_renderer_idle_bytes
        ),
        "0 B lazy renderer".to_string(),
    );
    row(
        "   Idle Process VmRSS (pre-Lite)",
        format!("{:.2} MiB", r.idle_hybrid_shield.idle_process_vm_rss_mb),
        format!(
            "~300 MiB ({:.1}x less)",
            r.idle_hybrid_shield.idle_rss_reduction_vs_old_x
        ),
    );
    println!("{sep}");
    row(
        &format!(
            "B. YouTube & Reddit ({} URLs)",
            r.youtube_reddit_shield.corpus_cases
        ),
        format!(
            "{:.1}% ({} false)",
            r.youtube_reddit_shield.accuracy_pct, r.youtube_reddit_shield.false_blocks
        ),
        "0 false media/API".to_string(),
    );
    row(
        &format!(
            "   check_url_fast ({} lookups)",
            r.youtube_reddit_shield.fast_lookup_total
        ),
        format!("{:.1} ns/lookup", r.youtube_reddit_shield.fast_lookup_ns),
        format!(
            "{:.2} M/s (< 500 ns)",
            r.youtube_reddit_shield.fast_lookups_per_sec / 1_000_000.0
        ),
    );
    row(
        "   Cosmetic CSS (YT / Reddit)",
        format!(
            "{} B / {} B",
            r.youtube_reddit_shield.youtube_cosmetic_css_bytes,
            r.youtube_reddit_shield.reddit_cosmetic_css_bytes
        ),
        format!("{:.2} us/host (safe)", r.youtube_reddit_shield.cosmetic_us_per_call),
    );
    row(
        "   URL Tracking Stripper",
        format!(
            "{}/{} ({} stripped)",
            r.youtube_reddit_shield.tracking_cases_passed,
            r.youtube_reddit_shield.tracking_cases_total,
            r.youtube_reddit_shield.total_tracking_params_stripped
        ),
        format!("{:.0} ns/url", r.youtube_reddit_shield.strip_params_ns_per_url),
    );
    println!("{sep}");
    row(
        &format!(
            "C. Zero-Copy Lite (@{:.1}x DPR)",
            r.zero_copy_mobile_render.effective_dpr
        ),
        format!(
            "{}->{}",
            r.zero_copy_mobile_render.uncapped_physical, r.zero_copy_mobile_render.capped_physical
        ),
        format!(
            "{:.2}->{:.2} MB ({:.1}x)",
            r.zero_copy_mobile_render.uncapped_framebuffer_mb,
            r.zero_copy_mobile_render.capped_framebuffer_mb,
            r.zero_copy_mobile_render.framebuffer_reduction_x
        ),
    );
    row(
        "   rasterize_into_slice (warm avg)",
        format!(
            "{:.2} ms ({:.0} fps)",
            r.zero_copy_mobile_render.warm_slice_avg_ms,
            r.zero_copy_mobile_render.warm_slice_fps_headroom
        ),
        "0 internal Pixmap B".to_string(),
    );
    row(
        "   Post trim_memory_aggressive()",
        format!("{} B", r.zero_copy_mobile_render.post_trim_renderer_bytes),
        "Reclaimed to 0 B".to_string(),
    );
    println!("{sep}");
    row(
        "D1. Arena DOM (10k, shrink_to_fit)",
        format!("{:.1} B/node", r.arena_dom.bytes_per_node),
        format!(
            "400-800 B ({:.1}x)",
            r.arena_dom.reduction_vs_chrome_400b_x
        ),
    );
    row(
        "    DomNode / parse / spare cap",
        format!(
            "{}B / {:.2}ms / {}",
            r.arena_dom.dom_node_struct_bytes,
            r.arena_dom.parse_ms,
            r.arena_dom.spare_node_capacity
        ),
        format!("Total: {:.2} MiB", r.arena_dom.estimated_memory_mb),
    );
    row(
        "D2. EnginePage::hibernate_js()",
        format!(
            "-{:.1} KiB freed",
            r.js_hibernation.bytes_reclaimed_by_hibernate as f64 / 1024.0
        ),
        format!("{:.2} ms (DOM kept)", r.js_hibernation.hibernate_ms),
    );
    println!("{sep}");
    row(
        "E. kestrel-js Idle VM / Cold Start",
        format!(
            "{:.1} KiB / {:.0} us",
            r.kestrel_js_vs_boa.kestrel_idle_kib, r.kestrel_js_vs_boa.kestrel_cold_start_us
        ),
        format!(
            "Boa {:.0} us ({:.1}x)",
            r.kestrel_js_vs_boa.boa_cold_start_us, r.kestrel_js_vs_boa.startup_speedup_x
        ),
    );
    row(
        "   5k Obj Shapes / Monomorphic IC",
        format!(
            "{} shapes / {:.1}% IC",
            r.kestrel_js_vs_boa.kestrel_shapes_for_5k_objs,
            r.kestrel_js_vs_boa.kestrel_ic_hit_rate_pct
        ),
        format!(
            "{:.2}ms vs Boa {:.2}ms",
            r.kestrel_js_vs_boa.kestrel_hot_loop_ms, r.kestrel_js_vs_boa.boa_hot_loop_ms
        ),
    );
    row(
        "   Active JS DOM Page RAM",
        format!(
            "{:.1} KiB (0 threads)",
            r.kestrel_js_vs_boa.kestrel_dom_page_bytes as f64 / 1024.0
        ),
        format!(
            "Boa {:.0} KiB ({:.1}x)",
            r.kestrel_js_vs_boa.boa_dom_page_bytes as f64 / 1024.0,
            r.kestrel_js_vs_boa.page_ram_reduction_vs_boa_x
        ),
    );
    println!("{sep}");
    row(
        "2. Global AdBlock (100k URLs)",
        format!("{:.0} ns/lookup", r.adblock.ns_per_lookup),
        format!("{:.2} M lookups/sec", r.adblock.lookups_per_sec / 1_000_000.0),
    );
    row(
        &format!("3. Full HiDPI ({})", r.mobile_render.viewport_physical),
        format!(
            "{:.2} ms ({:.0} fps)",
            r.mobile_render.warm_raster_avg_ms, r.mobile_render.warm_fps_headroom
        ),
        format!(
            "{}/{} culled",
            r.mobile_render.culled_commands, r.mobile_render.total_display_commands
        ),
    );
    row(
        "4. Live Full-Lite Process VmRSS",
        format!("{:.2} MiB", r.browser_rss.vm_rss_mb),
        format!(
            "180-300 MiB ({:.1}x)",
            r.browser_rss.reduction_vs_chrome_typical_x
        ),
    );
    println!("{sep}");
    row(
        &format!("5. Global Search ({} docs, 4s)", r.search_engine.input_docs),
        format!("{:.0} docs/sec", r.search_engine.ingest_docs_per_sec),
        "Pure-Rust Tantivy".to_string(),
    );
    row(
        "   Index On-Disk (LZ4 + redb)",
        format!("{:.2} MiB", r.search_engine.index_disk_mb),
        format!("{:.0} B/doc", r.search_engine.bytes_per_indexed_doc),
    );
    row(
        "   SimHash / PageRank",
        format!(
            "{:.0}/s / {:.1}ms",
            r.search_engine.simhash_docs_per_sec, r.search_engine.pagerank_ms
        ),
        format!("{} iters (d=0.85)", r.search_engine.pagerank_iterations),
    );
    row(
        "   Query P50 / P95 / P99",
        format!(
            "{:.2}/{:.2}/{:.2} ms",
            r.search_engine.query_p50_ms,
            r.search_engine.query_p95_ms,
            r.search_engine.query_p99_ms
        ),
        format!("{:.0} QPS (0 API)", r.search_engine.query_qps),
    );
    println!("└─────────────────────────────────────┴───────────────────────┴───────────────────────┘");
}

fn generate_large_dom_html(item_count: usize) -> String {
    let mut html = String::with_capacity(item_count * 48 + 256);
    html.push_str("<!DOCTYPE html><html><head><title>10k DOM Bench</title></head><body><ul id=\"feed\">");
    for i in 0..item_count {
        html.push_str("<li class=\"row\" data-i=\"");
        html.push_str(&i.to_string());
        html.push_str("\">Kestrel Item #");
        html.push_str(&i.to_string());
        html.push_str("</li>");
    }
    html.push_str("</ul></body></html>");
    html
}

fn generate_realistic_mobile_portal_html(feed_cards: usize) -> String {
    let mut html = String::with_capacity(feed_cards * 160 + 2048);
    html.push_str(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>Kestrel Mobile Portal Benchmark</title>
  <style>
    body { margin: 0; padding: 12px; background-color: #f1f5f9; color: #0f172a; font-size: 14px; }
    .hdr { display: flex; justify-content: space-between; align-items: center; background-color: #0f172a; color: #fff; padding: 12px; border-radius: 12px; margin-bottom: 10px; }
    .grid { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; margin-bottom: 10px; }
    .tile { background-color: #ffffff; border: 1px solid #cbd5e1; border-radius: 10px; padding: 10px; }
    .card { background-color: #ffffff; border: 1px solid #e2e8f0; border-radius: 10px; padding: 10px; margin-bottom: 8px; }
    .title { font-size: 15px; font-weight: 700; color: #1d4ed8; margin-bottom: 4px; }
    .meta { font-size: 12px; color: #64748b; }
  </style>
</head>
<body>
  <div class="hdr"><span>Kestrel Mobile</span><span>İstanbul • Global</span></div>
  <div class="grid">
    <div class="tile"><div class="title">Arena DOM</div><div class="meta">64-byte nodes</div></div>
    <div class="tile"><div class="title">Tantivy Search</div><div class="meta">4-shard BM25F</div></div>
    <div class="tile"><div class="title">AdBlock Shield</div><div class="meta">&lt;1 µs lookup</div></div>
    <div class="tile"><div class="title">tiny-skia SIMD</div><div class="meta">Viewport culled</div></div>
  </div>
"#,
    );
    for i in 0..feed_cards {
        html.push_str(&format!(
            r#"  <div class="card"><div class="title"><a href="https://example.org/post/{i}">İstanbul &amp; Global Rust Web Story #{i}</a></div><div class="meta">Kestrel pure-Rust flexbox and grid layout benchmark — Türkçe ğüşıöç • مرحبا</div></div>"#
        ));
    }
    html.push_str("</body></html>");
    html
}

fn generate_multilingual_corpus(count: usize) -> Vec<CrawledDocument> {
    let langs = ["tr", "en", "de", "fr", "ar", "ja"];

    let tr_words = [
        "İstanbul", "Ankara", "İzmir", "Şanlıurfa", "Boğaziçi", "tarayıcı", "arama", "motoru",
        "hızlı", "bellek", "güvenlik", "mimarisi", "ağ", "veritabanı", "algoritma", "dağıtık",
        "mobil", "gizlilik", "şifreleme", "yazılım", "sistem", "bulut", "sunucu", "çekirdek",
        "paralel", "indeks", "grafik", "metin", "katman", "performans", "açık", "kaynak",
        "teknoloji", "mühendislik", "ölçeklenebilir", "bağımsız", "küresel", "veri", "akış", "paket",
    ];
    let en_words = [
        "kestrel", "rust", "mobile", "browser", "arena", "dom", "tantivy", "sharded", "search",
        "engine", "pagerank", "simhash", "network", "security", "layout", "flexbox", "grid",
        "graphics", "rasterizer", "glyph", "cache", "privacy", "tracker", "shield", "compact",
        "latency", "throughput", "memory", "kernel", "storage", "btree", "protocol", "http2",
        "tls", "compression", "tokenizer", "stemmer", "unicode", "crawler", "frontier",
    ];
    let de_words = [
        "München", "Berlin", "Hamburg", "Suchmaschine", "Browser", "Speicher", "Sicherheit",
        "Netzwerk", "Verteilung", "Indexierung", "Leistung", "Datenschutz", "Quellcode", "System",
        "Architektur", "Grafik", "Entwicklung", "Geschwindigkeit", "Skalierung", "Algorithmen",
        "Datenbank", "Protokoll", "Anwendung", "Plattform", "Technik", "Forschung", "Analyse",
        "Kryptographie", "Kompression", "Verbindung", "Schnittstelle", "Optimierung",
    ];
    let fr_words = [
        "Paris", "Lyon", "Marseille", "navigateur", "moteur", "recherche", "mémoire", "sécurité",
        "réseau", "indexation", "performance", "confidentialité", "architecture", "système",
        "algorithme", "données", "rapide", "indépendant", "graphique", "protocole", "serveur",
        "stockage", "compression", "analyse", "développement", "interface", "vitesse", "calcul",
        "distribution", "fiabilité", "technologie", "ingénierie",
    ];
    let ar_words = [
        "كيستريل", "متصفح", "محرك", "بحث", "مستقل", "سريع", "ذاكرة", "أمان", "شبكة", "خصوصية",
        "هندسة", "برمجة", "توزيع", "فهرسة", "بيانات", "خادم", "واجهة", "تشفير", "أداء", "نظام",
        "إسطنبول", "القاهرة", "الرياض", "تطوير", "تقنية", "حماية", "محتوى", "تصميم", "سرعة", "كفاءة",
    ];
    let ja_words = [
        "東京", "大阪", "京都", "ブラウザ", "検索", "エンジン", "高速", "軽量", "メモリ", "分散",
        "並列", "通信", "暗号", "設計", "基盤", "描画", "解析", "最適化", "保護", "独立",
        "技術", "開発", "構成", "索引", "圧縮", "応答", "安定", "効率", "携帯", "言語",
    ];

    let now = 1_766_600_000u64;
    let mut docs = Vec::with_capacity(count);
    for i in 0..count {
        let domain_idx = i % 200;
        let domain = format!("domain{domain_idx}.kestrel.test");
        let url = format!("https://{domain}/doc/{i}");

        // 2% intentional near-duplicates (share nearly identical token stream with doc i-1)
        // so SimHash near-duplicate detection is realistically exercised.
        let is_near_dup = i > 50 && i % 50 == 0;
        let seed_idx = if is_near_dup { i - 1 } else { i };
        let lang_idx = seed_idx % langs.len();
        let lang = langs[lang_idx];
        let vocab: &[&str] = match lang_idx {
            0 => &tr_words,
            1 => &en_words,
            2 => &de_words,
            3 => &fr_words,
            4 => &ar_words,
            _ => &ja_words,
        };

        // Deterministic splitmix64 PRNG per document yields distinct multi-term shingles so
        // genuinely distinct documents stay well above SimHash Hamming threshold (>3).
        let mut state = (seed_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(0xBF58_476D_1CE4_E5B9);
        let mut next_u64 = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut title_parts = Vec::with_capacity(6);
        // Ensure benchmark probe keywords appear in a realistic subset of docs.
        if seed_idx % 12 == 0 {
            title_parts.push(match lang_idx {
                0 => "İstanbul",
                1 => "Rust",
                2 => "München",
                3 => "Paris",
                4 => "كيستريل",
                _ => "東京",
            });
        }
        for _ in 0..5 {
            let idx = (next_u64() as usize) % vocab.len();
            title_parts.push(vocab[idx]);
        }
        let title = format!("{} #{seed_idx}", title_parts.join(" "));

        let mut body_parts = Vec::with_capacity(34);
        if seed_idx % 20 == 1 {
            body_parts.push("arena dom tantivy sharded search");
        }
        for _ in 0..32 {
            let idx = (next_u64() as usize) % vocab.len();
            body_parts.push(vocab[idx]);
        }
        let unique_suffix = if is_near_dup {
            format!("rev{}", seed_idx)
        } else {
            format!("doc{i} d{domain_idx}")
        };
        let body_text = format!("{} {unique_suffix}", body_parts.join(" "));

        // Power-law outgoing links favoring authority hub domains 0..10.
        let hub = i % 10;
        let peer = (i + 7) % count.max(1);
        let outgoing_links = vec![
            format!("https://domain{hub}.kestrel.test/doc/{hub}"),
            format!("https://domain{}.kestrel.test/doc/{peer}", peer % 200),
        ];

        let content_hash = xxh3_64(body_text.as_bytes());
        docs.push(CrawledDocument {
            url,
            canonical_url: None,
            domain,
            title: title.clone(),
            meta_description: format!("{} — {}", title, vocab[(next_u64() as usize) % vocab.len()]),
            headings: vec![title],
            body_text,
            outgoing_links,
            lang: lang.to_string(),
            content_hash,
            simhash: 0,
            status_code: 200,
            fetched_at_unix: now.saturating_sub((i as u64 % 365) * 86_400),
            content_length: 256,
        });
    }
    docs
}
