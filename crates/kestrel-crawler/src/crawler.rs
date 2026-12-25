//! High-concurrency async web crawler (`KestrelCrawler`) built on `tokio` + `reqwest` (`rustls`),
//! with streaming byte-size caps, redirect validation, retries with exponential backoff,
//! sitemap discovery, live `CrawlStats` telemetry, and batched ingestion into [`DocumentSink`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ahash::{AHashMap, AHashSet};
use kestrel_types::{
    CrawlStats, CrawledDocument, IndexStats, KestrelError, KestrelResult, SearchBackend, SearchHit,
    SearchQuery, SearchResponse,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use url::Url;

use crate::extractor::{
    parse_robots_directives, parse_sitemap_xml, ContentExtractor, RobotsMeta, SitemapDocument,
};
use crate::frontier::{CrawlFrontier, CrawlTask, EnqueueBatchResult, LeasedTask, PopOutcome};
use crate::robots::{RobotsConfig, RobotsEngine};
use crate::ssrf::{SsrfConfig, SsrfGuard};
use crate::url_norm::{UrlNormalizer, UrlNormalizerConfig};

/// Maximum redirect hops followed per crawl fetch.
const MAX_REDIRECTS: usize = 5;
/// Maximum sitemap URLs accepted from a single XML sitemap file.
const MAX_URLS_PER_SITEMAP: usize = 2_000;
/// Maximum child sitemaps expanded from a single `<sitemapindex>`.
const MAX_SITEMAP_INDEX_CHILDREN: usize = 16;

/// Trait for ingesting crawled documents and anchor text into a search engine backend
/// (e.g., `kestrel-search-core::ShardedSearchEngine` or [`InMemorySearchBackend`]).
pub trait DocumentSink: Send + Sync {
    /// Ingest a batch of crawled documents. Returns the number of newly indexed documents.
    fn index_batch(&self, docs: Vec<CrawledDocument>) -> KestrelResult<usize>;

    /// Record discovered `(source_url, target_url, anchor_text)` triples for PageRank / anchor indexing.
    fn record_anchors(&self, _anchors: &[(String, String, String)]) -> KestrelResult<()> {
        Ok(())
    }

    /// Flush/commit buffered index changes so they become searchable.
    fn commit(&self) -> KestrelResult<()> {
        Ok(())
    }
}

impl DocumentSink for kestrel_search_core::ShardedSearchEngine {
    fn index_batch(&self, docs: Vec<CrawledDocument>) -> KestrelResult<usize> {
        let summary = kestrel_search_core::ShardedSearchEngine::index_batch(self, &docs)?;
        Ok((summary.inserted + summary.updated) as usize)
    }

    fn record_anchors(&self, anchors: &[(String, String, String)]) -> KestrelResult<()> {
        if anchors.is_empty() {
            return Ok(());
        }
        let inputs: Vec<kestrel_search_core::AnchorInput> = anchors
            .iter()
            .map(|(_src, target, text)| kestrel_search_core::AnchorInput {
                target_url: target.clone(),
                anchor_text: text.clone(),
            })
            .collect();
        self.add_anchors(&inputs)
    }

    fn commit(&self) -> KestrelResult<()> {
        kestrel_search_core::ShardedSearchEngine::commit(self)?;
        let _ = self.recompute_pagerank();
        Ok(())
    }
}

/// Configuration for [`KestrelCrawler`].
#[derive(Debug, Clone)]
pub struct CrawlerConfig {
    /// Full HTTP `User-Agent` header sent on requests.
    pub user_agent: String,
    /// Product token matched against `robots.txt` `User-agent:` groups (default: `"KestrelBot"`).
    pub robots_agent_token: String,
    /// Number of concurrent async worker tasks (default: `16`).
    pub concurrency: usize,
    /// Optional hard limit on total successfully crawled pages before stopping.
    pub max_pages: Option<u64>,
    /// Maximum crawl depth from seeds (default: `4`).
    pub max_depth: u16,
    /// Hard streaming byte cap per downloaded HTML/XML document (default: 2 MiB).
    pub max_page_bytes: usize,
    /// Total per-request HTTP timeout (default: 15 seconds).
    pub request_timeout: Duration,
    /// TCP + TLS connect timeout (default: 8 seconds).
    pub connect_timeout: Duration,
    /// Base backoff duration for exponential retry on HTTP 429/5xx/timeouts.
    pub base_retry_backoff: Duration,
    /// Number of documents buffered before flushing a batch to [`DocumentSink`].
    pub batch_size: usize,
    /// **TEST HARNESS ONLY**: allows connecting to `127.0.0.0/8` and `::1`.
    pub allow_loopback_for_tests: bool,
    /// Enforce RFC 9309 `robots.txt` policies (default: `true`).
    pub respect_robots: bool,
    /// Automatically discover and ingest URLs from `Sitemap:` directives in `robots.txt`.
    pub discover_sitemaps: bool,
    /// Follow discovered outgoing links into the frontier.
    pub follow_links: bool,
    /// Optional domain allowlist (if `Some`, only hosts matching or subdomains of listed entries are enqueued).
    pub allowed_domains: Option<Vec<String>>,
    /// URL canonicalization and spider-trap guard settings.
    pub url_normalizer: UrlNormalizerConfig,
}

impl Default for CrawlerConfig {
    fn default() -> Self {
        Self {
            user_agent: "KestrelBot/0.1 (+https://kestrel.dev/bot)".to_string(),
            robots_agent_token: "KestrelBot".to_string(),
            concurrency: 16,
            max_pages: None,
            max_depth: 4,
            max_page_bytes: 2 * 1024 * 1024,
            request_timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(8),
            base_retry_backoff: Duration::from_millis(500),
            batch_size: 32,
            allow_loopback_for_tests: false,
            respect_robots: true,
            discover_sitemaps: true,
            follow_links: true,
            allowed_domains: None,
            url_normalizer: UrlNormalizerConfig::default(),
        }
    }
}

/// Lock-free live operational telemetry for [`KestrelCrawler`].
pub struct CrawlTelemetry {
    started_at: Instant,
    pages_crawled: AtomicU64,
    pages_failed: AtomicU64,
    pages_deduplicated: AtomicU64,
    robots_blocked: AtomicU64,
    bytes_downloaded: AtomicU64,
}

impl Default for CrawlTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl CrawlTelemetry {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            pages_crawled: AtomicU64::new(0),
            pages_failed: AtomicU64::new(0),
            pages_deduplicated: AtomicU64::new(0),
            robots_blocked: AtomicU64::new(0),
            bytes_downloaded: AtomicU64::new(0),
        }
    }

    pub fn snapshot(&self, queue_depth: u64, domains_visited: u64) -> CrawlStats {
        let pages_crawled = self.pages_crawled.load(Ordering::Relaxed);
        let elapsed_secs = self.started_at.elapsed().as_secs_f64();
        let pages_per_sec = if elapsed_secs > 1e-6 {
            pages_crawled as f64 / elapsed_secs
        } else {
            0.0
        };
        CrawlStats {
            pages_crawled,
            pages_failed: self.pages_failed.load(Ordering::Relaxed),
            pages_deduplicated: self.pages_deduplicated.load(Ordering::Relaxed),
            robots_blocked: self.robots_blocked.load(Ordering::Relaxed),
            bytes_downloaded: self.bytes_downloaded.load(Ordering::Relaxed),
            queue_depth,
            domains_visited,
            elapsed_secs,
            pages_per_sec,
        }
    }
}

#[derive(Default)]
struct BatchBuffer {
    docs: Vec<CrawledDocument>,
    anchors: Vec<(String, String, String)>,
}

/// Result returned when dynamically submitting URLs via [`KestrelCrawler::enqueue_seeds`].
#[derive(Debug, Clone, Default)]
pub struct SeedEnqueueReport {
    pub accepted: usize,
    pub deduplicated: usize,
    pub skipped_limits: usize,
    pub rejected: Vec<(String, String)>,
}

/// High-concurrency polite async web crawler backed by `tokio`, `reqwest` (`rustls`),
/// `SsrfGuard`, `RobotsEngine`, `CrawlFrontier`, and `ContentExtractor`.
pub struct KestrelCrawler {
    config: CrawlerConfig,
    client: reqwest::Client,
    normalizer: UrlNormalizer,
    ssrf: Arc<SsrfGuard>,
    robots: Arc<RobotsEngine>,
    frontier: Arc<CrawlFrontier>,
    extractor: ContentExtractor,
    sink: Arc<dyn DocumentSink>,
    telemetry: Arc<CrawlTelemetry>,
    batch_buffer: Arc<Mutex<BatchBuffer>>,
    seen_content_hashes: Arc<Mutex<AHashSet<u64>>>,
    fetched_sitemaps: Arc<Mutex<AHashSet<String>>>,
}

impl KestrelCrawler {
    /// Construct a new [`KestrelCrawler`] with pinned `rustls` TLS and SSRF-safe DNS resolution.
    pub fn new(
        config: CrawlerConfig,
        frontier: Arc<CrawlFrontier>,
        sink: Arc<dyn DocumentSink>,
    ) -> KestrelResult<Self> {
        let ssrf = Arc::new(SsrfGuard::new(SsrfConfig {
            allow_loopback_for_tests: config.allow_loopback_for_tests,
        }));

        let client = reqwest::Client::builder()
            .user_agent(config.user_agent.clone())
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::clone(&ssrf).into_reqwest_resolver())
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| KestrelError::Network(format!("failed to build HTTP client: {e}")))?;

        let robots = Arc::new(RobotsEngine::new(
            RobotsConfig {
                user_agent: config.robots_agent_token.clone(),
                ..Default::default()
            },
            client.clone(),
            Arc::clone(&ssrf),
        ));

        let normalizer = UrlNormalizer::new(config.url_normalizer.clone());

        Ok(Self {
            config,
            client,
            normalizer,
            ssrf,
            robots,
            frontier,
            extractor: ContentExtractor::default(),
            sink,
            telemetry: Arc::new(CrawlTelemetry::new()),
            batch_buffer: Arc::new(Mutex::new(BatchBuffer::default())),
            seen_content_hashes: Arc::new(Mutex::new(AHashSet::new())),
            fetched_sitemaps: Arc::new(Mutex::new(AHashSet::new())),
        })
    }

    pub fn frontier(&self) -> &Arc<CrawlFrontier> {
        &self.frontier
    }

    pub fn robots(&self) -> &Arc<RobotsEngine> {
        &self.robots
    }

    pub fn ssrf(&self) -> &Arc<SsrfGuard> {
        &self.ssrf
    }

    pub fn normalizer(&self) -> &UrlNormalizer {
        &self.normalizer
    }

    /// Snapshot live crawler statistics.
    pub fn stats(&self) -> CrawlStats {
        self.telemetry.snapshot(
            self.frontier.pending_count() as u64,
            self.frontier.domains_count() as u64,
        )
    }

    /// Normalize and enqueue seed URLs at priority `priority` (0 = highest) and depth 0.
    pub fn enqueue_seeds(&self, urls: &[String], priority: u8) -> KestrelResult<SeedEnqueueReport> {
        let mut report = SeedEnqueueReport::default();
        let mut tasks = Vec::with_capacity(urls.len());

        for raw in urls {
            match self.normalizer.normalize(raw) {
                Ok(norm) => {
                    if !self.is_domain_allowed(&norm.host) {
                        report
                            .rejected
                            .push((raw.clone(), format!("domain `{}` outside allowlist", norm.host)));
                        continue;
                    }
                    tasks.push(CrawlTask::new(
                        norm.canonical,
                        norm.host,
                        norm.url_hash,
                        0,
                        priority,
                    ));
                }
                Err(reason) => {
                    report.rejected.push((raw.clone(), reason.to_string()));
                }
            }
        }

        let batch: EnqueueBatchResult = self.frontier.enqueue_batch(tasks)?;
        report.accepted = batch.enqueued;
        report.deduplicated = batch.deduplicated;
        report.skipped_limits = batch.skipped_limits;
        Ok(report)
    }

    /// Run a finite crawl pool until the frontier empties, `max_pages` is reached,
    /// or `shutdown` signals `true`. Flushes and commits all indexed documents before returning.
    pub async fn run(self: &Arc<Self>, shutdown: watch::Receiver<bool>) -> KestrelResult<CrawlStats> {
        self.run_inner(shutdown, false).await
    }

    /// Run a continuous background crawl pool that stays alive waiting for newly enqueued seeds
    /// (e.g., via `POST /api/v1/crawl`) until `shutdown` signals `true`.
    pub async fn run_continuous(
        self: &Arc<Self>,
        shutdown: watch::Receiver<bool>,
    ) -> KestrelResult<CrawlStats> {
        self.run_inner(shutdown, true).await
    }

    async fn run_inner(
        self: &Arc<Self>,
        shutdown: watch::Receiver<bool>,
        continuous: bool,
    ) -> KestrelResult<CrawlStats> {
        let worker_count = self.config.concurrency.max(1);
        let mut handles = Vec::with_capacity(worker_count);

        for worker_id in 0..worker_count {
            let crawler = Arc::clone(self);
            let mut rx = shutdown.clone();
            handles.push(tokio::spawn(async move {
                crawler.worker_loop(worker_id, &mut rx, continuous).await;
            }));
        }

        for handle in handles {
            if let Err(err) = handle.await {
                warn!("crawler worker task panicked: {err}");
            }
        }

        self.flush_batch(true)?;
        Ok(self.stats())
    }

    async fn worker_loop(
        &self,
        worker_id: usize,
        shutdown: &mut watch::Receiver<bool>,
        continuous: bool,
    ) {
        let mut last_flush = Instant::now();

        loop {
            if *shutdown.borrow() {
                break;
            }
            if let Some(limit) = self.config.max_pages {
                if self.telemetry.pages_crawled.load(Ordering::Relaxed) >= limit {
                    break;
                }
            }

            match self.frontier.pop_ready() {
                PopOutcome::Ready(lease) => {
                    self.process_lease(worker_id, lease).await;
                    if last_flush.elapsed() >= Duration::from_secs(2) {
                        if let Err(e) = self.flush_batch(false) {
                            warn!("worker {worker_id}: periodic flush failed: {e}");
                        }
                        last_flush = Instant::now();
                    }
                }
                PopOutcome::Wait(duration) => {
                    let sleep_for = duration.min(Duration::from_millis(250));
                    tokio::select! {
                        _ = tokio::time::sleep(sleep_for) => {}
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                break;
                            }
                        }
                    }
                }
                PopOutcome::WaitingForInFlight => {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                break;
                            }
                        }
                    }
                }
                PopOutcome::Empty => {
                    if continuous {
                        // Periodically flush pending documents while idle in continuous mode.
                        if last_flush.elapsed() >= Duration::from_secs(1) {
                            let _ = self.flush_batch(true);
                            last_flush = Instant::now();
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    break;
                                }
                            }
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    async fn process_lease(&self, worker_id: usize, lease: LeasedTask) {
        let raw_url = lease.task.url.clone();
        let parsed_url = match Url::parse(&raw_url) {
            Ok(u) => u,
            Err(e) => {
                warn!("worker {worker_id}: invalid queued URL `{raw_url}`: {e}");
                self.telemetry.pages_failed.fetch_add(1, Ordering::Relaxed);
                let _ = self.frontier.complete(lease);
                return;
            }
        };

        // 1. SSRF pre-flight check before any network activity.
        if let Err(err) = self.ssrf.check_url(&parsed_url).await {
            debug!("worker {worker_id}: SSRF blocked `{raw_url}`: {err}");
            self.telemetry.pages_failed.fetch_add(1, Ordering::Relaxed);
            let _ = self.frontier.complete(lease);
            return;
        }

        // 2. RFC 9309 robots.txt check + Crawl-delay + Sitemap discovery.
        if self.config.respect_robots {
            match self.robots.check(&parsed_url).await {
                Ok(decision) => {
                    if let Some(delay) = decision.crawl_delay {
                        let _ = self.frontier.set_host_crawl_delay(&lease.task.host, delay);
                    }
                    if self.config.discover_sitemaps && !decision.sitemaps.is_empty() {
                        for sitemap_url in decision.sitemaps {
                            self.discover_sitemap_once(&sitemap_url, lease.task.depth)
                                .await;
                        }
                    }
                    if !decision.allowed {
                        debug!("worker {worker_id}: robots.txt blocked `{raw_url}`");
                        self.telemetry
                            .robots_blocked
                            .fetch_add(1, Ordering::Relaxed);
                        let _ = self.frontier.complete(lease);
                        return;
                    }
                }
                Err(err) => {
                    warn!("worker {worker_id}: robots check failed for `{raw_url}`: {err}");
                    self.telemetry
                        .robots_blocked
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = self.frontier.complete(lease);
                    return;
                }
            }
        }

        // 3. Fetch with manual SSRF/robots-checked redirects & streaming 2 MB size cap.
        match self.fetch_page_with_redirects(parsed_url).await {
            FetchOutcome::Html(fetched) => {
                let extracted = self.extractor.extract(&fetched.html, &fetched.final_url);
                let effective_robots = extracted.robots_meta.merge(fetched.header_robots);

                // Discover outgoing links unless page specifies `nofollow` or we hit max_depth.
                let mut outgoing_normalized: Vec<String> = Vec::new();
                let mut anchors: Vec<(String, String, String)> = Vec::new();
                let mut child_tasks: Vec<CrawlTask> = Vec::new();
                let next_depth = lease.task.depth.saturating_add(1);

                if !effective_robots.nofollow {
                    let mut seen_out = AHashSet::new();
                    for link in &extracted.links {
                        if link.rel_nofollow {
                            continue;
                        }
                        if let Ok(norm) = self.normalizer.normalize(&link.href) {
                            if seen_out.insert(norm.url_hash) {
                                if !link.anchor_text.is_empty() {
                                    anchors.push((
                                        fetched.final_url_str.clone(),
                                        norm.canonical.clone(),
                                        link.anchor_text.clone(),
                                    ));
                                }
                                outgoing_normalized.push(norm.canonical.clone());

                                if self.config.follow_links
                                    && next_depth <= self.config.max_depth
                                    && self.is_domain_allowed(&norm.host)
                                {
                                    let child_priority = (next_depth.min(255) as u8).max(1);
                                    child_tasks.push(CrawlTask::new(
                                        norm.canonical,
                                        norm.host,
                                        norm.url_hash,
                                        next_depth,
                                        child_priority,
                                    ));
                                }
                            }
                        }
                    }
                }

                if !child_tasks.is_empty() {
                    if let Err(e) = self.frontier.enqueue_batch(child_tasks) {
                        warn!("worker {worker_id}: failed to enqueue discovered links: {e}");
                    }
                }

                // Respect `noindex` (from `<meta name="robots">` or `X-Robots-Tag`).
                if effective_robots.noindex {
                    debug!(
                        "worker {worker_id}: honoring noindex for `{}`",
                        fetched.final_url_str
                    );
                    let _ = self.frontier.complete(lease);
                    return;
                }

                let final_host = fetched
                    .final_url
                    .host_str()
                    .unwrap_or(&lease.task.host)
                    .to_ascii_lowercase();
                let doc = extracted.into_crawled_document(
                    &fetched.final_url_str,
                    &final_host,
                    fetched.status_code,
                    now_unix(),
                    fetched.bytes_read,
                    outgoing_normalized,
                );

                // Exact content-hash deduplication across different URLs.
                let is_unique_content = {
                    let mut hashes = self.seen_content_hashes.lock();
                    hashes.insert(doc.content_hash)
                };

                if !is_unique_content {
                    self.telemetry
                        .pages_deduplicated
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = self.frontier.complete(lease);
                    return;
                }

                // Check max_pages limit atomically before accepting document.
                if let Some(limit) = self.config.max_pages {
                    let prev = self.telemetry.pages_crawled.fetch_add(1, Ordering::Relaxed);
                    if prev >= limit {
                        self.telemetry.pages_crawled.fetch_sub(1, Ordering::Relaxed);
                        let _ = self.frontier.complete(lease);
                        return;
                    }
                } else {
                    self.telemetry.pages_crawled.fetch_add(1, Ordering::Relaxed);
                }

                let should_flush = {
                    let mut buf = self.batch_buffer.lock();
                    buf.docs.push(doc);
                    buf.anchors.extend(anchors);
                    buf.docs.len() >= self.config.batch_size.max(1)
                };
                if should_flush {
                    if let Err(e) = self.flush_batch(false) {
                        warn!("worker {worker_id}: batch ingestion error: {e}");
                    }
                }

                let _ = self.frontier.complete(lease);
            }
            FetchOutcome::BlockedByRobots => {
                self.telemetry
                    .robots_blocked
                    .fetch_add(1, Ordering::Relaxed);
                let _ = self.frontier.complete(lease);
            }
            FetchOutcome::SkipNonHtml => {
                let _ = self.frontier.complete(lease);
            }
            FetchOutcome::Retryable { retry_after, reason } => {
                let exp_shift = lease.task.retries.min(5) as u32;
                let default_backoff = self
                    .config
                    .base_retry_backoff
                    .saturating_mul(1u32 << exp_shift);
                let backoff = retry_after.unwrap_or(default_backoff).min(Duration::from_secs(30));
                debug!(
                    "worker {worker_id}: transient failure for `{raw_url}` ({reason}); backoff={backoff:?}"
                );
                match self.frontier.requeue_with_backoff(lease, backoff) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => {
                        self.telemetry.pages_failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            FetchOutcome::PermanentFailure(reason) => {
                debug!("worker {worker_id}: failed `{raw_url}`: {reason}");
                self.telemetry.pages_failed.fetch_add(1, Ordering::Relaxed);
                let _ = self.frontier.complete(lease);
            }
        }
    }

    async fn fetch_page_with_redirects(&self, initial_url: Url) -> FetchOutcome {
        let mut current_url = initial_url;

        for hop in 0..=MAX_REDIRECTS {
            if hop > 0 {
                if let Err(e) = self.ssrf.check_url(&current_url).await {
                    return FetchOutcome::PermanentFailure(format!("redirect SSRF blocked: {e}"));
                }
                if self.config.respect_robots {
                    match self.robots.check(&current_url).await {
                        Ok(dec) if !dec.allowed => return FetchOutcome::BlockedByRobots,
                        Err(e) => {
                            return FetchOutcome::PermanentFailure(format!(
                                "redirect robots check failed: {e}"
                            ));
                        }
                        _ => {}
                    }
                }
            }

            let resp = match self
                .client
                .get(current_url.clone())
                .header(
                    http::header::ACCEPT,
                    "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
                )
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if err.is_timeout() || err.is_connect() {
                        return FetchOutcome::Retryable {
                            retry_after: None,
                            reason: err.to_string(),
                        };
                    }
                    return FetchOutcome::PermanentFailure(err.to_string());
                }
            };

            let status = resp.status();

            // Manual redirect handling so every hop passes URL normalization + SSRF + robots.
            if status.is_redirection() {
                if hop == MAX_REDIRECTS {
                    return FetchOutcome::PermanentFailure("too many redirects".into());
                }
                let Some(loc) = resp
                    .headers()
                    .get(http::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                else {
                    return FetchOutcome::PermanentFailure("redirect missing Location header".into());
                };
                match self.normalizer.normalize_with_base(&current_url, loc) {
                    Ok(next) => {
                        current_url = next.url;
                        continue;
                    }
                    Err(reason) => {
                        return FetchOutcome::PermanentFailure(format!(
                            "redirect target rejected: {reason}"
                        ));
                    }
                }
            }

            // Retryable 429 / 5xx status codes.
            if status == http::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                let retry_after = parse_retry_after(resp.headers());
                return FetchOutcome::Retryable {
                    retry_after,
                    reason: format!("HTTP {}", status.as_u16()),
                };
            }

            if !status.is_success() {
                return FetchOutcome::PermanentFailure(format!("HTTP {}", status.as_u16()));
            }

            // Skip non-HTML content types.
            if let Some(ct) = resp
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
            {
                let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                if !mime.is_empty() && mime != "text/html" && mime != "application/xhtml+xml" {
                    return FetchOutcome::SkipNonHtml;
                }
            }

            // Parse `X-Robots-Tag` headers if present.
            let mut header_robots = RobotsMeta::default();
            for val in resp.headers().get_all("x-robots-tag") {
                if let Ok(s) = val.to_str() {
                    header_robots = header_robots.merge(parse_robots_directives(s));
                }
            }

            // Early Content-Length check against streaming byte cap.
            if let Some(declared_len) = resp.content_length() {
                if declared_len > self.config.max_page_bytes as u64 {
                    return FetchOutcome::PermanentFailure(format!(
                        "Content-Length {declared_len} exceeds max_page_bytes {}",
                        self.config.max_page_bytes
                    ));
                }
            }

            // Stream response chunks with strict byte cap (`max_page_bytes`, default 2 MiB).
            let body = match self.read_body_capped(resp, self.config.max_page_bytes).await {
                Ok(bytes) => bytes,
                Err(msg) => return FetchOutcome::PermanentFailure(msg),
            };

            let bytes_read = body.len() as u64;
            let html = String::from_utf8_lossy(&body).into_owned();
            let final_url_str = current_url.to_string();

            return FetchOutcome::Html(FetchedHtml {
                final_url: current_url,
                final_url_str,
                status_code: status.as_u16(),
                html,
                bytes_read,
                header_robots,
            });
        }

        FetchOutcome::PermanentFailure("redirect loop".into())
    }

    async fn read_body_capped(
        &self,
        mut resp: reqwest::Response,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let initial_cap = resp
            .content_length()
            .map(|n| (n as usize).min(max_bytes).min(65_536))
            .unwrap_or(8_192);
        let mut buf = Vec::with_capacity(initial_cap);

        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                // Record bytes received so far and immediately abort the stream!
                self.telemetry
                    .bytes_downloaded
                    .fetch_add(buf.len() as u64, Ordering::Relaxed);
                return Err(format!("streamed body exceeded max_page_bytes ({max_bytes})"));
            }
            buf.extend_from_slice(&chunk);
        }

        self.telemetry
            .bytes_downloaded
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }

    /// Discover URLs from an XML sitemap (with optional 1-level `<sitemapindex>` expansion).
    async fn discover_sitemap_once(&self, raw_sitemap_url: &str, base_depth: u16) {
        let Ok(norm) = self.normalizer.normalize_sitemap_url(raw_sitemap_url) else {
            return;
        };
        {
            let mut fetched = self.fetched_sitemaps.lock();
            if !fetched.insert(norm.canonical.clone()) {
                return;
            }
        }

        let Some(xml) = self.fetch_sitemap_text(&norm.url).await else {
            return;
        };

        match parse_sitemap_xml(&xml) {
            SitemapDocument::UrlSet(entries) => {
                self.enqueue_sitemap_urls(&entries, base_depth);
            }
            SitemapDocument::Index(children) => {
                for child_url in children.into_iter().take(MAX_SITEMAP_INDEX_CHILDREN) {
                    let Ok(child_norm) = self.normalizer.normalize_sitemap_url(&child_url) else {
                        continue;
                    };
                    let already = {
                        let mut fetched = self.fetched_sitemaps.lock();
                        !fetched.insert(child_norm.canonical.clone())
                    };
                    if already {
                        continue;
                    }
                    if let Some(child_xml) = self.fetch_sitemap_text(&child_norm.url).await {
                        if let SitemapDocument::UrlSet(entries) = parse_sitemap_xml(&child_xml) {
                            self.enqueue_sitemap_urls(&entries, base_depth);
                        }
                    }
                }
            }
        }
    }

    async fn fetch_sitemap_text(&self, url: &Url) -> Option<String> {
        if self.ssrf.check_url(url).await.is_err() {
            return None;
        }
        let resp = self
            .client
            .get(url.clone())
            .header(http::header::ACCEPT, "application/xml,text/xml;q=0.9,*/*;q=0.1")
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = self.read_body_capped(resp, self.config.max_page_bytes).await.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn enqueue_sitemap_urls(&self, entries: &[crate::extractor::SitemapUrl], base_depth: u16) {
        let mut tasks = Vec::new();
        for entry in entries.iter().take(MAX_URLS_PER_SITEMAP) {
            if let Ok(norm) = self.normalizer.normalize(&entry.loc) {
                if !self.is_domain_allowed(&norm.host) {
                    continue;
                }
                let prio = match entry.priority {
                    Some(p) if p >= 0.8 => 0,
                    Some(p) if p >= 0.5 => 1,
                    _ => 2,
                };
                let depth = base_depth.min(self.config.max_depth);
                tasks.push(CrawlTask::new(
                    norm.canonical,
                    norm.host,
                    norm.url_hash,
                    depth,
                    prio,
                ));
            }
        }
        if !tasks.is_empty() {
            let count = tasks.len();
            if let Ok(res) = self.frontier.enqueue_batch(tasks) {
                info!(
                    "sitemap discovery enqueued {} new URLs ({} duplicates, {} total candidates)",
                    res.enqueued, res.deduplicated, count
                );
            }
        }
    }

    fn flush_batch(&self, commit: bool) -> KestrelResult<()> {
        let (docs, anchors) = {
            let mut buf = self.batch_buffer.lock();
            (
                std::mem::take(&mut buf.docs),
                std::mem::take(&mut buf.anchors),
            )
        };

        if !docs.is_empty() {
            self.sink.index_batch(docs)?;
        }
        if !anchors.is_empty() {
            self.sink.record_anchors(&anchors)?;
        }
        if commit {
            self.sink.commit()?;
        }
        Ok(())
    }

    fn is_domain_allowed(&self, host: &str) -> bool {
        let Some(ref allowlist) = self.config.allowed_domains else {
            return true;
        };
        let lower = host.to_ascii_lowercase();
        allowlist.iter().any(|allowed| {
            let a = allowed.to_ascii_lowercase();
            lower == a || lower.ends_with(&format!(".{a}"))
        })
    }
}

struct FetchedHtml {
    final_url: Url,
    final_url_str: String,
    status_code: u16,
    html: String,
    bytes_read: u64,
    header_robots: RobotsMeta,
}

enum FetchOutcome {
    Html(FetchedHtml),
    BlockedByRobots,
    SkipNonHtml,
    Retryable {
        retry_after: Option<Duration>,
        reason: String,
    },
    PermanentFailure(String),
}

fn parse_retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let val = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();
    val.parse::<u64>().ok().map(Duration::from_secs)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Thread-Safe In-Memory Search Backend (implements SearchBackend + DocumentSink)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InMemoryStore {
    docs: Vec<CrawledDocument>,
    url_to_idx: AHashMap<String, usize>,
    anchors: Vec<(String, String, String)>,
    last_commit_unix: u64,
}

/// Lightweight, thread-safe in-memory implementation of both [`SearchBackend`] and
/// [`DocumentSink`]. Supports Turkish/Unicode diacritic folding, multi-field scoring,
/// query-biased snippet generation, and prefix autocomplete — ideal for unit/integration
/// tests and standalone dry-run testing without external dependencies.
#[derive(Default)]
pub struct InMemorySearchBackend {
    store: RwLock<InMemoryStore>,
}

impl InMemorySearchBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a snapshot of all stored documents (useful for assertions in tests).
    pub fn documents(&self) -> Vec<CrawledDocument> {
        self.store.read().docs.clone()
    }

    /// Return recorded `(source_url, target_url, anchor_text)` triples.
    pub fn anchors(&self) -> Vec<(String, String, String)> {
        self.store.read().anchors.clone()
    }
}

impl DocumentSink for InMemorySearchBackend {
    fn index_batch(&self, docs: Vec<CrawledDocument>) -> KestrelResult<usize> {
        let mut store = self.store.write();
        let mut added = 0usize;
        for doc in docs {
            if let Some(&idx) = store.url_to_idx.get(&doc.url) {
                store.docs[idx] = doc;
            } else {
                let idx = store.docs.len();
                store.url_to_idx.insert(doc.url.clone(), idx);
                store.docs.push(doc);
                added += 1;
            }
        }
        Ok(added)
    }

    fn record_anchors(&self, anchors: &[(String, String, String)]) -> KestrelResult<()> {
        let mut store = self.store.write();
        store.anchors.extend(anchors.iter().cloned());
        Ok(())
    }

    fn commit(&self) -> KestrelResult<()> {
        self.store.write().last_commit_unix = now_unix();
        Ok(())
    }
}

impl SearchBackend for InMemorySearchBackend {
    fn search(&self, query: &SearchQuery) -> KestrelResult<SearchResponse> {
        let started = Instant::now();
        let terms = tokenize_folded(&query.text);
        let store = self.store.read();

        if terms.is_empty() {
            return Ok(SearchResponse {
                query: query.text.clone(),
                corrected_query: None,
                total_hits: 0,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                shard_count: 1,
                hits: Vec::new(),
                suggestions: Vec::new(),
            });
        }

        let mut scored: Vec<(f32, SearchHit)> = Vec::new();
        for doc in &store.docs {
            let title_folded = fold_text(&doc.title);
            let headings_folded = fold_text(&doc.headings.join(" "));
            let desc_folded = fold_text(&doc.meta_description);
            let body_folded = fold_text(&doc.body_text);
            let url_folded = fold_text(&doc.url);

            let mut bm25 = 0.0f32;
            let mut matched_terms = 0usize;

            for term in &terms {
                let mut term_score = 0.0f32;
                if title_folded.contains(term) {
                    term_score += 4.5;
                }
                if headings_folded.contains(term) {
                    term_score += 2.5;
                }
                if desc_folded.contains(term) {
                    term_score += 1.5;
                }
                if url_folded.contains(term) {
                    term_score += 1.2;
                }
                let body_occurrences = body_folded.matches(term.as_str()).count().min(10) as f32;
                if body_occurrences > 0.0 {
                    term_score += 1.0 + body_occurrences.ln_1p();
                }
                if term_score > 0.0 {
                    matched_terms += 1;
                    bm25 += term_score;
                }
            }

            if matched_terms == 0 {
                continue;
            }

            let coverage_boost = (matched_terms as f32) / (terms.len() as f32);
            let lang_boost = match &query.lang_hint {
                Some(hint) if hint.eq_ignore_ascii_case(&doc.lang) => 1.25,
                _ => 1.0,
            };
            let score = bm25 * (0.5 + 0.5 * coverage_boost) * lang_boost;
            let snippet = build_snippet(doc, &terms);

            scored.push((
                score,
                SearchHit {
                    url: doc.url.clone(),
                    title: if doc.title.is_empty() {
                        doc.url.clone()
                    } else {
                        doc.title.clone()
                    },
                    snippet,
                    score,
                    bm25_score: bm25,
                    pagerank: 0.15,
                    domain: doc.domain.clone(),
                    lang: doc.lang.clone(),
                    fetched_at_unix: doc.fetched_at_unix,
                },
            ));
        }

        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.url.cmp(&b.1.url)));
        let total_hits = scored.len() as u64;
        let offset = query.offset();
        let per_page = query.clamped_per_page();
        let hits: Vec<SearchHit> = scored
            .into_iter()
            .skip(offset)
            .take(per_page)
            .map(|(_, h)| h)
            .collect();

        Ok(SearchResponse {
            query: query.text.clone(),
            corrected_query: None,
            total_hits,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            shard_count: 1,
            hits,
            suggestions: self.suggest(&query.text, 5).unwrap_or_default(),
        })
    }

    fn suggest(&self, prefix: &str, limit: usize) -> KestrelResult<Vec<String>> {
        let needle = fold_text(prefix.trim());
        if needle.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let store = self.store.read();
        let mut results = Vec::new();
        let mut seen = AHashSet::new();

        for doc in &store.docs {
            if !doc.title.is_empty() && fold_text(&doc.title).starts_with(&needle) {
                let key = fold_text(&doc.title);
                if seen.insert(key) {
                    results.push(doc.title.clone());
                    if results.len() >= limit {
                        return Ok(results);
                    }
                }
            }
            for word in doc.title.split_whitespace().chain(doc.headings.iter().flat_map(|h| h.split_whitespace())) {
                let clean = word.trim_matches(|c: char| !c.is_alphanumeric());
                let folded = fold_text(clean);
                if folded.len() >= needle.len() && folded.starts_with(&needle) && seen.insert(folded) {
                    results.push(clean.to_string());
                    if results.len() >= limit {
                        return Ok(results);
                    }
                }
            }
        }
        Ok(results)
    }

    fn stats(&self) -> KestrelResult<IndexStats> {
        let store = self.store.read();
        let domains: AHashSet<&str> = store.docs.iter().map(|d| d.domain.as_str()).collect();
        let approx_bytes: u64 = store
            .docs
            .iter()
            .map(|d| (d.title.len() + d.body_text.len() + d.url.len()) as u64)
            .sum();
        Ok(IndexStats {
            total_docs: store.docs.len() as u64,
            shard_count: 1,
            index_size_bytes: approx_bytes,
            unique_domains: domains.len() as u64,
            pagerank_iterations: 0,
            last_commit_unix: store.last_commit_unix,
        })
    }
}

fn fold_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'İ' | 'I' | 'ı' | 'i' => out.push('i'),
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ç' | 'ç' => out.push('c'),
            'Ö' | 'ö' => out.push('o'),
            'Ü' | 'ü' => out.push('u'),
            'É' | 'é' | 'È' | 'è' | 'Ê' | 'ê' => out.push('e'),
            'Á' | 'á' | 'À' | 'à' | 'Â' | 'â' | 'Ä' | 'ä' => out.push('a'),
            'Ñ' | 'ñ' => out.push('n'),
            other => {
                for lc in other.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn tokenize_folded(input: &str) -> Vec<String> {
    fold_text(input)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect()
}

fn build_snippet(doc: &CrawledDocument, terms: &[String]) -> String {
    let source = if !doc.body_text.is_empty() {
        &doc.body_text
    } else {
        &doc.meta_description
    };
    let excerpt: String = source.chars().take(180).collect();
    if excerpt.is_empty() {
        return String::new();
    }

    // Highlight matched words with `<b>...</b>`.
    let mut highlighted = Vec::new();
    for word in excerpt.split_whitespace() {
        let folded = fold_text(word);
        if terms.iter().any(|t| !t.is_empty() && folded.contains(t.as_str())) {
            highlighted.push(format!("<b>{word}</b>"));
        } else {
            highlighted.push(word.to_string());
        }
    }
    let mut result = highlighted.join(" ");
    if source.chars().count() > 180 {
        result.push_str("...");
    }
    result
}
