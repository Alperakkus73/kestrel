//! 64-bit SimHash near-duplicate detector with 4-band 16-bit LSH buckets persisted in `redb`.
//!
//! By the pigeonhole principle, any two 64-bit fingerprints within Hamming distance `<= 3`
//! MUST share at least one identical 16-bit band out of 4 bands (`4 * 16 = 64` bits).
//! This yields 100% recall for `Hamming <= 3` in O(1) average B-tree lookups.

use ahash::AHashMap;
use kestrel_types::{KestrelError, KestrelResult};
use redb::{
    MultimapTableDefinition, ReadableMultimapTable, ReadableTable, TableDefinition, WriteTransaction,
};
use xxhash_rust::xxh3::xxh3_64;

use crate::analyzer::KestrelTokenizer;

/// Default maximum Hamming distance considered a near-duplicate (classic Google SimHash k=3).
pub const DEFAULT_MAX_HAMMING_DISTANCE: u32 = 3;

/// `redb` multimap: `((band_idx << 16) | band_16bits) -> simhash_u64`.
pub const SIMHASH_BANDS_TABLE: MultimapTableDefinition<u32, u64> =
    MultimapTableDefinition::new("simhash_bands");

/// `redb` table: `simhash_u64 -> canonical_url_hash`.
pub const SIMHASH_OWNER_TABLE: TableDefinition<u64, u64> =
    TableDefinition::new("simhash_owner");

/// `redb` table: `canonical_url_hash -> simhash_u64` (enables clean updates and deletions).
pub const SIMHASH_BY_URL_TABLE: TableDefinition<u64, u64> =
    TableDefinition::new("simhash_by_url");

/// Result returned when a near-duplicate page is detected in the LSH store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NearDuplicateMatch {
    pub matched_simhash: u64,
    pub owner_url_hash: u64,
    pub hamming_distance: u32,
}

/// Stateless 64-bit weighted-shingle SimHash calculator and LSH band helper.
pub struct SimHash;

impl SimHash {
    /// Computes a 64-bit SimHash fingerprint over plain text using TF-weighted tokens
    /// and 2-word shingles.
    pub fn compute(text: &str) -> u64 {
        Self::compute_document("", &[], text)
    }

    /// Computes a 64-bit SimHash fingerprint over structured document fields
    /// (title + headings + body text).
    pub fn compute_document(title: &str, headings: &[String], body: &str) -> u64 {
        let mut weights: AHashMap<u64, f64> = AHashMap::with_capacity(256);

        // Title tokens carry higher semantic weight
        for tok in KestrelTokenizer::surface_terms(title, None) {
            if tok.chars().count() >= 2 {
                let h = xxh3_64(tok.as_bytes());
                let entry = weights.entry(h).or_insert(0.0);
                *entry = (*entry + 3.0).min(18.0);
            }
        }

        // Heading tokens carry moderate structural weight
        for h_str in headings {
            for tok in KestrelTokenizer::surface_terms(h_str, None) {
                if tok.chars().count() >= 2 {
                    let h = xxh3_64(tok.as_bytes());
                    let entry = weights.entry(h).or_insert(0.0);
                    *entry = (*entry + 1.5).min(18.0);
                }
            }
        }

        // Body unigrams (Zipfian TF weighting capped at 16.0) + 2-word shingles
        let body_tokens: Vec<String> = KestrelTokenizer::surface_terms(body, None)
            .into_iter()
            .filter(|t| t.len() >= 2)
            .collect();

        for tok in &body_tokens {
            let h = xxh3_64(tok.as_bytes());
            let entry = weights.entry(h).or_insert(0.0);
            *entry = (*entry + 1.0).min(16.0);
        }

        if body_tokens.len() >= 2 {
            let mut shingle_buf = String::with_capacity(64);
            for pair in body_tokens.windows(2) {
                shingle_buf.clear();
                shingle_buf.push_str(&pair[0]);
                shingle_buf.push('\x1f');
                shingle_buf.push_str(&pair[1]);
                let h = xxh3_64(shingle_buf.as_bytes());
                let entry = weights.entry(h).or_insert(0.0);
                *entry = (*entry + 0.25).min(4.0);
            }
        }

        if weights.is_empty() {
            return 0;
        }

        let mut acc = [0.0f64; 64];
        for (feature_hash, weight) in weights {
            for (bit, slot) in acc.iter_mut().enumerate() {
                if ((feature_hash >> bit) & 1) == 1 {
                    *slot += weight;
                } else {
                    *slot -= weight;
                }
            }
        }

        let mut fingerprint = 0u64;
        for (bit, &val) in acc.iter().enumerate() {
            if val > 0.0 {
                fingerprint |= 1u64 << bit;
            }
        }
        fingerprint
    }

    /// Computes the Hamming distance (number of differing bits) between two 64-bit SimHashes.
    #[inline]
    pub const fn hamming_distance(a: u64, b: u64) -> u32 {
        (a ^ b).count_ones()
    }

    /// Returns `true` if `a` and `b` are within `max_hamming` bits of each other.
    #[inline]
    pub const fn is_near_duplicate(a: u64, b: u64, max_hamming: u32) -> bool {
        Self::hamming_distance(a, b) <= max_hamming
    }

    /// Splits a 64-bit SimHash into 4 tagged 16-bit LSH band keys: `(band_idx << 16) | band_value`.
    #[inline]
    pub const fn lsh_bands(hash: u64) -> [u32; 4] {
        [
            (hash & 0xFFFF) as u32,
            (1u32 << 16) | (((hash >> 16) & 0xFFFF) as u32),
            (2u32 << 16) | (((hash >> 32) & 0xFFFF) as u32),
            (3u32 << 16) | (((hash >> 48) & 0xFFFF) as u32),
        ]
    }
}

/// Persistent `redb`-backed banded LSH SimHash index operations.
pub struct SimHashIndex;

impl SimHashIndex {
    /// Initializes all SimHash tables inside a `redb` write transaction.
    pub fn ensure_tables(write_txn: &WriteTransaction) -> KestrelResult<()> {
        write_txn
            .open_multimap_table(SIMHASH_BANDS_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(SIMHASH_OWNER_TABLE)
            .map_err(storage_err)?;
        write_txn
            .open_table(SIMHASH_BY_URL_TABLE)
            .map_err(storage_err)?;
        Ok(())
    }

    /// Checks whether `simhash` matches an existing document owned by a DIFFERENT URL within
    /// `max_hamming` bits using the 4-band LSH index.
    pub fn find_near_duplicate_in_txn(
        write_txn: &WriteTransaction,
        simhash: u64,
        incoming_url_hash: u64,
        max_hamming: u32,
    ) -> KestrelResult<Option<NearDuplicateMatch>> {
        if simhash == 0 {
            return Ok(None);
        }

        let bands_table = write_txn
            .open_multimap_table(SIMHASH_BANDS_TABLE)
            .map_err(storage_err)?;
        let owner_table = write_txn
            .open_table(SIMHASH_OWNER_TABLE)
            .map_err(storage_err)?;

        let mut best: Option<NearDuplicateMatch> = None;

        for band_key in SimHash::lsh_bands(simhash) {
            let candidates = bands_table.get(band_key).map_err(storage_err)?;
            for item in candidates {
                let candidate_hash = item.map_err(storage_err)?.value();
                let dist = SimHash::hamming_distance(simhash, candidate_hash);
                if dist <= max_hamming {
                    if let Some(owner_guard) =
                        owner_table.get(candidate_hash).map_err(storage_err)?
                    {
                        let owner_url_hash = owner_guard.value();
                        if owner_url_hash != incoming_url_hash {
                            let is_better = best
                                .map(|b| dist < b.hamming_distance)
                                .unwrap_or(true);
                            if is_better {
                                best = Some(NearDuplicateMatch {
                                    matched_simhash: candidate_hash,
                                    owner_url_hash,
                                    hamming_distance: dist,
                                });
                                if dist == 0 {
                                    return Ok(best);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(best)
    }

    /// Inserts or updates a URL's 64-bit SimHash in the banded LSH `redb` tables.
    pub fn upsert_in_txn(
        write_txn: &WriteTransaction,
        url_hash: u64,
        simhash: u64,
    ) -> KestrelResult<()> {
        if simhash == 0 {
            return Ok(());
        }

        // Remove previous fingerprint for this URL if it changed
        let prev_hash = {
            let by_url = write_txn
                .open_table(SIMHASH_BY_URL_TABLE)
                .map_err(storage_err)?;
            let found = by_url
                .get(url_hash)
                .map_err(storage_err)?
                .map(|g| g.value());
            found
        };

        if let Some(old_hash) = prev_hash {
            if old_hash == simhash {
                return Ok(());
            }
            Self::remove_fingerprint(write_txn, url_hash, old_hash)?;
        }

        {
            let mut bands_table = write_txn
                .open_multimap_table(SIMHASH_BANDS_TABLE)
                .map_err(storage_err)?;
            for band_key in SimHash::lsh_bands(simhash) {
                bands_table.insert(band_key, simhash).map_err(storage_err)?;
            }
        }
        {
            let mut owner_table = write_txn
                .open_table(SIMHASH_OWNER_TABLE)
                .map_err(storage_err)?;
            owner_table.insert(simhash, url_hash).map_err(storage_err)?;
        }
        {
            let mut by_url = write_txn
                .open_table(SIMHASH_BY_URL_TABLE)
                .map_err(storage_err)?;
            by_url.insert(url_hash, simhash).map_err(storage_err)?;
        }

        Ok(())
    }

    /// Removes a URL's stored SimHash from the banded LSH tables.
    pub fn remove_url_in_txn(write_txn: &WriteTransaction, url_hash: u64) -> KestrelResult<()> {
        let old_hash = {
            let mut by_url = write_txn
                .open_table(SIMHASH_BY_URL_TABLE)
                .map_err(storage_err)?;
            let removed = by_url
                .remove(url_hash)
                .map_err(storage_err)?
                .map(|g| g.value());
            removed
        };
        if let Some(h) = old_hash {
            Self::remove_fingerprint(write_txn, url_hash, h)?;
        }
        Ok(())
    }

    fn remove_fingerprint(
        write_txn: &WriteTransaction,
        url_hash: u64,
        simhash: u64,
    ) -> KestrelResult<()> {
        let owned_by_url = {
            let owner_table = write_txn
                .open_table(SIMHASH_OWNER_TABLE)
                .map_err(storage_err)?;
            let owned = owner_table
                .get(simhash)
                .map_err(storage_err)?
                .map(|g| g.value() == url_hash)
                .unwrap_or(false);
            owned
        };
        if owned_by_url {
            {
                let mut owner_table = write_txn
                    .open_table(SIMHASH_OWNER_TABLE)
                    .map_err(storage_err)?;
                owner_table.remove(simhash).map_err(storage_err)?;
            }
            {
                let mut bands_table = write_txn
                    .open_multimap_table(SIMHASH_BANDS_TABLE)
                    .map_err(storage_err)?;
                for band_key in SimHash::lsh_bands(simhash) {
                    bands_table.remove(band_key, simhash).map_err(storage_err)?;
                }
            }
        }
        Ok(())
    }
}

fn storage_err<E: std::fmt::Display>(err: E) -> KestrelError {
    KestrelError::Storage(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_duplicate_95_percent_identical_within_hamming_3() {
        let title = "Rust Systems Programming Memory Safety Architecture Guide";
        let headings = vec![
            "Ownership and Borrowing Fundamentals".to_string(),
            "Zero Cost Abstractions in Practice".to_string(),
        ];
        let shared_body = "\
            Rust is a modern systems programming language focused on safety, speed, and concurrency. \
            Memory safety without garbage collection allows Rust services and search engines to run \
            with deterministic latency and tiny memory footprints. Ownership rules guarantee that \
            every value in Rust has a single owner and that references never outlive their data. \
            The Rust compiler enforces borrowing rules at compile time so data races and use after \
            free bugs are prevented before deployment. High throughput search indexes written in Rust \
            rely on SIMD bitpacking, memory mapped inverted lists, and lock free readers for fast \
            query serving across distributed shards. Developers choose Rust for browsers, databases, \
            crawlers, and embedded infrastructure because Rust combines low level control with \
            ergonomic high level abstractions and reliable tooling across platforms. ";

        let doc_a = format!("{shared_body}Published in December 2026 by the Kestrel Engineering Team.");
        let doc_b = format!("{shared_body}Updated in January 2027 by the Kestrel Docs Mirror.");

        let h_a = SimHash::compute_document(title, &headings, &doc_a);
        let h_b = SimHash::compute_document(title, &headings, &doc_b);
        let dist = SimHash::hamming_distance(h_a, h_b);

        assert_ne!(h_a, 0);
        assert!(
            dist <= 3,
            "expected Hamming distance <= 3 for 95% identical documents, got {dist}"
        );
    }

    #[test]
    fn distinct_pages_far_apart() {
        let h1 = SimHash::compute_document(
            "İstanbul Hava Durumu Tahmini",
            &["Marmara Bölgesi Sıcaklıkları".into()],
            "İstanbul genelinde bugün parçalı bulutlu ve rüzgarlı bir hava hakim olacak. Sıcaklıklar on beş derece civarında seyredecek.",
        );
        let h2 = SimHash::compute_document(
            "Quantum Computing Error Correction Survey",
            &["Surface Codes and Logical Qubits".into()],
            "Fault tolerant quantum processors require topological surface codes to suppress physical gate errors below threshold levels.",
        );
        let dist = SimHash::hamming_distance(h1, h2);
        assert!(dist > 10, "distinct docs should have large Hamming distance, got {dist}");
    }

    #[test]
    fn lsh_bands_guarantee_match_on_small_hamming() {
        let base: u64 = 0xDEAD_BEEF_CAFE_BABE;
        // Flip 3 arbitrary bits across different bands
        let mutated = base ^ (1 << 2) ^ (1 << 20) ^ (1 << 55);
        assert_eq!(SimHash::hamming_distance(base, mutated), 3);
        let b1 = SimHash::lsh_bands(base);
        let b2 = SimHash::lsh_bands(mutated);
        // At least one of the 4 bands MUST be identical!
        assert!(b1.iter().any(|x| b2.contains(x)));
    }
}
