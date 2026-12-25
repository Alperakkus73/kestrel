//! Self-contained, 100% offline, reproducible End-to-End Global Web demonstration (`kestrel-cli demo-e2e`).
//!
//! Spins up:
//! 1. An in-process multilingual mock global web server (TR, EN, DE, AR RTL, JA, SEO spam page,
//!    `robots.txt`, `sitemap.xml`, external CSS, real PNG hero image, Boa JS script, and ad/tracker embeds).
//! 2. A real 4-shard `kestrel_search_core::ShardedSearchEngine` + `kestrel_crawler::KestrelCrawler`
//!    + `kestrel_crawler::SearchApiRouter` (`kestrel-searchd`).
//! 3. Kestrel Browser (`KestrelNetClient`, `AdBlockEngine`, `BrowserEngine`, `FontTextMeasurer`,
//!    and `KestrelRenderer`), which queries `kestrel-searchd`, renders `serp.png`, simulates a mobile
//!    touch tap on result #1, navigates while blocking ads/trackers, executes page JS via Boa,
//!    renders `page.png`, and writes full verification telemetry to `report.json`.

use std::io::Cursor;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use kestrel_crawler::{
    CrawlFrontier, CrawlerConfig, FrontierConfig, KestrelCrawler, RateLimitConfig, SearchApiRouter,
    SearchServerConfig,
};
use kestrel_engine::{BrowserEngine, EngineConfig, NodeKind, TapOutcome};
use kestrel_net::{KestrelNetClient, NetClientConfig};
use kestrel_render::KestrelRenderer;
use kestrel_search_core::{SearchEngineConfig, ShardedSearchEngine};
use kestrel_types::{
    CrawlStats, CrawledDocument, ImageStore, IndexStats, PageMetrics, SearchBackend, SearchHit,
    SearchQuery, Viewport,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::watch;
use xxhash_rust::xxh3::xxh3_64;

use crate::browse::{load_url_into_engine, query_kestrel_search_api, render_page_to_png};
use crate::telemetry::{
    analyze_frame_visuals, FrameVisualStats, ProcessMemory, SharedRendererMeasurer,
};

const EXPECTED_JS_BADGE_TEXT: &str = "Boa JS Aktif • Kestrel Engine Doğrulandı";

#[derive(Clone)]
struct MockWebState {
    base_url: String,
    hero_png: Arc<Vec<u8>>,
}

/// Verification assertions recorded in `report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct E2eAssertions {
    pub robots_blocked_private_page: bool,
    pub sitemap_page_discovered: bool,
    pub turkish_diacritic_search_matched_top1: bool,
    pub seo_spam_demoted_below_authority: bool,
    pub multilingual_queries_matched: bool,
    pub serp_tap_navigated_to_top1: bool,
    pub adblock_blocked_trackers: bool,
    pub external_css_and_image_loaded: bool,
    pub boa_js_mutated_dom: bool,
    pub screenshots_valid_non_blank: bool,
    pub all_passed: bool,
}

/// Multilingual probe hit summary recorded in `report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultilingualProbe {
    pub language: String,
    pub query: String,
    pub total_hits: u64,
    pub top_url: Option<String>,
    pub top_title: Option<String>,
}

/// Full structured report saved to `<out-dir>/report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DemoE2eReport {
    pub elapsed_total_ms: f64,
    pub mock_web_origin: String,
    pub searchd_origin: String,
    pub crawl_stats: CrawlStats,
    pub index_stats: IndexStats,
    pub pagerank_iterations: u32,
    pub primary_query: String,
    pub primary_search_elapsed_ms: f64,
    pub primary_hits: Vec<SearchHit>,
    pub multilingual_probes: Vec<MultilingualProbe>,
    pub tap_x: f32,
    pub tap_y: f32,
    pub tap_scroll_y: f32,
    pub tapped_url: String,
    pub destination_title: String,
    pub destination_js_status_text: String,
    pub destination_blocked_urls: Vec<(String, String)>,
    pub destination_stylesheets_loaded: usize,
    pub destination_images_loaded: usize,
    pub serp_metrics: PageMetrics,
    pub page_metrics: PageMetrics,
    pub serp_visual: FrameVisualStats,
    pub page_visual: FrameVisualStats,
    pub serp_png_path: String,
    pub page_png_path: String,
    pub process_memory: ProcessMemory,
    pub assertions: E2eAssertions,
}

/// Runs the full offline end-to-end global-web demo and writes `serp.png`, `page.png`, and `report.json`.
pub async fn run_demo_e2e(out_dir: &Path) -> Result<DemoE2eReport> {
    let total_start = Instant::now();
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create output directory `{}`", out_dir.display()))?;

    let index_dir = out_dir.join("search-index");
    if index_dir.exists() {
        let _ = std::fs::remove_dir_all(&index_dir);
    }

    // 1. Spin up in-process multilingual mock global web server.
    let web_listener = TcpListener::bind("127.0.0.1:0").await?;
    let web_addr = web_listener.local_addr()?;
    let mock_web_origin = format!("http://127.0.0.1:{}", web_addr.port());
    let hero_png = Arc::new(generate_istanbul_hero_png(340, 130)?);
    let mock_router = build_mock_global_web(MockWebState {
        base_url: mock_web_origin.clone(),
        hero_png,
    });
    let (web_shutdown_tx, mut web_shutdown_rx) = watch::channel(false);
    let web_task = tokio::spawn(async move {
        let _ = axum::serve(web_listener, mock_router)
            .with_graceful_shutdown(async move {
                let _ = web_shutdown_rx.changed().await;
            })
            .await;
    });

    // 2. Spin up real 4-shard ShardedSearchEngine + KestrelCrawler.
    let search_engine = Arc::new(ShardedSearchEngine::open_with_config(
        SearchEngineConfig::on_disk(&index_dir, 4),
    )?);

    // Pre-seed 40 balanced non-query background documents (10 per shard) so Tantivy's
    // shard-local IDF remains stable across all 4 shards regardless of ephemeral port hashing.
    let background_docs = generate_balanced_background_docs(&search_engine, 10);
    search_engine.index_batch(&background_docs)?;

    let frontier = Arc::new(CrawlFrontier::open_in_memory(FrontierConfig {
        default_crawl_delay: Duration::from_millis(5),
        max_concurrent_per_host: 4,
        max_depth: 3,
        max_pending: 1_000,
        max_retries: 1,
    })?);

    let crawler_cfg = CrawlerConfig {
        concurrency: 4,
        max_pages: Some(32),
        max_depth: 3,
        batch_size: 4,
        allow_loopback_for_tests: true,
        respect_robots: true,
        discover_sitemaps: true,
        follow_links: true,
        request_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(3),
        base_retry_backoff: Duration::from_millis(50),
        ..CrawlerConfig::default()
    };

    let crawler = Arc::new(KestrelCrawler::new(
        crawler_cfg,
        frontier,
        Arc::clone(&search_engine) as Arc<dyn kestrel_crawler::DocumentSink>,
    )?);

    let seed_url = format!("{mock_web_origin}/istanbul");
    crawler.enqueue_seeds(&[seed_url], 0)?;

    let (_crawl_shutdown_tx, crawl_shutdown_rx) = watch::channel(false);
    let crawl_stats = crawler.run(crawl_shutdown_rx).await?;
    search_engine.commit()?;
    let pr_stats = search_engine.recompute_pagerank()?;
    let index_stats = search_engine.stats()?;

    // 3. Spin up real kestrel-searchd HTTP API (`SearchApiRouter`).
    let search_listener = TcpListener::bind("127.0.0.1:0").await?;
    let search_addr = search_listener.local_addr()?;
    let searchd_origin = format!("http://127.0.0.1:{}", search_addr.port());
    let search_router = SearchApiRouter::build(
        Arc::clone(&search_engine) as Arc<dyn SearchBackend>,
        Some(Arc::clone(&crawler)),
        SearchServerConfig {
            rate_limit: RateLimitConfig {
                requests_per_second: 100,
                burst_size: 200,
                enabled: true,
                trust_x_forwarded_for: false,
            },
            request_timeout: Duration::from_secs(10),
        },
    );
    let (search_shutdown_tx, mut search_shutdown_rx) = watch::channel(false);
    let search_task = tokio::spawn(async move {
        let _ = axum::serve(
            search_listener,
            search_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = search_shutdown_rx.changed().await;
        })
        .await;
    });

    // 4. Verify search index guarantees (robots, sitemap, Turkish folding, spam demotion, multilingual).
    let secret_probe = search_engine.search(&SearchQuery::new("topsecret_robots_token"))?;
    let robots_blocked_private_page =
        secret_probe.total_hits == 0 && crawl_stats.robots_blocked >= 1;

    let sitemap_probe = search_engine.search(&SearchQuery::new("sitemap_discovery_marker"))?;
    let sitemap_page_discovered = sitemap_probe
        .hits
        .iter()
        .any(|h| h.url.ends_with("/sitemap-guide"));

    // 5. Query live kestrel-searchd over HTTP via KestrelNetClient.
    let net = KestrelNetClient::new(
        NetClientConfig::default()
            .with_adblock_enabled(true)
            .with_ssrf_protection(false),
    )?;
    let viewport = Viewport::new(390, 844, 2.0);
    let renderer = Arc::new(Mutex::new(KestrelRenderer::new()));
    let engine = BrowserEngine::with_text_measurer(
        EngineConfig {
            enable_js: true,
            dark_mode: false,
            ..EngineConfig::default()
        },
        Arc::new(SharedRendererMeasurer::new(Arc::clone(&renderer))),
    );

    let (primary_search, search_fetch_ms) =
        query_kestrel_search_api(&net, &searchd_origin, "istanbul").await?;

    let expected_top_url = format!("{mock_web_origin}/istanbul");
    let spam_url = format!("{mock_web_origin}/spam-seo-istanbul");

    let top_hit = primary_search
        .hits
        .first()
        .ok_or_else(|| anyhow!("expected non-empty hits for query `istanbul`"))?;
    let turkish_diacritic_search_matched_top1 =
        top_hit.url == expected_top_url && top_hit.title.contains("İstanbul");

    let authority_rank = primary_search
        .hits
        .iter()
        .position(|h| h.url == expected_top_url);
    let spam_rank = primary_search.hits.iter().position(|h| h.url == spam_url);
    let seo_spam_demoted_below_authority = match (authority_rank, spam_rank) {
        (Some(auth_idx), Some(spam_idx)) => auth_idx < spam_idx,
        (Some(0), None) => true,
        _ => false,
    };

    // Multilingual probes over live HTTP API (DE, AR, JA, EN).
    let probe_specs = [
        ("de", "munchen suchmaschine"),
        ("ar", "كيستريل"),
        ("ja", "東京"),
        ("en", "arena dom mobile browser"),
    ];
    let mut multilingual_probes = Vec::with_capacity(probe_specs.len());
    let mut multilingual_queries_matched = true;
    for (lang, q) in probe_specs {
        let (resp, _) = query_kestrel_search_api(&net, &searchd_origin, q).await?;
        let matched = !resp.hits.is_empty();
        if !matched {
            multilingual_queries_matched = false;
        }
        multilingual_probes.push(MultilingualProbe {
            language: lang.to_string(),
            query: q.to_string(),
            total_hits: resp.total_hits,
            top_url: resp.hits.first().map(|h| h.url.clone()),
            top_title: resp.hits.first().map(|h| h.title.clone()),
        });
    }

    // 6. Render live Kestrel SERP to `<out-dir>/serp.png`.
    let mut serp_page = engine.load_serp(&primary_search, viewport);
    serp_page.metrics.fetch_ms = search_fetch_ms;
    let serp_png_path = out_dir.join("serp.png");
    let serp_frame = {
        let mut guard = renderer.lock();
        render_page_to_png(
            &mut guard,
            &serp_page,
            &ImageStore::new(),
            0.0,
            &serp_png_path,
        )?
    };
    let serp_visual = analyze_frame_visuals(&serp_frame);

    // 7. Simulate real mobile touch tap on Result #1 hitbox inside SERP!
    let top_hitbox = serp_page
        .hitboxes()
        .iter()
        .find(|hb| hb.href.as_deref() == Some(expected_top_url.as_str()))
        .cloned()
        .ok_or_else(|| anyhow!("could not locate result #1 hitbox for `{expected_top_url}`"))?;

    let tap_x = top_hitbox.rect.x + top_hitbox.rect.width * 0.5;
    let content_tap_y = top_hitbox.rect.y + top_hitbox.rect.height * 0.5;
    let tap_scroll_y = if content_tap_y >= viewport.height as f32 {
        (content_tap_y - (viewport.height as f32 * 0.4)).max(0.0)
    } else {
        0.0
    };
    let tap_y = content_tap_y - tap_scroll_y;

    let tap_outcome = serp_page.handle_tap(tap_x, tap_y, tap_scroll_y);
    let tapped_url = match tap_outcome {
        TapOutcome::Navigate { href, .. } => href,
        other => bail!("expected TapOutcome::Navigate on result #1, got {other:?}"),
    };
    let serp_tap_navigated_to_top1 = tapped_url == expected_top_url;

    // 8. Navigate Kestrel Browser to tapped destination URL, block ad/tracker subresources,
    //    run Boa JS, and render `<out-dir>/page.png`.
    let dest_ctx = load_url_into_engine(&net, &engine, &tapped_url, viewport).await?;
    let js_status_text = extract_element_text(&dest_ctx.page, "js-status").unwrap_or_default();
    let boa_js_mutated_dom = js_status_text.contains(EXPECTED_JS_BADGE_TEXT);
    let adblock_blocked_trackers = dest_ctx.blocked_urls.len() >= 3;
    let external_css_and_image_loaded =
        dest_ctx.stylesheets_loaded >= 1 && dest_ctx.images_loaded >= 1;

    let page_png_path = out_dir.join("page.png");
    let page_frame = {
        let mut guard = renderer.lock();
        render_page_to_png(
            &mut guard,
            &dest_ctx.page,
            &dest_ctx.images,
            0.0,
            &page_png_path,
        )?
    };
    let page_visual = analyze_frame_visuals(&page_frame);

    // Confirm both PNG files exist, decode cleanly via `image`, and are rich non-blank visuals.
    let serp_decoded = image::open(&serp_png_path)
        .context("failed to verify serp.png")?
        .to_rgba8();
    let page_decoded = image::open(&page_png_path)
        .context("failed to verify page.png")?
        .to_rgba8();
    let screenshots_valid_non_blank = serp_decoded.width() == viewport.physical_width()
        && serp_decoded.height() == viewport.physical_height()
        && page_decoded.width() == viewport.physical_width()
        && page_decoded.height() == viewport.physical_height()
        && serp_visual.non_background_pixels > 5_000
        && page_visual.non_background_pixels > 15_000
        && page_visual.distinct_color_buckets >= 8;

    let all_passed = robots_blocked_private_page
        && sitemap_page_discovered
        && turkish_diacritic_search_matched_top1
        && seo_spam_demoted_below_authority
        && multilingual_queries_matched
        && serp_tap_navigated_to_top1
        && adblock_blocked_trackers
        && external_css_and_image_loaded
        && boa_js_mutated_dom
        && screenshots_valid_non_blank;

    let assertions = E2eAssertions {
        robots_blocked_private_page,
        sitemap_page_discovered,
        turkish_diacritic_search_matched_top1,
        seo_spam_demoted_below_authority,
        multilingual_queries_matched,
        serp_tap_navigated_to_top1,
        adblock_blocked_trackers,
        external_css_and_image_loaded,
        boa_js_mutated_dom,
        screenshots_valid_non_blank,
        all_passed,
    };

    // Shut down local mock servers cleanly.
    let _ = web_shutdown_tx.send(true);
    let _ = search_shutdown_tx.send(true);
    let _ = web_task.await;
    let _ = search_task.await;

    let report = DemoE2eReport {
        elapsed_total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        mock_web_origin,
        searchd_origin,
        crawl_stats,
        index_stats,
        pagerank_iterations: pr_stats.iterations_run,
        primary_query: "istanbul".to_string(),
        primary_search_elapsed_ms: primary_search.elapsed_ms,
        primary_hits: primary_search.hits,
        multilingual_probes,
        tap_x,
        tap_y,
        tap_scroll_y,
        tapped_url,
        destination_title: dest_ctx.page.title.clone(),
        destination_js_status_text: js_status_text,
        destination_blocked_urls: dest_ctx.blocked_urls,
        destination_stylesheets_loaded: dest_ctx.stylesheets_loaded,
        destination_images_loaded: dest_ctx.images_loaded,
        serp_metrics: serp_frame.metrics,
        page_metrics: page_frame.metrics,
        serp_visual,
        page_visual,
        serp_png_path: serp_png_path.display().to_string(),
        page_png_path: page_png_path.display().to_string(),
        process_memory: ProcessMemory::current(),
        assertions,
    };

    let report_path = out_dir.join("report.json");
    std::fs::write(&report_path, serde_json::to_string_pretty(&report)?)
        .with_context(|| format!("failed to write `{}`", report_path.display()))?;

    if !report.assertions.all_passed {
        bail!("demo-e2e assertions failed: {:?}", report.assertions);
    }

    Ok(report)
}

/// Prints a crisp terminal summary of [`DemoE2eReport`].
pub fn print_demo_e2e_report(r: &DemoE2eReport) {
    println!("┌──────────────────────────────────────────────────────────────────────┐");
    println!("│ KESTREL END-TO-END GLOBAL WEB DEMO — ALL ASSERTIONS PASSED          │");
    println!("├─────────────────────────────┬────────────────────────────────────────┤");
    println!("│ Total E2E Wall Time         │ {:>8.2} ms                            │", r.elapsed_total_ms);
    println!("│ Crawled / Indexed / Blocked │ {:>3} crawled, {:>3} docs, {:>2} robots-blk │", r.crawl_stats.pages_crawled, r.index_stats.total_docs, r.crawl_stats.robots_blocked);
    println!("│ Shards / PageRank Iters     │ {:>3} shards / {:>3} PageRank iters        │", r.index_stats.shard_count, r.pagerank_iterations);
    println!("│ Query `istanbul` Latency    │ {:>8.3} ms ({} hits)                   │", r.primary_search_elapsed_ms, r.primary_hits.len());
    if let Some(top) = r.primary_hits.first() {
        println!("│ #1 Ranked Result (Turkish)  │ score={:<5.2} pr={:<5.3} /istanbul       │", top.score, top.pagerank);
    }
    println!("│ Mobile Touch Tap Hitbox     │ ({:>5.1}, {:>5.1}) -> /istanbul          │", r.tap_x, r.tap_y);
    println!("│ AdBlock Trackers Blocked    │ {:>3} trackers blocked pre-flight        │", r.destination_blocked_urls.len());
    println!("│ External Assets Loaded      │ {:>2} CSS stylesheet, {:>2} PNG image       │", r.destination_stylesheets_loaded, r.destination_images_loaded);
    println!("│ Boa JS DOM Mutation         │ Verified (#js-status updated)          │");
    println!("│ SERP Screenshot             │ {}x{} px ({:.1}% ink)              │", r.serp_visual.width, r.serp_visual.height, r.serp_visual.non_background_ratio * 100.0);
    println!("│ Page Screenshot             │ {}x{} px ({:.1}% ink)              │", r.page_visual.width, r.page_visual.height, r.page_visual.non_background_ratio * 100.0);
    println!("│ Process VmRSS / VmHWM       │ {:>6.2} / {:>6.2} MiB                   │", r.process_memory.vm_rss_mb(), r.process_memory.vm_hwm_mb());
    println!("└─────────────────────────────┴────────────────────────────────────────┘");
}

fn extract_element_text(page: &kestrel_engine::EnginePage, id: &str) -> Option<String> {
    let dom = page.dom();
    let el_id = dom.get_element_by_id(id)?;
    let mut out = String::new();
    let mut child_opt = dom.node(el_id).first_child();
    while let Some(cid) = child_opt {
        let node = dom.node(cid);
        if let NodeKind::Text(ref t) = node.kind {
            out.push_str(t);
        }
        child_opt = node.next_sibling();
    }
    Some(out)
}

fn build_mock_global_web(state: MockWebState) -> Router {
    Router::new()
        .route("/robots.txt", get(serve_robots))
        .route("/sitemap.xml", get(serve_sitemap))
        .route("/styles/article.css", get(serve_css))
        .route("/assets/istanbul-hero.png", get(serve_hero_png))
        .route("/istanbul", get(serve_istanbul))
        .route("/bogazici", get(serve_bogazici))
        .route("/rust-mobile", get(serve_rust_mobile))
        .route("/muenchen", get(serve_muenchen))
        .route("/arabic-rtl", get(serve_arabic_rtl))
        .route("/tokyo-ja", get(serve_tokyo_ja))
        .route("/sitemap-guide", get(serve_sitemap_guide))
        .route("/spam-seo-istanbul", get(serve_spam_seo))
        .route("/private/secret.html", get(serve_private_secret))
        .with_state(state)
}

async fn serve_robots(State(st): State<MockWebState>) -> Response {
    let body = format!(
        "User-agent: *\nDisallow: /private/\nAllow: /\nSitemap: {}/sitemap.xml\n",
        st.base_url
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn serve_sitemap(State(st): State<MockWebState>) -> Response {
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>{0}/istanbul</loc></url>
  <url><loc>{0}/sitemap-guide</loc></url>
  <url><loc>{0}/arabic-rtl</loc></url>
  <url><loc>{0}/tokyo-ja</loc></url>
  <url><loc>{0}/spam-seo-istanbul</loc></url>
</urlset>"#,
        st.base_url
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn serve_css() -> Response {
    let css = r#"
body { background-color: #f4f7fb; color: #1a202c; font-size: 15px; margin: 0; padding: 14px; }
.topbar { display: flex; justify-content: space-between; align-items: center; background-color: #0f172a; color: #ffffff; padding: 12px 14px; border-radius: 12px; margin-bottom: 12px; }
.brand { font-size: 16px; font-weight: 700; color: #38bdf8; }
.pill { background-color: #1e293b; color: #e2e8f0; padding: 4px 10px; border-radius: 10px; font-size: 12px; }
.card { background-color: #ffffff; border: 1px solid #dbe4f0; border-radius: 14px; padding: 14px; margin-bottom: 12px; }
.hero-title { font-size: 21px; font-weight: 700; color: #0f172a; margin: 0 0 8px 0; }
.subtitle { font-size: 13px; color: #475569; margin: 0 0 10px 0; }
.badge { background-color: #dcfce7; color: #166534; border: 1px solid #86efac; border-radius: 8px; padding: 8px 10px; font-size: 13px; font-weight: 700; margin: 10px 0; }
.grid { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; margin-top: 10px; }
.stat { background-color: #f8fafc; border: 1px solid #e2e8f0; border-radius: 10px; padding: 10px; }
.stat-val { font-size: 16px; font-weight: 700; color: #1d4ed8; }
.stat-lbl { font-size: 12px; color: #64748b; }
.nav-links { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 10px; }
.nav-links a { color: #1d4ed8; font-size: 13px; font-weight: 700; }
"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        css,
    )
        .into_response()
}

async fn serve_hero_png(State(st): State<MockWebState>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/png")],
        (*st.hero_png).clone(),
    )
        .into_response()
}

async fn serve_istanbul() -> Html<String> {
    Html(format!(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>İstanbul Teknoloji ve Rust Tarayıcı Rehberi</title>
  <meta name="description" content="İstanbul merkezli açık kaynak Rust mobil tarayıcı ve bağımsız küresel arama motoru rehberi.">
  <link rel="stylesheet" href="/styles/article.css">
  <script src="https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js"></script>
  <script src="https://www.google-analytics.com/analytics.js"></script>
</head>
<body>
  <div class="topbar">
    <span class="brand">KESTREL • İSTANBUL</span>
    <span class="pill">Saf Rust • 0 WebView</span>
  </div>
  <div class="card">
    <h1 class="hero-title">İstanbul Teknoloji ve Rust Tarayıcı Rehberi</h1>
    <p class="subtitle">Boğaziçi, Şanlıurfa ve tüm dünya için 4 kat daha düşük bellekli mobil web motoru.</p>
    <img src="/assets/istanbul-hero.png" width="334" height="130" alt="İstanbul Boğazı">
    <img src="https://doubleclick.net/pixel.gif" width="1" height="1" alt="">
    <div id="js-status" class="badge">JavaScript bekleniyor...</div>
    <p>İstanbul yazılım ekosistemi, Arena DOM mimarisi, Taffy Flexbox/Grid yerleşimi ve bağımsız Tantivy arama motoru ile modern mobil tarayıcılarda devrim yaratıyor. Türkçe karakterler (ğüşıöç ĞÜŞİÖÇ) tam doğrulukla indekslenir ve çizilir.</p>
    <div class="grid">
      <div class="stat"><div class="stat-val">64 B</div><div class="stat-lbl">Arena DOM Düğümü</div></div>
      <div class="stat"><div class="stat-val">&lt;1 µs</div><div class="stat-lbl">Reklam Kalkanı</div></div>
    </div>
  </div>
  <div class="card">
    <div class="nav-links">
      <a href="/bogazici">Boğaziçi Rehberi</a>
      <a href="/rust-mobile">Rust Mobile Engine</a>
      <a href="/muenchen">München Suchmaschine</a>
      <a href="/arabic-rtl">كيستريل العربي</a>
      <a href="/tokyo-ja">東京 Rust ブラウザ</a>
      <a href="/private/secret.html">Gizli Alan</a>
    </div>
  </div>
  <script>
    var statusEl = document.getElementById("js-status");
    if (statusEl) {{
      statusEl.textContent = "{EXPECTED_JS_BADGE_TEXT}";
    }}
  </script>
</body>
</html>"#
    ))
}

async fn serve_bogazici() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>Boğaziçi Bilim ve Denizcilik Tarihi</title>
  <meta name="description" content="Boğaziçi kıyılarında teknoloji, denizcilik ve açık kaynak mühendislik kültürü.">
</head>
<body>
  <h1>Boğaziçi Bilim ve Denizcilik Tarihi</h1>
  <p>Boğaziçi kıyıları, yüzyıllardır iki kıta arasında denizcilik, bilim ve mühendislik köprüsü olmuştur. Modern yazılım toplulukları burada düşük bellekli sistemler geliştiriyor.</p>
  <p>Detaylar için <a href="/istanbul">İstanbul Teknoloji Rehberi</a> ve <a href="/rust-mobile">Rust Mobil Tarayıcı</a> sayfalarına göz atın.</p>
</body>
</html>"#,
    )
}

async fn serve_rust_mobile() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Kestrel Arena DOM Mobile Browser Architecture</title>
  <meta name="description" content="How pure-Rust Arena DOM, Taffy layout, tiny-skia, and Tantivy achieve 4x lower mobile memory.">
</head>
<body>
  <h1>Kestrel Arena DOM Mobile Browser Architecture</h1>
  <p>Kestrel replaces multi-hundred-megabyte C++ browser stacks with a contiguous 64-byte Arena DOM, viewport-culled tiny-skia rendering, zero-allocation tracker shielding, and an independent sharded Tantivy search engine.</p>
  <p>Read the <a href="/istanbul">İstanbul Turkish engineering guide</a>, <a href="/muenchen">München search research</a>, and <a href="/tokyo-ja">Tokyo browser notes</a>.</p>
</body>
</html>"#,
    )
}

async fn serve_muenchen() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="de">
<head>
  <meta charset="utf-8">
  <title>München Open-Source Suchmaschine in Rust</title>
  <meta name="description" content="Unabhängige Web-Suchmaschine aus München mit verteiltem PageRank und Tantivy.">
</head>
<body>
  <h1>München Open-Source Suchmaschine</h1>
  <p>In München entwickeln Ingenieure eine schnelle, datenschutzfreundliche Suchmaschine mit deterministischem Sharding, SimHash-Deduplizierung und globalem PageRank. Empfohlen: <a href="/istanbul">İstanbul Leitfaden</a> und <a href="/rust-mobile">Rust Browser</a>.</p>
</body>
</html>"#,
    )
}

async fn serve_arabic_rtl() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="ar" dir="rtl">
<head>
  <meta charset="utf-8">
  <title>كيستريل — متصفح ومحرك بحث مستقل</title>
  <meta name="description" content="متصفح كيستريل السريع للهواتف المحمولة ومحرك البحث العالمي المستقل بلغة رست.">
</head>
<body>
  <h1>كيستريل متصفح سريع ومحرك بحث مستقل</h1>
  <p>يدعم متصفح كيستريل النصوص العربية من اليمين إلى اليسار مع استهلاك منخفض جداً للذاكرة وتجربة تصفح خالية من المتتبعات. اقرأ أيضاً <a href="/istanbul">دليل إسطنبول التقني</a>.</p>
</body>
</html>"#,
    )
}

async fn serve_tokyo_ja() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="ja">
<head>
  <meta charset="utf-8">
  <title>東京の高速Rustモバイルブラウザと独立検索エンジン</title>
  <meta name="description" content="東京発の純RustモバイルブラウザKestrelと分散検索エンジンの設計解説。">
</head>
<body>
  <h1>東京の高速Rustモバイルブラウザと独立検索エンジン</h1>
  <p>東京のモバイル開発者向けに設計されたKestrelは、Arena DOMとTantivy分散インデックスで従来の4倍軽量な動作を実現します。<a href="/istanbul">イスタンブール技術ガイド</a>や<a href="/rust-mobile">Rust設計解説</a>も参照してください。</p>
</body>
</html>"#,
    )
}

async fn serve_sitemap_guide() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Kestrel Sitemap Discovery Verification Page</title>
  <meta name="description" content="Discovered exclusively through robots.txt Sitemap XML parsing.">
</head>
<body>
  <h1>Kestrel Sitemap Discovery Verification</h1>
  <p>This document contains sitemap_discovery_marker and is linked exclusively from sitemap.xml to prove RFC 9309 sitemap ingestion works end-to-end. Reference: <a href="/istanbul">İstanbul Portal</a>.</p>
</body>
</html>"#,
    )
}

async fn serve_spam_seo() -> Html<String> {
    let stuffed = "istanbul ".repeat(85);
    let mut links = String::new();
    for i in 0..30 {
        links.push_str(&format!(
            r##"<a href="#promo-{i}">buy cheap istanbul deal {i}</a> "##
        ));
    }
    Html(format!(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>istanbul istanbul istanbul best cheap buy istanbul click free</title>
  <meta name="description" content="istanbul istanbul istanbul cheap free click now">
</head>
<body>
  <h1>istanbul istanbul istanbul</h1>
  <p>{stuffed}</p>
  <div>{links}</div>
</body>
</html>"#
    ))
}

async fn serve_private_secret() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><title>Private Area</title></head>
<body><p>topsecret_robots_token must never appear in the Kestrel search index.</p></body>
</html>"#,
    )
}

/// Procedurally generates a crisp Bosphorus sunset gradient + geometric bridge hero PNG.
fn generate_istanbul_hero_png(width: u32, height: u32) -> Result<Vec<u8>> {
    let mut img = RgbaImage::new(width, height);
    let wf = width as f32;
    let hf = height as f32;

    for y in 0..height {
        let yf = y as f32 / hf;
        for x in 0..width {
            let pixel = if yf < 0.66 {
                // Warm twilight sky gradient (deep navy -> violet -> amber horizon).
                let t = yf / 0.66;
                let r = (18.0 + t * 224.0) as u8;
                let g = (30.0 + t * 118.0) as u8;
                let b = (78.0 + (1.0 - t) * 75.0) as u8;
                Rgba([r, g, b, 255])
            } else {
                // Bosphorus water reflection with subtle ripples.
                let t = (yf - 0.66) / 0.34;
                let shimmer = (((x as f32 * 0.14).sin() + 1.0) * 14.0) as u8;
                let r = (24.0 + (1.0 - t) * 50.0) as u8;
                let g = (52.0 + (1.0 - t) * 42.0) as u8;
                let b = (115.0 - t * 35.0) as u8;
                Rgba([r.saturating_add(shimmer / 2), g, b.saturating_add(shimmer), 255])
            };
            img.put_pixel(x, y, pixel);
        }
    }

    // Glowing sun disc near horizon
    let sun_x = wf * 0.72;
    let sun_y = hf * 0.44;
    let sun_r = hf * 0.15;
    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - sun_x;
            let dy = y as f32 - sun_y;
            if dx * dx + dy * dy <= sun_r * sun_r {
                img.put_pixel(x, y, Rgba([255, 224, 130, 255]));
            }
        }
    }

    // Bosphorus suspension bridge silhouette (towers + deck + parabolic main cable)
    let deck_y = (hf * 0.63) as u32;
    let t1_x = (wf * 0.28) as u32;
    let t2_x = (wf * 0.72) as u32;
    let tower_top = (hf * 0.24) as u32;
    let dark = Rgba([15, 23, 42, 255]);

    for x in 0..width {
        for dy in 0..4 {
            if deck_y + dy < height {
                img.put_pixel(x, deck_y + dy, dark);
            }
        }
        // Parabolic suspension cable between towers
        let norm = if x >= t1_x && x <= t2_x {
            let mid = (t1_x + t2_x) as f32 * 0.5;
            let half = (t2_x - t1_x) as f32 * 0.5;
            let d = (x as f32 - mid) / half;
            tower_top as f32 + (1.0 - d * d) * (deck_y as f32 - tower_top as f32 - 8.0)
        } else if x < t1_x {
            let t = x as f32 / t1_x.max(1) as f32;
            deck_y as f32 - t * (deck_y as f32 - tower_top as f32)
        } else {
            let t = (width - x) as f32 / (width - t2_x).max(1) as f32;
            deck_y as f32 - t * (deck_y as f32 - tower_top as f32)
        };
        let cy = (norm.round() as u32).min(height - 1);
        img.put_pixel(x, cy, dark);
        if cy + 1 < height {
            img.put_pixel(x, cy + 1, dark);
        }
    }

    for tx in [t1_x, t2_x] {
        for y in tower_top..(deck_y + 10).min(height) {
            for dx in 0..6 {
                if tx + dx < width {
                    img.put_pixel(tx + dx, y, dark);
                }
            }
        }
    }

    let mut bytes = Vec::new();
    let encoder = PngEncoder::new(Cursor::new(&mut bytes));
    encoder.write_image(img.as_raw(), width, height, ExtendedColorType::Rgba8)?;
    Ok(bytes)
}

/// Generates `per_shard` distinct non-query background documents for every shard in `engine`
/// so small-corpus demos maintain balanced per-shard IDF regardless of ephemeral port hashing.
fn generate_balanced_background_docs(
    engine: &ShardedSearchEngine,
    per_shard: usize,
) -> Vec<CrawledDocument> {
    let shard_count = engine.shard_count() as usize;
    let mut per_shard_counts = vec![0usize; shard_count];
    let mut docs = Vec::with_capacity(shard_count * per_shard);

    let subjects = [
        ("astronomy", "Orbital telescope photometry and exoplanet spectroscopy archives"),
        ("oceanography", "Deep thermohaline circulation currents and bathymetric telemetry"),
        ("botany", "Alpine conifer resilience and alpine meadow chlorophyll fluorescence"),
        ("geology", "Basalt stratigraphy, seismic wave tomography, and tectonic plates"),
        ("acoustics", "Concert hall reverberation modeling and harmonic timber resonance"),
        ("metallurgy", "Titanium alloy grain refinement and cryogenic fracture toughness"),
        ("meteorology", "Stratospheric jet stream dynamics and barometric pressure grids"),
        ("cartography", "Geodetic projection accuracy and elevation contour interpolation"),
        ("ceramics", "Kiln vitrification chemistry and mineral glaze crystallization"),
        ("linguistics", "Historical phonology, agglutinative morphology, and dialect atlases"),
    ];

    let now = 1_766_500_000u64;
    let mut seq = 0usize;
    while docs.len() < shard_count * per_shard {
        let url = format!("https://archive{}.example.net/reference/{seq}", seq % 12);
        let shard = engine.shard_for_url(&url) as usize;
        seq += 1;
        if per_shard_counts[shard] >= per_shard {
            continue;
        }
        let idx = per_shard_counts[shard];
        per_shard_counts[shard] += 1;

        let (topic, desc) = subjects[(shard * 3 + idx) % subjects.len()];
        let title = format!("Reference Monograph on {topic} Volume {shard}-{idx}");
        let body_text = format!(
            "{desc}. Independent field study entry {seq} for shard {shard} index {idx}, covering peer-reviewed laboratory measurements, open datasets, and reproducible archival tables."
        );
        let content_hash = xxh3_64(body_text.as_bytes());
        docs.push(CrawledDocument {
            url,
            canonical_url: None,
            domain: format!("archive{}.example.net", seq % 12),
            title: title.clone(),
            meta_description: desc.to_string(),
            headings: vec![title],
            body_text,
            outgoing_links: Vec::new(),
            lang: "en".to_string(),
            content_hash,
            simhash: 0,
            status_code: 200,
            fetched_at_unix: now.saturating_sub((seq as u64) * 3_600),
            content_length: 256,
        });
    }
    docs
}
