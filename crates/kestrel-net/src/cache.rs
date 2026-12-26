//! Persistent disk (`redb` + `postcard`) and in-memory LRU HTTP response cache.
//!
//! Honors RFC 9111 `Cache-Control` directives (`max-age`, `no-store`, `no-cache`,
//! `immutable`, `must-revalidate`), `Expires`, `ETag` (`If-None-Match` -> 304),
//! `Last-Modified` (`If-Modified-Since` -> 304), and enforces a strict byte-size
//! ceiling with LRU eviction for mobile storage hygiene.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_types::{HttpResponseData, KestrelError, KestrelResult};
use lru::LruCache;
use parking_lot::Mutex;
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::util::{now_unix_secs, parse_http_date};

const ENTRIES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("http_cache_entries");
const LRU_TABLE: TableDefinition<u64, &str> = TableDefinition::new("http_cache_lru");
const META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("http_cache_meta");

const META_NEXT_SEQ: &str = "next_seq";
const META_TOTAL_BYTES: &str = "total_bytes";

/// Parsed HTTP `Cache-Control` directives (RFC 9111).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheControl {
    pub no_store: bool,
    pub no_cache: bool,
    pub must_revalidate: bool,
    pub immutable: bool,
    pub private: bool,
    pub public: bool,
    pub max_age: Option<u64>,
    pub s_maxage: Option<u64>,
}

impl CacheControl {
    /// Parses one or more `Cache-Control` header values.
    pub fn parse_headers(headers: &[(String, String)]) -> Self {
        let mut cc = Self::default();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("cache-control") {
                cc.merge_header_value(value);
            }
        }
        cc
    }

    /// Parses a single `Cache-Control` header value.
    pub fn parse(value: &str) -> Self {
        let mut cc = Self::default();
        cc.merge_header_value(value);
        cc
    }

    fn merge_header_value(&mut self, value: &str) {
        for raw_dir in value.split(',') {
            let dir = raw_dir.trim();
            if dir.is_empty() {
                continue;
            }
            let (name, val) = match dir.split_once('=') {
                Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"'))),
                None => (dir, None),
            };
            if name.eq_ignore_ascii_case("no-store") {
                self.no_store = true;
            } else if name.eq_ignore_ascii_case("no-cache") {
                self.no_cache = true;
            } else if name.eq_ignore_ascii_case("must-revalidate") {
                self.must_revalidate = true;
            } else if name.eq_ignore_ascii_case("immutable") {
                self.immutable = true;
            } else if name.eq_ignore_ascii_case("private") {
                self.private = true;
            } else if name.eq_ignore_ascii_case("public") {
                self.public = true;
            } else if name.eq_ignore_ascii_case("max-age") {
                if let Some(secs) = val.and_then(|v| v.parse::<u64>().ok()) {
                    self.max_age = Some(secs);
                }
            } else if name.eq_ignore_ascii_case("s-maxage") {
                if let Some(secs) = val.and_then(|v| v.parse::<u64>().ok()) {
                    self.s_maxage = Some(secs);
                }
            }
        }
    }
}

/// Serialized HTTP response entry stored in memory or `redb`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedResponse {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub stored_at_unix: u64,
    pub max_age_secs: Option<u64>,
    pub must_revalidate: bool,
    pub no_cache: bool,
    pub immutable: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub access_seq: u64,
}

impl CachedResponse {
    /// Returns `true` if the cached entry is still fresh at `now_unix` and does not require revalidation.
    pub fn is_fresh_at(&self, now_unix: u64) -> bool {
        if self.no_cache {
            return false;
        }
        let Some(max_age) = self.max_age_secs else {
            return false;
        };
        if max_age == 0 {
            return false;
        }
        now_unix.saturating_sub(self.stored_at_unix) < max_age
    }

    /// Returns `true` if this entry carries conditional revalidation validators (`ETag` or `Last-Modified`).
    #[inline]
    pub fn has_validators(&self) -> bool {
        self.etag.is_some() || self.last_modified.is_some()
    }

    /// Converts the cached entry back into an [`HttpResponseData`] marked `from_cache = true`.
    pub fn into_http_response(self, fetch_ms: f64) -> HttpResponseData {
        HttpResponseData {
            url: self.url,
            final_url: self.final_url,
            status: self.status,
            content_type: self.content_type,
            headers: self.headers,
            body: self.body,
            fetch_ms,
            from_cache: true,
        }
    }

    fn estimated_byte_size(&self) -> usize {
        let headers_len: usize = self
            .headers
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum();
        self.url.len()
            + self.final_url.len()
            + self.content_type.len()
            + headers_len
            + self.body.len()
            + self.etag.as_ref().map_or(0, String::len)
            + self.last_modified.as_ref().map_or(0, String::len)
            + 64
    }
}

/// Outcome of querying [`HttpCache`] for a URL.
#[derive(Debug, Clone)]
pub enum CacheLookup {
    /// No cached representation exists (or it is stale with no revalidation validators).
    Miss,
    /// Fresh cached response ready to serve immediately without network I/O.
    Fresh(CachedResponse),
    /// Cached response requires conditional revalidation (`If-None-Match` / `If-Modified-Since`).
    StaleRevalidate {
        entry: CachedResponse,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// Snapshot of [`HttpCache`] storage usage and hit/miss telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub is_persistent: bool,
    pub entry_count: usize,
    pub total_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub revalidations: u64,
    pub evictions: u64,
}

struct MemoryCacheState {
    lru: LruCache<String, CachedResponse>,
    cap: NonZeroUsize,
    total_bytes: usize,
    next_seq: u64,
}

enum CacheBackend {
    Memory(Mutex<MemoryCacheState>),
    Disk {
        db: Database,
        write_lock: Mutex<()>,
    },
}

/// Thread-safe HTTP cache supporting persistent `redb` disk storage and automatic
/// in-memory LRU fallback for incognito sessions or unit tests.
pub struct HttpCache {
    backend: CacheBackend,
    max_bytes: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    revalidations: AtomicU64,
    evictions: AtomicU64,
}

impl HttpCache {
    /// Creates an in-memory LRU cache bounded by `max_bytes` (for incognito mode or tests).
    pub fn in_memory(max_bytes: usize) -> Self {
        let cap = NonZeroUsize::new(4096).expect("non-zero capacity");
        Self {
            backend: CacheBackend::Memory(Mutex::new(MemoryCacheState {
                lru: LruCache::new(cap),
                cap,
                total_bytes: 0,
                next_seq: 1,
            })),
            max_bytes: max_bytes.max(1024),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            revalidations: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Opens a persistent `redb`-backed cache in `cache_dir/http_cache.redb`.
    pub fn open_disk(cache_dir: &Path, max_bytes: usize) -> KestrelResult<Self> {
        std::fs::create_dir_all(cache_dir)?;
        let db_path = cache_dir.join("http_cache.redb");
        let db = Database::create(&db_path)
            .map_err(|e| KestrelError::Storage(format!("failed to open redb cache: {e}")))?;

        // Ensure all required tables exist and initialize metadata if empty.
        {
            let write_txn = db
                .begin_write()
                .map_err(|e| KestrelError::Storage(format!("redb begin_write failed: {e}")))?;
            {
                let _entries = write_txn
                    .open_table(ENTRIES_TABLE)
                    .map_err(|e| KestrelError::Storage(format!("open entries table: {e}")))?;
                let _lru = write_txn
                    .open_table(LRU_TABLE)
                    .map_err(|e| KestrelError::Storage(format!("open lru table: {e}")))?;
                let mut meta = write_txn
                    .open_table(META_TABLE)
                    .map_err(|e| KestrelError::Storage(format!("open meta table: {e}")))?;
                if meta
                    .get(META_NEXT_SEQ)
                    .map_err(|e| KestrelError::Storage(e.to_string()))?
                    .is_none()
                {
                    meta.insert(META_NEXT_SEQ, 1u64)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                }
                if meta
                    .get(META_TOTAL_BYTES)
                    .map_err(|e| KestrelError::Storage(e.to_string()))?
                    .is_none()
                {
                    meta.insert(META_TOTAL_BYTES, 0u64)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                }
            }
            write_txn
                .commit()
                .map_err(|e| KestrelError::Storage(format!("redb init commit failed: {e}")))?;
        }

        Ok(Self {
            backend: CacheBackend::Disk {
                db,
                write_lock: Mutex::new(()),
            },
            max_bytes: max_bytes.max(1024),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            revalidations: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        })
    }

    /// Opens a persistent disk cache if `cache_dir` is `Some`, otherwise falls back to in-memory LRU.
    pub fn open(cache_dir: Option<&Path>, max_bytes: usize) -> KestrelResult<Self> {
        match cache_dir {
            Some(dir) => Self::open_disk(dir, max_bytes),
            None => Ok(Self::in_memory(max_bytes)),
        }
    }

    /// Returns `true` if backed by persistent `redb` storage on disk.
    pub fn is_persistent(&self) -> bool {
        matches!(self.backend, CacheBackend::Disk { .. })
    }

    /// Looks up `url` in the cache at the current wall-clock time.
    pub fn lookup(&self, url: &str) -> CacheLookup {
        self.lookup_at(url, now_unix_secs())
    }

    /// Looks up `url` in the cache evaluated at `now_unix` seconds (deterministic for testing).
    pub fn lookup_at(&self, url: &str, now_unix: u64) -> CacheLookup {
        let entry = match &self.backend {
            CacheBackend::Memory(lock) => {
                let mut state = lock.lock();
                state.lru.get(url).cloned()
            }
            CacheBackend::Disk { db, write_lock } => self.disk_get_and_touch(db, write_lock, url),
        };

        let Some(entry) = entry else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return CacheLookup::Miss;
        };

        if entry.is_fresh_at(now_unix) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            CacheLookup::Fresh(entry)
        } else if entry.has_validators() {
            self.revalidations.fetch_add(1, Ordering::Relaxed);
            let etag = entry.etag.clone();
            let last_modified = entry.last_modified.clone();
            CacheLookup::StaleRevalidate {
                entry,
                etag,
                last_modified,
            }
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            CacheLookup::Miss
        }
    }

    /// Stores an HTTP response if its status and `Cache-Control` / `Expires` / validator headers
    /// permit caching. Returns `Ok(true)` if stored, `Ok(false)` if bypassed (e.g. `no-store`
    /// or larger than `max_bytes`).
    pub fn put(&self, response: &HttpResponseData) -> KestrelResult<bool> {
        self.put_at(response, now_unix_secs())
    }

    /// Stores an HTTP response stamped with `now_unix` seconds (deterministic for testing).
    pub fn put_at(&self, response: &HttpResponseData, now_unix: u64) -> KestrelResult<bool> {
        if !is_cacheable_status(response.status) {
            return Ok(false);
        }

        let cc = CacheControl::parse_headers(&response.headers);
        if cc.no_store {
            // Ensure any previous cached representation is purged when origin sends `no-store`.
            let _ = self.remove(&response.url);
            return Ok(false);
        }

        let etag = find_header(&response.headers, "etag").map(ToOwned::to_owned);
        let last_modified = find_header(&response.headers, "last-modified").map(ToOwned::to_owned);
        let max_age_secs = compute_freshness_secs(&cc, &response.headers, now_unix);

        // Only cache if we have a positive freshness lifetime OR conditional validators (`ETag`/`Last-Modified`).
        let has_freshness = max_age_secs.is_some_and(|s| s > 0) && !cc.no_cache;
        if !has_freshness && etag.is_none() && last_modified.is_none() {
            return Ok(false);
        }

        let entry = CachedResponse {
            url: response.url.clone(),
            final_url: response.final_url.clone(),
            status: response.status,
            content_type: response.content_type.clone(),
            headers: response.headers.clone(),
            body: response.body.clone(),
            stored_at_unix: now_unix,
            max_age_secs,
            must_revalidate: cc.must_revalidate,
            no_cache: cc.no_cache,
            immutable: cc.immutable,
            etag,
            last_modified,
            access_seq: 0,
        };

        self.store_entry(entry)
    }

    /// Updates a cached entry after receiving `304 Not Modified` from the origin server,
    /// merging new freshness/validator headers and returning the refreshed response.
    pub fn refresh_on_304(
        &self,
        url: &str,
        response_headers: &[(String, String)],
    ) -> KestrelResult<Option<CachedResponse>> {
        self.refresh_on_304_at(url, response_headers, now_unix_secs())
    }

    /// Updates a cached entry on `304 Not Modified` evaluated at `now_unix` seconds.
    pub fn refresh_on_304_at(
        &self,
        url: &str,
        response_headers: &[(String, String)],
        now_unix: u64,
    ) -> KestrelResult<Option<CachedResponse>> {
        let existing = match &self.backend {
            CacheBackend::Memory(lock) => lock.lock().lru.peek(url).cloned(),
            CacheBackend::Disk { db, .. } => self.disk_peek(db, url),
        };
        let Some(mut entry) = existing else {
            return Ok(None);
        };

        // Merge updated headers from 304 response into stored headers.
        for (name, val) in response_headers {
            if let Some(slot) = entry
                .headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                slot.1 = val.clone();
            } else {
                entry.headers.push((name.clone(), val.clone()));
            }
        }

        let cc = CacheControl::parse_headers(&entry.headers);
        if cc.no_store {
            let _ = self.remove(url);
            return Ok(Some(entry));
        }

        entry.stored_at_unix = now_unix;
        entry.max_age_secs = compute_freshness_secs(&cc, &entry.headers, now_unix);
        entry.no_cache = cc.no_cache;
        entry.must_revalidate = cc.must_revalidate;
        entry.immutable = cc.immutable;
        if let Some(et) = find_header(response_headers, "etag") {
            entry.etag = Some(et.to_owned());
        }
        if let Some(lm) = find_header(response_headers, "last-modified") {
            entry.last_modified = Some(lm.to_owned());
        }

        let _ = self.store_entry(entry.clone())?;
        Ok(Some(entry))
    }

    /// Removes a single URL from the cache if present.
    pub fn remove(&self, url: &str) -> KestrelResult<bool> {
        match &self.backend {
            CacheBackend::Memory(lock) => {
                let mut state = lock.lock();
                if let Some(old) = state.lru.pop(url) {
                    state.total_bytes = state
                        .total_bytes
                        .saturating_sub(old.estimated_byte_size());
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            CacheBackend::Disk { db, write_lock } => {
                let _guard = write_lock.lock();
                let write_txn = db
                    .begin_write()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;
                let removed = {
                    let mut entries = write_txn
                        .open_table(ENTRIES_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut lru = write_txn
                        .open_table(LRU_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut meta = write_txn
                        .open_table(META_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;

                    let old_bytes = entries
                        .remove(url)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?
                        .map(|g| g.value().to_vec());

                    if let Some(raw) = old_bytes {
                        let old_size = (url.len() + raw.len()) as u64;
                        if let Ok(decoded) = postcard::from_bytes::<CachedResponse>(&raw) {
                            let _ = lru.remove(decoded.access_seq);
                        }
                        let cur_total = meta
                            .get(META_TOTAL_BYTES)
                            .map_err(|e| KestrelError::Storage(e.to_string()))?
                            .map_or(0, |v| v.value());
                        meta.insert(META_TOTAL_BYTES, cur_total.saturating_sub(old_size))
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                        true
                    } else {
                        false
                    }
                };
                write_txn
                    .commit()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;
                Ok(removed)
            }
        }
    }

    /// Purges all cached entries.
    pub fn clear(&self) -> KestrelResult<()> {
        match &self.backend {
            CacheBackend::Memory(lock) => {
                let mut state = lock.lock();
                state.lru.clear();
                state.total_bytes = 0;
                Ok(())
            }
            CacheBackend::Disk { db, write_lock } => {
                let _guard = write_lock.lock();
                let write_txn = db
                    .begin_write()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;
                {
                    let mut entries = write_txn
                        .open_table(ENTRIES_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut lru = write_txn
                        .open_table(LRU_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut meta = write_txn
                        .open_table(META_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;

                    let keys: Vec<String> = entries
                        .iter()
                        .map_err(|e| KestrelError::Storage(e.to_string()))?
                        .filter_map(|r| r.ok().map(|(k, _)| k.value().to_owned()))
                        .collect();
                    for k in keys {
                        entries
                            .remove(k.as_str())
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    }

                    let seqs: Vec<u64> = lru
                        .iter()
                        .map_err(|e| KestrelError::Storage(e.to_string()))?
                        .filter_map(|r| r.ok().map(|(k, _)| k.value()))
                        .collect();
                    for s in seqs {
                        lru.remove(s)
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    }

                    meta.insert(META_TOTAL_BYTES, 0u64)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                }
                write_txn
                    .commit()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;
                Ok(())
            }
        }
    }

    /// Immediately evicts all in-memory HTTP cache entries and releases LRU table capacity
    /// (designed for Android `onTrimMemory`). Leaves persistent `redb` disk caches intact.
    ///
    /// Returns the estimated number of heap bytes freed.
    pub fn trim_memory(&self) -> usize {
        match &self.backend {
            CacheBackend::Memory(lock) => {
                let mut state = lock.lock();
                let freed = state.total_bytes + state.lru.len() * 64;
                let cap = state.cap;
                state.lru = LruCache::new(cap);
                state.total_bytes = 0;
                freed
            }
            CacheBackend::Disk { .. } => 0,
        }
    }

    /// Returns the estimated in-memory RAM footprint of this [`HttpCache`] in bytes.
    ///
    /// Persistent `redb` entries stored on disk are not counted as heap RAM.
    pub fn estimated_memory_bytes(&self) -> usize {
        match &self.backend {
            CacheBackend::Memory(lock) => {
                let state = lock.lock();
                std::mem::size_of::<Self>() + state.total_bytes + state.lru.len() * 64
            }
            CacheBackend::Disk { .. } => std::mem::size_of::<Self>(),
        }
    }

    /// Returns a snapshot of cache capacity, stored bytes, entry count, and hit/miss metrics.
    pub fn stats(&self) -> CacheStats {
        let (is_persistent, entry_count, total_bytes) = match &self.backend {
            CacheBackend::Memory(lock) => {
                let state = lock.lock();
                (false, state.lru.len(), state.total_bytes)
            }
            CacheBackend::Disk { db, .. } => {
                let (count, bytes) = self.disk_counts(db).unwrap_or((0, 0));
                (true, count, bytes)
            }
        };
        CacheStats {
            is_persistent,
            entry_count,
            total_bytes,
            max_bytes: self.max_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            revalidations: self.revalidations.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    fn store_entry(&self, mut entry: CachedResponse) -> KestrelResult<bool> {
        match &self.backend {
            CacheBackend::Memory(lock) => {
                let entry_size = entry.estimated_byte_size();
                if entry_size > self.max_bytes {
                    return Ok(false);
                }
                let mut state = lock.lock();
                if let Some(old) = state.lru.pop(&entry.url) {
                    state.total_bytes = state
                        .total_bytes
                        .saturating_sub(old.estimated_byte_size());
                }
                while state.total_bytes + entry_size > self.max_bytes {
                    let Some((_, evicted)) = state.lru.pop_lru() else {
                        break;
                    };
                    state.total_bytes = state
                        .total_bytes
                        .saturating_sub(evicted.estimated_byte_size());
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
                entry.access_seq = state.next_seq;
                state.next_seq = state.next_seq.saturating_add(1);
                state.total_bytes += entry_size;
                state.lru.put(entry.url.clone(), entry);
                Ok(true)
            }
            CacheBackend::Disk { db, write_lock } => {
                let _guard = write_lock.lock();
                let write_txn = db
                    .begin_write()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;

                let stored = {
                    let mut entries = write_txn
                        .open_table(ENTRIES_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut lru = write_txn
                        .open_table(LRU_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;
                    let mut meta = write_txn
                        .open_table(META_TABLE)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?;

                    let seq = meta
                        .get(META_NEXT_SEQ)
                        .map_err(|e| KestrelError::Storage(e.to_string()))?
                        .map_or(1, |v| v.value());
                    entry.access_seq = seq;

                    let encoded = postcard::to_allocvec(&entry)
                        .map_err(|e| KestrelError::Serialization(e.to_string()))?;
                    let new_size = (entry.url.len() + encoded.len()) as u64;
                    if (new_size as usize) > self.max_bytes {
                        false
                    } else {
                        let mut total_bytes = meta
                            .get(META_TOTAL_BYTES)
                            .map_err(|e| KestrelError::Storage(e.to_string()))?
                            .map_or(0, |v| v.value());

                        // Remove old entry with same URL if overwriting.
                        let existing_raw = entries
                            .remove(entry.url.as_str())
                            .map_err(|e| KestrelError::Storage(e.to_string()))?
                            .map(|g| g.value().to_vec());
                        if let Some(raw) = existing_raw {
                            let old_size = (entry.url.len() + raw.len()) as u64;
                            total_bytes = total_bytes.saturating_sub(old_size);
                            if let Ok(old_entry) = postcard::from_bytes::<CachedResponse>(&raw) {
                                let _ = lru.remove(old_entry.access_seq);
                            }
                        }

                        // Evict least-recently-used entries until within max_bytes.
                        while total_bytes + new_size > (self.max_bytes as u64) {
                            let oldest = lru
                                .first()
                                .map_err(|e| KestrelError::Storage(e.to_string()))?
                                .map(|(k, v)| (k.value(), v.value().to_owned()));
                            let Some((old_seq, old_url)) = oldest else {
                                total_bytes = 0;
                                break;
                            };
                            lru.remove(old_seq)
                                .map_err(|e| KestrelError::Storage(e.to_string()))?;
                            if let Some(evicted) = entries
                                .remove(old_url.as_str())
                                .map_err(|e| KestrelError::Storage(e.to_string()))?
                            {
                                let ev_size = (old_url.len() + evicted.value().len()) as u64;
                                total_bytes = total_bytes.saturating_sub(ev_size);
                                self.evictions.fetch_add(1, Ordering::Relaxed);
                            }
                        }

                        entries
                            .insert(entry.url.as_str(), encoded.as_slice())
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                        lru.insert(seq, entry.url.as_str())
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                        total_bytes += new_size;
                        meta.insert(META_NEXT_SEQ, seq.saturating_add(1))
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                        meta.insert(META_TOTAL_BYTES, total_bytes)
                            .map_err(|e| KestrelError::Storage(e.to_string()))?;
                        true
                    }
                };

                write_txn
                    .commit()
                    .map_err(|e| KestrelError::Storage(e.to_string()))?;
                Ok(stored)
            }
        }
    }

    fn disk_peek(&self, db: &Database, url: &str) -> Option<CachedResponse> {
        let read_txn = db.begin_read().ok()?;
        let entries = read_txn.open_table(ENTRIES_TABLE).ok()?;
        let raw = entries.get(url).ok()??;
        postcard::from_bytes::<CachedResponse>(raw.value()).ok()
    }

    fn disk_get_and_touch(
        &self,
        db: &Database,
        write_lock: &Mutex<()>,
        url: &str,
    ) -> Option<CachedResponse> {
        let mut entry = self.disk_peek(db, url)?;
        // Advance LRU recency sequence on disk so hot entries survive eviction.
        if let Some(_guard) = write_lock.try_lock() {
            if let Ok(write_txn) = db.begin_write() {
                let updated = (|| -> Option<()> {
                    let mut entries = write_txn.open_table(ENTRIES_TABLE).ok()?;
                    let mut lru = write_txn.open_table(LRU_TABLE).ok()?;
                    let mut meta = write_txn.open_table(META_TABLE).ok()?;

                    let new_seq = meta.get(META_NEXT_SEQ).ok()?.map_or(1, |v| v.value());
                    let old_seq = entry.access_seq;
                    entry.access_seq = new_seq;

                    if let Ok(encoded) = postcard::to_allocvec(&entry) {
                        let old_encoded_len =
                            entries.get(url).ok()?.map_or(encoded.len(), |g| g.value().len()) as u64;
                        let new_encoded_len = encoded.len() as u64;
                        let _ = lru.remove(old_seq);
                        lru.insert(new_seq, url).ok()?;
                        entries.insert(url, encoded.as_slice()).ok()?;
                        meta.insert(META_NEXT_SEQ, new_seq.saturating_add(1)).ok()?;
                        if new_encoded_len != old_encoded_len {
                            let cur_total = meta.get(META_TOTAL_BYTES).ok()?.map_or(0, |v| v.value());
                            let adjusted = cur_total
                                .saturating_sub(old_encoded_len)
                                .saturating_add(new_encoded_len);
                            meta.insert(META_TOTAL_BYTES, adjusted).ok()?;
                        }
                    }
                    Some(())
                })();
                if updated.is_some() {
                    let _ = write_txn.commit();
                }
            }
        }
        Some(entry)
    }

    fn disk_counts(&self, db: &Database) -> Option<(usize, usize)> {
        let read_txn = db.begin_read().ok()?;
        let entries = read_txn.open_table(ENTRIES_TABLE).ok()?;
        let meta = read_txn.open_table(META_TABLE).ok()?;
        let count = entries.len().ok()? as usize;
        let bytes = meta
            .get(META_TOTAL_BYTES)
            .ok()?
            .map_or(0, |v| v.value() as usize);
        Some((count, bytes))
    }
}

fn is_cacheable_status(status: u16) -> bool {
    matches!(status, 200 | 203 | 204 | 206 | 300 | 301 | 404 | 410)
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn compute_freshness_secs(
    cc: &CacheControl,
    headers: &[(String, String)],
    now_unix: u64,
) -> Option<u64> {
    if let Some(max_age) = cc.max_age {
        return Some(max_age);
    }
    if let Some(expires_str) = find_header(headers, "expires") {
        return match parse_http_date(expires_str) {
            Some(exp_unix) if exp_unix > now_unix => Some(exp_unix - now_unix),
            _ => Some(0),
        };
    }
    None
}
