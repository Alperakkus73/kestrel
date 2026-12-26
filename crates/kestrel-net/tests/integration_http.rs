//! End-to-end local HTTP server integration tests for `KestrelNetClient` and `DohResolver`.
//!
//! Spins up an ephemeral local `axum` + `tokio::net::TcpListener` server on `127.0.0.1:0`
//! (zero external internet dependency) and exercises caching (`redb` + 304 Not Modified),
//! pre-flight ad-blocking, third-party cookie isolation, redirect loop protection,
//! streaming size caps, SSRF defenses, DoH resolution, and concurrent subresource loading.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use kestrel_net::{
    encode_dns_query, BlockCategory, DohProvider, DohRecordType, DohResolver, KestrelError,
    KestrelNetClient, NetClientConfig, ResourceType, ResourceTypeMask, ThirdPartyMode,
    DEFAULT_USER_AGENT,
};
use serde::Deserialize;
use tokio::net::TcpListener;

fn temp_cache_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "kestrel_net_int_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ))
}

#[derive(Default)]
struct ServerCounters {
    cached_hits: AtomicUsize,
    etag_200_hits: AtomicUsize,
    etag_304_hits: AtomicUsize,
    nostore_hits: AtomicUsize,
    blocked_endpoint_hits: AtomicUsize,
    ignored_asset_hits: AtomicUsize,
    ssrf_hits: AtomicUsize,
    doh_hits: AtomicUsize,
}

async fn spawn_test_server() -> (String, Arc<ServerCounters>) {
    let counters = Arc::new(ServerCounters::default());

    let app = Router::new()
        .route("/echo-ua", get(handle_echo_ua))
        .route("/echo-json", post(handle_echo_json))
        .route("/cached", get(handle_cached))
        .route("/etag", get(handle_etag))
        .route("/last-modified", get(handle_last_modified))
        .route("/nostore", get(handle_nostore))
        .route("/set-cookie", get(handle_set_cookie))
        .route("/echo-cookie", get(handle_echo_cookie))
        .route("/redirect/start", get(handle_redirect_start))
        .route("/redirect/final", get(handle_redirect_final))
        .route("/redirect/to-ad", get(handle_redirect_to_ad))
        .route("/loop/a", get(handle_loop_a))
        .route("/loop/b", get(handle_loop_b))
        .route("/chain/{n}", get(handle_chain))
        .route("/huge-declared", get(handle_huge_declared))
        .route("/ads/evil-banner.js", get(handle_blocked_endpoint))
        .route("/page", get(handle_page))
        .route("/page-csp", get(handle_page_csp))
        .route("/css/main.css", get(handle_css_main))
        .route("/css/theme.css", get(handle_css_theme))
        .route("/img/hero.png", get(handle_img))
        .route("/img/icon.png", get(handle_img))
        .route("/img/extra.png", get(handle_img))
        .route("/tracking-pixel/1.png", get(handle_blocked_endpoint))
        .route("/commented-out.png", get(handle_ignored_asset))
        .route("/inside-script.png", get(handle_ignored_asset))
        .route("/ssrf-target", get(handle_ssrf_target))
        .route("/dns-json", get(handle_doh_json))
        .route("/dns-wire", post(handle_doh_wire))
        .with_state(Arc::clone(&counters));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}"), counters)
}

async fn handle_echo_ua(headers: HeaderMap) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain")], ua).into_response()
}

async fn handle_echo_json(body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

async fn handle_last_modified(headers: HeaderMap) -> Response {
    const LM: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
    if headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        == Some(LM)
    {
        return (
            StatusCode::NOT_MODIFIED,
            [(header::LAST_MODIFIED, LM), (header::CACHE_CONTROL, "no-cache")],
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::LAST_MODIFIED, LM),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        "last-modified-body",
    )
        .into_response()
}

async fn handle_cached(State(c): State<Arc<ServerCounters>>) -> Response {
    let n = c.cached_hits.fetch_add(1, Ordering::SeqCst) + 1;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::CACHE_CONTROL, "public, max-age=120, immutable"),
        ],
        format!("cached-body-hit-{n}"),
    )
        .into_response()
}

async fn handle_etag(State(c): State<Arc<ServerCounters>>, headers: HeaderMap) -> Response {
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    if inm == Some("\"kestrel-v1\"") {
        c.etag_304_hits.fetch_add(1, Ordering::SeqCst);
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, "\"kestrel-v1\""),
                (header::CACHE_CONTROL, "no-cache"),
            ],
        )
            .into_response();
    }
    c.etag_200_hits.fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::ETAG, "\"kestrel-v1\""),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        "etag-validated-payload",
    )
        .into_response()
}

async fn handle_nostore(State(c): State<Arc<ServerCounters>>) -> Response {
    let n = c.nostore_hits.fetch_add(1, Ordering::SeqCst) + 1;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        format!("fresh-{n}"),
    )
        .into_response()
}

async fn handle_set_cookie() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::SET_COOKIE, "kestrel_sid=tok42; Path=/; HttpOnly; Max-Age=3600"),
        ],
        "cookie-set",
    )
        .into_response()
}

async fn handle_echo_cookie(headers: HeaderMap) -> Response {
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain")], cookie).into_response()
}

async fn handle_redirect_start() -> Response {
    (
        StatusCode::FOUND,
        [(header::LOCATION, "/redirect/final")],
        "",
    )
        .into_response()
}

async fn handle_redirect_final() -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain")], "arrived").into_response()
}

async fn handle_redirect_to_ad() -> Response {
    (
        StatusCode::FOUND,
        [(header::LOCATION, "https://doubleclick.net/pixel.js")],
        "",
    )
        .into_response()
}

async fn handle_loop_a() -> Response {
    (StatusCode::FOUND, [(header::LOCATION, "/loop/b")], "").into_response()
}

async fn handle_loop_b() -> Response {
    (StatusCode::FOUND, [(header::LOCATION, "/loop/a")], "").into_response()
}

async fn handle_chain(Path(n): Path<usize>) -> Response {
    let next = format!("/chain/{}", n + 1);
    (StatusCode::FOUND, [(header::LOCATION, next)], "").into_response()
}

async fn handle_huge_declared() -> Response {
    let payload = vec![b'X'; 32 * 1024];
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        payload,
    )
        .into_response()
}

async fn handle_blocked_endpoint(State(c): State<Arc<ServerCounters>>) -> Response {
    c.blocked_endpoint_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::OK, "should-never-be-fetched").into_response()
}

async fn handle_ignored_asset(State(c): State<Arc<ServerCounters>>) -> Response {
    c.ignored_asset_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::OK, "ignored").into_response()
}

async fn handle_ssrf_target(State(c): State<Arc<ServerCounters>>) -> Response {
    c.ssrf_hits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::OK, "internal-secret").into_response()
}

async fn handle_page() -> Response {
    let html = r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="/css/main.css">
  <link rel="StyleSheet" href='/css/theme.css'>
  <link rel="alternate stylesheet" href="/css/alt-ignored.css">
  <script>var decoy = '<img src="/inside-script.png">';</script>
</head>
<body>
  <!-- <img src="/commented-out.png"> -->
  <img src="/img/hero.png" alt="hero">
  <img src="/img/icon.png?v=1&amp;size=2">
  <img src="data:image/png;base64,iVBORw0KGgo=">
  <img src="https://doubleclick.net/pixel.gif">
  <img src="/tracking-pixel/1.png">
</body>
</html>"#;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

async fn handle_page_csp() -> Response {
    let html = r#"<!doctype html>
<html><head>
  <link rel="stylesheet" href="/css/main.css">
</head><body>
  <img src="/img/hero.png">
  <img src="https://untrusted.cdn.example/banner.png">
</body></html>"#;
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; img-src 'self'",
            ),
        ],
        html,
    )
        .into_response()
}

async fn handle_css_main() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css")],
        "body { margin: 0; }",
    )
        .into_response()
}

async fn handle_css_theme() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/css")],
        "h1 { color: #1a73e8; }",
    )
        .into_response()
}

async fn handle_img() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/png")],
        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
    )
        .into_response()
}

#[derive(Deserialize)]
struct DohQueryParams {
    name: String,
    #[serde(rename = "type")]
    rtype: Option<String>,
}

async fn handle_doh_json(
    State(c): State<Arc<ServerCounters>>,
    Query(q): Query<DohQueryParams>,
) -> Response {
    c.doh_hits.fetch_add(1, Ordering::SeqCst);
    let rtype = q.rtype.as_deref().unwrap_or("A");
    let body = if rtype.eq_ignore_ascii_case("A") {
        format!(
            r#"{{"Status":0,"Answer":[{{"name":"{}","type":1,"TTL":120,"data":"93.184.216.34"}}]}}"#,
            q.name
        )
    } else {
        r#"{"Status":0,"Answer":[]}"#.to_string()
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dns-json")],
        body,
    )
        .into_response()
}

async fn handle_doh_wire(State(c): State<Arc<ServerCounters>>) -> Response {
    c.doh_hits.fetch_add(1, Ordering::SeqCst);
    let mut pkt = encode_dns_query("wire.kestrel.test", DohRecordType::A).unwrap();
    pkt[2] = 0x81;
    pkt[3] = 0x80;
    pkt[7] = 0x01; // ANCOUNT = 1
    pkt.extend_from_slice(&[0xc0, 0x0c]);
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&90u32.to_be_bytes());
    pkt.extend_from_slice(&4u16.to_be_bytes());
    pkt.extend_from_slice(&[1, 1, 1, 1]);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dns-message")],
        pkt,
    )
        .into_response()
}

// =============================================================================
// Integration Tests
// =============================================================================

#[tokio::test]
async fn client_user_agent_and_basic_fetch() {
    let (base, _) = spawn_test_server().await;
    let client = KestrelNetClient::with_defaults().unwrap();

    let resp = client.fetch_document(&format!("{base}/echo-ua")).await.unwrap();
    assert_eq!(resp.status, 200);
    assert!(!resp.from_cache);
    assert_eq!(String::from_utf8(resp.body).unwrap(), DEFAULT_USER_AGENT);

    // Verify POST JSON roundtrip
    let posted = client
        .post_json(
            &format!("{base}/echo-json"),
            &serde_json::json!({"query": "kestrel", "page": 1}),
        )
        .await
        .unwrap();
    assert_eq!(posted.status, 200);
    assert!(!posted.from_cache);
    let parsed: serde_json::Value = serde_json::from_slice(&posted.body).unwrap();
    assert_eq!(parsed["query"], "kestrel");

    // Verify Last-Modified -> If-Modified-Since -> 304 Not Modified
    let lm1 = client
        .fetch_document(&format!("{base}/last-modified"))
        .await
        .unwrap();
    assert_eq!(lm1.status, 200);
    assert!(!lm1.from_cache);
    assert_eq!(lm1.body, b"last-modified-body");

    let lm2 = client
        .fetch_document(&format!("{base}/last-modified"))
        .await
        .unwrap();
    assert_eq!(lm2.status, 200);
    assert!(lm2.from_cache);
    assert_eq!(lm2.body, b"last-modified-body");
}

#[tokio::test]
async fn client_persistent_redb_cache_and_304_not_modified() {
    let (base, counters) = spawn_test_server().await;
    let cache_dir = temp_cache_dir("client_redb_304");

    {
        let client = KestrelNetClient::new(
            NetClientConfig::default()
                .with_cache_dir(&cache_dir)
                .with_cache_max_bytes(4 * 1024 * 1024),
        )
        .unwrap();
        assert!(client.cache().is_persistent());

        // 1) Cache-Control: max-age=120 -> 1st miss, 2nd fresh disk cache hit!
        let r1 = client.fetch_document(&format!("{base}/cached")).await.unwrap();
        assert!(!r1.from_cache);
        assert_eq!(r1.body, b"cached-body-hit-1");
        assert_eq!(counters.cached_hits.load(Ordering::SeqCst), 1);

        let r2 = client.fetch_document(&format!("{base}/cached")).await.unwrap();
        assert!(r2.from_cache);
        assert_eq!(r2.body, b"cached-body-hit-1");
        assert_eq!(counters.cached_hits.load(Ordering::SeqCst), 1);

        // 2) ETag + Cache-Control: no-cache -> 1st 200 OK, 2nd sends If-None-Match -> 304 Not Modified!
        let e1 = client.fetch_document(&format!("{base}/etag")).await.unwrap();
        assert_eq!(e1.status, 200);
        assert!(!e1.from_cache);
        assert_eq!(e1.body, b"etag-validated-payload");
        assert_eq!(counters.etag_200_hits.load(Ordering::SeqCst), 1);
        assert_eq!(counters.etag_304_hits.load(Ordering::SeqCst), 0);

        let e2 = client.fetch_document(&format!("{base}/etag")).await.unwrap();
        assert_eq!(e2.status, 200);
        assert!(e2.from_cache);
        assert_eq!(e2.body, b"etag-validated-payload");
        assert_eq!(counters.etag_200_hits.load(Ordering::SeqCst), 1);
        assert_eq!(counters.etag_304_hits.load(Ordering::SeqCst), 1);

        // 3) Cache-Control: no-store -> never cached
        let n1 = client.fetch_document(&format!("{base}/nostore")).await.unwrap();
        let n2 = client.fetch_document(&format!("{base}/nostore")).await.unwrap();
        assert!(!n1.from_cache);
        assert!(!n2.from_cache);
        assert_eq!(n1.body, b"fresh-1");
        assert_eq!(n2.body, b"fresh-2");
        assert_eq!(counters.nostore_hits.load(Ordering::SeqCst), 2);
    }

    // Reopen fresh client pointing to the SAME `redb` cache directory -> still served from disk!
    {
        let client2 = KestrelNetClient::new(
            NetClientConfig::default()
                .with_cache_dir(&cache_dir)
                .with_cache_max_bytes(4 * 1024 * 1024),
        )
        .unwrap();
        let r3 = client2.fetch_document(&format!("{base}/cached")).await.unwrap();
        assert!(r3.from_cache);
        assert_eq!(r3.body, b"cached-body-hit-1");
        assert_eq!(counters.cached_hits.load(Ordering::SeqCst), 1);
    }

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[tokio::test]
async fn client_adblock_blocks_before_tcp_and_on_redirect_hops() {
    let (base, counters) = spawn_test_server().await;
    let client = KestrelNetClient::with_defaults().unwrap();
    client.adblock().add_block_pattern(
        "/ads/evil-banner.js",
        BlockCategory::Ads,
        ResourceTypeMask::SCRIPT,
        ThirdPartyMode::Any,
    );

    // Direct request blocked before TCP connect -> server hit count MUST stay 0!
    let err = client
        .fetch_resource(
            &format!("{base}/ads/evil-banner.js"),
            Some(&base),
            ResourceType::Script,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, KestrelError::BlockedByShield { .. }));
    assert_eq!(counters.blocked_endpoint_hits.load(Ordering::SeqCst), 0);

    // Redirect hopping onto `doubleclick.net` is blocked before touching doubleclick!
    let redir_err = client
        .fetch_document(&format!("{base}/redirect/to-ad"))
        .await
        .unwrap_err();
    assert!(matches!(redir_err, KestrelError::BlockedByShield { .. }));
}

#[tokio::test]
async fn client_first_party_cookies_work_and_third_party_cookies_blocked() {
    let (base, _) = spawn_test_server().await;
    let client = KestrelNetClient::with_defaults().unwrap();

    // Cross-site subresource request must NOT store third-party cookies
    let _ = client
        .fetch_resource(
            &format!("{base}/set-cookie"),
            Some("http://unrelated-publisher.example/page"),
            ResourceType::Xhr,
        )
        .await
        .unwrap();
    assert_eq!(client.cookies().len(), 0);
    assert_eq!(client.cookies().stats().blocked_third_party_set, 1);

    // First-party navigation stores cookie and sends it back on subsequent first-party requests
    let _ = client.fetch_document(&format!("{base}/set-cookie")).await.unwrap();
    assert_eq!(client.cookies().len(), 1);

    let echoed = client.fetch_document(&format!("{base}/echo-cookie")).await.unwrap();
    assert_eq!(String::from_utf8(echoed.body).unwrap(), "kestrel_sid=tok42");

    // Third-party subresource request to same server must NOT leak the first-party cookie!
    let cross_site = client
        .fetch_resource(
            &format!("{base}/echo-cookie"),
            Some("http://unrelated-publisher.example/page"),
            ResourceType::Image,
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8(cross_site.body).unwrap(), "");
    assert_eq!(client.cookies().stats().blocked_third_party_send, 1);
}

#[tokio::test]
async fn client_mixed_content_blocks_active_http_on_https_page() {
    let (base, counters) = spawn_test_server().await;
    let client = KestrelNetClient::with_defaults().unwrap();

    let err = client
        .fetch_resource(
            &format!("{base}/ssrf-target"),
            Some("https://secure-app.example/dashboard"),
            ResourceType::Script,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("blocked active mixed content"),
        "expected mixed content block, got: {err}"
    );
    assert_eq!(counters.ssrf_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn client_redirect_loop_and_hop_limit_and_size_cap() {
    let (base, _) = spawn_test_server().await;
    let client = KestrelNetClient::new(
        NetClientConfig::default()
            .with_max_redirects(3)
            .with_max_response_bytes(4096),
    )
    .unwrap();

    // Valid redirect works and records final_url
    let ok = client
        .fetch_document(&format!("{base}/redirect/start"))
        .await
        .unwrap();
    assert_eq!(ok.body, b"arrived");
    assert_eq!(ok.final_url, format!("{base}/redirect/final"));

    // A -> B -> A loop detected immediately
    let loop_err = client
        .fetch_document(&format!("{base}/loop/a"))
        .await
        .unwrap_err();
    assert!(
        loop_err.to_string().contains("redirect loop"),
        "expected redirect loop error, got: {loop_err}"
    );

    // Chain exceeding max_redirects=3 aborted
    let chain_err = client
        .fetch_document(&format!("{base}/chain/0"))
        .await
        .unwrap_err();
    assert!(
        chain_err.to_string().contains("maximum redirects"),
        "expected max redirects error, got: {chain_err}"
    );

    // Declared huge body rejected by max_response_bytes=4096
    let huge_err = client
        .fetch_document(&format!("{base}/huge-declared"))
        .await
        .unwrap_err();
    assert!(
        huge_err.to_string().contains("max size cap"),
        "expected size cap error, got: {huge_err}"
    );

    // Streaming chunked body without Content-Length also aborted by streaming byte counter!
    let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chunked_addr = chunked_listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = chunked_listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            let chunk = vec![b'A'; 2048];
            for _ in 0..5 {
                let header = format!("{:x}\r\n", chunk.len());
                if sock.write_all(header.as_bytes()).await.is_err() {
                    break;
                }
                if sock.write_all(&chunk).await.is_err() {
                    break;
                }
                if sock.write_all(b"\r\n").await.is_err() {
                    break;
                }
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        }
    });

    let stream_err = client
        .fetch_document(&format!("http://{chunked_addr}/stream"))
        .await
        .unwrap_err();
    assert!(
        stream_err.to_string().contains("max size cap"),
        "expected streaming size cap error, got: {stream_err}"
    );
}

#[tokio::test]
async fn client_ssrf_protection_blocks_loopback_before_connect() {
    let (base, counters) = spawn_test_server().await;
    let client = KestrelNetClient::new(NetClientConfig::default().with_ssrf_protection(true))
        .unwrap();

    let err = client
        .fetch_document(&format!("{base}/ssrf-target"))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("SSRF protection"),
        "expected SSRF error, got: {err}"
    );
    assert_eq!(counters.ssrf_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn doh_resolver_json_and_wire_and_caching() {
    let (base, counters) = spawn_test_server().await;

    // 1. JSON DoH mode with TTL cache
    let json_doh = DohResolver::new(DohProvider::Custom(format!("{base}/dns-json"))).unwrap();
    let ips = json_doh.resolve("example.kestrel.test").await.unwrap();
    assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    let hits_after_first = counters.doh_hits.load(Ordering::SeqCst);
    assert!(hits_after_first >= 1);

    // Second resolve served from in-memory TTL cache (zero extra HTTP hits!)
    let ips_cached = json_doh.resolve("example.kestrel.test").await.unwrap();
    assert_eq!(ips_cached, ips);
    assert_eq!(counters.doh_hits.load(Ordering::SeqCst), hits_after_first);
    assert_eq!(json_doh.cached_len(), 1);

    // 2. Wire-format RFC 8484 DoH mode
    let wire_doh = DohResolver::with_options(
        format!("{base}/dns-wire"),
        Duration::from_secs(5),
        64,
        true,
    )
    .unwrap();
    let wire_ips = wire_doh.resolve("wire.kestrel.test").await.unwrap();
    assert_eq!(wire_ips, vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]);
}

#[tokio::test]
async fn client_fetch_page_with_subresources_concurrent_adblock_and_csp() {
    let (base, counters) = spawn_test_server().await;
    let client = KestrelNetClient::new(
        NetClientConfig::default().with_subresource_limits(16, 4),
    )
    .unwrap();

    let bundle = client
        .fetch_page_with_subresources(&format!("{base}/page"))
        .await
        .unwrap();

    assert_eq!(bundle.document.status, 200);
    assert_eq!(bundle.stylesheets.len(), 2);
    assert!(bundle.stylesheets[0].url.ends_with("/css/main.css"));
    assert!(bundle.stylesheets[1].url.ends_with("/css/theme.css"));
    assert_eq!(bundle.stylesheets[0].response.body, b"body { margin: 0; }");

    assert_eq!(bundle.images.len(), 2);
    assert!(bundle.images[0].url.ends_with("/img/hero.png"));
    assert!(bundle.images[1].url.ends_with("/img/icon.png?v=1&size=2"));

    // Both `doubleclick.net/pixel.gif` AND `/tracking-pixel/1.png` must be blocked pre-flight!
    assert_eq!(bundle.blocked_urls.len(), 2);
    assert_eq!(counters.blocked_endpoint_hits.load(Ordering::SeqCst), 0);
    // Commented-out and inline-script fake `<img>` tags must never be requested!
    assert_eq!(counters.ignored_asset_hits.load(Ordering::SeqCst), 0);

    // CSP enforcement on `/page-csp`: blocks cross-origin image before connecting!
    let csp_bundle = client
        .fetch_page_with_subresources(&format!("{base}/page-csp"))
        .await
        .unwrap();
    assert_eq!(csp_bundle.csp_policies.len(), 1);
    assert_eq!(csp_bundle.stylesheets.len(), 1);
    assert_eq!(csp_bundle.images.len(), 1);
    assert_eq!(csp_bundle.blocked_urls.len(), 1);
    assert_eq!(csp_bundle.blocked_urls[0].1, "csp");

    // Mobile subresource cap prioritizes stylesheets over images.
    let capped_client = KestrelNetClient::new(
        NetClientConfig::default().with_subresource_limits(2, 2),
    )
    .unwrap();
    let capped = capped_client
        .fetch_page_with_subresources(&format!("{base}/page"))
        .await
        .unwrap();
    assert_eq!(capped.stylesheets.len(), 2);
    assert_eq!(capped.images.len(), 0);
}

#[tokio::test]
async fn client_mobile_low_ram_lazy_doh_and_trim_memory_evicts_http_and_doh_caches() {
    let (base, counters) = spawn_test_server().await;

    let cfg = NetClientConfig::mobile_low_ram()
        .with_doh(DohProvider::Custom(format!("{base}/dns-json")));
    assert_eq!(cfg.cache_max_bytes, 4 * 1024 * 1024);
    assert_eq!(cfg.max_response_bytes, 2 * 1024 * 1024);
    assert_eq!(cfg.pool_max_idle_per_host, 2);
    assert_eq!(cfg.pool_idle_timeout, Duration::from_secs(15));

    let client = KestrelNetClient::new(cfg).unwrap();
    // DoH must remain strictly lazy until first use.
    assert!(!client.is_doh_initialized());

    // Fetch a cacheable document into the in-memory LRU cache.
    let r1 = client.fetch_document(&format!("{base}/cached")).await.unwrap();
    assert!(!r1.from_cache);
    assert_eq!(client.cache().stats().entry_count, 1);
    assert!(!client.is_doh_initialized());

    // Verify cache hit works before trim.
    let r2 = client.fetch_document(&format!("{base}/cached")).await.unwrap();
    assert!(r2.from_cache);
    assert_eq!(counters.cached_hits.load(Ordering::SeqCst), 1);

    // Lazily initialize DoH on first access and populate its DNS cache.
    let doh = client.doh().expect("DoH configured");
    assert!(client.is_doh_initialized());
    let ips = doh.resolve("lazy-test.kestrel.example").await.unwrap();
    assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    assert_eq!(doh.cached_len(), 1);

    let mem_before_trim = client.estimated_memory_bytes();
    assert!(mem_before_trim > 0);

    // Android `onTrimMemory` -> evicts in-memory HTTP cache & DoH cache immediately!
    client.trim_memory();
    assert_eq!(client.cache().stats().entry_count, 0);
    assert_eq!(client.cache().stats().total_bytes, 0);
    assert_eq!(doh.cached_len(), 0);
    assert!(client.estimated_memory_bytes() < mem_before_trim);

    // Subsequent fetch hits origin again because in-memory cache was evicted.
    let r3 = client.fetch_document(&format!("{base}/cached")).await.unwrap();
    assert!(!r3.from_cache);
    assert_eq!(counters.cached_hits.load(Ordering::SeqCst), 2);
}

