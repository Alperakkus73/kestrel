//! Kestrel polite distributed web crawler, RFC 9309 `robots.txt` engine, SSRF guard,
//! persistent `redb` URL frontier, boilerplate-free `html5ever` content extractor,
//! curated global seed list, and standalone `axum` Search API + mobile SERP server (`kestrel-searchd`).

pub mod crawler;
pub mod extractor;
pub mod frontier;
pub mod robots;
pub mod seeds;
pub mod server;
pub mod ssrf;
pub mod url_norm;

pub use crawler::{
    CrawlTelemetry, CrawlerConfig, DocumentSink, InMemorySearchBackend, KestrelCrawler,
    SeedEnqueueReport,
};
pub use extractor::{
    compute_simhash, parse_robots_directives, parse_sitemap_xml, ContentExtractor, ExtractedLink,
    ExtractedPage, RobotsMeta, SitemapDocument, SitemapUrl,
};
pub use frontier::{
    CrawlFrontier, CrawlTask, EnqueueBatchResult, FrontierConfig, LeasedTask, PopOutcome,
};
pub use robots::{RobotsConfig, RobotsDecision, RobotsEngine, RobotsRules, MAX_ROBOTS_BYTES};
pub use seeds::{global_seed_urls, seeds_by_category, seeds_by_lang, SeedEntry, GLOBAL_SEEDS};
pub use server::{
    render_mobile_serp, CombinedStatsResponse, CrawlEnqueueRequest, CrawlEnqueueResponse,
    RateLimitConfig, RejectedUrlInfo, SearchApiRouter, SearchQueryParams, SearchServerConfig,
    SearchServerState, SuggestQueryParams, SuggestResponse, MAX_MOBILE_SERP_BYTES,
};
pub use ssrf::{is_ip_blocked, SsrfConfig, SsrfError, SsrfGuard};
pub use url_norm::{
    build_origin, NormalizedUrl, UrlNormalizer, UrlNormalizerConfig, UrlRejectionReason,
};

pub use kestrel_types::{
    CrawlStats, CrawledDocument, IndexStats, KestrelError, KestrelResult, SearchBackend, SearchHit,
    SearchQuery, SearchResponse,
};
