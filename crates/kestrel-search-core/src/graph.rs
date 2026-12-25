//! Web Link Graph, Anchor Text Store, and Damped Iterative Sparse PageRank / HostRank (`WebGraph`).
//!
//! Persists `(source_url -> target_url)` and `(source_domain -> target_domain)` edges in `redb`,
//! runs power-iteration sparse PageRank (`d = 0.85`) for both URL-level authority (PageRank)
//! and domain-level authority (HostRank), and maintains an in-memory `RankCache` for
//! zero-disk-I/O query-time re-ranking.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ahash::{AHashMap, AHashSet};
use kestrel_types::{KestrelError, KestrelResult};
use parking_lot::RwLock;
use redb::{
    Database, MultimapTableDefinition, ReadableMultimapTable, ReadableTable, TableDefinition,
    WriteTransaction,
};
use xxhash_rust::xxh3::xxh3_64;

/// Default PageRank damping factor (`d = 0.85`).
pub const DEFAULT_PAGERANK_DAMPING: f64 = 0.85;
/// Default maximum power iterations (converges early once L1 delta < tolerance).
pub const DEFAULT_PAGERANK_MAX_ITERS: u32 = 80;
/// Default L1 convergence tolerance.
pub const DEFAULT_PAGERANK_TOLERANCE: f64 = 1e-6;
/// Maximum stored incoming anchor text snippets per target URL.
const MAX_ANCHORS_PER_URL: usize = 48;
/// Maximum byte length of a single anchor text string.
const MAX_ANCHOR_BYTES: usize = 128;

pub const URL_OUTLINKS_TABLE: MultimapTableDefinition<u64, u64> =
    MultimapTableDefinition::new("url_outlinks");
pub const DOMAIN_OUTLINKS_TABLE: MultimapTableDefinition<u64, u64> =
    MultimapTableDefinition::new("domain_outlinks");
pub const URL_PAGERANK_TABLE: TableDefinition<u64, f32> = TableDefinition::new("url_pagerank");
pub const DOMAIN_HOSTRANK_TABLE: TableDefinition<u64, f32> =
    TableDefinition::new("domain_hostrank");
pub const ANCHOR_TEXTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("anchor_texts");
pub const GRAPH_META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("graph_meta");

const META_ITERATIONS_KEY: &str = "pagerank_iterations";
const META_LAST_COMPUTED_KEY: &str = "last_computed_unix";

/// Anchor text contribution from a source page to a target URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorInput {
    pub target_url: String,
    pub anchor_text: String,
}

/// Summary statistics returned by [`WebGraph::recompute`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRankStats {
    pub url_nodes: usize,
    pub url_edges: usize,
    pub domain_nodes: usize,
    pub domain_edges: usize,
    pub iterations_run: u32,
    pub total_iterations_lifetime: u32,
    pub final_l1_delta: f64,
}

/// In-memory mirror of persisted PageRank and HostRank vectors for O(1) query-time scoring.
#[derive(Debug, Default)]
pub struct RankCache {
    pub url_ranks: AHashMap<u64, f32>,
    pub domain_ranks: AHashMap<u64, f32>,
    pub total_iterations: u32,
}

/// Persistent web link graph and PageRank/HostRank engine backed by `redb`.
pub struct WebGraph {
    db: Arc<Database>,
    cache: Arc<RwLock<RankCache>>,
    damping: f64,
    max_iterations: u32,
    tolerance: f64,
}

impl WebGraph {
    /// Creates a new `WebGraph` over a shared `redb::Database`, loading cached ranks from disk.
    pub fn new(db: Arc<Database>, damping: f64) -> KestrelResult<Self> {
        let graph = Self {
            db,
            cache: Arc::new(RwLock::new(RankCache::default())),
            damping: damping.clamp(0.1, 0.99),
            max_iterations: DEFAULT_PAGERANK_MAX_ITERS,
            tolerance: DEFAULT_PAGERANK_TOLERANCE,
        };
        graph.init_tables()?;
        graph.load_cache_from_db()?;
        Ok(graph)
    }

    /// Creates a standalone in-memory `WebGraph` (useful for unit tests and ephemeral runs).
    pub fn in_memory() -> KestrelResult<Self> {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(storage_err)?;
        Self::new(Arc::new(db), DEFAULT_PAGERANK_DAMPING)
    }

    /// Ensures all graph tables exist inside `write_txn`.
    pub fn ensure_tables(write_txn: &WriteTransaction) -> KestrelResult<()> {
        write_txn
            .open_multimap_table(URL_OUTLINKS_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_multimap_table(DOMAIN_OUTLINKS_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(URL_PAGERANK_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(DOMAIN_HOSTRANK_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(ANCHOR_TEXTS_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(GRAPH_META_TABLE)
            .map_err(storage_err)?;
        Ok(())
    }

    fn init_tables(&self) -> KestrelResult<()> {
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        Self::ensure_tables(&write_txn)?;
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }

    /// Loads persisted URL PageRank and domain HostRank vectors into the fast in-memory cache.
    pub fn load_cache_from_db(&self) -> KestrelResult<()> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let mut cache = self.cache.write();
        cache.url_ranks.clear();
        cache.domain_ranks.clear();

        if let Ok(url_table) = read_txn.open_table(URL_PAGERANK_TABLE) {
            for entry in url_table.iter().map_err(storage_err)? {
                let (k, v) = entry.map_err(storage_err)?;
                cache.url_ranks.insert(k.value(), v.value());
            }
        }

        if let Ok(dom_table) = read_txn.open_table(DOMAIN_HOSTRANK_TABLE) {
            for entry in dom_table.iter().map_err(storage_err)? {
                let (k, v) = entry.map_err(storage_err)?;
                cache.domain_ranks.insert(k.value(), v.value());
            }
        }

        if let Ok(meta_table) = read_txn.open_table(GRAPH_META_TABLE) {
            if let Some(iters) = meta_table
                .get(META_ITERATIONS_KEY)
                .map_err(storage_err)?
            {
                cache.total_iterations = iters.value() as u32;
            }
        }

        Ok(())
    }

    /// Records outgoing links for a source URL/domain inside an existing `redb` write transaction.
    pub fn record_outlinks_in_txn(
        write_txn: &WriteTransaction,
        source_url: &str,
        source_domain: &str,
        outgoing_links: &[String],
    ) -> KestrelResult<()> {
        let src_url_hash = hash_canonical_url(source_url);
        let src_dom_hash = hash_domain(source_domain);

        let mut url_table = write_txn
            .open_multimap_table(URL_OUTLINKS_TABLE)
            .map_err(storage_err)?;
        let mut dom_table = write_txn
            .open_multimap_table(DOMAIN_OUTLINKS_TABLE)
            .map_err(storage_err)?;

        // Replace previous outlinks from this source URL for clean re-crawls
        url_table.remove_all(src_url_hash).map_err(storage_err)?;

        let mut seen_urls = AHashSet::with_capacity(outgoing_links.len());
        let mut seen_domains = AHashSet::new();

        for raw_target in outgoing_links {
            let clean_target = strip_fragment(raw_target.trim());
            if clean_target.is_empty() {
                continue;
            }
            let dst_url_hash = hash_canonical_url(clean_target);
            if dst_url_hash != src_url_hash && seen_urls.insert(dst_url_hash) {
                url_table
                    .insert(src_url_hash, dst_url_hash)
                    .map_err(storage_err)?;
            }

            if let Some(dst_domain) = extract_domain(clean_target) {
                let dst_dom_hash = hash_domain(&dst_domain);
                if dst_dom_hash != src_dom_hash && seen_domains.insert(dst_dom_hash) {
                    dom_table
                        .insert(src_dom_hash, dst_dom_hash)
                        .map_err(storage_err)?;
                }
            }
        }

        Ok(())
    }

    /// Convenience standalone method to add outgoing links from `source_url` to `targets`.
    pub fn add_links(&self, source_url: &str, targets: &[String]) -> KestrelResult<()> {
        let source_domain = extract_domain(source_url).unwrap_or_default();
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        Self::record_outlinks_in_txn(&write_txn, source_url, &source_domain, targets)?;
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }

    /// Appends anchor texts pointing to target URLs inside an existing `redb` write transaction.
    pub fn record_anchors_in_txn(
        write_txn: &WriteTransaction,
        anchors: &[AnchorInput],
    ) -> KestrelResult<()> {
        if anchors.is_empty() {
            return Ok(());
        }

        let mut grouped: AHashMap<u64, Vec<&str>> = AHashMap::new();
        for a in anchors {
            let clean_url = strip_fragment(a.target_url.trim());
            let clean_text = a.anchor_text.trim();
            if clean_url.is_empty() || clean_text.is_empty() {
                continue;
            }
            let truncated = truncate_utf8(clean_text, MAX_ANCHOR_BYTES);
            grouped
                .entry(hash_canonical_url(clean_url))
                .or_default()
                .push(truncated);
        }

        let mut table = write_txn
            .open_table(ANCHOR_TEXTS_TABLE)
            .map_err(storage_err)?;

        for (target_hash, incoming) in grouped {
            let mut existing: Vec<String> = match table.get(target_hash).map_err(storage_err)? {
                Some(guard) => postcard::from_bytes(guard.value()).unwrap_or_default(),
                None => Vec::new(),
            };

            let mut changed = false;
            for text in incoming {
                if existing.len() >= MAX_ANCHORS_PER_URL {
                    break;
                }
                if !existing.iter().any(|e| e.eq_ignore_ascii_case(text)) {
                    existing.push(text.to_string());
                    changed = true;
                }
            }

            if changed {
                let bytes = postcard::to_allocvec(&existing)
                    .map_err(|e| KestrelError::Serialization(e.to_string()))?;
                table
                    .insert(target_hash, bytes.as_slice())
                    .map_err(storage_err)?;
            }
        }

        Ok(())
    }

    /// Reads accumulated incoming anchor text for `target_url_hash` inside a write transaction.
    pub fn get_anchors_in_txn(
        write_txn: &WriteTransaction,
        target_url_hash: u64,
    ) -> KestrelResult<String> {
        let table = write_txn
            .open_table(ANCHOR_TEXTS_TABLE)
            .map_err(storage_err)?;
        if let Some(guard) = table.get(target_url_hash).map_err(storage_err)? {
            let list: Vec<String> = postcard::from_bytes(guard.value()).unwrap_or_default();
            return Ok(list.join(" "));
        }
        Ok(String::new())
    }

    /// Computes damped iterative sparse PageRank (URL level) and HostRank (domain level),
    /// persists results atomically into `redb`, and refreshes the in-memory `RankCache`.
    ///
    /// Pass `known_url_hashes` and `known_domain_hashes` so isolated indexed documents with
    /// zero links still participate in the probability distribution cleanly.
    pub fn recompute(
        &self,
        known_url_hashes: &[u64],
        known_domain_hashes: &[u64],
    ) -> KestrelResult<PageRankStats> {
        let (url_edges_raw, dom_edges_raw, prev_iters) = {
            let read_txn = self.db.begin_read().map_err(storage_err)?;
            let mut url_edges = Vec::new();
            let mut dom_edges = Vec::new();

            let url_table = read_txn
                .open_multimap_table(URL_OUTLINKS_TABLE)
                .map_err(storage_err)?;
            for entry in url_table.iter().map_err(storage_err)? {
                let (src_guard, dst_iter) = entry.map_err(storage_err)?;
                let src = src_guard.value();
                for dst_res in dst_iter {
                    let dst = dst_res.map_err(storage_err)?.value();
                    if src != dst {
                        url_edges.push((src, dst));
                    }
                }
            }

            let dom_table = read_txn
                .open_multimap_table(DOMAIN_OUTLINKS_TABLE)
                .map_err(storage_err)?;
            for entry in dom_table.iter().map_err(storage_err)? {
                let (src_guard, dst_iter) = entry.map_err(storage_err)?;
                let src = src_guard.value();
                for dst_res in dst_iter {
                    let dst = dst_res.map_err(storage_err)?.value();
                    if src != dst {
                        dom_edges.push((src, dst));
                    }
                }
            }

            let prev_iters = read_txn
                .open_table(GRAPH_META_TABLE)
                .ok()
                .and_then(|t| t.get(META_ITERATIONS_KEY).ok().flatten().map(|g| g.value()))
                .unwrap_or(0) as u32;

            (url_edges, dom_edges, prev_iters)
        };

        let url_result = solve_sparse_pagerank(
            known_url_hashes,
            &url_edges_raw,
            self.damping,
            self.max_iterations,
            self.tolerance,
        );
        let dom_result = solve_sparse_pagerank(
            known_domain_hashes,
            &dom_edges_raw,
            self.damping,
            self.max_iterations,
            self.tolerance,
        );

        let iterations_run = url_result.iterations.max(dom_result.iterations);
        let total_iterations_lifetime = prev_iters.saturating_add(iterations_run);
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        // Persist atomically to redb
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut url_pr_table = write_txn
                .open_table(URL_PAGERANK_TABLE)
                .map_err(storage_err)?;
            for (&hash, &rank) in &url_result.ranks {
                url_pr_table.insert(hash, rank).map_err(storage_err)?;
            }
        }
        {
            let mut dom_pr_table = write_txn
                .open_table(DOMAIN_HOSTRANK_TABLE)
                .map_err(storage_err)?;
            for (&hash, &rank) in &dom_result.ranks {
                dom_pr_table.insert(hash, rank).map_err(storage_err)?;
            }
        }
        {
            let mut meta_table = write_txn
                .open_table(GRAPH_META_TABLE)
                .map_err(storage_err)?;
            meta_table
                .insert(META_ITERATIONS_KEY, total_iterations_lifetime as u64)
                .map_err(storage_err)?;
            meta_table
                .insert(META_LAST_COMPUTED_KEY, now_unix)
                .map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;

        let stats = PageRankStats {
            url_nodes: url_result.ranks.len(),
            url_edges: url_edges_raw.len(),
            domain_nodes: dom_result.ranks.len(),
            domain_edges: dom_edges_raw.len(),
            iterations_run,
            total_iterations_lifetime,
            final_l1_delta: url_result.final_delta,
        };

        // Swap into live query cache
        {
            let mut cache = self.cache.write();
            cache.url_ranks = url_result.ranks;
            cache.domain_ranks = dom_result.ranks;
            cache.total_iterations = total_iterations_lifetime;
        }

        Ok(stats)
    }

    /// Returns the computed PageRank for a URL (`0.0` if unknown).
    pub fn url_pagerank(&self, url: &str) -> f32 {
        let h = hash_canonical_url(url);
        self.url_pagerank_by_hash(h)
    }

    /// Returns the computed PageRank for a pre-hashed canonical URL (`0.0` if unknown).
    #[inline]
    pub fn url_pagerank_by_hash(&self, url_hash: u64) -> f32 {
        self.cache
            .read()
            .url_ranks
            .get(&url_hash)
            .copied()
            .unwrap_or(0.0)
    }

    /// Returns the computed HostRank for a domain (`0.0` if unknown).
    pub fn host_rank(&self, domain: &str) -> f32 {
        let h = hash_domain(domain);
        self.host_rank_by_hash(h)
    }

    /// Returns the computed HostRank for a pre-hashed domain (`0.0` if unknown).
    #[inline]
    pub fn host_rank_by_hash(&self, domain_hash: u64) -> f32 {
        self.cache
            .read()
            .domain_ranks
            .get(&domain_hash)
            .copied()
            .unwrap_or(0.0)
    }

    /// Blends URL-level PageRank (70%) and domain-level HostRank (30%) for final re-ranking.
    #[inline]
    pub fn effective_authority(&self, url_hash: u64, domain_hash: u64) -> f32 {
        let cache = self.cache.read();
        let url_pr = cache.url_ranks.get(&url_hash).copied().unwrap_or(0.0);
        let host_pr = cache.domain_ranks.get(&domain_hash).copied().unwrap_or(0.0);
        if host_pr > 0.0 && url_pr > 0.0 {
            0.7 * url_pr + 0.3 * host_pr
        } else if url_pr > 0.0 {
            url_pr
        } else {
            0.5 * host_pr
        }
    }

    /// Returns total lifetime PageRank iterations executed across restarts.
    #[inline]
    pub fn total_iterations(&self) -> u32 {
        self.cache.read().total_iterations
    }
}

struct SparsePrOutput {
    ranks: AHashMap<u64, f32>,
    iterations: u32,
    final_delta: f64,
}

fn solve_sparse_pagerank(
    extra_nodes: &[u64],
    edges: &[(u64, u64)],
    damping: f64,
    max_iterations: u32,
    tolerance: f64,
) -> SparsePrOutput {
    let mut id_to_idx: AHashMap<u64, usize> =
        AHashMap::with_capacity(extra_nodes.len() + edges.len());
    let mut idx_to_id: Vec<u64> = Vec::with_capacity(extra_nodes.len() + edges.len());

    let mut intern = |node_id: u64| -> usize {
        if let Some(&idx) = id_to_idx.get(&node_id) {
            idx
        } else {
            let idx = idx_to_id.len();
            id_to_idx.insert(node_id, idx);
            idx_to_id.push(node_id);
            idx
        }
    };

    for &n in extra_nodes {
        intern(n);
    }
    for &(src, dst) in edges {
        intern(src);
        intern(dst);
    }

    let n = idx_to_id.len();
    if n == 0 {
        return SparsePrOutput {
            ranks: AHashMap::new(),
            iterations: 0,
            final_delta: 0.0,
        };
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(src, dst) in edges {
        if src == dst {
            continue;
        }
        let u = id_to_idx[&src];
        let v = id_to_idx[&dst];
        adj[u].push(v);
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    let inv_n = 1.0 / (n as f64);
    let mut rank = vec![inv_n; n];
    let mut next_rank = vec![0.0f64; n];
    let mut iterations = 0u32;
    let mut final_delta = 0.0f64;

    for iter in 1..=max_iterations {
        iterations = iter;

        let mut dangling_sum = 0.0f64;
        for (u, neighbors) in adj.iter().enumerate() {
            if neighbors.is_empty() {
                dangling_sum += rank[u];
            }
        }

        let base = (1.0 - damping) * inv_n + damping * dangling_sum * inv_n;
        next_rank.fill(base);

        for (u, neighbors) in adj.iter().enumerate() {
            if !neighbors.is_empty() {
                let share = damping * rank[u] / (neighbors.len() as f64);
                for &v in neighbors {
                    next_rank[v] += share;
                }
            }
        }

        let mut delta = 0.0f64;
        for i in 0..n {
            delta += (next_rank[i] - rank[i]).abs();
        }
        std::mem::swap(&mut rank, &mut next_rank);
        final_delta = delta;

        if delta < tolerance {
            break;
        }
    }

    let mut ranks = AHashMap::with_capacity(n);
    for (idx, &node_id) in idx_to_id.iter().enumerate() {
        ranks.insert(node_id, rank[idx] as f32);
    }

    SparsePrOutput {
        ranks,
        iterations,
        final_delta,
    }
}

/// Deterministic XXH3-64 hash for a canonical URL (strips fragment `#...` and trims whitespace).
#[inline]
pub fn hash_canonical_url(url: &str) -> u64 {
    xxh3_64(strip_fragment(url.trim()).as_bytes())
}

/// Deterministic XXH3-64 hash for a normalized lowercase domain string.
#[inline]
pub fn hash_domain(domain: &str) -> u64 {
    xxh3_64(domain.trim().to_ascii_lowercase().as_bytes())
}

/// Strips any URL `#fragment` suffix.
#[inline]
pub fn strip_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Extracts lowercase hostname from a URL string.
pub fn extract_domain(url_str: &str) -> Option<String> {
    url::Url::parse(url_str)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn storage_err<E: std::fmt::Display>(err: E) -> KestrelError {
    KestrelError::Storage(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagerank_and_hostrank_converge_with_authority_above_isolated() {
        let graph = WebGraph::in_memory().expect("in-memory graph");
        let authority = "https://authority.org/guide";
        let isolated = "https://isolated.example/page";

        // 8 distinct domains link to authority.org/guide
        let mut extra_urls = vec![hash_canonical_url(authority), hash_canonical_url(isolated)];
        let mut extra_domains = vec![hash_domain("authority.org"), hash_domain("isolated.example")];

        for i in 0..8 {
            let src = format!("https://blog{i}.example.net/post");
            extra_urls.push(hash_canonical_url(&src));
            extra_domains.push(hash_domain(&format!("blog{i}.example.net")));
            graph
                .add_links(&src, &[authority.to_string()])
                .expect("add_links");
        }

        let stats = graph
            .recompute(&extra_urls, &extra_domains)
            .expect("recompute pagerank");

        assert!(stats.iterations_run > 0);
        assert!(stats.final_l1_delta < 1e-5, "delta = {}", stats.final_l1_delta);

        let pr_auth = graph.url_pagerank(authority);
        let pr_iso = graph.url_pagerank(isolated);
        assert!(
            pr_auth > pr_iso * 3.0,
            "expected authority PR ({pr_auth}) >> isolated PR ({pr_iso})"
        );

        let hr_auth = graph.host_rank("authority.org");
        let hr_iso = graph.host_rank("isolated.example");
        assert!(
            hr_auth > hr_iso * 3.0,
            "expected authority HostRank ({hr_auth}) >> isolated HostRank ({hr_iso})"
        );
    }
}
