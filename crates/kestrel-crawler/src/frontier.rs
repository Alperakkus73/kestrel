//! Persistent, polite, crash-resumable URL frontier backed by `redb`.
//!
//! Features:
//! - Per-host politeness queues with configurable default delay and `robots.txt` `Crawl-delay` overrides
//! - Per-host concurrency limits
//! - Multi-tier priority scheduling (seed priority + crawl depth + fair round-robin across hosts)
//! - Persistent `xxh3_64` seen-URL deduplication and ACID pending queue in `redb`

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ahash::{AHashMap, AHashSet};
use kestrel_types::{KestrelError, KestrelResult};
use parking_lot::Mutex;
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

/// Table mapping `xxh3_64(canonical_url)` -> `discovered_at_unix`.
const SEEN_URLS: TableDefinition<u64, u64> = TableDefinition::new("seen_urls");
/// Table mapping monotonic `seq_id` -> `postcard`-encoded [`CrawlTask`].
const PENDING_QUEUE: TableDefinition<u64, &[u8]> = TableDefinition::new("pending_queue");
/// Table mapping lowercased `host` -> `postcard`-encoded [`HostMeta`].
const HOST_META: TableDefinition<&str, &[u8]> = TableDefinition::new("host_meta");

/// Configuration for [`CrawlFrontier`].
#[derive(Debug, Clone)]
pub struct FrontierConfig {
    /// Default politeness interval between consecutive fetches to the same host.
    pub default_crawl_delay: Duration,
    /// Maximum simultaneous in-flight requests allowed per host (default: `1`).
    pub max_concurrent_per_host: usize,
    /// Maximum crawl depth allowed (0 = seeds only). Default: `4`.
    pub max_depth: u16,
    /// Hard cap on pending queue entries to bound memory/disk. Default: `500_000`.
    pub max_pending: usize,
    /// Maximum retry attempts for transient 5xx/429/network errors. Default: `2`.
    pub max_retries: u8,
}

impl Default for FrontierConfig {
    fn default() -> Self {
        Self {
            default_crawl_delay: Duration::from_millis(1000),
            max_concurrent_per_host: 1,
            max_depth: 4,
            max_pending: 500_000,
            max_retries: 2,
        }
    }
}

/// Serializable crawl job stored in `redb` and scheduled by [`CrawlFrontier`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrawlTask {
    pub url: String,
    pub host: String,
    pub url_hash: u64,
    pub depth: u16,
    /// Lower numerical priority is crawled first (`0` = top seed / high authority).
    pub priority: u8,
    pub discovered_at_unix: u64,
    pub retries: u8,
}

impl CrawlTask {
    pub fn new(
        url: impl Into<String>,
        host: impl Into<String>,
        url_hash: u64,
        depth: u16,
        priority: u8,
    ) -> Self {
        Self {
            url: url.into(),
            host: host.into(),
            url_hash,
            depth,
            priority,
            discovered_at_unix: now_unix(),
            retries: 0,
        }
    }
}

/// Persisted per-host politeness & authority metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HostMeta {
    crawl_delay_ms: Option<u64>,
    pages_crawled: u64,
    last_fetch_unix: u64,
}

/// An active lease returned by [`CrawlFrontier::pop_ready`].
/// Call [`CrawlFrontier::complete`] or [`CrawlFrontier::requeue_with_backoff`] when done.
#[derive(Debug, Clone)]
pub struct LeasedTask {
    pub seq_id: u64,
    pub task: CrawlTask,
}

/// Result of attempting to pop the next polite task from [`CrawlFrontier`].
#[derive(Debug)]
pub enum PopOutcome {
    /// A task is ready for immediate crawling.
    Ready(LeasedTask),
    /// Tasks exist in the frontier, but all queued hosts are cooling down or at concurrency cap.
    Wait(Duration),
    /// No tasks are pending, but other workers still have tasks in flight that may discover links.
    WaitingForInFlight,
    /// Frontier is completely empty (zero pending, zero in flight).
    Empty,
}

/// Summary of a batch enqueue operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnqueueBatchResult {
    pub enqueued: usize,
    pub deduplicated: usize,
    pub skipped_limits: usize,
}

#[derive(Debug, Clone)]
struct QueuedEntry {
    seq_id: u64,
    task: CrawlTask,
}

impl PartialEq for QueuedEntry {
    fn eq(&self, other: &Self) -> bool {
        self.seq_id == other.seq_id
    }
}
impl Eq for QueuedEntry {}

impl Ord for QueuedEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap, so reverse comparisons so lower priority / depth / seq_id come first.
        other
            .task
            .priority
            .cmp(&self.task.priority)
            .then_with(|| other.task.depth.cmp(&self.task.depth))
            .then_with(|| other.seq_id.cmp(&self.seq_id))
    }
}

impl PartialOrd for QueuedEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct HostQueue {
    tasks: BinaryHeap<QueuedEntry>,
    in_flight: usize,
    next_allowed_at: Instant,
    crawl_delay: Duration,
    last_dispatched_tick: u64,
}

impl HostQueue {
    fn new(default_delay: Duration) -> Self {
        Self {
            tasks: BinaryHeap::new(),
            in_flight: 0,
            next_allowed_at: Instant::now(),
            crawl_delay: default_delay,
            last_dispatched_tick: 0,
        }
    }
}

struct FrontierState {
    hosts: AHashMap<String, HostQueue>,
    domains_seen: AHashSet<String>,
    total_pending: usize,
    total_in_flight: usize,
    next_seq_id: u64,
    dispatch_tick: u64,
}

/// Persistent polite URL frontier backed by `redb`.
pub struct CrawlFrontier {
    db: Database,
    config: FrontierConfig,
    state: Mutex<FrontierState>,
}

impl CrawlFrontier {
    /// Open or create an on-disk `redb`-backed frontier and recover any pending tasks
    /// left over from a previous run or crash.
    pub fn open(path: impl AsRef<Path>, config: FrontierConfig) -> KestrelResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let db = Database::create(path.as_ref())
            .map_err(|e| KestrelError::Storage(format!("failed to open frontier redb: {e}")))?;
        Self::from_database(db, config)
    }

    /// Create an in-memory `redb`-backed frontier (ideal for unit/integration tests).
    pub fn open_in_memory(config: FrontierConfig) -> KestrelResult<Self> {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|e| KestrelError::Storage(format!("failed to create in-memory redb: {e}")))?;
        Self::from_database(db, config)
    }

    fn from_database(db: Database, config: FrontierConfig) -> KestrelResult<Self> {
        // Ensure tables exist.
        {
            let write_txn = db.begin_write().map_err(storage_err)?;
            {
                let _ = write_txn.open_table(SEEN_URLS).map_err(storage_err)?;
                let _ = write_txn.open_table(PENDING_QUEUE).map_err(storage_err)?;
                let _ = write_txn.open_table(HOST_META).map_err(storage_err)?;
            }
            write_txn.commit().map_err(storage_err)?;
        }

        // Crash recovery: load persisted host policies and all uncompleted pending tasks.
        let mut hosts: AHashMap<String, HostQueue> = AHashMap::new();
        let mut domains_seen: AHashSet<String> = AHashSet::new();
        let mut total_pending = 0usize;
        let mut max_seq_id = 0u64;

        let read_txn = db.begin_read().map_err(storage_err)?;

        {
            let host_table = read_txn.open_table(HOST_META).map_err(storage_err)?;
            for entry in host_table.iter().map_err(storage_err)? {
                let (k, v) = entry.map_err(storage_err)?;
                let host = k.value().to_string();
                if let Ok(meta) = postcard::from_bytes::<HostMeta>(v.value()) {
                    let delay = meta
                        .crawl_delay_ms
                        .map(Duration::from_millis)
                        .unwrap_or(config.default_crawl_delay)
                        .max(config.default_crawl_delay);
                    hosts.insert(host.clone(), HostQueue::new(delay));
                    domains_seen.insert(host);
                }
            }
        }

        {
            let pending_table = read_txn.open_table(PENDING_QUEUE).map_err(storage_err)?;
            for entry in pending_table.iter().map_err(storage_err)? {
                let (k, v) = entry.map_err(storage_err)?;
                let seq_id = k.value();
                max_seq_id = max_seq_id.max(seq_id);
                if let Ok(task) = postcard::from_bytes::<CrawlTask>(v.value()) {
                    let host = task.host.clone();
                    domains_seen.insert(host.clone());
                    let hq = hosts
                        .entry(host)
                        .or_insert_with(|| HostQueue::new(config.default_crawl_delay));
                    hq.tasks.push(QueuedEntry { seq_id, task });
                    total_pending += 1;
                }
            }
        }

        Ok(Self {
            db,
            config,
            state: Mutex::new(FrontierState {
                hosts,
                domains_seen,
                total_pending,
                total_in_flight: 0,
                next_seq_id: max_seq_id.saturating_add(1),
                dispatch_tick: 0,
            }),
        })
    }

    pub fn config(&self) -> &FrontierConfig {
        &self.config
    }

    /// Enqueue a single normalized task. Returns `Ok(true)` if newly queued,
    /// `Ok(false)` if deduplicated or skipped due to depth/queue limits.
    pub fn enqueue(&self, task: CrawlTask) -> KestrelResult<bool> {
        let res = self.enqueue_batch(vec![task])?;
        Ok(res.enqueued == 1)
    }

    /// Enqueue a batch of tasks atomically in a single `redb` ACID write transaction.
    pub fn enqueue_batch(&self, tasks: Vec<CrawlTask>) -> KestrelResult<EnqueueBatchResult> {
        if tasks.is_empty() {
            return Ok(EnqueueBatchResult::default());
        }

        let mut state = self.state.lock();
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        let mut result = EnqueueBatchResult::default();
        let mut accepted: Vec<QueuedEntry> = Vec::new();

        {
            let mut seen_table = write_txn.open_table(SEEN_URLS).map_err(storage_err)?;
            let mut pending_table = write_txn.open_table(PENDING_QUEUE).map_err(storage_err)?;

            for task in tasks {
                if task.depth > self.config.max_depth
                    || state.total_pending + accepted.len() >= self.config.max_pending
                {
                    result.skipped_limits += 1;
                    continue;
                }

                // Check `xxh3_64` seen-URL table for deduplication.
                if seen_table
                    .get(task.url_hash)
                    .map_err(storage_err)?
                    .is_some()
                {
                    result.deduplicated += 1;
                    continue;
                }

                let seq_id = state.next_seq_id;
                state.next_seq_id = state.next_seq_id.saturating_add(1);

                let encoded = postcard::to_stdvec(&task)
                    .map_err(|e| KestrelError::Serialization(e.to_string()))?;

                seen_table
                    .insert(task.url_hash, task.discovered_at_unix)
                    .map_err(storage_err)?;
                pending_table
                    .insert(seq_id, encoded.as_slice())
                    .map_err(storage_err)?;

                accepted.push(QueuedEntry { seq_id, task });
                result.enqueued += 1;
            }
        }

        write_txn.commit().map_err(storage_err)?;

        for entry in accepted {
            let host = entry.task.host.clone();
            state.domains_seen.insert(host.clone());
            let hq = state
                .hosts
                .entry(host)
                .or_insert_with(|| HostQueue::new(self.config.default_crawl_delay));
            hq.tasks.push(entry);
            state.total_pending += 1;
        }

        Ok(result)
    }

    /// Update a host's effective crawl delay (e.g., from `robots.txt` `Crawl-delay`),
    /// enforcing at least `config.default_crawl_delay` and persisting to `redb`.
    pub fn set_host_crawl_delay(&self, host: &str, delay: Duration) -> KestrelResult<()> {
        let effective = delay.max(self.config.default_crawl_delay);
        let effective_ms = effective.as_millis().min(u64::MAX as u128) as u64;

        {
            let mut state = self.state.lock();
            let hq = state
                .hosts
                .entry(host.to_string())
                .or_insert_with(|| HostQueue::new(effective));
            hq.crawl_delay = effective;
        }

        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut host_table = write_txn.open_table(HOST_META).map_err(storage_err)?;
            let mut meta = host_table
                .get(host)
                .map_err(storage_err)?
                .and_then(|v| postcard::from_bytes::<HostMeta>(v.value()).ok())
                .unwrap_or_default();
            meta.crawl_delay_ms = Some(effective_ms);
            let encoded = postcard::to_stdvec(&meta)
                .map_err(|e| KestrelError::Serialization(e.to_string()))?;
            host_table
                .insert(host, encoded.as_slice())
                .map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }

    /// Pop the highest-priority task whose host respects politeness delay and concurrency caps.
    pub fn pop_ready(&self) -> PopOutcome {
        let mut state = self.state.lock();
        if state.total_pending == 0 {
            return if state.total_in_flight > 0 {
                PopOutcome::WaitingForInFlight
            } else {
                PopOutcome::Empty
            };
        }

        let now = Instant::now();
        let max_per_host = self.config.max_concurrent_per_host.max(1);

        let mut best_host: Option<String> = None;
        let mut best_key: Option<(u8, u16, u64)> = None; // (priority, depth, last_dispatched_tick)
        let mut earliest_wait: Option<Duration> = None;

        for (host, hq) in &state.hosts {
            let Some(top) = hq.tasks.peek() else {
                continue;
            };
            if hq.in_flight >= max_per_host {
                // Another worker is currently fetching this host; poll shortly.
                let hint = hq.crawl_delay.min(Duration::from_millis(50));
                earliest_wait = Some(earliest_wait.map_or(hint, |e| e.min(hint)));
                continue;
            }
            if hq.next_allowed_at > now {
                let wait = hq.next_allowed_at.saturating_duration_since(now);
                earliest_wait = Some(earliest_wait.map_or(wait, |e| e.min(wait)));
                continue;
            }

            let candidate_key = (top.task.priority, top.task.depth, hq.last_dispatched_tick);
            if best_key.is_none_or(|bk| candidate_key < bk) {
                best_key = Some(candidate_key);
                best_host = Some(host.clone());
            }
        }

        if let Some(host) = best_host {
            state.dispatch_tick = state.dispatch_tick.saturating_add(1);
            let tick = state.dispatch_tick;
            let hq = state.hosts.get_mut(&host).expect("selected host exists");
            let entry = hq.tasks.pop().expect("selected host has task");
            hq.in_flight += 1;
            hq.last_dispatched_tick = tick;
            hq.next_allowed_at = now + hq.crawl_delay;
            state.total_pending = state.total_pending.saturating_sub(1);
            state.total_in_flight += 1;

            PopOutcome::Ready(LeasedTask {
                seq_id: entry.seq_id,
                task: entry.task,
            })
        } else {
            let wait = earliest_wait.unwrap_or(Duration::from_millis(25));
            PopOutcome::Wait(wait.max(Duration::from_millis(5)))
        }
    }

    /// Mark a leased task as finished, removing it from `PENDING_QUEUE` in `redb`
    /// and updating per-host politeness cooldowns.
    pub fn complete(&self, lease: LeasedTask) -> KestrelResult<()> {
        {
            let mut state = self.state.lock();
            state.total_in_flight = state.total_in_flight.saturating_sub(1);
            if let Some(hq) = state.hosts.get_mut(&lease.task.host) {
                hq.in_flight = hq.in_flight.saturating_sub(1);
                let after_cooldown = Instant::now() + hq.crawl_delay;
                if after_cooldown > hq.next_allowed_at {
                    hq.next_allowed_at = after_cooldown;
                }
            }
        }

        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut pending_table = write_txn.open_table(PENDING_QUEUE).map_err(storage_err)?;
            pending_table.remove(lease.seq_id).map_err(storage_err)?;

            let mut host_table = write_txn.open_table(HOST_META).map_err(storage_err)?;
            let mut meta = host_table
                .get(lease.task.host.as_str())
                .map_err(storage_err)?
                .and_then(|v| postcard::from_bytes::<HostMeta>(v.value()).ok())
                .unwrap_or_default();
            meta.pages_crawled = meta.pages_crawled.saturating_add(1);
            meta.last_fetch_unix = now_unix();
            let encoded = postcard::to_stdvec(&meta)
                .map_err(|e| KestrelError::Serialization(e.to_string()))?;
            host_table
                .insert(lease.task.host.as_str(), encoded.as_slice())
                .map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }

    /// Re-queue a transiently failed task with exponential backoff if under `max_retries`.
    /// Returns `Ok(true)` if re-queued, `Ok(false)` if retries are exhausted (and removed).
    pub fn requeue_with_backoff(&self, mut lease: LeasedTask, backoff: Duration) -> KestrelResult<bool> {
        if lease.task.retries >= self.config.max_retries {
            self.complete(lease)?;
            return Ok(false);
        }

        lease.task.retries = lease.task.retries.saturating_add(1);

        // Update persisted task retries in `PENDING_QUEUE`.
        let encoded = postcard::to_stdvec(&lease.task)
            .map_err(|e| KestrelError::Serialization(e.to_string()))?;
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut pending_table = write_txn.open_table(PENDING_QUEUE).map_err(storage_err)?;
            pending_table
                .insert(lease.seq_id, encoded.as_slice())
                .map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;

        {
            let mut state = self.state.lock();
            state.total_in_flight = state.total_in_flight.saturating_sub(1);
            let host = lease.task.host.clone();
            let hq = state
                .hosts
                .entry(host)
                .or_insert_with(|| HostQueue::new(self.config.default_crawl_delay));
            hq.in_flight = hq.in_flight.saturating_sub(1);
            let next_at = Instant::now() + backoff.max(hq.crawl_delay);
            if next_at > hq.next_allowed_at {
                hq.next_allowed_at = next_at;
            }
            hq.tasks.push(QueuedEntry {
                seq_id: lease.seq_id,
                task: lease.task,
            });
            state.total_pending += 1;
        }

        Ok(true)
    }

    /// Check whether a URL hash has already been seen.
    pub fn is_seen(&self, url_hash: u64) -> KestrelResult<bool> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let seen_table = read_txn.open_table(SEEN_URLS).map_err(storage_err)?;
        Ok(seen_table.get(url_hash).map_err(storage_err)?.is_some())
    }

    /// Total unique URLs recorded in the persistent `SEEN_URLS` table.
    pub fn seen_count(&self) -> KestrelResult<u64> {
        let read_txn = self.db.begin_read().map_err(storage_err)?;
        let seen_table = read_txn.open_table(SEEN_URLS).map_err(storage_err)?;
        seen_table.len().map_err(storage_err)
    }

    /// Current number of pending queued URLs.
    pub fn pending_count(&self) -> usize {
        self.state.lock().total_pending
    }

    /// Current number of leased in-flight URLs.
    pub fn in_flight_count(&self) -> usize {
        self.state.lock().total_in_flight
    }

    /// Distinct hosts registered in the frontier.
    pub fn domains_count(&self) -> usize {
        self.state.lock().domains_seen.len()
    }
}

fn storage_err<E: std::fmt::Display>(err: E) -> KestrelError {
    KestrelError::Storage(err.to_string())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use xxhash_rust::xxh3::xxh3_64;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        std::env::temp_dir().join(format!(
            "kestrel_frontier_test_{}_{}_{}.redb",
            std::process::id(),
            label,
            id
        ))
    }

    #[test]
    fn deduplicates_prioritizes_and_enforces_host_politeness() {
        let cfg = FrontierConfig {
            default_crawl_delay: Duration::from_millis(40),
            max_concurrent_per_host: 1,
            max_depth: 3,
            ..Default::default()
        };
        let frontier = CrawlFrontier::open_in_memory(cfg).unwrap();

        let t1 = CrawlTask::new("https://a.example/low", "a.example", xxh3_64(b"a_low"), 2, 2);
        let t2 = CrawlTask::new("https://a.example/seed", "a.example", xxh3_64(b"a_seed"), 0, 0);
        let t3 = CrawlTask::new("https://b.example/seed", "b.example", xxh3_64(b"b_seed"), 0, 0);
        let dup = CrawlTask::new("https://a.example/seed", "a.example", xxh3_64(b"a_seed"), 0, 0);

        let batch = frontier.enqueue_batch(vec![t1, t2, t3, dup]).unwrap();
        assert_eq!(batch.enqueued, 3);
        assert_eq!(batch.deduplicated, 1);
        assert_eq!(frontier.pending_count(), 3);
        assert_eq!(frontier.seen_count().unwrap(), 3);

        // First two pops should yield the two priority-0 seeds from two different hosts immediately!
        let lease1 = match frontier.pop_ready() {
            PopOutcome::Ready(l) => l,
            other => panic!("expected Ready, got {other:?}"),
        };
        assert_eq!(lease1.task.priority, 0);

        let lease2 = match frontier.pop_ready() {
            PopOutcome::Ready(l) => l,
            other => panic!("expected Ready for second host, got {other:?}"),
        };
        assert_eq!(lease2.task.priority, 0);
        assert_ne!(lease1.task.host, lease2.task.host);

        // Third task belongs to `a.example`, which currently has `in_flight == 1` -> must Wait!
        assert!(matches!(frontier.pop_ready(), PopOutcome::Wait(_)));

        frontier.complete(lease1).unwrap();
        frontier.complete(lease2).unwrap();

        // Still cooling down on `a.example` for 40ms -> Wait, then Ready after sleep!
        assert!(matches!(frontier.pop_ready(), PopOutcome::Wait(_)));
        std::thread::sleep(Duration::from_millis(50));

        let lease3 = match frontier.pop_ready() {
            PopOutcome::Ready(l) => l,
            other => panic!("expected Ready after politeness cooldown, got {other:?}"),
        };
        assert_eq!(lease3.task.url, "https://a.example/low");
        frontier.complete(lease3).unwrap();
        assert!(matches!(frontier.pop_ready(), PopOutcome::Empty));
    }

    #[test]
    fn crash_resumes_uncompleted_tasks_and_preserves_seen_dedup_on_disk() {
        let db_path = temp_db_path("crash_resume");
        let _ = std::fs::remove_file(&db_path);

        let cfg = FrontierConfig {
            default_crawl_delay: Duration::from_millis(1),
            ..Default::default()
        };

        {
            let frontier = CrawlFrontier::open(&db_path, cfg.clone()).unwrap();
            frontier
                .enqueue_batch(vec![
                    CrawlTask::new("https://site.test/1", "site.test", xxh3_64(b"1"), 0, 0),
                    CrawlTask::new("https://site.test/2", "site.test", xxh3_64(b"2"), 1, 1),
                ])
                .unwrap();

            // Simulate completing `/1` and crashing while `/2` is still pending (or leased!).
            let lease1 = match frontier.pop_ready() {
                PopOutcome::Ready(l) => l,
                other => panic!("expected Ready, got {other:?}"),
            };
            assert_eq!(lease1.task.url, "https://site.test/1");
            frontier.complete(lease1).unwrap();
            // Drop frontier without completing `/2` (simulates abrupt crash).
        }

        // Re-open from disk: `/2` must still be queued, and `/1` must still be deduplicated!
        {
            let resumed = CrawlFrontier::open(&db_path, cfg).unwrap();
            assert_eq!(resumed.pending_count(), 1);
            assert_eq!(resumed.seen_count().unwrap(), 2);

            // Re-enqueueing `/1` must be deduplicated!
            let added_again = resumed
                .enqueue(CrawlTask::new(
                    "https://site.test/1",
                    "site.test",
                    xxh3_64(b"1"),
                    0,
                    0,
                ))
                .unwrap();
            assert!(!added_again);

            let lease2 = match resumed.pop_ready() {
                PopOutcome::Ready(l) => l,
                other => panic!("expected recovered /2, got {other:?}"),
            };
            assert_eq!(lease2.task.url, "https://site.test/2");
            resumed.complete(lease2).unwrap();
            assert!(matches!(resumed.pop_ready(), PopOutcome::Empty));
        }

        let _ = std::fs::remove_file(&db_path);
    }
}
