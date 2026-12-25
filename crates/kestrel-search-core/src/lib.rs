//! Kestrel Independent Global Search Engine Core (`kestrel-search-core`).
//!
//! Zero third-party search APIs or JVM/C++ dependencies. Built purely in Rust on:
//! - `tantivy` (SIMD-accelerated memory-mapped inverted index with pure-Rust LZ4 compression)
//! - `redb` (ACID embedded B-tree for metadata, banded SimHash LSH, anchor texts, and web graph)
//! - `rust-stemmers` + `unicode-normalization` (18-language Snowball stemming, NFKC, Turkish-safe
//!   lowercasing, global diacritic folding, and CJK bigram tokenization)
//! - `xxhash-rust` (XXH3-64 deterministic shard routing, exact content hashing, and 64-bit SimHash)

pub mod analyzer;
pub mod engine;
pub mod graph;
pub mod quality;
pub mod query;
pub mod simhash;

pub use analyzer::{
    contains_turkish_specific_chars, detect_script_language, fold_diacritics, is_cjk,
    lowercase_turkish_aware, normalize_fold_word, normalize_lang_tag, KestrelTokenStream,
    KestrelTokenizer, LanguageCode, TokenizerConfig, KESTREL_TOKENIZER_NAME,
};
pub use engine::{
    BatchIngestSummary, IngestOutcome, IngestResult, SearchEngineConfig, ShardedSearchEngine,
    DEFAULT_PAGERANK_ALPHA, MAX_SHARD_COUNT,
};
pub use graph::{
    extract_domain, hash_canonical_url, hash_domain, strip_fragment, AnchorInput, PageRankStats,
    WebGraph, DEFAULT_PAGERANK_DAMPING,
};
pub use quality::{
    freshness_boost, lang_boost, QualityBreakdown, QualityScorer, MAX_QUALITY_SCORE,
    MIN_QUALITY_SCORE,
};
pub use query::{
    damerau_levenshtein, AutocompleteIndex, ParsedQuery, SnippetGenerator, SpellChecker,
};
pub use simhash::{
    NearDuplicateMatch, SimHash, SimHashIndex, DEFAULT_MAX_HAMMING_DISTANCE,
};

pub use kestrel_types::{
    CrawledDocument, IndexStats, KestrelError, KestrelResult, SearchBackend, SearchHit,
    SearchQuery, SearchResponse,
};
