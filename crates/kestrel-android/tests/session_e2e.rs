//! End-to-end tests for `kestrel-android` (`BrowserSession`, multi-tab state, omnibox routing,
//! subresource CSS/image/script loading, AdBlock Shield, Kestrel SERP + tap navigation,
//! back/forward/reload, JS click mutation, scroll/resize/zoom, redb disk cache, and JSON contracts).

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
    BrowserSession, NavigationEnvelope, SessionConfig, SessionMetricsSnapshot, TabEntryJson,
    TapEnvelope,
};
use kestrel_types::{
    NavigationResult, SearchHit, SearchResponse, TabSummary, TapResult, Viewport,
};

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

    let base_url = rx.recv_timeout(Duration::from_secs(5)).expect("mock server bound");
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
<html lang="tr">
<head>
  <meta charset="utf-8">
  <title>İstanbul Destination Page</title>
  <style>
    body { margin: 0; padding: 16px; background: #0f172a; color: #f8fafc; }
    h1 { color: #38bdf8; }
  </style>
</head>
<body>
  <h1>İstanbul — Kestrel Destination</h1>
  <p>Pure-Rust rendered page reached from Kestrel Search SERP!</p>
</body>
</html>"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn handle_long() -> impl IntoResponse {
    let mut blocks = String::new();
    for i in 0..40 {
        blocks.push_str(&format!(
            r#"<div style="height:60px;margin:8px;background:#e2e8f0;padding:8px;">Section #{i}</div>"#
        ));
    }
    let html = format!(
        r#"<!DOCTYPE html><html><head><title>Long Page</title></head><body style="margin:0">{blocks}</body></html>"#
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn handle_interactive() -> impl IntoResponse {
    let html = r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <title>Interactive Before</title>
  <style>
    body { margin: 0; padding: 12px; background: #ffffff; }
    #toggle { display: block; width: 220px; height: 60px; background: #1d4ed8; color: #ffffff; padding: 12px; }
    #swatch { display: block; width: 220px; height: 100px; margin-top: 12px; background: #dc2626; }
  </style>
</head>
<body>
  <button id="toggle" onclick="document.getElementById('swatch').style.backgroundColor = '#16a34a'; document.title = 'Interactive After';">Toggle Green</button>
  <div id="swatch">Color Swatch</div>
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
) -> Json<SearchResponse> {
    let q = params.get("q").cloned().unwrap_or_default();
    let dest_url = format!("{}/dest", st.base_url);
    Json(SearchResponse {
        query: q,
        corrected_query: None,
        total_hits: 2,
        elapsed_ms: 1.8,
        shard_count: 4,
        hits: vec![
            SearchHit {
                url: dest_url,
                title: "İstanbul Kestrel Browser Guide".to_string(),
                snippet: "Ultra-fast pure-Rust mobile browser and independent search engine.".to_string(),
                score: 12.4,
                bm25_score: 8.9,
                pagerank: 0.91,
                domain: "127.0.0.1".to_string(),
                lang: "tr".to_string(),
                fetched_at_unix: 1_766_000_000,
            },
            SearchHit {
                url: format!("{}/article", st.base_url),
                title: "Kestrel Mobile Article".to_string(),
                snippet: "Benchmarking Arena DOM and pre-flight AdBlock Shield.".to_string(),
                score: 9.2,
                bm25_score: 6.7,
                pagerank: 0.78,
                domain: "127.0.0.1".to_string(),
                lang: "en".to_string(),
                fetched_at_unix: 1_766_000_000,
            },
        ],
        suggestions: vec!["kestrel rust mobile".to_string()],
    })
}

fn has_color_approx(rgba: &[u8], target: [u8; 3], tol: i16) -> bool {
    rgba.chunks_exact(4).any(|px| {
        px[3] >= 240
            && (px[0] as i16 - target[0] as i16).abs() <= tol
            && (px[1] as i16 - target[1] as i16).abs() <= tol
            && (px[2] as i16 - target[2] as i16).abs() <= tol
    })
}

fn is_non_blank_rgba(rgba: &[u8]) -> bool {
    if rgba.len() < 8 {
        return false;
    }
    let first = &rgba[0..4];
    rgba.chunks_exact(4).any(|px| px != first)
}

#[test]
fn start_page_about_page_and_internal_urls_render_non_blank_rgba() {
    let session = BrowserSession::new(390, 844, 2.0, "http://127.0.0.1:1", "")
        .expect("create session");

    // Re-navigating to kestrel://start on boot (mirroring Android MainActivity) must not duplicate history.
    let boot = session.navigate_envelope("kestrel://start");
    assert!(boot.ok);
    assert_eq!(boot.navigation.final_url, "kestrel://start");
    assert!(!boot.can_go_back);
    assert!(!boot.can_go_forward);
    assert_eq!(boot.width, 780);
    assert_eq!(boot.height, 1688);

    let rgba = session.render_rgba();
    assert_eq!(rgba.len(), 780 * 1688 * 4);
    assert!(is_non_blank_rgba(&rgba), "start page RGBA must be non-blank");

    // Navigate to kestrel://about
    let about = session.navigate_envelope("kestrel://about");
    assert!(about.ok);
    assert_eq!(about.navigation.final_url, "kestrel://about");
    assert!(about.navigation.title.contains("Kestrel"));
    assert!(about.can_go_back);
    let about_rgba = session.render_rgba();
    assert_eq!(about_rgba.len(), 780 * 1688 * 4);
    assert!(is_non_blank_rgba(&about_rgba), "about page RGBA must be non-blank");

    // Navigate to data: URL and about:blank
    let data_res = session.navigate("data:text/html,<h1>Hello%20Kestrel</h1>");
    assert!(data_res.error.is_none());
    assert_eq!(data_res.status_code, 200);

    let blank = session.navigate("about:blank");
    assert_eq!(blank.final_url, "about:blank");
    assert_eq!(blank.status_code, 200);
}

#[test]
fn live_http_navigation_loads_css_image_js_blocks_ads_and_reloads() {
    let (base_url, article_hits, _server) = spawn_mock_web_and_search_server();

    let session = BrowserSession::new(360, 640, 1.0, &base_url, "").expect("create session");
    assert!(session.is_adblock_enabled());

    let article_url = format!("{base_url}/article");
    let nav = session.navigate(&article_url);
    assert!(nav.error.is_none(), "unexpected error: {:?}", nav.error);
    assert_eq!(nav.status_code, 200);
    assert_eq!(nav.final_url, article_url);
    // External /app.js mutates document.title to "Article Ready"
    assert_eq!(nav.title, "Article Ready");
    // AdBlock Shield must have blocked both the ad image and google-analytics script pre-flight!
    assert!(
        nav.metrics.blocked_requests >= 2,
        "expected >= 2 blocked ad/tracker requests, got {}",
        nav.metrics.blocked_requests
    );
    assert!(nav.metrics.dom_nodes > 10);
    assert!(nav.metrics.estimated_memory_bytes > 0);
    assert_eq!(article_hits.load(Ordering::SeqCst), 1);

    let rgba = session.render_rgba();
    assert_eq!(rgba.len(), 360 * 640 * 4);
    assert!(is_non_blank_rgba(&rgba));
    // External /theme.css paints crimson banner (#dc2626 = 220, 38, 38)
    assert!(
        has_color_approx(&rgba, [220, 38, 38], 3),
        "external CSS crimson banner color should be rendered into RGBA"
    );
    // External /hero.png paints cyan pixels (0, 180, 220)
    assert!(
        has_color_approx(&rgba, [0, 180, 220], 3),
        "external PNG cyan image should be decoded and rendered into RGBA"
    );

    // Reload bypasses HTTP cache and fetches a fresh copy from the server
    let reloaded = session.reload();
    assert!(reloaded.error.is_none());
    assert_eq!(reloaded.status_code, 200);
    assert_eq!(article_hits.load(Ordering::SeqCst), 2);

    // Toggle AdBlock Shield runtime state
    session.set_adblock_enabled(false);
    assert!(!session.is_adblock_enabled());
    let snap = session.get_metrics_snapshot();
    assert!(!snap.ad_block_enabled);
    session.set_adblock_enabled(true);
    assert!(session.is_adblock_enabled());
}

#[test]
fn search_query_renders_serp_tap_link_navigates_and_back_forward_works() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = BrowserSession::new(390, 844, 1.0, &base_url, "").expect("create session");

    // Raw query classified as SearchQuery -> queries /api/v1/search?q=... -> renders SERP!
    let serp = session.navigate_envelope("kestrel rust istanbul");
    assert!(serp.ok, "serp error: {:?}", serp.navigation.error);
    assert_eq!(serp.action, "search");
    assert!(serp.navigation.final_url.starts_with("kestrel://search?q="));
    assert!(serp.navigation.title.contains("Kestrel Search"));

    let serp_rgba = session.render_rgba();
    assert_eq!(serp_rgba.len(), 390 * 844 * 4);
    assert!(is_non_blank_rgba(&serp_rgba), "SERP RGBA must be non-blank");

    // Locate the first search result hitbox pointing to /dest and tap its center
    let expected_dest = format!("{base_url}/dest");
    let hitboxes = session.active_link_hitboxes();
    let (link_rect, _) = hitboxes
        .iter()
        .find(|(_, href)| href == &expected_dest)
        .expect("SERP must emit LinkHitbox for top result /dest");

    let tap_x = link_rect.x + link_rect.width * 0.5;
    let tap_y = link_rect.y + link_rect.height * 0.5;
    let tap_env = session.tap_envelope(tap_x, tap_y);
    assert!(tap_env.ok);
    assert!(tap_env.tap.navigated);
    assert_eq!(tap_env.action, "link");
    assert_eq!(tap_env.tap.hit_link.as_deref(), Some(expected_dest.as_str()));
    assert_eq!(tap_env.final_url, expected_dest);
    assert_eq!(tap_env.title, "İstanbul Destination Page");
    assert!(tap_env.can_go_back);
    assert!(!tap_env.can_go_forward);

    let dest_rgba = session.render_rgba();
    assert!(is_non_blank_rgba(&dest_rgba));
    // Dark background (#0f172a = 15, 23, 42) from /dest page
    assert!(has_color_approx(&dest_rgba, [15, 23, 42], 3));

    // Back -> returns to SERP
    assert!(session.back());
    let after_back = session.get_metrics_snapshot();
    assert!(after_back.final_url.starts_with("kestrel://search?q="));
    assert!(after_back.can_go_back); // back to kestrel://start
    assert!(after_back.can_go_forward);

    // Forward -> returns to /dest
    assert!(session.forward());
    let after_fwd = session.get_metrics_snapshot();
    assert_eq!(after_fwd.final_url, expected_dest);
    assert!(!after_fwd.can_go_forward);
    assert!(!session.forward());
}

#[test]
fn offline_search_server_renders_graceful_status_page_without_panicking() {
    // Bind and immediately release an ephemeral port so connections fail immediately.
    let closed_port = {
        let sock = std::net::TcpListener::bind("127.0.0.1:0").expect("bind temp port");
        sock.local_addr().expect("addr").port()
    };
    let offline_endpoint = format!("http://127.0.0.1:{closed_port}");

    let session = BrowserSession::with_config(SessionConfig {
        viewport: Viewport::new(390, 844, 1.0),
        search_endpoint: offline_endpoint,
        connect_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(2),
        ..SessionConfig::default()
    })
    .expect("create offline session");

    let env = session.navigate_envelope("rust pure browser offline check");
    assert!(!env.ok);
    assert_eq!(env.action, "error");
    assert_eq!(env.navigation.status_code, 503);
    assert!(env.navigation.error.is_some());
    assert!(env.navigation.title.contains("Kestrel"));

    let rgba = session.render_rgba();
    assert_eq!(rgba.len(), 390 * 844 * 4);
    assert!(
        is_non_blank_rgba(&rgba),
        "offline search error page must still rasterize cleanly"
    );
}

#[test]
fn js_click_handler_mutates_dom_and_rerenders_in_place() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = BrowserSession::new(360, 400, 1.0, &base_url, "").expect("create session");

    let url = format!("{base_url}/interactive");
    let nav = session.navigate(&url);
    assert!(nav.error.is_none());
    assert_eq!(nav.title, "Interactive Before");

    let before_rgba = session.render_rgba();
    assert!(has_color_approx(&before_rgba, [220, 38, 38], 3));
    assert!(!has_color_approx(&before_rgba, [22, 163, 74], 3));

    // Find the button's interactive click hitbox and tap it
    let hitboxes = session.active_link_hitboxes();
    let (btn_rect, _) = hitboxes
        .iter()
        .find(|(_, href)| href.starts_with("kestrel-event://click/"))
        .expect("interactive button must emit click hitbox");

    let tap_env = session.tap_envelope(
        btn_rect.x + btn_rect.width * 0.5,
        btn_rect.y + btn_rect.height * 0.5,
    );
    assert!(tap_env.ok);
    assert!(!tap_env.tap.navigated);
    assert_eq!(tap_env.action, "js");
    assert_eq!(tap_env.title, "Interactive After");

    let after_rgba = session.render_rgba();
    assert_ne!(before_rgba, after_rgba);
    assert!(
        has_color_approx(&after_rgba, [22, 163, 74], 3),
        "JS click mutation should re-render swatch green (#16a34a)"
    );
}

#[test]
fn multi_tab_scroll_clamping_resize_zoom_and_disk_cache_work_end_to_end() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let tmp_cache = std::env::temp_dir().join(format!(
        "kestrel_android_test_cache_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_cache);

    let session = BrowserSession::new(
        390,
        600,
        2.0,
        &base_url,
        tmp_cache.to_string_lossy(),
    )
    .expect("create session with redb disk cache");

    // Tab 1 navigates to /long
    let long_url = format!("{base_url}/long");
    let nav1 = session.navigate(&long_url);
    assert!(nav1.error.is_none());

    // Scroll clamping checks (negative, NaN, and huge downward scroll)
    session.scroll(-50.0, -200.0);
    assert_eq!(session.get_metrics_snapshot().scroll_y, 0.0);
    session.scroll(f32::NAN, f32::INFINITY);
    assert_eq!(session.get_metrics_snapshot().scroll_y, 0.0);
    session.scroll(0.0, 250.0);
    assert!((session.get_metrics_snapshot().scroll_y - 250.0).abs() < 0.01);
    session.scroll(0.0, 999_999.0);
    let max_clamped = session.get_metrics_snapshot().scroll_y;
    assert!(max_clamped > 500.0 && max_clamped < 10_000.0);

    // Open Tab 2 and navigate to /dest
    let tab2 = session.new_tab();
    assert_eq!(tab2, 2);
    assert_eq!(session.active_tab_id(), 2);
    let dest_url = format!("{base_url}/dest");
    let nav2 = session.navigate(&dest_url);
    assert_eq!(nav2.final_url, dest_url);

    let tabs = session.list_tabs();
    assert_eq!(tabs.len(), 2);
    assert!(tabs.iter().any(|t| t.id == 1 && !t.active && t.url == long_url));
    assert!(tabs.iter().any(|t| t.id == 2 && t.active && t.url == dest_url));

    // Resize while on Tab 2 -> switch back to Tab 1 -> Tab 1 resizes lazily and renders new size
    session.resize(412, 700, 1.5);
    session.set_zoom(1.25);
    assert!(session.switch_tab(1));
    assert!(!session.switch_tab(999));
    let frame = session.render_frame().expect("render resized zoomed frame");
    assert_eq!(frame.width, Viewport::new(412, 700, 1.5).physical_width());
    assert_eq!(frame.height, Viewport::new(412, 700, 1.5).physical_height());
    assert_eq!(frame.final_url, long_url);

    // Close Tab 1 -> automatically switches to Tab 2
    assert!(session.close_tab(1));
    assert!(!session.close_tab(1));
    assert_eq!(session.active_tab_id(), 2);
    assert_eq!(session.list_tabs().len(), 1);

    // Closing the very last tab opens a fresh kestrel://start tab cleanly
    assert!(session.close_tab(2));
    let remaining = session.list_tabs();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].url, "kestrel://start");
    assert!(remaining[0].active);

    drop(session);
    let _ = std::fs::remove_dir_all(&tmp_cache);
}

#[test]
fn thread_safety_and_kotlin_json_contracts_roundtrip() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BrowserSession>();

    let session = Arc::new(
        BrowserSession::new(390, 844, 2.0, "http://127.0.0.1:8080", "")
            .expect("create session"),
    );

    // Verify concurrent read/render safety across multiple threads
    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&session);
        handles.push(std::thread::spawn(move || {
            let _ = s.get_metrics_json();
            let _ = s.list_tabs_json();
            let _ = s.render_rgba();
        }));
    }
    for h in handles {
        h.join().expect("worker thread clean");
    }

    // Verify every JSON contract matches BOTH kestrel-types AND Android KestrelModels.kt
    let nav_json = session.navigate_json("kestrel://about");
    let _as_core_nav: NavigationResult =
        serde_json::from_str(&nav_json).expect("deserialize NavigationResult");
    let as_env: NavigationEnvelope =
        serde_json::from_str(&nav_json).expect("deserialize NavigationEnvelope");
    assert!(as_env.ok);
    assert_eq!(as_env.width, 780);
    assert_eq!(as_env.height, 1688);

    let tap_json = session.tap_json(1.0, 1.0);
    let _as_core_tap: TapResult = serde_json::from_str(&tap_json).expect("deserialize TapResult");
    let as_tap_env: TapEnvelope = serde_json::from_str(&tap_json).expect("deserialize TapEnvelope");
    assert_eq!(as_tap_env.action, "none");

    let metrics_json = session.get_metrics_json();
    let snap: SessionMetricsSnapshot =
        serde_json::from_str(&metrics_json).expect("deserialize SessionMetricsSnapshot");
    assert!(snap.dom_memory_bytes > 0);
    assert!(snap.renderer_memory_bytes > 0);
    assert!(snap.engine_memory_bytes > 0);
    assert!(snap.metrics.estimated_memory_bytes > 0);
    #[cfg(target_os = "linux")]
    assert!(snap.process_rss_bytes > 0);

    let tabs_json = session.list_tabs_json();
    let _as_core_tabs: Vec<TabSummary> =
        serde_json::from_str(&tabs_json).expect("deserialize Vec<TabSummary>");
    let as_tab_entries: Vec<TabEntryJson> =
        serde_json::from_str(&tabs_json).expect("deserialize Vec<TabEntryJson>");
    assert_eq!(as_tab_entries.len(), 1);
    assert!(as_tab_entries[0].summary.active);
}

#[test]
fn start_page_kestrel_search_link_tap_executes_search_serp() {
    let (base_url, _hits, _server) = spawn_mock_web_and_search_server();
    let session = BrowserSession::new(390, 844, 1.0, &base_url, "").expect("create session");

    // Built-in start page contains a quick-card link to `kestrel://search?q=rust+browser+engine`
    let hitboxes = session.active_link_hitboxes();
    let (search_rect, search_href) = hitboxes
        .iter()
        .find(|(_, href)| href.starts_with("kestrel://search?q="))
        .expect("start page must include kestrel://search quick-card hitbox");

    let tap_env = session.tap_envelope(
        search_rect.x + search_rect.width * 0.5,
        search_rect.y + search_rect.height * 0.5,
    );
    assert!(tap_env.ok, "unexpected tap error: {:?}", tap_env.error);
    assert!(tap_env.tap.navigated);
    assert_eq!(tap_env.tap.hit_link.as_deref(), Some(search_href.as_str()));
    assert!(tap_env.final_url.starts_with("kestrel://search?q="));
    assert!(tap_env.title.contains("Kestrel Search"));
    assert!(tap_env.can_go_back);
}
