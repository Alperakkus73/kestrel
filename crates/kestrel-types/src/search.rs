use serde::{Deserialize, Serialize};

use crate::error::KestrelResult;

/// Normalized document extracted by `kestrel-crawler` and indexed by `kestrel-search-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrawledDocument {
    pub url: String,
    pub canonical_url: Option<String>,
    pub domain: String,
    pub title: String,
    pub meta_description: String,
    pub headings: Vec<String>,
    pub body_text: String,
    pub outgoing_links: Vec<String>,
    /// BCP-47 / ISO 639-1 language code (e.g., `"en"`, `"tr"`, `"de"`).
    pub lang: String,
    /// Exact content hash (XXH3-64) for fast unchanged-page detection.
    pub content_hash: u64,
    /// 64-bit SimHash fingerprint for near-duplicate detection (Hamming distance <= 3).
    pub simhash: u64,
    pub status_code: u16,
    pub fetched_at_unix: u64,
    pub content_length: u64,
}

/// Query request submitted to Kestrel's independent global search engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: String,
    /// 1-indexed page number.
    pub page: u32,
    /// Number of results per page (clamped to `1..=50`).
    pub per_page: u32,
    /// Optional BCP-47 language preference for ranking boost.
    pub lang_hint: Option<String>,
    /// Whether adult/spam safe-search filtering is active.
    pub safe_search: bool,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            page: 1,
            per_page: 10,
            lang_hint: None,
            safe_search: true,
        }
    }

    /// Clamped page size within `1..=50`.
    #[inline]
    pub fn clamped_per_page(&self) -> usize {
        self.per_page.clamp(1, 50) as usize
    }

    /// Zero-based hit offset for pagination.
    #[inline]
    pub fn offset(&self) -> usize {
        let page_idx = self.page.saturating_sub(1) as usize;
        page_idx.saturating_mul(self.clamped_per_page())
    }
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self::new("")
    }
}

/// Single ranked result returned by `kestrel-search-core`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    /// Final blended ranking score (BM25F + PageRank + freshness + domain authority - spam penalty).
    pub score: f32,
    /// Raw Tantivy BM25 text relevance score.
    pub bm25_score: f32,
    /// Precomputed PageRank authority score.
    pub pagerank: f32,
    pub domain: String,
    pub lang: String,
    pub fetched_at_unix: u64,
}

/// Complete search engine response across all index shards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub corrected_query: Option<String>,
    pub total_hits: u64,
    pub elapsed_ms: f64,
    pub shard_count: u32,
    pub hits: Vec<SearchHit>,
    pub suggestions: Vec<String>,
}

/// Operational statistics reported by `kestrel-crawler`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct CrawlStats {
    pub pages_crawled: u64,
    pub pages_failed: u64,
    pub pages_deduplicated: u64,
    pub robots_blocked: u64,
    pub bytes_downloaded: u64,
    pub queue_depth: u64,
    pub domains_visited: u64,
    pub elapsed_secs: f64,
    pub pages_per_sec: f64,
}

/// Index health and scale metrics reported by `kestrel-search-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub total_docs: u64,
    pub shard_count: u32,
    pub index_size_bytes: u64,
    pub unique_domains: u64,
    pub pagerank_iterations: u32,
    pub last_commit_unix: u64,
}

/// Trait implemented by local or distributed Kestrel search backends.
pub trait SearchBackend: Send + Sync {
    fn search(&self, query: &SearchQuery) -> KestrelResult<SearchResponse>;
    fn suggest(&self, prefix: &str, limit: usize) -> KestrelResult<Vec<String>>;
    fn stats(&self) -> KestrelResult<IndexStats>;
}
