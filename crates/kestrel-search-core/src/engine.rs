//! Horizontally sharded Tantivy + `redb` global search engine (`ShardedSearchEngine`).
//!
//! Architecture:
//! - Deterministic document partitioning across `N` independent Tantivy shards via
//!   `xxh3_64(canonical_url) % shard_count` (scalable from 1–8 shards locally to 64–1024 across nodes).
//! - BM25F-style multi-field boosted `DisjunctionMaxQuery` over `title`, `url_tokens`, `anchor_text`,
//!   `h1`, `meta_description`, and `body`, plus `PhraseQuery` exact phrase and proximity boosts.
//! - Lock-free parallel scatter-gather across shards via `std::thread::scope`.
//! - Global re-ranking combining BM25F, anti-spam static quality (`[0.1, 1.5]`), precomputed
//!   PageRank/HostRank authority (`1 + alpha * ln(1 + pr * 1000)`), freshness decay, and language boost.
//! - Atomic `redb` persistence for metadata, exact/SimHash deduplication, domain counts, and link graph.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ahash::AHashMap;
use kestrel_types::{
    CrawledDocument, IndexStats, KestrelError, KestrelResult, SearchBackend, SearchHit,
    SearchQuery, SearchResponse,
};
use parking_lot::{Mutex, RwLock};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use tantivy::collector::{Count, TopDocs};
use tantivy::directory::MmapDirectory;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TantivyDocument, TextFieldIndexing, TextOptions, Value, FAST,
    INDEXED, STORED, STRING,
};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term};
use xxhash_rust::xxh3::xxh3_64;

use crate::analyzer::{
    normalize_lang_tag, KestrelTokenizer, KESTREL_TOKENIZER_NAME,
};
use crate::graph::{
    extract_domain, hash_canonical_url, hash_domain, strip_fragment, AnchorInput, PageRankStats,
    WebGraph, DEFAULT_PAGERANK_DAMPING,
};
use crate::quality::{freshness_boost, lang_boost, QualityScorer};
use crate::query::{AutocompleteIndex, ParsedQuery, SnippetGenerator, SpellChecker};
use crate::simhash::{SimHash, SimHashIndex, DEFAULT_MAX_HAMMING_DISTANCE};

/// Minimum Tantivy heap budget per single-thread shard writer (15 MiB).
const MIN_SHARD_WRITER_HEAP: usize = 15_000_000;
/// Maximum allowed shard count per engine instance.
pub const MAX_SHARD_COUNT: u32 = 1024;
/// Default PageRank blend weight `alpha` in `(1.0 + alpha * log1p(pr * 1000.0))`.
pub const DEFAULT_PAGERANK_ALPHA: f32 = 0.25;

// BM25F field boosts
const BOOST_TITLE: f32 = 4.5;
const BOOST_URL_TOKENS: f32 = 3.5;
const BOOST_ANCHOR_TEXT: f32 = 3.0;
const BOOST_H1: f32 = 2.5;
const BOOST_META_DESC: f32 = 1.8;
const BOOST_BODY: f32 = 1.0;

// `redb` metadata tables
const DOC_META_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("doc_meta");
const CONTENT_HASH_OWNER_TABLE: TableDefinition<u64, u64> =
    TableDefinition::new("content_hash_owner");
const DOMAIN_COUNTS_TABLE: TableDefinition<&str, u64> = TableDefinition::new("domain_counts");
const ENGINE_META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("engine_meta");

const META_TOTAL_DOCS_KEY: &str = "total_docs";
const META_LAST_COMMIT_KEY: &str = "last_commit_unix";
const META_SHARD_COUNT_KEY: &str = "shard_count";

/// Configuration options for [`ShardedSearchEngine`].
#[derive(Debug, Clone)]
pub struct SearchEngineConfig {
    /// Storage directory for Tantivy shards and `meta.redb`. `None` creates an in-memory engine.
    pub data_dir: Option<PathBuf>,
    /// Number of horizontal Tantivy shards (`1..=1024`, default `4`).
    pub shard_count: u32,
    /// Per-shard `IndexWriter` heap budget in bytes (clamped to `>= 15_000_000`).
    pub writer_heap_bytes_per_shard: usize,
    /// Enables exact (`xxh3_64`) and near-duplicate (64-bit SimHash) deduplication on ingest.
    pub dedup_enabled: bool,
    /// Maximum 64-bit SimHash Hamming distance considered a near-duplicate (default `3`).
    pub simhash_max_hamming: u32,
    /// Damping factor for PageRank and HostRank (`0.85` default).
    pub pagerank_damping: f64,
    /// Blending coefficient `alpha` for `(1.0 + alpha * log1p(pagerank * 1000.0))`.
    pub pagerank_alpha: f32,
    /// Maximum UTF-8 bytes of `body_text` retained in Tantivy's LZ4 docstore for snippet generation.
    pub max_stored_body_bytes: usize,
}

impl Default for SearchEngineConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            shard_count: 4,
            writer_heap_bytes_per_shard: MIN_SHARD_WRITER_HEAP,
            dedup_enabled: true,
            simhash_max_hamming: DEFAULT_MAX_HAMMING_DISTANCE,
            pagerank_damping: DEFAULT_PAGERANK_DAMPING,
            pagerank_alpha: DEFAULT_PAGERANK_ALPHA,
            max_stored_body_bytes: 16_384,
        }
    }
}

impl SearchEngineConfig {
    /// Creates a disk-backed configuration at `data_dir` with `shard_count` shards.
    pub fn on_disk(data_dir: impl Into<PathBuf>, shard_count: u32) -> Self {
        Self {
            data_dir: Some(data_dir.into()),
            shard_count: shard_count.clamp(1, MAX_SHARD_COUNT),
            ..Self::default()
        }
    }

    /// Creates an in-memory configuration with `shard_count` shards.
    pub fn in_memory(shard_count: u32) -> Self {
        Self {
            data_dir: None,
            shard_count: shard_count.clamp(1, MAX_SHARD_COUNT),
            ..Self::default()
        }
    }
}

/// Outcome of indexing a single [`CrawledDocument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    /// New document inserted into shard.
    Inserted,
    /// Existing URL's content changed and was updated in place.
    Updated,
    /// Existing URL had identical `content_hash`; skipped cleanly.
    Unchanged,
    /// Different URL had identical `content_hash`; rejected as exact duplicate.
    ExactDuplicate { existing_url_hash: u64 },
    /// Different URL had a 64-bit SimHash within `<= max_hamming`; rejected as near-duplicate.
    NearDuplicate {
        existing_url_hash: u64,
        hamming_distance: u32,
    },
}

/// Detailed result of ingesting a document into [`ShardedSearchEngine`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IngestResult {
    pub outcome: IngestOutcome,
    pub shard_id: u32,
    pub url_hash: u64,
    pub simhash: u64,
    pub quality_score: f32,
}

/// Aggregated statistics for a batch ingestion call (`index_batch`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchIngestSummary {
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub exact_duplicates: u64,
    pub near_duplicates: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDocMeta {
    url: String,
    domain: String,
    title: String,
    lang: String,
    content_hash: u64,
    simhash: u64,
    quality_score: f32,
    fetched_at_unix: u64,
    shard_id: u32,
}

#[derive(Debug, Clone, Copy)]
struct ShardFields {
    title: Field,
    url_tokens: Field,
    h1: Field,
    anchor_text: Field,
    meta_description: Field,
    body: Field,
    url: Field,
    url_hash: Field,
    domain: Field,
    domain_suffixes: Field,
    lang: Field,
    fetched_at: Field,
    quality_score: Field,
    raw_title: Field,
    raw_body: Field,
}

fn build_shard_schema() -> (Schema, ShardFields) {
    let mut sb = Schema::builder();

    let kestrel_indexed = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(KESTREL_TOKENIZER_NAME)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let kestrel_indexed_stored = kestrel_indexed.clone().set_stored();

    let title = sb.add_text_field("title", kestrel_indexed.clone());
    let url_tokens = sb.add_text_field("url_tokens", kestrel_indexed.clone());
    let h1 = sb.add_text_field("h1", kestrel_indexed.clone());
    let anchor_text = sb.add_text_field("anchor_text", kestrel_indexed.clone());
    let meta_description = sb.add_text_field("meta_description", kestrel_indexed_stored);
    let body = sb.add_text_field("body", kestrel_indexed);

    let url = sb.add_text_field("url", STRING | STORED);
    let url_hash = sb.add_u64_field("url_hash", INDEXED | FAST | STORED);
    let domain = sb.add_text_field("domain", STRING | FAST | STORED);
    let domain_suffixes = sb.add_text_field("domain_suffixes", STRING);
    let lang = sb.add_text_field("lang", STRING | FAST | STORED);
    let fetched_at = sb.add_u64_field("fetched_at", FAST | STORED);
    let quality_score = sb.add_f64_field("quality_score", FAST | STORED);
    let raw_title = sb.add_text_field("raw_title", STORED);
    let raw_body = sb.add_text_field("raw_body", STORED);

    let schema = sb.build();
    let fields = ShardFields {
        title,
        url_tokens,
        h1,
        anchor_text,
        meta_description,
        body,
        url,
        url_hash,
        domain,
        domain_suffixes,
        lang,
        fetched_at,
        quality_score,
        raw_title,
        raw_body,
    };
    (schema, fields)
}

struct SearchShard {
    _id: u32,
    _index: Index,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    dirty: AtomicBool,
}

struct PreparedDoc {
    canonical_url: String,
    url_hash: u64,
    domain: String,
    lang: String,
    content_hash: u64,
    simhash: u64,
    quality_score: f32,
    shard_id: u32,
    title_tok: tantivy::tokenizer::PreTokenizedString,
    url_tok: tantivy::tokenizer::PreTokenizedString,
    h1_tok: tantivy::tokenizer::PreTokenizedString,
    meta_tok: tantivy::tokenizer::PreTokenizedString,
    body_tok: tantivy::tokenizer::PreTokenizedString,
    raw_title: String,
    raw_meta: String,
    raw_body: String,
    fetched_at_unix: u64,
    outgoing_links: Vec<String>,
    anchors: Vec<AnchorInput>,
}

struct RawCandidate {
    url: String,
    url_hash: u64,
    domain: String,
    lang: String,
    fetched_at_unix: u64,
    quality_score: f32,
    bm25_score: f32,
    raw_title: String,
    raw_meta: String,
    raw_body: String,
}

/// Independent horizontally sharded Rust search engine core implementing [`SearchBackend`].
pub struct ShardedSearchEngine {
    config: SearchEngineConfig,
    fields: ShardFields,
    shards: Vec<SearchShard>,
    db: Arc<Database>,
    graph: WebGraph,
    spell_checker: RwLock<SpellChecker>,
    autocomplete: RwLock<AutocompleteIndex>,
    total_docs: AtomicU64,
    unique_domains: AtomicU64,
    last_commit_unix: AtomicU64,
}

impl ShardedSearchEngine {
    /// Opens (or initializes) a persistent disk-backed sharded search engine at `data_dir`.
    pub fn open(data_dir: impl AsRef<Path>, shard_count: u32) -> KestrelResult<Self> {
        Self::open_with_config(SearchEngineConfig::on_disk(
            data_dir.as_ref().to_path_buf(),
            shard_count,
        ))
    }

    /// Creates a purely in-memory sharded search engine (ideal for tests and ephemeral nodes).
    pub fn in_memory(shard_count: u32) -> KestrelResult<Self> {
        Self::open_with_config(SearchEngineConfig::in_memory(shard_count))
    }

    /// Opens or creates a sharded search engine using explicit [`SearchEngineConfig`].
    pub fn open_with_config(mut config: SearchEngineConfig) -> KestrelResult<Self> {
        config.shard_count = config.shard_count.clamp(1, MAX_SHARD_COUNT);
        config.writer_heap_bytes_per_shard = config
            .writer_heap_bytes_per_shard
            .max(MIN_SHARD_WRITER_HEAP);

        let (schema, fields) = build_shard_schema();

        // Initialize or open redb metadata & link graph database
        let db = if let Some(ref dir) = config.data_dir {
            std::fs::create_dir_all(dir)?;
            let meta_path = dir.join("meta.redb");
            let db = if meta_path.exists() {
                Database::open(&meta_path).map_err(storage_err)?
            } else {
                Database::create(&meta_path).map_err(storage_err)?
            };
            Arc::new(db)
        } else {
            let db = Database::builder()
                .create_with_backend(redb::backends::InMemoryBackend::new())
                .map_err(storage_err)?;
            Arc::new(db)
        };

        // Ensure all redb tables exist and validate persisted shard_count on disk reopen
        {
            let write_txn = db.begin_write().map_err(storage_err)?;
            write_txn.open_table(DOC_META_TABLE).map_err(storage_err)?;
            write_txn
                .open_table(CONTENT_HASH_OWNER_TABLE)
                .map_err(storage_err)?;
            write_txn
                .open_table(DOMAIN_COUNTS_TABLE)
                .map_err(storage_err)?;
            {
                let mut meta = write_txn
                    .open_table(ENGINE_META_TABLE)
                    .map_err(storage_err)?;
                let persisted_opt = meta
                    .get(META_SHARD_COUNT_KEY)
                    .map_err(storage_err)?
                    .map(|g| g.value() as u32);
                if let Some(persisted) = persisted_opt {
                    if persisted > 0 && persisted != config.shard_count {
                        config.shard_count = persisted;
                    }
                } else {
                    meta.insert(META_SHARD_COUNT_KEY, config.shard_count as u64)
                        .map_err(storage_err)?;
                }
            }
            SimHashIndex::ensure_tables(&write_txn)?;
            WebGraph::ensure_tables(&write_txn)?;
            write_txn.commit().map_err(storage_err)?;
        }

        let graph = WebGraph::new(Arc::clone(&db), config.pagerank_damping)?;

        // Open/create N independent Tantivy shards
        let mut shards = Vec::with_capacity(config.shard_count as usize);
        for shard_id in 0..config.shard_count {
            let index = if let Some(ref dir) = config.data_dir {
                let shard_dir = dir.join("shards").join(format!("shard_{shard_id}"));
                std::fs::create_dir_all(&shard_dir)?;
                let mmap_dir = MmapDirectory::open(&shard_dir).map_err(index_err)?;
                Index::open_or_create(mmap_dir, schema.clone()).map_err(index_err)?
            } else {
                Index::create_in_ram(schema.clone())
            };

            index
                .tokenizers()
                .register(KESTREL_TOKENIZER_NAME, KestrelTokenizer::default());

            let writer = index
                .writer_with_num_threads(1, config.writer_heap_bytes_per_shard)
                .map_err(index_err)?;
            let reader = index
                .reader_builder()
                .reload_policy(ReloadPolicy::Manual)
                .try_into()
                .map_err(index_err)?;

            shards.push(SearchShard {
                _id: shard_id,
                _index: index,
                reader,
                writer: Mutex::new(writer),
                dirty: AtomicBool::new(false),
            });
        }

        // Hydrate counters, autocomplete, and spellcheck dictionary from persisted redb metadata
        let mut spell = SpellChecker::new(2);
        let mut autocomplete = AutocompleteIndex::new();
        let mut total_docs = 0u64;
        let mut unique_domains = 0u64;
        let mut last_commit_unix = 0u64;

        {
            let read_txn = db.begin_read().map_err(storage_err)?;
            if let Ok(meta_table) = read_txn.open_table(ENGINE_META_TABLE) {
                if let Some(v) = meta_table.get(META_TOTAL_DOCS_KEY).map_err(storage_err)? {
                    total_docs = v.value();
                }
                if let Some(v) = meta_table
                    .get(META_LAST_COMMIT_KEY)
                    .map_err(storage_err)?
                {
                    last_commit_unix = v.value();
                }
            }
            if let Ok(dom_table) = read_txn.open_table(DOMAIN_COUNTS_TABLE) {
                for entry in dom_table.iter().map_err(storage_err)? {
                    let (_, count) = entry.map_err(storage_err)?;
                    if count.value() > 0 {
                        unique_domains += 1;
                    }
                }
            }
            if let Ok(doc_table) = read_txn.open_table(DOC_META_TABLE) {
                let mut counted = 0u64;
                for entry in doc_table.iter().map_err(storage_err)? {
                    let (_, val) = entry.map_err(storage_err)?;
                    counted += 1;
                    if let Ok(dm) = postcard::from_bytes::<StoredDocMeta>(val.value()) {
                        spell.index_text(&dm.title, 3);
                        autocomplete.index_document_title(&dm.title, dm.quality_score as f64);
                    }
                }
                if total_docs == 0 && counted > 0 {
                    total_docs = counted;
                }
            }
        }

        Ok(Self {
            config,
            fields,
            shards,
            db,
            graph,
            spell_checker: RwLock::new(spell),
            autocomplete: RwLock::new(autocomplete),
            total_docs: AtomicU64::new(total_docs),
            unique_domains: AtomicU64::new(unique_domains),
            last_commit_unix: AtomicU64::new(last_commit_unix),
        })
    }

    /// Deterministically maps a canonical URL to its owning shard index (`0..shard_count`).
    #[inline]
    pub fn shard_for_url(&self, canonical_url: &str) -> u32 {
        let h = hash_canonical_url(canonical_url);
        (h % (self.shards.len() as u64)) as u32
    }

    /// Returns the number of configured horizontal shards.
    #[inline]
    pub fn shard_count(&self) -> u32 {
        self.shards.len() as u32
    }

    /// Returns a reference to the underlying [`WebGraph`] for direct PageRank/HostRank inspection.
    #[inline]
    pub fn web_graph(&self) -> &WebGraph {
        &self.graph
    }

    /// Indexes a single [`CrawledDocument`]. Call [`Self::commit`] to make writes visible to search.
    pub fn index_document(&self, doc: &CrawledDocument) -> KestrelResult<IngestResult> {
        self.index_document_with_anchors(doc, &[])
    }

    /// Indexes a single [`CrawledDocument`] along with extracted `(target_url, anchor_text)` pairs.
    pub fn index_document_with_anchors(
        &self,
        doc: &CrawledDocument,
        anchors: &[AnchorInput],
    ) -> KestrelResult<IngestResult> {
        let prepared = self.prepare_document(doc, anchors);
        let results = self.ingest_prepared_batch(vec![prepared])?;
        Ok(results[0])
    }

    /// Indexes a batch of [`CrawledDocument`]s with parallel pre-tokenization and a single atomic
    /// `redb` metadata transaction for high throughput. Call [`Self::commit`] when ready to publish.
    pub fn index_batch(&self, docs: &[CrawledDocument]) -> KestrelResult<BatchIngestSummary> {
        if docs.is_empty() {
            return Ok(BatchIngestSummary::default());
        }

        // Parallelize SimHash + quality scoring + language-aware tokenization for large batches
        let prepared: Vec<PreparedDoc> = if docs.len() >= 64 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8);
            let chunk_size = docs.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let handles: Vec<_> = docs
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|d| self.prepare_document(d, &[]))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut all = Vec::with_capacity(docs.len());
                for h in handles {
                    if let Ok(mut part) = h.join() {
                        all.append(&mut part);
                    }
                }
                all
            })
        } else {
            docs.iter()
                .map(|d| self.prepare_document(d, &[]))
                .collect()
        };

        let results = self.ingest_prepared_batch(prepared)?;
        let mut summary = BatchIngestSummary::default();
        for r in results {
            match r.outcome {
                IngestOutcome::Inserted => summary.inserted += 1,
                IngestOutcome::Updated => summary.updated += 1,
                IngestOutcome::Unchanged => summary.unchanged += 1,
                IngestOutcome::ExactDuplicate { .. } => summary.exact_duplicates += 1,
                IngestOutcome::NearDuplicate { .. } => summary.near_duplicates += 1,
            }
        }
        Ok(summary)
    }

    /// Records incoming anchor texts for target URLs independently of document ingestion.
    pub fn add_anchors(&self, anchors: &[AnchorInput]) -> KestrelResult<()> {
        if anchors.is_empty() {
            return Ok(());
        }
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        WebGraph::record_anchors_in_txn(&write_txn, anchors)?;
        write_txn.commit().map_err(storage_err)?;
        Ok(())
    }

    /// Deletes a document by URL from its Tantivy shard and metadata/dedup stores.
    /// Call [`Self::commit`] to publish the deletion.
    pub fn delete_url(&self, url: &str) -> KestrelResult<bool> {
        let canonical = strip_fragment(url.trim());
        if canonical.is_empty() {
            return Ok(false);
        }
        let url_hash = hash_canonical_url(canonical);
        let shard_idx = (url_hash % (self.shards.len() as u64)) as usize;

        let removed_meta: Option<StoredDocMeta> = {
            let write_txn = self.db.begin_write().map_err(storage_err)?;
            let old_bytes = {
                let mut doc_table = write_txn.open_table(DOC_META_TABLE).map_err(storage_err)?;
                let removed = doc_table
                    .remove(url_hash)
                    .map_err(storage_err)?
                    .map(|g| g.value().to_vec());
                removed
            };
            let parsed = old_bytes
                .as_deref()
                .and_then(|b| postcard::from_bytes::<StoredDocMeta>(b).ok());

            if let Some(ref meta) = parsed {
                SimHashIndex::remove_url_in_txn(&write_txn, url_hash)?;
                {
                    let mut ch_table = write_txn
                        .open_table(CONTENT_HASH_OWNER_TABLE)
                        .map_err(storage_err)?;
                    let owns = ch_table
                        .get(meta.content_hash)
                        .map_err(storage_err)?
                        .map(|g| g.value() == url_hash)
                        .unwrap_or(false);
                    if owns {
                        ch_table.remove(meta.content_hash).map_err(storage_err)?;
                    }
                }
                {
                    let mut dom_table = write_txn
                        .open_table(DOMAIN_COUNTS_TABLE)
                        .map_err(storage_err)?;
                    let cur = dom_table
                        .get(meta.domain.as_str())
                        .map_err(storage_err)?
                        .map(|g| g.value())
                        .unwrap_or(0);
                    if cur <= 1 {
                        dom_table.remove(meta.domain.as_str()).map_err(storage_err)?;
                        self.unique_domains.fetch_sub(1, Ordering::Relaxed);
                    } else {
                        dom_table
                            .insert(meta.domain.as_str(), cur - 1)
                            .map_err(storage_err)?;
                    }
                }
                let new_total = self.total_docs.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
                {
                    let mut em = write_txn
                        .open_table(ENGINE_META_TABLE)
                        .map_err(storage_err)?;
                    em.insert(META_TOTAL_DOCS_KEY, new_total)
                        .map_err(storage_err)?;
                }
            }
            write_txn.commit().map_err(storage_err)?;
            parsed
        };

        if removed_meta.is_some() {
            let shard = &self.shards[shard_idx];
            let writer = shard.writer.lock();
            writer.delete_term(Term::from_field_text(self.fields.url, canonical));
            shard.dirty.store(true, Ordering::Release);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Commits all pending Tantivy shard writes in parallel and immediately reloads readers.
    pub fn commit(&self) -> KestrelResult<()> {
        let dirty_shards: Vec<&SearchShard> = self
            .shards
            .iter()
            .filter(|s| s.dirty.load(Ordering::Acquire))
            .collect();
        let dirty_count = dirty_shards.len();

        if !dirty_shards.is_empty() {
            let errors: Vec<KestrelError> = std::thread::scope(|scope| {
                let handles: Vec<_> = dirty_shards
                    .into_iter()
                    .map(|shard| {
                        scope.spawn(move || -> KestrelResult<()> {
                            {
                                let mut writer = shard.writer.lock();
                                writer.commit().map_err(index_err)?;
                            }
                            shard.dirty.store(false, Ordering::Release);
                            shard.reader.reload().map_err(index_err)?;
                            Ok(())
                        })
                    })
                    .collect();

                let mut errs = Vec::new();
                for h in handles {
                    match h.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => errs.push(e),
                        Err(_) => errs.push(KestrelError::SearchIndex(
                            "shard commit thread panicked".into(),
                        )),
                    }
                }
                errs
            });

            if let Some(first_err) = errors.into_iter().next() {
                return Err(first_err);
            }
        }

        let now = current_unix_secs();
        self.last_commit_unix.store(now, Ordering::Relaxed);
        let write_txn = self.db.begin_write().map_err(storage_err)?;
        {
            let mut em = write_txn
                .open_table(ENGINE_META_TABLE)
                .map_err(storage_err)?;
            em.insert(META_LAST_COMMIT_KEY, now).map_err(storage_err)?;
        }
        write_txn.commit().map_err(storage_err)?;
        tracing::debug!(
            dirty_shards = dirty_count,
            total_docs = self.total_docs.load(Ordering::Relaxed),
            "kestrel-search-core committed shards"
        );
        Ok(())
    }

    /// Recomputes URL-level PageRank and domain-level HostRank over the persisted link graph
    /// and immediately refreshes the live query re-ranking cache.
    pub fn recompute_pagerank(&self) -> KestrelResult<PageRankStats> {
        let (known_urls, known_domains) = {
            let read_txn = self.db.begin_read().map_err(storage_err)?;
            let mut urls = Vec::new();
            let mut domains = Vec::new();

            let doc_table = read_txn.open_table(DOC_META_TABLE).map_err(storage_err)?;
            for entry in doc_table.iter().map_err(storage_err)? {
                let (k, _) = entry.map_err(storage_err)?;
                urls.push(k.value());
            }

            let dom_table = read_txn
                .open_table(DOMAIN_COUNTS_TABLE)
                .map_err(storage_err)?;
            for entry in dom_table.iter().map_err(storage_err)? {
                let (dom, count) = entry.map_err(storage_err)?;
                if count.value() > 0 {
                    domains.push(hash_domain(dom.value()));
                }
            }
            (urls, domains)
        };

        let stats = self.graph.recompute(&known_urls, &known_domains)?;
        tracing::debug!(
            url_nodes = stats.url_nodes,
            domain_nodes = stats.domain_nodes,
            iterations = stats.iterations_run,
            l1_delta = stats.final_l1_delta,
            "kestrel-search-core recomputed PageRank/HostRank"
        );
        Ok(stats)
    }

    fn prepare_document(&self, doc: &CrawledDocument, anchors: &[AnchorInput]) -> PreparedDoc {
        let canonical_url =
            strip_fragment(doc.canonical_url.as_deref().unwrap_or(&doc.url).trim()).to_string();
        let url_hash = hash_canonical_url(&canonical_url);
        let domain = if !doc.domain.trim().is_empty() {
            doc.domain.trim().to_ascii_lowercase()
        } else {
            extract_domain(&canonical_url).unwrap_or_default()
        };
        let lang = normalize_lang_tag(&doc.lang);
        let lang_opt = (!lang.is_empty()).then_some(lang.as_str());

        let content_hash = if doc.content_hash != 0 {
            doc.content_hash
        } else {
            compute_content_hash(&doc.title, &doc.body_text)
        };
        let simhash = if doc.simhash != 0 {
            doc.simhash
        } else {
            SimHash::compute_document(&doc.title, &doc.headings, &doc.body_text)
        };
        let quality_score = QualityScorer::score(doc);
        let shard_id = (url_hash % (self.shards.len() as u64)) as u32;

        let url_text = KestrelTokenizer::tokenize_url(&canonical_url);
        let headings_joined = doc.headings.join(" ");

        let title_tok = KestrelTokenizer::pre_tokenize(&doc.title, lang_opt);
        let url_tok = KestrelTokenizer::pre_tokenize(&url_text, None);
        let h1_tok = KestrelTokenizer::pre_tokenize(&headings_joined, lang_opt);
        let meta_tok = KestrelTokenizer::pre_tokenize(&doc.meta_description, lang_opt);
        let body_tok = KestrelTokenizer::pre_tokenize(&doc.body_text, lang_opt);

        let raw_body = truncate_utf8_owned(&doc.body_text, self.config.max_stored_body_bytes);

        PreparedDoc {
            canonical_url,
            url_hash,
            domain,
            lang,
            content_hash,
            simhash,
            quality_score,
            shard_id,
            title_tok,
            url_tok,
            h1_tok,
            meta_tok,
            body_tok,
            raw_title: doc.title.clone(),
            raw_meta: doc.meta_description.clone(),
            raw_body,
            fetched_at_unix: doc.fetched_at_unix,
            outgoing_links: doc.outgoing_links.clone(),
            anchors: anchors.to_vec(),
        }
    }

    fn ingest_prepared_batch(
        &self,
        prepared: Vec<PreparedDoc>,
    ) -> KestrelResult<Vec<IngestResult>> {
        let mut results = Vec::with_capacity(prepared.len());
        let mut shard_docs: Vec<Vec<(Option<String>, TantivyDocument)>> =
            (0..self.shards.len()).map(|_| Vec::new()).collect();
        let mut spell_updates: Vec<(String, String)> = Vec::new();
        let mut suggest_updates: Vec<(String, f64)> = Vec::new();

        let mut delta_total_docs: i64 = 0;
        let mut delta_unique_domains: i64 = 0;

        {
            let write_txn = self.db.begin_write().map_err(storage_err)?;

            for p in prepared {
                if p.canonical_url.is_empty() {
                    return Err(KestrelError::InvalidUrl {
                        url: p.canonical_url,
                        reason: "empty canonical URL".into(),
                    });
                }

                // Always record outlinks & anchors even if content unchanged
                if !p.outgoing_links.is_empty() {
                    WebGraph::record_outlinks_in_txn(
                        &write_txn,
                        &p.canonical_url,
                        &p.domain,
                        &p.outgoing_links,
                    )?;
                }
                if !p.anchors.is_empty() {
                    WebGraph::record_anchors_in_txn(&write_txn, &p.anchors)?;
                }

                // Lookup existing metadata for this URL
                let existing_meta: Option<StoredDocMeta> = {
                    let doc_table = write_txn.open_table(DOC_META_TABLE).map_err(storage_err)?;
                    let found = doc_table
                        .get(p.url_hash)
                        .map_err(storage_err)?
                        .and_then(|g| postcard::from_bytes::<StoredDocMeta>(g.value()).ok());
                    found
                };

                if self.config.dedup_enabled {
                    // 1. Same URL unchanged check
                    if let Some(ref existing) = existing_meta {
                        if existing.content_hash == p.content_hash {
                            results.push(IngestResult {
                                outcome: IngestOutcome::Unchanged,
                                shard_id: p.shard_id,
                                url_hash: p.url_hash,
                                simhash: p.simhash,
                                quality_score: p.quality_score,
                            });
                            continue;
                        }
                    }

                    // 2. Exact content duplicate across different URLs
                    let exact_dup_owner = {
                        let ch_table = write_txn
                            .open_table(CONTENT_HASH_OWNER_TABLE)
                            .map_err(storage_err)?;
                        let owner = ch_table
                            .get(p.content_hash)
                            .map_err(storage_err)?
                            .map(|g| g.value());
                        owner
                    };
                    if let Some(owner_hash) = exact_dup_owner {
                        if owner_hash != p.url_hash {
                            results.push(IngestResult {
                                outcome: IngestOutcome::ExactDuplicate {
                                    existing_url_hash: owner_hash,
                                },
                                shard_id: p.shard_id,
                                url_hash: p.url_hash,
                                simhash: p.simhash,
                                quality_score: p.quality_score,
                            });
                            continue;
                        }
                    }

                    // 3. 64-bit SimHash near-duplicate check via 4-band LSH
                    if let Some(near) = SimHashIndex::find_near_duplicate_in_txn(
                        &write_txn,
                        p.simhash,
                        p.url_hash,
                        self.config.simhash_max_hamming,
                    )? {
                        results.push(IngestResult {
                            outcome: IngestOutcome::NearDuplicate {
                                existing_url_hash: near.owner_url_hash,
                                hamming_distance: near.hamming_distance,
                            },
                            shard_id: p.shard_id,
                            url_hash: p.url_hash,
                            simhash: p.simhash,
                            quality_score: p.quality_score,
                        });
                        continue;
                    }
                }

                // Fetch accumulated incoming anchor texts for this URL
                let anchor_text = WebGraph::get_anchors_in_txn(&write_txn, p.url_hash)?;
                let lang_opt = (!p.lang.is_empty()).then_some(p.lang.as_str());
                let anchor_tok = KestrelTokenizer::pre_tokenize(&anchor_text, lang_opt);

                // Update content hash owner table
                {
                    let mut ch_table = write_txn
                        .open_table(CONTENT_HASH_OWNER_TABLE)
                        .map_err(storage_err)?;
                    if let Some(ref old) = existing_meta {
                        if old.content_hash != p.content_hash {
                            let owns = ch_table
                                .get(old.content_hash)
                                .map_err(storage_err)?
                                .map(|g| g.value() == p.url_hash)
                                .unwrap_or(false);
                            if owns {
                                ch_table.remove(old.content_hash).map_err(storage_err)?;
                            }
                        }
                    }
                    ch_table
                        .insert(p.content_hash, p.url_hash)
                        .map_err(storage_err)?;
                }

                // Update SimHash banded LSH index
                SimHashIndex::upsert_in_txn(&write_txn, p.url_hash, p.simhash)?;

                // Update domain counts
                {
                    let mut dom_table = write_txn
                        .open_table(DOMAIN_COUNTS_TABLE)
                        .map_err(storage_err)?;
                    if let Some(ref old) = existing_meta {
                        if old.domain != p.domain && !old.domain.is_empty() {
                            let prev_c = dom_table
                                .get(old.domain.as_str())
                                .map_err(storage_err)?
                                .map(|g| g.value())
                                .unwrap_or(0);
                            if prev_c <= 1 {
                                dom_table.remove(old.domain.as_str()).map_err(storage_err)?;
                                delta_unique_domains -= 1;
                            } else {
                                dom_table
                                    .insert(old.domain.as_str(), prev_c - 1)
                                    .map_err(storage_err)?;
                            }
                        }
                    }
                    let should_inc_domain = existing_meta
                        .as_ref()
                        .map(|old| old.domain != p.domain)
                        .unwrap_or(true);
                    if should_inc_domain && !p.domain.is_empty() {
                        let cur_c = dom_table
                            .get(p.domain.as_str())
                            .map_err(storage_err)?
                            .map(|g| g.value())
                            .unwrap_or(0);
                        if cur_c == 0 {
                            delta_unique_domains += 1;
                        }
                        dom_table
                            .insert(p.domain.as_str(), cur_c + 1)
                            .map_err(storage_err)?;
                    }
                }

                // Persist StoredDocMeta
                let stored_meta = StoredDocMeta {
                    url: p.canonical_url.clone(),
                    domain: p.domain.clone(),
                    title: p.raw_title.clone(),
                    lang: p.lang.clone(),
                    content_hash: p.content_hash,
                    simhash: p.simhash,
                    quality_score: p.quality_score,
                    fetched_at_unix: p.fetched_at_unix,
                    shard_id: p.shard_id,
                };
                let encoded_meta = postcard::to_allocvec(&stored_meta)
                    .map_err(|e| KestrelError::Serialization(e.to_string()))?;
                {
                    let mut doc_table =
                        write_txn.open_table(DOC_META_TABLE).map_err(storage_err)?;
                    doc_table
                        .insert(p.url_hash, encoded_meta.as_slice())
                        .map_err(storage_err)?;
                }

                // Assemble TantivyDocument for target shard
                let mut tdoc = TantivyDocument::new();
                tdoc.add_pre_tokenized_text(self.fields.title, p.title_tok);
                tdoc.add_pre_tokenized_text(self.fields.url_tokens, p.url_tok);
                tdoc.add_pre_tokenized_text(self.fields.h1, p.h1_tok);
                tdoc.add_pre_tokenized_text(self.fields.anchor_text, anchor_tok);
                tdoc.add_pre_tokenized_text(self.fields.meta_description, p.meta_tok);
                tdoc.add_pre_tokenized_text(self.fields.body, p.body_tok);

                tdoc.add_text(self.fields.url, &p.canonical_url);
                tdoc.add_u64(self.fields.url_hash, p.url_hash);
                tdoc.add_text(self.fields.domain, &p.domain);
                for suffix in domain_suffixes(&p.domain) {
                    tdoc.add_text(self.fields.domain_suffixes, suffix);
                }
                tdoc.add_text(self.fields.lang, &p.lang);
                tdoc.add_u64(self.fields.fetched_at, p.fetched_at_unix);
                tdoc.add_f64(self.fields.quality_score, p.quality_score as f64);
                tdoc.add_text(self.fields.raw_title, &p.raw_title);
                tdoc.add_text(self.fields.raw_body, &p.raw_body);

                let delete_old_url = existing_meta.as_ref().map(|_| p.canonical_url.clone());
                let outcome = if existing_meta.is_some() {
                    IngestOutcome::Updated
                } else {
                    delta_total_docs += 1;
                    IngestOutcome::Inserted
                };

                shard_docs[p.shard_id as usize].push((delete_old_url, tdoc));
                spell_updates.push((p.raw_title.clone(), p.raw_meta.clone()));
                suggest_updates.push((p.raw_title, p.quality_score as f64));

                results.push(IngestResult {
                    outcome,
                    shard_id: p.shard_id,
                    url_hash: p.url_hash,
                    simhash: p.simhash,
                    quality_score: p.quality_score,
                });
            }

            if delta_total_docs != 0 {
                let prev = self.total_docs.load(Ordering::Relaxed);
                let next = (prev as i64 + delta_total_docs).max(0) as u64;
                let mut em = write_txn
                    .open_table(ENGINE_META_TABLE)
                    .map_err(storage_err)?;
                em.insert(META_TOTAL_DOCS_KEY, next).map_err(storage_err)?;
            }

            write_txn.commit().map_err(storage_err)?;
        }

        // Update atomic counters after successful redb commit
        if delta_total_docs > 0 {
            self.total_docs
                .fetch_add(delta_total_docs as u64, Ordering::Relaxed);
        }
        if delta_unique_domains > 0 {
            self.unique_domains
                .fetch_add(delta_unique_domains as u64, Ordering::Relaxed);
        } else if delta_unique_domains < 0 {
            self.unique_domains
                .fetch_sub((-delta_unique_domains) as u64, Ordering::Relaxed);
        }

        // Push Tantivy documents into each shard concurrently
        let write_errors: Vec<KestrelError> = std::thread::scope(|scope| {
            let handles: Vec<_> = shard_docs
                .into_iter()
                .enumerate()
                .filter(|(_, docs)| !docs.is_empty())
                .map(|(shard_idx, docs)| {
                    let shard = &self.shards[shard_idx];
                    let url_field = self.fields.url;
                    scope.spawn(move || -> KestrelResult<()> {
                        let writer = shard.writer.lock();
                        for (maybe_old_url, tdoc) in docs {
                            if let Some(old_url) = maybe_old_url {
                                writer.delete_term(Term::from_field_text(url_field, &old_url));
                            }
                            writer.add_document(tdoc).map_err(index_err)?;
                        }
                        shard.dirty.store(true, Ordering::Release);
                        Ok(())
                    })
                })
                .collect();

            let mut errs = Vec::new();
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => errs.push(e),
                    Err(_) => errs.push(KestrelError::SearchIndex(
                        "shard writer thread panicked".into(),
                    )),
                }
            }
            errs
        });

        if let Some(err) = write_errors.into_iter().next() {
            return Err(err);
        }

        // Update SymSpell dictionary and prefix autocomplete index
        if !spell_updates.is_empty() {
            let mut spell = self.spell_checker.write();
            for (title, meta) in &spell_updates {
                spell.index_text(title, 4);
                if !meta.is_empty() {
                    spell.index_text(meta, 1);
                }
            }
        }
        if !suggest_updates.is_empty() {
            let mut ac = self.autocomplete.write();
            for (title, weight) in &suggest_updates {
                ac.index_document_title(title, *weight);
            }
        }

        Ok(results)
    }

    fn execute_scatter_gather(
        &self,
        tantivy_query: &(dyn Query + Sync),
        per_shard_limit: usize,
    ) -> KestrelResult<(Vec<RawCandidate>, u64)> {
        if self.shards.len() == 1 {
            return self.search_single_shard(&self.shards[0], tantivy_query, per_shard_limit);
        }

        std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .shards
                .iter()
                .map(|shard| {
                    scope.spawn(move || {
                        self.search_single_shard(shard, tantivy_query, per_shard_limit)
                    })
                })
                .collect();

            let mut merged = Vec::with_capacity(per_shard_limit * 2);
            let mut total_hits = 0u64;

            for h in handles {
                let (mut shard_cands, shard_count) = h.join().map_err(|_| {
                    KestrelError::SearchIndex("shard search worker panicked".into())
                })??;
                total_hits = total_hits.saturating_add(shard_count);
                merged.append(&mut shard_cands);
            }

            Ok((merged, total_hits))
        })
    }

    fn search_single_shard(
        &self,
        shard: &SearchShard,
        tantivy_query: &dyn Query,
        limit: usize,
    ) -> KestrelResult<(Vec<RawCandidate>, u64)> {
        let searcher = shard.reader.searcher();
        let (top_docs, count) = searcher
            .search(tantivy_query, &(TopDocs::with_limit(limit), Count))
            .map_err(index_err)?;

        let mut candidates = Vec::with_capacity(top_docs.len());
        for (bm25_score, doc_addr) in top_docs {
            let doc: TantivyDocument = searcher.doc(doc_addr).map_err(index_err)?;
            let url = doc
                .get_first(self.fields.url)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let url_hash = doc
                .get_first(self.fields.url_hash)
                .and_then(|v| v.as_u64())
                .unwrap_or_else(|| hash_canonical_url(&url));
            let domain = doc
                .get_first(self.fields.domain)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let lang = doc
                .get_first(self.fields.lang)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let fetched_at_unix = doc
                .get_first(self.fields.fetched_at)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let quality_score = doc
                .get_first(self.fields.quality_score)
                .and_then(|v| v.as_f64())
                .unwrap_or(1.0) as f32;
            let raw_title = doc
                .get_first(self.fields.raw_title)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let raw_meta = doc
                .get_first(self.fields.meta_description)
                .and_then(|v| v.as_pre_tokenized_text())
                .map(|p| p.text)
                .or_else(|| {
                    doc.get_first(self.fields.meta_description)
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let raw_body = doc
                .get_first(self.fields.raw_body)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();

            candidates.push(RawCandidate {
                url,
                url_hash,
                domain,
                lang,
                fetched_at_unix,
                quality_score,
                bm25_score,
                raw_title,
                raw_meta,
                raw_body,
            });
        }

        Ok((candidates, count as u64))
    }

    fn build_bm25f_query(
        &self,
        parsed: &ParsedQuery,
        preferred_lang: Option<&str>,
        require_all_terms: bool,
    ) -> Box<dyn Query> {
        let mut root_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let mut has_positive_clause = false;

        // 1. Site filters (`site:example.com` and `-site:spam.com`)
        for site in &parsed.site_filters {
            let tq: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(self.fields.domain_suffixes, site),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::Must, tq));
            has_positive_clause = true;
        }
        for ex_site in &parsed.excluded_sites {
            let tq: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(self.fields.domain_suffixes, ex_site),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::MustNot, tq));
        }

        // 2. Strict language filter (`lang:tr`)
        if let Some(ref lang_code) = parsed.lang_filter {
            let tq: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(self.fields.lang, lang_code),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::Must, tq));
            has_positive_clause = true;
        }

        // 3. Exact phrase matches (`"exact phrase"`)
        for phrase in &parsed.exact_phrases {
            if let Some(pq) = self.build_multi_field_phrase_query(phrase, preferred_lang, 0, 1.3) {
                root_clauses.push((Occur::Must, pq));
                has_positive_clause = true;
            }
        }

        // 4. Positive free-text terms with BM25F field boosts via DisjunctionMaxQuery
        let mut all_positive_surface: Vec<String> = Vec::new();
        let mut term_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        for raw_term in &parsed.terms {
            let analyzed = KestrelTokenizer::analyze_query_terms(raw_term, preferred_lang);
            for (surface, stem_opt) in analyzed {
                all_positive_surface.push(surface.clone());
                let field_q = self.build_multi_field_term_query(&surface, stem_opt.as_deref());
                let occur = if require_all_terms {
                    Occur::Must
                } else {
                    Occur::Should
                };
                term_clauses.push((occur, field_q));
            }
        }

        if !term_clauses.is_empty() {
            if require_all_terms {
                root_clauses.extend(term_clauses);
            } else {
                // Wrap OR terms inside a required sub-query so filters & exclusions still apply strictly
                root_clauses.push((Occur::Must, Box::new(BooleanQuery::new(term_clauses))));
            }
            has_positive_clause = true;
        }

        // 5. Optional proximity boost for 2..=5 positive terms (rewards adjacent term occurrences)
        if all_positive_surface.len() >= 2 && all_positive_surface.len() <= 5 {
            let joined = all_positive_surface.join(" ");
            if let Some(prox_q) =
                self.build_multi_field_phrase_query(&joined, preferred_lang, 2, 0.45)
            {
                root_clauses.push((Occur::Should, prox_q));
            }
        }

        // 6. Exclusions (`-word` and `-"excluded phrase"`)
        for ex in &parsed.excluded_terms {
            for (surface, stem_opt) in KestrelTokenizer::analyze_query_terms(ex, preferred_lang) {
                let mut ex_fields: Vec<(Occur, Box<dyn Query>)> = Vec::new();
                for field in [
                    self.fields.title,
                    self.fields.h1,
                    self.fields.meta_description,
                    self.fields.body,
                    self.fields.url_tokens,
                ] {
                    ex_fields.push((
                        Occur::Should,
                        Box::new(TermQuery::new(
                            Term::from_field_text(field, &surface),
                            IndexRecordOption::Basic,
                        )),
                    ));
                    if let Some(ref st) = stem_opt {
                        ex_fields.push((
                            Occur::Should,
                            Box::new(TermQuery::new(
                                Term::from_field_text(field, st),
                                IndexRecordOption::Basic,
                            )),
                        ));
                    }
                }
                root_clauses.push((Occur::MustNot, Box::new(BooleanQuery::new(ex_fields))));
            }
        }
        for ex_phrase in &parsed.excluded_phrases {
            if let Some(pq) =
                self.build_multi_field_phrase_query(ex_phrase, preferred_lang, 0, 1.0)
            {
                root_clauses.push((Occur::MustNot, pq));
            }
        }

        if !has_positive_clause {
            root_clauses.push((Occur::Must, Box::new(AllQuery)));
        }

        Box::new(BooleanQuery::new(root_clauses))
    }

    fn build_multi_field_term_query(&self, surface: &str, stem: Option<&str>) -> Box<dyn Query> {
        let boosted_fields = [
            (self.fields.title, BOOST_TITLE),
            (self.fields.url_tokens, BOOST_URL_TOKENS),
            (self.fields.anchor_text, BOOST_ANCHOR_TEXT),
            (self.fields.h1, BOOST_H1),
            (self.fields.meta_description, BOOST_META_DESC),
            (self.fields.body, BOOST_BODY),
        ];

        let mut per_field: Vec<Box<dyn Query>> = Vec::with_capacity(boosted_fields.len());
        for (field, boost) in boosted_fields {
            let surface_q: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(field, surface),
                IndexRecordOption::WithFreqs,
            ));

            let field_inner: Box<dyn Query> = if let Some(st) = stem {
                if st != surface {
                    let stem_q: Box<dyn Query> = Box::new(BoostQuery::new(
                        Box::new(TermQuery::new(
                            Term::from_field_text(field, st),
                            IndexRecordOption::WithFreqs,
                        )),
                        0.85,
                    ));
                    Box::new(DisjunctionMaxQuery::with_tie_breaker(
                        vec![surface_q, stem_q],
                        0.0,
                    ))
                } else {
                    surface_q
                }
            } else {
                surface_q
            };

            per_field.push(Box::new(BoostQuery::new(field_inner, boost)));
        }

        Box::new(DisjunctionMaxQuery::with_tie_breaker(per_field, 0.15))
    }

    fn build_multi_field_phrase_query(
        &self,
        phrase: &str,
        preferred_lang: Option<&str>,
        slop: u32,
        scale: f32,
    ) -> Option<Box<dyn Query>> {
        let analyzed = KestrelTokenizer::analyze_query_terms(phrase, preferred_lang);
        if analyzed.is_empty() {
            return None;
        }
        if analyzed.len() == 1 {
            let (ref s, ref st) = analyzed[0];
            return Some(Box::new(BoostQuery::new(
                self.build_multi_field_term_query(s, st.as_deref()),
                scale,
            )));
        }

        let fields = [
            (self.fields.title, BOOST_TITLE * scale),
            (self.fields.anchor_text, BOOST_ANCHOR_TEXT * scale),
            (self.fields.h1, BOOST_H1 * scale),
            (self.fields.meta_description, BOOST_META_DESC * scale),
            (self.fields.body, BOOST_BODY * scale),
        ];

        let mut per_field: Vec<Box<dyn Query>> = Vec::with_capacity(fields.len());
        for (field, boost) in fields {
            let terms: Vec<Term> = analyzed
                .iter()
                .map(|(surf, _)| Term::from_field_text(field, surf))
                .collect();
            let mut pq = PhraseQuery::new(terms);
            if slop > 0 {
                pq.set_slop(slop);
            }
            per_field.push(Box::new(BoostQuery::new(Box::new(pq), boost)));
        }

        Some(Box::new(DisjunctionMaxQuery::with_tie_breaker(
            per_field, 0.1,
        )))
    }
}

impl SearchBackend for ShardedSearchEngine {
    fn search(&self, query: &SearchQuery) -> KestrelResult<SearchResponse> {
        let started = Instant::now();
        let parsed = ParsedQuery::parse(&query.text);

        if parsed.is_empty() {
            return Ok(SearchResponse {
                query: query.text.clone(),
                corrected_query: None,
                total_hits: 0,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                shard_count: self.shard_count(),
                hits: Vec::new(),
                suggestions: Vec::new(),
            });
        }

        let preferred_lang = parsed
            .lang_filter
            .as_deref()
            .or(query.lang_hint.as_deref())
            .map(normalize_lang_tag)
            .filter(|s| !s.is_empty());

        let corrected_query = self.spell_checker.read().correct_query(&parsed);

        let per_page = query.clamped_per_page();
        let offset = query.offset();
        let needed = offset.saturating_add(per_page);
        let per_shard_limit = needed.saturating_mul(3).clamp(32, 250);

        // Primary strict AND scatter-gather search
        let primary_q = self.build_bm25f_query(&parsed, preferred_lang.as_deref(), true);
        let (mut candidates, mut total_hits) =
            self.execute_scatter_gather(primary_q.as_ref(), per_shard_limit)?;

        // Effective query used for snippet highlighting
        let mut highlight_parsed = parsed.clone();

        // Fallback 1: If 0 hits and SymSpell detected a clear typo, serve hits from corrected query
        if total_hits == 0 {
            if let Some(ref cq) = corrected_query {
                let cq_parsed = ParsedQuery::parse(cq);
                let cq_query =
                    self.build_bm25f_query(&cq_parsed, preferred_lang.as_deref(), true);
                let (cq_cands, cq_total) =
                    self.execute_scatter_gather(cq_query.as_ref(), per_shard_limit)?;
                if cq_total > 0 {
                    candidates = cq_cands;
                    total_hits = cq_total;
                    highlight_parsed = cq_parsed;
                }
            }
        }

        // Fallback 2: Relax multi-term AND -> OR when still 0 hits (keeping all filters/exclusions strict)
        if total_hits == 0 && parsed.terms.len() >= 2 {
            let relaxed_q = self.build_bm25f_query(&parsed, preferred_lang.as_deref(), false);
            let (rel_cands, rel_total) =
                self.execute_scatter_gather(relaxed_q.as_ref(), per_shard_limit)?;
            if rel_total > 0 {
                candidates = rel_cands;
                total_hits = rel_total;
            }
        }

        // Deduplicate by url_hash (defensive against overlapping segments) & apply hybrid global ranking
        let now_unix = current_unix_secs();
        let mut best_by_url: AHashMap<u64, (f32, f32, RawCandidate)> =
            AHashMap::with_capacity(candidates.len());

        for cand in candidates {
            let effective_pr = self
                .graph
                .effective_authority(cand.url_hash, hash_domain(&cand.domain));
            let pr_factor = 1.0 + self.config.pagerank_alpha * (effective_pr * 1000.0).ln_1p();
            let fresh = freshness_boost(cand.fetched_at_unix, now_unix);
            let l_boost = lang_boost(&cand.lang, preferred_lang.as_deref());

            // Exact hybrid ranking formula:
            // final_score = bm25f_score * quality_score * (1.0 + alpha * log1p(pagerank * 1000.0)) * freshness_boost * lang_boost
            let final_score =
                cand.bm25_score.max(0.01) * cand.quality_score * pr_factor * fresh * l_boost;

            match best_by_url.get(&cand.url_hash) {
                Some((existing_score, _, _)) if *existing_score >= final_score => {}
                _ => {
                    best_by_url.insert(cand.url_hash, (final_score, effective_pr, cand));
                }
            }
        }

        let mut ranked: Vec<(f32, f32, RawCandidate)> = best_by_url.into_values().collect();
        ranked.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.2.bm25_score
                        .partial_cmp(&a.2.bm25_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.2.url.cmp(&b.2.url))
        });

        // Paginate and generate XSS-safe query-biased snippets ONLY for the returned slice
        let hits: Vec<SearchHit> = ranked
            .into_iter()
            .skip(offset)
            .take(per_page)
            .map(|(final_score, effective_pr, cand)| {
                let snippet = SnippetGenerator::generate(
                    &cand.raw_body,
                    &cand.raw_meta,
                    &highlight_parsed.terms,
                    &highlight_parsed.exact_phrases,
                    200,
                );
                SearchHit {
                    url: cand.url,
                    title: cand.raw_title,
                    snippet,
                    score: final_score,
                    bm25_score: cand.bm25_score,
                    pagerank: effective_pr,
                    domain: cand.domain,
                    lang: cand.lang,
                    fetched_at_unix: cand.fetched_at_unix,
                }
            })
            .collect();

        let suggestions = self.suggest(&query.text, 5)?;

        Ok(SearchResponse {
            query: query.text.clone(),
            corrected_query,
            total_hits,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            shard_count: self.shard_count(),
            hits,
            suggestions,
        })
    }

    fn suggest(&self, prefix: &str, limit: usize) -> KestrelResult<Vec<String>> {
        Ok(self.autocomplete.read().suggest(prefix, limit.min(20)))
    }

    fn stats(&self) -> KestrelResult<IndexStats> {
        let index_size_bytes = match &self.config.data_dir {
            Some(dir) => dir_size_bytes(dir),
            None => self.total_docs.load(Ordering::Relaxed).saturating_mul(2048),
        };

        Ok(IndexStats {
            total_docs: self.total_docs.load(Ordering::Relaxed),
            shard_count: self.shard_count(),
            index_size_bytes,
            unique_domains: self.unique_domains.load(Ordering::Relaxed),
            pagerank_iterations: self.graph.total_iterations(),
            last_commit_unix: self.last_commit_unix.load(Ordering::Relaxed),
        })
    }
}

fn compute_content_hash(title: &str, body: &str) -> u64 {
    let mut buf = String::with_capacity(title.len() + body.len() + 1);
    buf.push_str(title.trim());
    buf.push('\x1e');
    buf.push_str(body.trim());
    xxh3_64(buf.as_bytes())
}

/// Generates all host suffix strings for `domain` (e.g. `"docs.rust-lang.org"` ->
/// `["docs.rust-lang.org", "rust-lang.org"]`) so `site:rust-lang.org` matches exact and subdomains.
fn domain_suffixes(domain: &str) -> Vec<&str> {
    let clean = domain.trim().trim_start_matches("www.").trim_matches('.');
    if clean.is_empty() {
        return Vec::new();
    }
    let mut suffixes = vec![clean];
    for (idx, ch) in clean.char_indices() {
        if ch == '.' && idx + 1 < clean.len() {
            let suffix = &clean[idx + 1..];
            if suffix.contains('.') {
                suffixes.push(suffix);
            }
        }
    }
    suffixes
}

fn truncate_utf8_owned(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn index_err<E: std::fmt::Display>(err: E) -> KestrelError {
    KestrelError::SearchIndex(err.to_string())
}

fn storage_err<E: std::fmt::Display>(err: E) -> KestrelError {
    KestrelError::Storage(err.to_string())
}
