//! End-to-end local mock-internet integration tests for `kestrel-crawler` and `kestrel-searchd`.
//!
//! Spins up an in-process HTTP web cluster on loopback (zero external internet access required)
//! with `robots.txt`, `sitemap.xml`, `noindex` pages, redirects, SSRF-redirect traps, spider traps,
//! oversized streaming payloads, flaky 503 retries, duplicate mirrors, and Turkish/English pages,
//! then verifies crawling -> extraction -> backend ingestion -> `/api/v1/search`, `/api/v1/suggest`,
//! `/api/v1/stats`, `POST /api/v1/crawl`, `/search` mobile HTML SERP (<10 KB, zero-JS), and
//! per-IP `governor` `429 Too Many Requests` rate limiting.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use kestrel_crawler::{
    CombinedStatsResponse, CrawlEnqueueRequest, CrawlEnqueueResponse, CrawlFrontier, CrawlerConfig,
    DocumentSink, FrontierConfig, InMemorySearchBackend, KestrelCrawler, RateLimitConfig,
    SearchApiRouter, SearchServerConfig, SuggestResponse, MAX_MOBILE_SERP_BYTES,
};
use kestrel_types::{SearchBackend, SearchResponse};
use tokio::sync::watch;
use tower::ServiceExt;

#[derive(Clone)]
struct MockWebState {
    base_url: String,
    robots_hits: Arc<AtomicUsize>,
    flaky_hits: Arc<AtomicUsize>,
    spider_trap_hits: Arc<AtomicUsize>,
    binary_zip_hits: Arc<AtomicUsize>,
    secret_blocked_hits: Arc<AtomicUsize>,
}

async fn spawn_mock_internet() -> (String, MockWebState) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock internet");
    let addr: SocketAddr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let state = MockWebState {
        base_url: base_url.clone(),
        robots_hits: Arc::new(AtomicUsize::new(0)),
        flaky_hits: Arc::new(AtomicUsize::new(0)),
        spider_trap_hits: Arc::new(AtomicUsize::new(0)),
        binary_zip_hits: Arc::new(AtomicUsize::new(0)),
        secret_blocked_hits: Arc::new(AtomicUsize::new(0)),
    };

    let app = Router::new()
        .route("/robots.txt", get(mock_robots))
        .route("/sitemap.xml", get(mock_sitemap))
        .route("/", get(mock_home))
        .route("/turkish", get(mock_turkish))
        .route("/secret/blocked", get(mock_secret_blocked))
        .route("/secret/public", get(mock_secret_public))
        .route("/noindex-page", get(mock_noindex))
        .route("/linked-from-noindex", get(mock_linked_from_noindex))
        .route("/sitemap-discovered", get(mock_sitemap_page))
        .route("/redirect-me", get(mock_redirect))
        .route("/redirect-target", get(mock_redirect_target))
        .route("/duplicate-mirror", get(mock_duplicate_mirror))
        .route("/flaky", get(mock_flaky))
        .route("/oversized", get(mock_oversized))
        .route("/a/b/a/b/a/b", get(mock_spider_trap))
        .route("/archive.zip", get(mock_binary_zip))
        .route("/ssrf-redirect", get(mock_ssrf_redirect))
        .with_state(state.clone());

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (base_url, state)
}

async fn mock_robots(State(st): State<MockWebState>) -> String {
    st.robots_hits.fetch_add(1, Ordering::SeqCst);
    format!(
        "User-agent: KestrelBot\n\
         Disallow: /secret/\n\
         Allow: /secret/public\n\
         Disallow: /*?trap=1\n\
         Crawl-delay: 0.01\n\
         Sitemap: {}/sitemap.xml\n",
        st.base_url
    )
}

async fn mock_sitemap(State(st): State<MockWebState>) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>{}/sitemap-discovered</loc>
    <priority>0.9</priority>
  </url>
</urlset>"#,
        st.base_url
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

async fn mock_home() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="en">
<head>
  <title>Kestrel Independent Web Hub</title>
  <meta name="description" content="Zero-third-party Rust search engine and browser portal.">
  <style>body { color: #111; }</style>
  <script>window.__tracker = "SHOULD_NOT_BE_INDEXED";</script>
</head>
<body>
  <header>GLOBAL_HEADER_BOILERPLATE</header>
  <nav>
    <a href="/turkish?utm_source=nav&fbclid=xyz#top">Istanbul Guide</a>
    <a href="/secret/blocked">Secret Admin</a>
    <a href="/secret/public">Public Disclosure</a>
    <a href="/noindex-page">Private Draft</a>
    <a href="/redirect-me">Moved Article</a>
    <a href="/duplicate-mirror">Mirror Copy</a>
    <a href="/flaky">Flaky Service</a>
    <a href="/oversized">Huge Payload</a>
    <a href="/a/b/a/b/a/b">Infinite Trap</a>
    <a href="/archive.zip">Binary Download</a>
  </nav>
  <div class="cookie-banner">COOKIE_CONSENT_NOISE</div>
  <main>
    <h1>Kestrel Independent Global Search</h1>
    <p>Kestrel builds a sovereign pure-Rust mobile browser and distributed search index.</p>
  </main>
  <footer>FOOTER_BOILERPLATE_TEXT</footer>
</body>
</html>"#,
    )
}

async fn mock_turkish() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="tr-TR">
<head>
  <title>İstanbul Teknoloji ve Hava Durumu</title>
  <meta name="description" content="İstanbul teknoloji haberleri ve bağımsız Rust arama motoru.">
</head>
<body>
  <nav>TURKISH_NAV_BOILERPLATE</nav>
  <article>
    <h1>İstanbul Yazılım Ekosistemi</h1>
    <p>İstanbul ve Ankara geliştiricileri hızlı, gizlilik odaklı arama motorları geliştiriyor.</p>
  </article>
  <footer>TURKISH_FOOTER_BOILERPLATE</footer>
</body>
</html>"#,
    )
}

async fn mock_secret_blocked(State(st): State<MockWebState>) -> Html<&'static str> {
    st.secret_blocked_hits.fetch_add(1, Ordering::SeqCst);
    Html("<html><head><title>Secret Blocked</title></head><body><p>TOP_SECRET_BLOCKED</p></body></html>")
}

async fn mock_secret_public() -> Html<&'static str> {
    Html("<html><head><title>Public Disclosure</title></head><body><p>Allowed by RFC 9309 longest-match rule.</p></body></html>")
}

async fn mock_noindex() -> Html<&'static str> {
    Html(
        r#"<html>
<head>
  <title>Do Not Index Me</title>
  <meta name="robots" content="noindex">
</head>
<body>
  <p>XYZZYQUARTZ99 should never appear in search results.</p>
  <a href="/linked-from-noindex">Followable Child</a>
</body>
</html>"#,
    )
}

async fn mock_linked_from_noindex() -> Html<&'static str> {
    Html("<html><head><title>Followable Child Page</title></head><body><p>Discovered cleanly from a noindex page.</p></body></html>")
}

async fn mock_sitemap_page() -> Html<&'static str> {
    Html("<html><head><title>Sitemap Exclusive Discovery</title></head><body><p>Found solely via robots.txt Sitemap XML directive.</p></body></html>")
}

async fn mock_redirect() -> Redirect {
    Redirect::temporary("/redirect-target?gclid=remove_me")
}

async fn mock_redirect_target() -> Html<&'static str> {
    Html("<html><head><title>Redirect Destination</title></head><body><p>Unique canonical article reached after 307 redirect.</p></body></html>")
}

async fn mock_duplicate_mirror() -> Html<&'static str> {
    // Exact same body text as `/redirect-target` to test content-hash deduplication!
    Html("<html><head><title>Redirect Destination</title></head><body><p>Unique canonical article reached after 307 redirect.</p></body></html>")
}

async fn mock_flaky(State(st): State<MockWebState>) -> Response {
    let attempt = st.flaky_hits.fetch_add(1, Ordering::SeqCst);
    if attempt == 0 {
        (StatusCode::SERVICE_UNAVAILABLE, "temporary overload").into_response()
    } else {
        Html("<html><head><title>Recovered Flaky Page</title></head><body><p>Succeeded cleanly after exponential backoff retry.</p></body></html>").into_response()
    }
}

async fn mock_oversized() -> Response {
    // Stream a ~3 MiB body (exceeds crawler 2 MiB max_page_bytes cap).
    let chunk = "x".repeat(64 * 1024);
    let body = format!(
        "<html><head><title>Oversized</title></head><body>{}</body></html>",
        chunk.repeat(48)
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn mock_spider_trap(State(st): State<MockWebState>) -> Html<&'static str> {
    st.spider_trap_hits.fetch_add(1, Ordering::SeqCst);
    Html("<html><head><title>Trap</title></head><body><p>Should never be fetched.</p></body></html>")
}

async fn mock_binary_zip(State(st): State<MockWebState>) -> Response {
    st.binary_zip_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::OK, b"PK\x03\x04binary".to_vec()).into_response()
}

async fn mock_ssrf_redirect() -> Redirect {
    Redirect::temporary("http://169.254.169.254/latest/meta-data/")
}

#[tokio::test]
async fn end_to_end_crawl_extract_search_api_mobile_serp_and_rate_limiter() {
    let (base_url, mock_state) = spawn_mock_internet().await;

    let frontier = Arc::new(
        CrawlFrontier::open_in_memory(FrontierConfig {
            default_crawl_delay: Duration::from_millis(10),
            max_concurrent_per_host: 2,
            max_depth: 3,
            max_retries: 2,
            ..Default::default()
        })
        .expect("in-memory frontier"),
    );

    let backend = Arc::new(InMemorySearchBackend::new());
    let search_backend: Arc<dyn SearchBackend> = backend.clone();
    let doc_sink: Arc<dyn DocumentSink> = backend.clone();

    let crawler = Arc::new(
        KestrelCrawler::new(
            CrawlerConfig {
                concurrency: 4,
                max_depth: 3,
                max_page_bytes: 2 * 1024 * 1024,
                base_retry_backoff: Duration::from_millis(20),
                batch_size: 4,
                allow_loopback_for_tests: true,
                respect_robots: true,
                discover_sitemaps: true,
                follow_links: true,
                ..Default::default()
            },
            Arc::clone(&frontier),
            doc_sink,
        )
        .expect("create crawler"),
    );

    let seed_report = crawler
        .enqueue_seeds(&[format!("{base_url}/"), format!("{base_url}/ssrf-redirect")], 0)
        .expect("enqueue seed");
    assert_eq!(seed_report.accepted, 2);

    let (_tx, rx) = watch::channel(false);
    let crawl_stats = crawler.run(rx).await.expect("run crawl");

    // 1. Verify robots.txt was fetched ONCE (cached in LRU TTL cache) and enforced!
    assert_eq!(
        mock_state.robots_hits.load(Ordering::SeqCst),
        1,
        "robots.txt must be fetched once per origin and served from LRU cache thereafter"
    );
    assert_eq!(
        mock_state.secret_blocked_hits.load(Ordering::SeqCst),
        0,
        "/secret/blocked must never be fetched"
    );
    assert!(crawl_stats.robots_blocked >= 1);

    // 2. Verify spider traps & binary extensions were rejected before hitting the network!
    assert_eq!(mock_state.spider_trap_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock_state.binary_zip_hits.load(Ordering::SeqCst), 0);

    // 3. Verify flaky 503 page succeeded on retry!
    assert_eq!(mock_state.flaky_hits.load(Ordering::SeqCst), 2);

    // 4. Verify indexed document corpus invariants.
    let docs = backend.documents();
    let urls: Vec<&str> = docs.iter().map(|d| d.url.as_str()).collect();

    assert!(urls.contains(&format!("{base_url}/").as_str()), "home indexed");
    assert!(
        urls.contains(&format!("{base_url}/turkish").as_str()),
        "turkish page canonicalized (tracking params stripped) and indexed: {urls:?}"
    );
    assert!(
        urls.contains(&format!("{base_url}/secret/public").as_str()),
        "RFC 9309 longest-match Allow page indexed"
    );
    assert!(
        urls.contains(&format!("{base_url}/sitemap-discovered").as_str()),
        "sitemap.xml page discovered and indexed"
    );
    assert!(
        urls.contains(&format!("{base_url}/linked-from-noindex").as_str()),
        "child linked from noindex page was still followed and indexed"
    );
    assert!(
        urls.contains(&format!("{base_url}/redirect-target").as_str()),
        "redirect destination canonicalized & indexed"
    );
    assert!(
        urls.contains(&format!("{base_url}/flaky").as_str()),
        "retried flaky page indexed"
    );

    // Must NOT be indexed:
    assert!(
        !urls.iter().any(|u| u.contains("/noindex-page")),
        "noindex page must never be indexed"
    );
    assert!(
        !urls.iter().any(|u| u.contains("/secret/blocked")),
        "robots-blocked page must never be indexed"
    );
    assert!(
        !urls.iter().any(|u| u.contains("/oversized")),
        "oversized >2MB page must be rejected"
    );
    assert!(
        !urls.iter().any(|u| u.contains("169.254.169.254")),
        "SSRF redirect target must never be indexed"
    );

    // Exact content deduplication caught the mirror copy!
    assert!(
        crawl_stats.pages_deduplicated >= 1,
        "expected duplicate mirror to be deduplicated: {crawl_stats:?}"
    );

    // Verify boilerplate stripping on indexed home & Turkish pages.
    let home_doc = docs.iter().find(|d| d.url == format!("{base_url}/")).unwrap();
    assert!(!home_doc.body_text.contains("GLOBAL_HEADER_BOILERPLATE"));
    assert!(!home_doc.body_text.contains("FOOTER_BOILERPLATE_TEXT"));
    assert!(!home_doc.body_text.contains("COOKIE_CONSENT_NOISE"));
    assert!(!home_doc.body_text.contains("SHOULD_NOT_BE_INDEXED"));
    assert!(home_doc.body_text.contains("sovereign pure-Rust mobile browser"));

    let tr_doc = docs
        .iter()
        .find(|d| d.url == format!("{base_url}/turkish"))
        .unwrap();
    assert_eq!(tr_doc.lang, "tr");
    assert!(!tr_doc.body_text.contains("TURKISH_NAV_BOILERPLATE"));
    assert!(!tr_doc.body_text.contains("TURKISH_FOOTER_BOILERPLATE"));

    // Verify anchor text extraction was recorded for PageRank / anchor indexing.
    assert!(backend
        .anchors()
        .iter()
        .any(|(_, target, anchor)| target.ends_with("/turkish") && anchor == "Istanbul Guide"));

    // 5. Test Search API Server (`axum` + `governor` rate limiting + zero-JS mobile HTML SERP).
    let app = SearchApiRouter::build(
        search_backend,
        Some(Arc::clone(&crawler)),
        SearchServerConfig {
            rate_limit: RateLimitConfig {
                requests_per_second: 1,
                burst_size: 20, // generous for functional checks first
                enabled: true,
                trust_x_forwarded_for: true,
            },
            ..Default::default()
        },
    );

    // GET /api/v1/search (Turkish query matching İstanbul!)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=istanbul+teknoloji&page=1&per_page=10&lang=tr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let search_resp: SearchResponse = serde_json::from_slice(&body_bytes).unwrap();
    assert!(search_resp.total_hits >= 1);
    assert_eq!(search_resp.hits[0].url, format!("{base_url}/turkish"));
    assert_eq!(search_resp.hits[0].lang, "tr");

    // Verify noindex sentinel returns ZERO results!
    let resp_noindex = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=XYZZYQUARTZ99")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body_ni = axum::body::to_bytes(resp_noindex.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let ni_resp: SearchResponse = serde_json::from_slice(&body_ni).unwrap();
    assert_eq!(ni_resp.total_hits, 0);

    // GET /api/v1/suggest
    let resp_sug = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/suggest?q=kes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_sug.status(), StatusCode::OK);
    let body_sug = axum::body::to_bytes(resp_sug.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let sug: SuggestResponse = serde_json::from_slice(&body_sug).unwrap();
    assert!(!sug.suggestions.is_empty());

    // GET /api/v1/stats
    let resp_stats = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_stats.status(), StatusCode::OK);
    let body_stats = axum::body::to_bytes(resp_stats.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let stats: CombinedStatsResponse = serde_json::from_slice(&body_stats).unwrap();
    assert!(stats.index.total_docs >= 6);
    assert!(stats.crawl.pages_crawled >= 6);
    assert!(stats.crawl.robots_blocked >= 1);

    // POST /api/v1/crawl (dynamic seed enqueueing + validation)
    let crawl_req = CrawlEnqueueRequest {
        urls: vec![
            "https://example.org/new-page".to_string(),
            format!("{base_url}/"), // duplicate!
            "https://example.org/a/b/a/b/a/b".to_string(), // spider trap rejected!
        ],
        priority: 0,
    };
    let resp_crawl = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/crawl")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&crawl_req).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_crawl.status(), StatusCode::ACCEPTED);
    let body_crawl = axum::body::to_bytes(resp_crawl.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let crawl_resp: CrawlEnqueueResponse = serde_json::from_slice(&body_crawl).unwrap();
    assert_eq!(crawl_resp.accepted, 1);
    assert_eq!(crawl_resp.deduplicated, 1);
    assert_eq!(crawl_resp.rejected.len(), 1);

    // GET /search?q=kestrel -> ultra-lightweight zero-JS mobile HTML SERP (<10 KB!)
    let resp_serp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/search?q=kestrel")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_serp.status(), StatusCode::OK);
    let serp_bytes = axum::body::to_bytes(resp_serp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert!(
        serp_bytes.len() < MAX_MOBILE_SERP_BYTES,
        "mobile HTML SERP must stay under 10 KB, got {} bytes",
        serp_bytes.len()
    );
    let serp_html = String::from_utf8(serp_bytes.to_vec()).unwrap();
    assert!(
        !serp_html.to_ascii_lowercase().contains("<script"),
        "mobile SERP must be strictly zero-JS"
    );
    assert!(serp_html.contains("Kestrel Independent Web Hub"));

    // XSS escaping check on `/search`
    let resp_xss = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/search?q=%3Cscript%3Ealert(1)%3C/script%3E")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let xss_html = String::from_utf8(
        axum::body::to_bytes(resp_xss.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!xss_html.to_ascii_lowercase().contains("<script>"));
    assert!(xss_html.contains("&lt;script&gt;"));

    // 6. Strict Anti-Bot Per-IP Rate Limiter (`governor`) 429 + Retry-After test!
    let strict_app = SearchApiRouter::build(
        backend.clone(),
        None,
        SearchServerConfig {
            rate_limit: RateLimitConfig {
                requests_per_second: 1,
                burst_size: 2,
                enabled: true,
                trust_x_forwarded_for: true,
            },
            ..Default::default()
        },
    );

    for i in 0..2 {
        let r = strict_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/search?q=kestrel")
                    .header("x-forwarded-for", "203.0.113.10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "burst request {i} should succeed");
    }

    // 3rd immediate request from same IP MUST trigger 429 + Retry-After!
    let throttled = strict_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=kestrel")
                .header("x-forwarded-for", "203.0.113.10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = throttled
        .headers()
        .get(header::RETRY_AFTER)
        .expect("429 response must include Retry-After header")
        .to_str()
        .unwrap();
    assert!(
        retry_after.parse::<u64>().unwrap_or(0) >= 1,
        "Retry-After should be >= 1s, got `{retry_after}`"
    );

    // A different IP address still has its own clean token bucket!
    let other_ip = strict_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=kestrel")
                .header("x-forwarded-for", "203.0.113.20")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(other_ip.status(), StatusCode::OK);
}

#[tokio::test]
async fn end_to_end_crawl_into_real_sharded_search_engine_and_serve() {
    let (base_url, _mock_state) = spawn_mock_internet().await;

    let frontier = Arc::new(
        CrawlFrontier::open_in_memory(FrontierConfig {
            default_crawl_delay: Duration::from_millis(10),
            max_concurrent_per_host: 2,
            max_depth: 2,
            max_retries: 2,
            ..Default::default()
        })
        .expect("in-memory frontier"),
    );

    // Real 4-shard Tantivy + redb + PageRank ShardedSearchEngine from kestrel-search-core!
    let engine = Arc::new(
        kestrel_search_core::ShardedSearchEngine::in_memory(4)
            .expect("create 4-shard ShardedSearchEngine"),
    );
    let search_backend: Arc<dyn SearchBackend> = engine.clone();
    let doc_sink: Arc<dyn DocumentSink> = engine.clone();

    let crawler = Arc::new(
        KestrelCrawler::new(
            CrawlerConfig {
                concurrency: 4,
                max_depth: 2,
                base_retry_backoff: Duration::from_millis(15),
                batch_size: 4,
                allow_loopback_for_tests: true,
                respect_robots: true,
                discover_sitemaps: true,
                follow_links: true,
                ..Default::default()
            },
            Arc::clone(&frontier),
            doc_sink,
        )
        .expect("create crawler"),
    );

    crawler
        .enqueue_seeds(&[format!("{base_url}/")], 0)
        .expect("enqueue seed");

    let (_tx, rx) = watch::channel(false);
    let stats = crawler.run(rx).await.expect("run crawl");
    assert!(stats.pages_crawled >= 5);

    let app = SearchApiRouter::build(
        search_backend,
        Some(Arc::clone(&crawler)),
        SearchServerConfig {
            rate_limit: RateLimitConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Search Turkish diacritic-folded query ("istanbul") against real ShardedSearchEngine!
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/search?q=istanbul&lang=tr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let parsed: SearchResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.shard_count, 4);
    assert!(parsed.total_hits >= 1);
    assert!(parsed.hits.iter().any(|h| h.url.ends_with("/turkish")));

    // Verify /api/v1/stats reports 4 shards and indexed docs > 0.
    let resp_stats = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_stats.status(), StatusCode::OK);
    let stats_body = axum::body::to_bytes(resp_stats.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let combined: CombinedStatsResponse = serde_json::from_slice(&stats_body).unwrap();
    assert_eq!(combined.index.shard_count, 4);
    assert!(combined.index.total_docs >= 5);

    // Verify zero-JS mobile HTML SERP (<10 KB) over real ShardedSearchEngine!
    let serp_resp = app
        .oneshot(
            Request::builder()
                .uri("/search?q=istanbul")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(serp_resp.status(), StatusCode::OK);
    let serp_bytes = axum::body::to_bytes(serp_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert!(serp_bytes.len() < MAX_MOBILE_SERP_BYTES);
    let serp_html = String::from_utf8(serp_bytes.to_vec()).unwrap();
    assert!(!serp_html.to_ascii_lowercase().contains("<script"));
    assert!(serp_html.contains("4 shards"));
}
