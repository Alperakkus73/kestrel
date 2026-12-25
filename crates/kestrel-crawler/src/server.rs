//! Standalone `axum` Search API and ultra-lightweight zero-JS mobile SERP server (`kestrel-searchd`)
//! with per-IP `governor` anti-bot token-bucket rate limiting.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use governor::clock::{Clock, DefaultClock};
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use kestrel_types::{CrawlStats, IndexStats, SearchBackend, SearchQuery, SearchResponse};
use serde::{Deserialize, Serialize};
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::crawler::KestrelCrawler;

/// Hard HTML byte target for Kestrel's mobile SERP page (<10 KB).
pub const MAX_MOBILE_SERP_BYTES: usize = 10_240;

/// Configuration for the per-IP anti-bot rate limiter (`governor`).
#[derive(Debug, Clone, Copy)]
pub struct RateLimitConfig {
    /// Sustained requests allowed per second per IP (default: `5`).
    pub requests_per_second: u32,
    /// Burst allowance per IP before `429 Too Many Requests` (default: `15`).
    pub burst_size: u32,
    /// Whether rate limiting is active (default: `true`).
    pub enabled: bool,
    /// Whether to trust `X-Forwarded-For` / `X-Real-IP` behind a reverse proxy (default: `false`).
    pub trust_x_forwarded_for: bool,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_second: 5,
            burst_size: 15,
            enabled: true,
            trust_x_forwarded_for: false,
        }
    }
}

/// Configuration for [`SearchApiRouter`].
#[derive(Debug, Clone)]
pub struct SearchServerConfig {
    pub rate_limit: RateLimitConfig,
    pub request_timeout: Duration,
}

impl Default for SearchServerConfig {
    fn default() -> Self {
        Self {
            rate_limit: RateLimitConfig::default(),
            request_timeout: Duration::from_secs(15),
        }
    }
}

type KeyedLimiter = RateLimiter<IpAddr, DefaultKeyedStateStore<IpAddr>, DefaultClock>;

/// Shared state for [`SearchApiRouter`].
#[derive(Clone)]
pub struct SearchServerState {
    pub backend: Arc<dyn SearchBackend>,
    pub crawler: Option<Arc<KestrelCrawler>>,
    limiter: Option<Arc<KeyedLimiter>>,
    rate_limit_config: RateLimitConfig,
}

impl SearchServerState {
    pub fn new(
        backend: Arc<dyn SearchBackend>,
        crawler: Option<Arc<KestrelCrawler>>,
        config: &SearchServerConfig,
    ) -> Self {
        let limiter = if config.rate_limit.enabled {
            let rps = NonZeroU32::new(config.rate_limit.requests_per_second.max(1))
                .expect("non-zero rps");
            let burst = NonZeroU32::new(config.rate_limit.burst_size.max(1))
                .expect("non-zero burst");
            let quota = Quota::per_second(rps).allow_burst(burst);
            Some(Arc::new(RateLimiter::keyed(quota)))
        } else {
            None
        };

        Self {
            backend,
            crawler,
            limiter,
            rate_limit_config: config.rate_limit,
        }
    }
}

/// Builder for the standalone Kestrel Search API & zero-JS mobile SERP `axum::Router`.
pub struct SearchApiRouter;

impl SearchApiRouter {
    /// Build an `axum::Router` exposing:
    /// - `GET /api/v1/search` (and `/v1/search`)
    /// - `GET /api/v1/suggest` (and `/v1/suggest`)
    /// - `GET /api/v1/stats` (and `/v1/stats`)
    /// - `POST /api/v1/crawl` (and `/v1/crawl`)
    /// - `GET /search` and `GET /` (zero-JS mobile-first HTML SERP <10 KB)
    /// - `GET /healthz`
    pub fn build(
        backend: Arc<dyn SearchBackend>,
        crawler: Option<Arc<KestrelCrawler>>,
        config: SearchServerConfig,
    ) -> Router {
        let state = SearchServerState::new(backend, crawler, &config);

        let protected_routes = Router::new()
            .route("/", get(serp_home_handler))
            .route("/search", get(serp_search_handler))
            .route("/api/v1/search", get(api_search_handler))
            .route("/api/v1/suggest", get(api_suggest_handler))
            .route("/api/v1/stats", get(api_stats_handler))
            .route("/api/v1/crawl", post(api_crawl_handler))
            // Compatibility aliases from ARCHITECTURE.md
            .route("/v1/search", get(api_search_handler))
            .route("/v1/suggest", get(api_suggest_handler))
            .route("/v1/stats", get(api_stats_handler))
            .route("/v1/crawl", post(api_crawl_handler))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                rate_limit_middleware,
            ))
            .with_state(state);

        Router::new()
            .route("/healthz", get(healthz_handler))
            .merge(protected_routes)
            .layer(CompressionLayer::new())
            .layer(CorsLayer::permissive())
            .layer(TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                config.request_timeout,
            ))
            .layer(TraceLayer::new_for_http())
    }
}

// ---------------------------------------------------------------------------
// Per-IP Governor Rate Limiter Middleware
// ---------------------------------------------------------------------------

async fn rate_limit_middleware(
    State(state): State<SearchServerState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(ref limiter) = state.limiter else {
        return next.run(req).await;
    };

    let client_ip = extract_client_ip(&req, state.rate_limit_config.trust_x_forwarded_for);
    match limiter.check_key(&client_ip) {
        Ok(()) => next.run(req).await,
        Err(not_until) => {
            let clock = DefaultClock::default();
            let wait = not_until.wait_time_from(clock.now());
            let retry_after_secs = wait.as_secs().max(1);
            let is_api = req.uri().path().starts_with("/api/") || req.uri().path().starts_with("/v1/");

            let mut resp = if is_api {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(serde_json::json!({
                        "error": "rate_limit_exceeded",
                        "message": "Too many requests from your IP address. Please slow down.",
                        "retry_after_secs": retry_after_secs
                    })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Html(format!(
                        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>429 Too Many Requests - Kestrel</title></head><body><h1>429 Too Many Requests</h1><p>Rate limit exceeded. Retry in {retry_after_secs}s.</p></body></html>"
                    )),
                )
                    .into_response()
            };

            if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            if let Ok(val) =
                HeaderValue::from_str(&state.rate_limit_config.requests_per_second.to_string())
            {
                resp.headers_mut().insert("x-ratelimit-limit", val);
            }
            resp
        }
    }
}

fn extract_client_ip(req: &Request<Body>, trust_xff: bool) -> IpAddr {
    if trust_xff {
        if let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(first) = xff.split(',').next().map(str::trim) {
                if let Ok(ip) = first.parse::<IpAddr>() {
                    return ip;
                }
            }
        }
        if let Some(real_ip) = req.headers().get("x-real-ip").and_then(|v| v.to_str().ok()) {
            if let Ok(ip) = real_ip.trim().parse::<IpAddr>() {
                return ip;
            }
        }
    }

    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        return addr.ip();
    }

    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

// ---------------------------------------------------------------------------
// API Request / Response DTOs & Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SearchQueryParams {
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default = "default_per_page")]
    pub per_page: u32,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default = "default_safe_search")]
    pub safe_search: bool,
}

fn default_page() -> u32 {
    1
}
fn default_per_page() -> u32 {
    10
}
fn default_safe_search() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct SuggestQueryParams {
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_suggest_limit")]
    pub limit: usize,
}

fn default_suggest_limit() -> usize {
    8
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SuggestResponse {
    pub query: String,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CombinedStatsResponse {
    pub index: IndexStats,
    pub crawl: CrawlStats,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CrawlEnqueueRequest {
    pub urls: Vec<String>,
    #[serde(default)]
    pub priority: u8,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrawlEnqueueResponse {
    pub accepted: usize,
    pub deduplicated: usize,
    pub skipped_limits: usize,
    pub rejected: Vec<RejectedUrlInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RejectedUrlInfo {
    pub url: String,
    pub reason: String,
}

async fn healthz_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "service": "kestrel-searchd" }))
}

async fn api_search_handler(
    State(state): State<SearchServerState>,
    Query(params): Query<SearchQueryParams>,
) -> Response {
    let query = SearchQuery {
        text: params.q.trim().to_string(),
        page: params.page.max(1),
        per_page: params.per_page.clamp(1, 50),
        lang_hint: params.lang.filter(|l| !l.trim().is_empty()),
        safe_search: params.safe_search,
    };

    match state.backend.search(&query) {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_suggest_handler(
    State(state): State<SearchServerState>,
    Query(params): Query<SuggestQueryParams>,
) -> Response {
    let limit = params.limit.clamp(1, 20);
    match state.backend.suggest(params.q.trim(), limit) {
        Ok(suggestions) => (
            StatusCode::OK,
            Json(SuggestResponse {
                query: params.q,
                suggestions,
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn api_stats_handler(State(state): State<SearchServerState>) -> Response {
    let index = match state.backend.stats() {
        Ok(s) => s,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };
    let crawl = state
        .crawler
        .as_ref()
        .map(|c| c.stats())
        .unwrap_or_default();

    (StatusCode::OK, Json(CombinedStatsResponse { index, crawl })).into_response()
}

async fn api_crawl_handler(
    State(state): State<SearchServerState>,
    Json(payload): Json<CrawlEnqueueRequest>,
) -> Response {
    let Some(ref crawler) = state.crawler else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "crawler_unavailable",
                "message": "This kestrel-searchd instance is running in read-only search mode."
            })),
        )
            .into_response();
    };

    if payload.urls.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "urls must not be empty" })),
        )
            .into_response();
    }
    if payload.urls.len() > 1_000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "at most 1000 URLs may be submitted per request" })),
        )
            .into_response();
    }

    match crawler.enqueue_seeds(&payload.urls, payload.priority) {
        Ok(report) => (
            StatusCode::ACCEPTED,
            Json(CrawlEnqueueResponse {
                accepted: report.accepted,
                deduplicated: report.deduplicated,
                skipped_limits: report.skipped_limits,
                rejected: report
                    .rejected
                    .into_iter()
                    .map(|(url, reason)| RejectedUrlInfo { url, reason })
                    .collect(),
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Ultra-Lightweight Zero-JS Mobile-First HTML SERP (<10 KB HTML!)
// ---------------------------------------------------------------------------

const SERP_CSS: &str = "body{font:15px/1.45 system-ui,-apple-system,sans-serif;max-width:680px;margin:0 auto;padding:12px;background:#fff;color:#1a1a1a}header{margin-bottom:14px}form{display:flex;gap:6px}input{flex:1;padding:10px 12px;font-size:16px;border:1px solid #ccc;border-radius:8px}button{padding:10px 14px;font-size:15px;border:0;border-radius:8px;background:#1a73e8;color:#fff;font-weight:600}.meta{font-size:12px;color:#5f6368;margin:8px 0 12px}.hit{margin:0 0 16px}.u{font-size:12px;color:#0b6b2f;word-break:break-all}.t{font-size:17px;color:#1a0dab;text-decoration:none;font-weight:600;display:block;margin:2px 0}.s{font-size:14px;color:#3c4043;margin:2px 0}.p{display:flex;gap:14px;margin-top:18px;font-size:14px}@media(prefers-color-scheme:dark){body{background:#121212;color:#e8eaed}input{background:#1f1f1f;color:#fff;border-color:#3c4043}.t{color:#8ab4f8}.u{color:#81c995}.s,.meta{color:#bdc1c6}}";

async fn serp_home_handler() -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Kestrel Search</title><style>{SERP_CSS}</style></head><body><header><h1>Kestrel Search</h1><form action=\"/search\" method=\"get\"><input type=\"search\" name=\"q\" placeholder=\"Search the independent web...\" autofocus><button type=\"submit\">Search</button></form></header><p class=\"meta\">Zero-JS, zero-tracker independent Rust search engine.</p></body></html>"
    ))
}

async fn serp_search_handler(
    State(state): State<SearchServerState>,
    Query(params): Query<SearchQueryParams>,
) -> Response {
    let trimmed = params.q.trim().to_string();
    if trimmed.is_empty() {
        return serp_home_handler().await.into_response();
    }

    let query = SearchQuery {
        text: trimmed,
        page: params.page.max(1),
        per_page: params.per_page.clamp(1, 10),
        lang_hint: params.lang.clone().filter(|l| !l.trim().is_empty()),
        safe_search: params.safe_search,
    };

    match state.backend.search(&query) {
        Ok(resp) => {
            let html = render_mobile_serp(&resp, &query);
            (StatusCode::OK, Html(html)).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!(
                "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Search Error</title></head><body><h1>Search Error</h1><p>{}</p></body></html>",
                escape_html(&err.to_string())
            )),
        )
            .into_response(),
    }
}

/// Render an ultra-lightweight, zero-JS, mobile-first HTML5 SERP guaranteed to stay under 10 KB.
pub fn render_mobile_serp(resp: &SearchResponse, query: &SearchQuery) -> String {
    let q_escaped = escape_html(&resp.query);
    let q_url = url::form_urlencoded::byte_serialize(resp.query.as_bytes()).collect::<String>();

    let mut html = String::with_capacity(4096);
    html.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    html.push_str("<title>");
    html.push_str(&q_escaped);
    html.push_str(" - Kestrel</title><style>");
    html.push_str(SERP_CSS);
    html.push_str("</style></head><body><header><form action=\"/search\" method=\"get\">");
    html.push_str("<input type=\"search\" name=\"q\" value=\"");
    html.push_str(&q_escaped);
    html.push_str("\"><button type=\"submit\">Go</button></form>");
    html.push_str(&format!(
        "<div class=\"meta\">{} results ({:.1} ms, {} shards)</div>",
        resp.total_hits, resp.elapsed_ms, resp.shard_count
    ));

    if let Some(ref corrected) = resp.corrected_query {
        let corr_url = url::form_urlencoded::byte_serialize(corrected.as_bytes()).collect::<String>();
        html.push_str(&format!(
            "<div class=\"meta\">Did you mean: <a href=\"/search?q={corr_url}\">{}</a>?</div>",
            escape_html(corrected)
        ));
    }
    html.push_str("</header><main>");

    if resp.hits.is_empty() {
        html.push_str("<p>No results found.</p>");
    } else {
        // Reserve ~512 bytes for footer/pagination so total HTML stays strictly < 10 KB.
        let budget = MAX_MOBILE_SERP_BYTES.saturating_sub(512);
        for hit in &resp.hits {
            let safe_href = sanitize_href(&hit.url);
            let title = escape_html(&truncate_str(&hit.title, 110));
            let display_url = escape_html(&truncate_str(&hit.url, 90));
            let snippet = sanitize_snippet(&truncate_str(&hit.snippet, 190));

            let entry = format!(
                "<article class=\"hit\"><div class=\"u\">{display_url}</div><a class=\"t\" href=\"{safe_href}\">{title}</a><p class=\"s\">{snippet}</p></article>"
            );
            if html.len() + entry.len() > budget {
                break;
            }
            html.push_str(&entry);
        }
    }

    html.push_str("</main><nav class=\"p\">");
    let lang_param = query
        .lang_hint
        .as_deref()
        .map(|l| {
            format!(
                "&amp;lang={}",
                url::form_urlencoded::byte_serialize(l.as_bytes()).collect::<String>()
            )
        })
        .unwrap_or_default();

    if query.page > 1 {
        html.push_str(&format!(
            "<a href=\"/search?q={q_url}&amp;page={}{lang_param}\">&laquo; Prev</a>",
            query.page - 1
        ));
    }
    let shown_end = (query.offset() + resp.hits.len()) as u64;
    if shown_end < resp.total_hits {
        html.push_str(&format!(
            "<a href=\"/search?q={q_url}&amp;page={}{lang_param}\">Next &raquo;</a>",
            query.page + 1
        ));
    }
    html.push_str("</nav></body></html>");
    html
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Escape all HTML in snippets EXCEPT safe `<b>` and `</b>` highlight tags.
fn sanitize_snippet(input: &str) -> String {
    let escaped = escape_html(input);
    escaped
        .replace("&lt;b&gt;", "<b>")
        .replace("&lt;/b&gt;", "</b>")
}

/// Ensure rendered result links only emit safe `http://` or `https://` URLs.
fn sanitize_href(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        escape_html(trimmed)
    } else {
        "#".to_string()
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max_chars).collect();
        t.push_str("...");
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_types::SearchHit;

    #[test]
    fn mobile_serp_stays_under_10kb_with_ten_verbose_hits_and_escapes_xss() {
        let hits: Vec<SearchHit> = (0..10)
            .map(|i| SearchHit {
                url: format!("https://example.com/articles/long-article-slug-{i}-with-extra-path"),
                title: format!("Result #{i} <script>alert({i})</script> {}", "Rust ".repeat(30)),
                snippet: format!(
                    "Matched <b>Kestrel</b> <img src=x onerror=alert(1)> {}",
                    "independent search engine ".repeat(20)
                ),
                score: 10.0 - i as f32,
                bm25_score: 8.0,
                pagerank: 0.5,
                domain: "example.com".into(),
                lang: "en".into(),
                fetched_at_unix: 1_760_000_000,
            })
            .collect();

        let resp = SearchResponse {
            query: "kestrel <script>".into(),
            corrected_query: Some("kestrel".into()),
            total_hits: 42,
            elapsed_ms: 3.4,
            shard_count: 4,
            hits,
            suggestions: vec![],
        };
        let query = SearchQuery::new("kestrel <script>");
        let html = render_mobile_serp(&resp, &query);

        assert!(
            html.len() < MAX_MOBILE_SERP_BYTES,
            "SERP exceeded 10 KB budget: {} bytes",
            html.len()
        );
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(!html.to_ascii_lowercase().contains("<img"));
        assert!(html.contains("<b>Kestrel</b>"));
        assert!(html.contains("Did you mean:"));
        assert!(html.contains("Next &raquo;"));
    }
}
