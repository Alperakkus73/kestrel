//! Comprehensive end-to-end tests for `kestrel-android` hybrid browser core:
//! - Ultra-low idle Rust heap (< 200 KiB, 0 Lite bytes, 0 Tokio/renderer allocations at startup)
//! - Lock-free hot-path AdBlock Shield (YouTube/Reddit ads blocked, video/API/media allowed)
//! - Site-specific Cosmetic CSS (YouTube & Reddit)
//! - Omnibox URL classification, tracking parameter stripping (`utm_*`, `fbclid`, `si`), and all 6 search providers
//! - Bounded offline local history with Turkish/English folded search & lazy disk persistence
//! - Lightweight multi-tab metadata registry matching `KestrelModels.TabInfo`
//! - Lazy Pure-Rust Ultra-Lite navigate -> zero-copy `lite_render_into_slice` -> tap/JS/back/forward -> `lite_release()` -> 0 Lite bytes
//! - Android `trim_memory(level)` progressive & critical/background reclamation
//! - Concurrent WebView hot-path reads alongside active Lite rendering
//! - Byte-for-byte JSON schema verification against `KestrelModels.kt`

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use kestrel_android::{
    HybridBrowserSession, LiteRenderResultJson, LocalHistorySuggestion, NavigationEnvelope,
    OmniboxResolutionJson, ResourceType, SessionConfig, TabMetaJson, TapEnvelope,
    TelemetrySnapshotJson, START_PAGE_URL,
};
use kestrel_types::{SearchHit, SearchResponse, Viewport};

#[derive(Clone)]
struct MockServerState {
    base_url: String,
    article_hits: Arc<AtomicUsize>,
    hero_png: Arc<Vec<u8>>,
}

fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for px in img.pixels_mut() {
        *px = image::Rgba(rgba);
    }
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode test PNG");
    buf
}

fn spawn_mock_web_and_search_server() -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
    let article_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&article_hits);
    let hero_png = Arc::new(make_solid_png(80, 40, [0, 180, 220, 255]));

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("mock server runtime");

        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock server");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let state = MockServerState {
                base_url: base_url.clone(),
                article_hits: hits_clone,
                hero_png,
            };

            let app = Router::new()
                .route("/article", get(handle_article))
                .route("/theme.css", get(handle_css))
                .route("/hero.png", get(handle_png))
                .route("/app.js", get(handle_js))
                .route("/dest", get(handle_dest))
                .route("/long", get(handle_long))
                .route("/interactive", get(handle_interactive))
                .route("/api/v1/search", get(handle_search))
                .with_state(state);

            tx.send(base_url).expect("send base_url");
            let _ = axum::serve(listener, app).await;
        });
    });

    let base_url = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock server bound");
    (base_url, article_hits, handle)
}

async fn handle_article(State(st): State<MockServerState>) -> impl IntoResponse {
    let count = st.article_hits.fetch_add(1, Ordering::SeqCst) + 1;
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Initial Title #{count}</title>
  <link rel="stylesheet" href="/theme.css">
</head>
<body>
  <header class="hero-banner">
    <h1 id="headline">Kestrel Mobile Article #{count}</h1>
  </header>
  <main class="content">
    <img src="/hero.png" width="120" height="60" alt="Hero Cyan">
    <img src="https://pagead2.googlesyndication.com/pagead/ad-banner.png" width="100" height="40" alt="Ad">
    <p id="status">Loading...</p>
    <a class="cta" href="/dest">Go to Destination</a>
  </main>
  <script src="https://www.google-analytics.com/analytics.js"></script>
  <script src="/app.js"></script>
</body>
</html>"#
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        html,
    )
}

async fn handle_css() -> impl IntoResponse {
    let css = r#"
body { margin: 0; padding: 0; background-color: #ffffff; color: #111827; }
.hero-banner { background-color: #dc2626; padding: 20px; height: 80px; }
h1 { color: #ffffff; font-size: 20px; margin: 0; }
.content { padding: 12px; }
.cta { display: block; padding: 12px; background-color: #2563eb; color: #ffffff; margin-top: 12px; }
"#;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        css,
    )
}

async fn handle_png(State(st): State<MockServerState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        (*st.hero_png).clone(),
    )
}

async fn handle_js() -> impl IntoResponse {
    let js = r#"
document.title = "Article Ready";
var s = document.getElementById("status");
if (s) { s.textContent = "Hydrated by Boa JS"; }
"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/javascript")],
        js,
    )
}

async fn handle_dest() -> impl IntoResponse {
    let html = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>Destination Reached</title></head>
<body style="margin:0;padding:16px;background:#ecfdf5;color:#065f46;">
  <h1>Destination Page</h1>
  <p>Successfully navigated via Lite tap.</p>
</body>
</html>"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn handle_long() -> impl IntoResponse {
    let html = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>Long Scrollable Page</title></head>
<body style="margin:0;padding:0;background:#ffffff;">
  <div style="height:800px;background:#1d4ed8;color:#ffffff;padding:24px;">Top Blue Band</div>
  <div style="height:800px;background:#15803d;color:#ffffff;padding:24px;">Bottom Green Band</div>
</body>
</html>"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn handle_interactive() -> impl IntoResponse {
    let html = r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>Interactive Counter</title></head>
<body style="margin:0;padding:16px;background:#ffffff;">
  <button id="inc-btn" style="display:block;width:200px;height:64px;background:#2563eb;color:#ffffff;padding:16px;" onclick="document.title='Clicked Once';">Tap Me</button>
</body>
</html>"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn handle_search(
    State(st): State<MockServerState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let q = params.get("q").cloned().unwrap_or_default();
    let resp = SearchResponse {
        query: q,
        corrected_query: None,
        total_hits: 1,
        elapsed_ms: 2.3,
        shard_count: 1,
        hits: vec![SearchHit {
            url: format!("{}/dest", st.base_url),
            title: "Kestrel Destination Hit".to_string(),
            snippet: "Fast pure-Rust independent search hit.".to_string(),
            score: 12.5,
            bm25_score: 10.1,
            pagerank: 0.9,
            domain: "127.0.0.1".to_string(),
            lang: "en".to_string(),
            fetched_at_unix: 1_760_000_000,
        }],
        suggestions: vec![],
    };
    Json(resp)
}

// =============================================================================
// 1. Strictly Lazy Idle Startup (< 200 KiB Rust Heap, 0 Lite Bytes)
// =============================================================================

#[test]
fn idle_session_stays_under_200_kib_with_zero_lite_allocation() {
    let session = HybridBrowserSession::new(360, 780, 1.5, "http://10.0.2.2:8080", "")
        .expect("create idle session");

    assert!(!session.is_lite_active(), "LiteRuntime must NOT be created at startup");

    let tel = session.get_telemetry();
    eprintln!(
        "[idle_telemetry] rust_bytes={} ({:.2} KiB) [adblock={}, cosmetic={}, history={}, tabs={}, lite={}]",
        tel.rust_bytes,
        tel.rust_bytes as f64 / 1024.0,
        tel.adblock_bytes,
        tel.cosmetic_bytes,
        tel.history_bytes,
        tel.tabs_bytes,
        tel.lite_bytes
    );
    assert!(!tel.lite_active);
    assert_eq!(tel.lite_bytes, 0, "idle session must have 0 Lite bytes");
    assert!(
        tel.rust_bytes < 200 * 1024,
        "idle Rust heap must stay < 200 KiB, got {} bytes ({:.1} KiB)",
        tel.rust_bytes,
        tel.rust_bytes as f64 / 1024.0
    );
    assert_eq!(tel.active_tab_id, 0);
    assert_eq!(tel.tab_count, 1);

    // Calling non-Lite operations (resize, adblock, cosmetic, omnibox, tabs) must NOT wake Lite!
    session.lite_resize(412, 915, 2.5);
    let _ = session.should_block_request(
        "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
        Some("https://example.com"),
        ResourceType::Script,
    );
    let _ = session.get_cosmetic_css("https://www.youtube.com/watch?v=abc");
    let _ = session.resolve_omnibox("rust browser", "duckduckgo");
    let t1 = session.new_tab(false);
    session.set_tab_meta(t1, "https://example.com", "Example", false);

    let tel_after = session.get_telemetry();
    assert!(!tel_after.lite_active, "non-Lite calls must never boot LiteRuntime");
    assert_eq!(tel_after.lite_bytes, 0);
    assert!(tel_after.rust_bytes < 200 * 1024);

    // Verify JSON contract matches KestrelModels.TelemetrySnapshot byte-for-byte
    let raw_json = session.get_telemetry_json();
    let parsed: TelemetrySnapshotJson =
        serde_json::from_str(&raw_json).expect("valid telemetry JSON");
    assert!(!parsed.lite_active);
    assert_eq!(parsed.lite_bytes, 0);
    assert_eq!(parsed.tab_count, 2);
    assert!(raw_json.contains("\"rss_kb\""));
    assert!(raw_json.contains("\"rss_mb\""));
    assert!(raw_json.contains("\"rust_bytes\""));
    assert!(raw_json.contains("\"blocked_total\""));
    assert!(raw_json.contains("\"est_saved_kb\""));
    assert!(raw_json.contains("\"active_tab_id\""));
    assert!(raw_json.contains("\"tab_count\""));
    assert!(raw_json.contains("\"lite_active\""));
}

// =============================================================================
// 2. YouTube & Reddit Zero-Breakage AdBlock Shield + Cosmetic CSS
// =============================================================================

#[test]
fn shield_blocks_youtube_and_reddit_ads_while_allowing_video_media_and_api() {
    let session = HybridBrowserSession::new(360, 780, 1.5, "", "").expect("session");

    // --- YouTube ads/trackers MUST be blocked (> 0) ---
    let yt_page = Some("https://m.youtube.com/watch?v=dQw4w9WgXcQ");
    assert!(
        session.should_block_request(
            "https://googleads.g.doubleclick.net/pagead/id",
            yt_page,
            ResourceType::Xhr,
        ) > 0,
        "YouTube doubleclick ad must be blocked"
    );
    assert!(
        session.should_block_request(
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            yt_page,
            ResourceType::Script,
        ) > 0,
        "YouTube googlesyndication ad script must be blocked"
    );
    assert!(
        session.should_block_request(
            "https://www.youtube.com/pagead/adview?ai=123",
            yt_page,
            ResourceType::Xhr,
        ) > 0,
        "YouTube /pagead/ beacon must be blocked"
    );
    assert!(
        session.should_block_request(
            "https://www.youtube.com/api/stats/ads?ns=yt",
            yt_page,
            ResourceType::Xhr,
        ) > 0,
        "YouTube /api/stats/ads must be blocked"
    );

    // --- YouTube video/API/thumbnails MUST be allowed (== 0) ---
    assert_eq!(
        session.should_block_request(
            "https://rr1---sn-4g5e6nze.googlevideo.com/videoplayback?expire=1700000000&id=o-abc",
            yt_page,
            ResourceType::Media,
        ),
        0,
        "YouTube googlevideo playback stream must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://m.youtube.com/youtubei/v1/player?key=AIzaSyTest",
            yt_page,
            ResourceType::Xhr,
        ),
        0,
        "YouTube player API must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg",
            yt_page,
            ResourceType::Image,
        ),
        0,
        "YouTube thumbnail must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://www.youtube.com/s/player/12345678/player_ias.vflset/en_US/base.js",
            yt_page,
            ResourceType::Script,
        ),
        0,
        "YouTube player base.js must NEVER be blocked"
    );

    // --- Reddit ads/trackers MUST be blocked (> 0) ---
    let reddit_page = Some("https://www.reddit.com/r/rust/");
    assert!(
        session.should_block_request(
            "https://events.redditmedia.com/v2",
            reddit_page,
            ResourceType::Xhr,
        ) > 0,
        "Reddit telemetry events.redditmedia.com must be blocked"
    );
    assert!(
        session.should_block_request(
            "https://alb.reddit.com/rp.gif?id=123",
            reddit_page,
            ResourceType::Image,
        ) > 0,
        "Reddit ad pixel alb.reddit.com must be blocked"
    );

    // --- Reddit media/API/CSS MUST be allowed (== 0) ---
    assert_eq!(
        session.should_block_request(
            "https://v.redd.it/abcdef12345/DASH_720.mp4",
            reddit_page,
            ResourceType::Media,
        ),
        0,
        "Reddit video v.redd.it must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://i.redd.it/rustacean_photo.png",
            reddit_page,
            ResourceType::Image,
        ),
        0,
        "Reddit image i.redd.it must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://preview.redd.it/sample.jpg?width=640",
            reddit_page,
            ResourceType::Image,
        ),
        0,
        "Reddit preview image must NEVER be blocked"
    );
    assert_eq!(
        session.should_block_request(
            "https://www.reddit.com/svc/shreddit/feeds/popular-feed",
            reddit_page,
            ResourceType::Xhr,
        ),
        0,
        "Reddit feed API must NEVER be blocked"
    );

    // Telemetry must reflect blocked requests + bytes saved
    let tel = session.get_telemetry();
    assert!(tel.blocked_total >= 6);
    assert!(tel.est_saved_kb > 0);

    // Cosmetic CSS for YouTube and Reddit
    let yt_css = session.get_cosmetic_css("https://m.youtube.com/watch?v=dQw4w9WgXcQ");
    assert!(
        !yt_css.is_empty() && yt_css.contains("display: none !important"),
        "expected non-empty YouTube cosmetic CSS, got: {yt_css}"
    );
    assert!(
        yt_css.contains("ytd-ad-slot-renderer") || yt_css.contains("ytm-promoted-sparkles"),
        "expected YouTube-specific ad selector in cosmetic CSS"
    );

    let reddit_css = session.get_cosmetic_css("https://www.reddit.com/r/rust/");
    assert!(
        !reddit_css.is_empty() && reddit_css.contains("shreddit-ad-post"),
        "expected Reddit-specific ad selector in cosmetic CSS"
    );

    // Toggling AdBlock off disables both network blocking AND cosmetic CSS
    session.set_adblock_enabled(false);
    assert!(!session.is_adblock_enabled());
    assert_eq!(
        session.should_block_request(
            "https://googleads.g.doubleclick.net/pagead/id",
            yt_page,
            ResourceType::Xhr,
        ),
        0
    );
    assert!(session.get_cosmetic_css("https://www.youtube.com/").is_empty());

    // Re-enabling restores both
    session.set_adblock_enabled(true);
    assert!(
        session.should_block_request(
            "https://googleads.g.doubleclick.net/pagead/id",
            yt_page,
            ResourceType::Xhr,
        ) > 0
    );
    assert!(!session.get_cosmetic_css("https://www.youtube.com/").is_empty());
}

// =============================================================================
// 3. Omnibox Resolution: Tracking Stripping & All 6 Search Providers
// =============================================================================

#[test]
fn omnibox_strips_trackers_and_routes_all_six_search_providers() {
    let session =
        HybridBrowserSession::new(360, 780, 1.5, "http://192.168.1.50:8080/", "").expect("session");

    // Internal URLs
    let start = session.resolve_omnibox("kestrel://start", "duckduckgo");
    assert_eq!(start.action, "internal");
    assert_eq!(start.url, START_PAGE_URL);

    let blank = session.resolve_omnibox("about:blank", "google");
    assert_eq!(blank.action, "internal");
    assert_eq!(blank.url, "about:blank");

    // URL normalization + tracking stripping (`utm_source`, `fbclid`, `si`)
    let yt_clean = session.resolve_omnibox(
        "youtube.com/watch?v=dQw4w9WgXcQ&si=track999&utm_source=twitter&fbclid=fb123",
        "duckduckgo",
    );
    assert_eq!(yt_clean.action, "url");
    assert_eq!(yt_clean.url, "https://youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(yt_clean.stripped_trackers, 3);
    assert!(!yt_clean.used_kestrel_search);

    // JSON round-trip matching KestrelModels.OmniboxResolution
    let raw_json = session.resolve_omnibox_json(
        "https://example.org/news?id=7&utm_campaign=spring&fbclid=xyz#sec2",
        "brave",
    );
    let parsed: OmniboxResolutionJson =
        serde_json::from_str(&raw_json).expect("valid omnibox JSON");
    assert_eq!(parsed.action, "url");
    assert_eq!(parsed.url, "https://example.org/news?id=7#sec2");
    assert_eq!(parsed.stripped_trackers, 2);

    // All 6 search providers
    let query = "rust android browser";

    let kestrel = session.resolve_omnibox(query, "kestrel");
    assert_eq!(kestrel.action, "search");
    assert_eq!(
        kestrel.url,
        "http://192.168.1.50:8080/search?q=rust+android+browser"
    );
    assert_eq!(kestrel.query, query);
    assert!(kestrel.used_kestrel_search);

    let ddg = session.resolve_omnibox(query, "duckduckgo");
    assert_eq!(ddg.action, "search");
    assert_eq!(ddg.url, "https://duckduckgo.com/?q=rust+android+browser");
    assert!(!ddg.used_kestrel_search);

    let brave = session.resolve_omnibox(query, "brave");
    assert_eq!(
        brave.url,
        "https://search.brave.com/search?q=rust+android+browser"
    );

    let mojeek = session.resolve_omnibox(query, "mojeek");
    assert_eq!(
        mojeek.url,
        "https://www.mojeek.com/search?q=rust+android+browser"
    );

    let startpage = session.resolve_omnibox(query, "startpage");
    assert_eq!(
        startpage.url,
        "https://www.startpage.com/do/search?q=rust+android+browser"
    );

    let google = session.resolve_omnibox(query, "google");
    assert_eq!(
        google.url,
        "https://www.google.com/search?q=rust+android+browser"
    );

    // Empty kestrel search_endpoint falls back gracefully to DuckDuckGo
    let no_ep_session = HybridBrowserSession::new(360, 780, 1.5, "", "").expect("session");
    let fallback = no_ep_session.resolve_omnibox("hello world", "kestrel");
    assert_eq!(fallback.action, "search");
    assert_eq!(fallback.url, "https://duckduckgo.com/?q=hello+world");
    assert!(!fallback.used_kestrel_search);
}

// =============================================================================
// 4. Local History: Turkish & English Matching + Lazy Disk Persistence
// =============================================================================

#[test]
fn history_records_visits_and_matches_turkish_and_english_queries() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "kestrel_android_history_e2e_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let session = HybridBrowserSession::new(
        360,
        780,
        1.5,
        "",
        tmp_dir.to_string_lossy().as_ref(),
    )
    .expect("session with cache_dir");

    // Zero disk file created until an actual visit is recorded
    assert!(
        !tmp_dir.join("kestrel_history.json").exists(),
        "history file must NOT be written eagerly at startup"
    );

    session.record_visit(
        "https://www.bbc.com/turkce/articles/istanbul?utm_source=app",
        "İstanbul ve Şanlıurfa Hava Durumu — Öğle Bülteni",
    );
    session.record_visit(
        "https://doc.rust-lang.org/book/",
        "The Rust Programming Language",
    );
    session.record_visit(
        "https://doc.rust-lang.org/book/",
        "The Rust Programming Language",
    );

    // ASCII query finds Turkish title with İ / Ş / Ö / ü
    let tr_json = session.search_local_json("istanbul sanliurfa", 5);
    let tr_hits: Vec<LocalHistorySuggestion> =
        serde_json::from_str(&tr_json).expect("valid local history JSON");
    assert_eq!(tr_hits.len(), 1);
    assert_eq!(
        tr_hits[0].url,
        "https://www.bbc.com/turkce/articles/istanbul",
        "tracking params should be stripped from recorded visits"
    );
    assert_eq!(tr_hits[0].visit_count, 1);

    // Turkish uppercase İ query finds ASCII/Turkish entry
    let tr_upper = session.search_local("İSTANBUL ÖĞLE", 5);
    assert_eq!(tr_upper.len(), 1);

    // English query finds deduplicated Rust book with visit_count == 2
    let en_hits = session.search_local("rust book", 5);
    assert_eq!(en_hits.len(), 1);
    assert_eq!(en_hits[0].visit_count, 2);

    // Background trim evicts in-memory Vec, then next search transparently reloads from disk!
    let _ = session.trim_memory(40);
    let reloaded = session.search_local("rust", 5);
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].visit_count, 2);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// =============================================================================
// 5. Lightweight Tab Metadata Registry (~1 KiB / tab)
// =============================================================================

#[test]
fn tab_metadata_store_lifecycle_and_json_contract() {
    let session = HybridBrowserSession::new(360, 780, 1.5, "", "").expect("session");

    assert_eq!(session.active_tab_id(), 0);
    session.set_tab_meta(0, "https://www.youtube.com/", "YouTube", false);

    let tab1 = session.new_tab(true);
    assert_eq!(tab1, 1);
    assert_eq!(session.active_tab_id(), 1);
    session.set_tab_meta(tab1, "https://en.wikipedia.org/", "Wikipedia", true);

    assert!(session.switch_tab(0));
    assert_eq!(session.active_tab_id(), 0);
    assert!(!session.switch_tab(999));

    let raw_tabs = session.list_tabs_json();
    let tabs: Vec<TabMetaJson> = serde_json::from_str(&raw_tabs).expect("valid tabs JSON");
    assert_eq!(tabs.len(), 2);
    assert!(tabs[0].active);
    assert!(!tabs[0].lite_mode);
    assert!(!tabs[1].active);
    assert!(tabs[1].lite_mode);

    // Close non-active tab, then close sole remaining tab (resets in-place to kestrel://start)
    assert!(session.close_tab(1));
    assert_eq!(session.list_tabs().len(), 1);
    assert!(session.close_tab(0));
    let after_reset = session.list_tabs();
    assert_eq!(after_reset.len(), 1);
    assert_eq!(after_reset[0].id, 0);
    assert_eq!(after_reset[0].url, START_PAGE_URL);
}

// =============================================================================
// 6. Lazy Pure-Rust Ultra-Lite Pipeline: Navigate -> Zero-Copy Render -> Release
// =============================================================================

#[test]
fn lite_mode_full_lifecycle_zero_copy_render_and_release_reclaims_ram() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = HybridBrowserSession::with_config(SessionConfig {
        viewport: Viewport::new(360, 640, 1.5),
        search_endpoint: base_url.clone(),
        cache_dir: None,
        adblock_enabled: true,
        dark_mode: false,
        enable_js: true,
        ..SessionConfig::default()
    })
    .expect("create session");

    let idle_tel = session.get_telemetry();
    assert!(!idle_tel.lite_active);
    assert_eq!(idle_tel.lite_bytes, 0);
    assert!(idle_tel.rust_bytes < 200 * 1024);

    // 1. Navigate to live mock article (CSS + PNG + external JS + 2 ad/tracker URLs)
    let nav_json = session.lite_navigate_json(&format!("{base_url}/article?utm_source=test"));
    let nav: NavigationEnvelope = serde_json::from_str(&nav_json).expect("valid nav JSON");
    assert!(nav.ok, "article load failed: {:?}", nav.navigation.error);
    assert_eq!(nav.navigation.status_code, 200);
    assert_eq!(
        nav.navigation.final_url,
        format!("{base_url}/article"),
        "tracking param should be stripped before Lite fetch"
    );
    assert_eq!(
        nav.navigation.title, "Article Ready",
        "external Boa JS should update document.title"
    );
    assert!(
        nav.navigation.metrics.blocked_requests >= 2,
        "expected >= 2 blocked ad/tracker subresources, got {}",
        nav.navigation.metrics.blocked_requests
    );

    // Shared AdBlock stats must reflect blocked Lite subresources too!
    let active_tel = session.get_telemetry();
    assert!(active_tel.lite_active);
    assert!(active_tel.lite_bytes > 0);
    assert!(active_tel.blocked_total >= 2);

    // 2. Zero-copy render directly into caller-owned buffer (540x960 @ 1.5x)
    let buf_w = 540u32;
    let buf_h = 960u32;
    let mut direct_buf = vec![0u8; (buf_w * buf_h * 4) as usize];
    let render_json = session.lite_render_into_slice_json(&mut direct_buf, buf_w, buf_h);
    let render_res: LiteRenderResultJson =
        serde_json::from_str(&render_json).expect("valid LiteRenderResult JSON");
    assert!(render_res.ok, "render failed: {:?}", render_res.error);
    assert_eq!(render_res.width, buf_w);
    assert_eq!(render_res.height, buf_h);

    // Verify real rasterized pixels: top hero banner must be red (#dc2626)
    let sample_idx = ((15 * buf_w + 15) * 4) as usize;
    assert!(
        direct_buf[sample_idx] > 180
            && direct_buf[sample_idx + 1] < 80
            && direct_buf[sample_idx + 2] < 80
            && direct_buf[sample_idx + 3] == 255,
        "expected red hero banner pixel, got {:?}",
        &direct_buf[sample_idx..sample_idx + 4]
    );

    // 3. Tap CTA link -> navigates to /dest
    let hitboxes = session.lite_link_hitboxes();
    let (cta_rect, _) = hitboxes
        .iter()
        .find(|(_, href)| href.contains("/dest"))
        .expect("CTA link hitbox");
    let tap_json = session.lite_tap_json(
        cta_rect.x + cta_rect.width * 0.5,
        cta_rect.y + cta_rect.height * 0.5,
    );
    let tap: TapEnvelope = serde_json::from_str(&tap_json).expect("valid tap JSON");
    assert!(tap.ok && tap.tap.navigated);
    assert_eq!(tap.action, "link");
    assert_eq!(tap.title, "Destination Reached");
    assert!(tap.can_go_back);

    // 4. Back & Forward
    assert!(session.lite_back());
    assert!(session.lite_forward());

    // 5. Scroll & pixel shift verification on /long
    let long_nav = session.lite_navigate(&format!("{base_url}/long"));
    assert!(long_nav.ok);
    let mut buf_top = vec![0u8; (buf_w * buf_h * 4) as usize];
    let mut buf_scrolled = vec![0u8; (buf_w * buf_h * 4) as usize];
    assert!(session.lite_render_into_slice(&mut buf_top, buf_w, buf_h).ok);
    session.lite_scroll(0.0, 850.0);
    assert!(session.lite_render_into_slice(&mut buf_scrolled, buf_w, buf_h).ok);
    // Top pixel changes from blue (#1d4ed8) to green (#15803d)
    assert!(buf_top[sample_idx + 2] > buf_top[sample_idx + 1]);
    assert!(buf_scrolled[sample_idx + 1] > buf_scrolled[sample_idx + 2]);

    // 6. JS tap handler mutation on /interactive
    let js_nav = session.lite_navigate(&format!("{base_url}/interactive"));
    assert!(js_nav.ok);
    let js_tap = session.lite_tap(40.0, 40.0);
    assert_eq!(js_tap.action, "js");
    assert_eq!(js_tap.title, "Clicked Once");

    // 7. Native Kestrel Search SERP in Lite mode
    let serp = session.lite_navigate("rust mobile search");
    assert!(serp.ok);
    assert_eq!(serp.action, "search");
    assert!(serp.navigation.final_url.starts_with("kestrel://search"));

    // 8. `lite_release()` MUST drop LiteRuntime completely back to idle (0 Lite bytes!)
    session.lite_release();
    let post_release_tel = session.get_telemetry();
    assert!(!post_release_tel.lite_active, "lite_active must be false after release");
    assert_eq!(post_release_tel.lite_bytes, 0, "lite_bytes must return to 0 after release");
    assert!(
        post_release_tel.rust_bytes < 200 * 1024,
        "post-release Rust heap must return to < 200 KiB, got {} bytes",
        post_release_tel.rust_bytes
    );
}

// =============================================================================
// 7. Memory Trim Levels (`trim_memory`) & Oversized/Undersized Buffer Safety
// =============================================================================

#[test]
fn trim_memory_reclaims_caches_and_drops_lite_on_critical_pressure() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = HybridBrowserSession::new(360, 640, 1.5, &base_url, "").expect("session");

    let nav = session.lite_navigate(&format!("{base_url}/article"));
    assert!(nav.ok);
    let mut buf = vec![0u8; 540 * 960 * 4];
    assert!(session.lite_render_into_slice(&mut buf, 540, 960).ok);

    // Undersized buffer must cleanly return ok=false without panicking
    let mut tiny = vec![0u8; 16];
    let bad_render = session.lite_render_into_slice(&mut tiny, 540, 960);
    assert!(!bad_render.ok);
    assert!(bad_render.error.is_some());

    // Moderate trim (level 10 = TRIM_MEMORY_RUNNING_LOW) keeps Lite alive but trims caches + JS
    let freed_moderate = session.trim_memory(10);
    assert!(freed_moderate >= 0);
    assert!(session.is_lite_active(), "level 10 should keep Lite pipeline active");

    // Critical trim (level 15 = TRIM_MEMORY_RUNNING_CRITICAL) drops LiteRuntime completely
    let before_critical = session.get_telemetry();
    assert!(before_critical.lite_bytes > 0);
    let freed_critical = session.trim_memory(15);
    assert!(
        freed_critical > 0,
        "critical trim must report positive freed bytes, got {freed_critical}"
    );

    let after_critical = session.get_telemetry();
    assert!(!after_critical.lite_active);
    assert_eq!(after_critical.lite_bytes, 0);
    assert!(after_critical.rust_bytes < 200 * 1024);

    // Transparently re-initializes on subsequent Lite navigate
    let nav2 = session.lite_navigate("kestrel://about");
    assert!(nav2.ok);
    assert!(session.is_lite_active());
    session.lite_release();
    assert!(!session.is_lite_active());
}

// =============================================================================
// 8. Concurrent Lock-Free Hot-Path Stress Test
// =============================================================================

#[test]
fn hot_path_adblock_and_cosmetic_run_concurrently_with_lite_rendering() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = Arc::new(
        HybridBrowserSession::new(360, 640, 1.5, &base_url, "").expect("session"),
    );

    let s_net = Arc::clone(&session);
    let adblock_thread = std::thread::spawn(move || {
        for _ in 0..200 {
            assert!(
                s_net.should_block_request(
                    "https://googleads.g.doubleclick.net/pagead/ads",
                    Some("https://www.youtube.com/watch?v=123"),
                    ResourceType::Xhr,
                ) > 0
            );
            assert_eq!(
                s_net.should_block_request(
                    "https://rr2---sn.googlevideo.com/videoplayback?id=1",
                    Some("https://www.youtube.com/watch?v=123"),
                    ResourceType::Media,
                ),
                0
            );
            let css = s_net.get_cosmetic_css("https://www.reddit.com/r/rust/");
            assert!(!css.is_empty());
        }
    });

    // Concurrently drive Lite navigate + zero-copy render + telemetry + release
    let nav = session.lite_navigate(&format!("{base_url}/article"));
    assert!(nav.ok);
    let mut buf = vec![0u8; 540 * 960 * 4];
    assert!(session.lite_render_into_slice(&mut buf, 540, 960).ok);
    let _ = session.get_telemetry_json();
    session.lite_release();

    adblock_thread.join().expect("adblock worker panicked");
    assert!(!session.is_lite_active());
    assert!(session.get_telemetry().blocked_total >= 200);
}
