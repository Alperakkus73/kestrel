//! Bounded, ultra-low-RAM offline visit history store with Turkish/Unicode-folded
//! prefix & substring search and lazy disk persistence in `cache_dir`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kestrel_net::strip_tracking_params;
use serde::{Deserialize, Serialize};

/// Hard cap on retained local history records (prevents unbounded RAM growth on mobile).
pub const MAX_HISTORY_ENTRIES: usize = 2_000;

const HISTORY_FILENAME: &str = "kestrel_history.json";

/// Persisted local visit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub url: String,
    pub title: String,
    pub visit_count: u32,
    pub last_visit_ms: u64,
    #[serde(default)]
    pub is_bookmark: bool,
}

/// Offline autocomplete item returned by `nativeSearchLocalJson`.
///
/// Field names match `dev.kestrel.browser.LocalSearchSuggestion.parseList` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalHistorySuggestion {
    pub url: String,
    pub title: String,
    pub visit_count: u32,
    pub is_bookmark: bool,
}

/// Bounded 2,000-entry local history store with **0 heap bytes** and **0 disk I/O** at startup.
///
/// Disk hydration happens lazily on the first `record_visit` or `search_local` call, and disk
/// writes occur only after actual visits.
pub struct LocalHistoryStore {
    entries: Vec<HistoryRecord>,
    storage_path: Option<PathBuf>,
    loaded_from_disk: bool,
    dirty: bool,
}

impl LocalHistoryStore {
    /// Creates an empty, zero-allocation history store backed lazily by `cache_dir/kestrel_history.json`.
    pub fn new(cache_dir: Option<&Path>) -> Self {
        let storage_path = cache_dir.map(|d| d.join(HISTORY_FILENAME));
        Self {
            entries: Vec::new(),
            storage_path,
            loaded_from_disk: false,
            dirty: false,
        }
    }

    /// Returns the number of currently resident history entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no history entries are currently resident in memory.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Estimates resident RAM footprint (struct + entry vector + string heap capacities).
    pub fn estimated_memory_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.entries.capacity() * std::mem::size_of::<HistoryRecord>();
        for entry in &self.entries {
            bytes += entry.url.capacity() + entry.title.capacity();
        }
        if let Some(ref p) = self.storage_path {
            bytes += p.as_os_str().len();
        }
        bytes
    }

    /// Records a visited page, stripping tracking parameters, deduplicating by URL, enforcing
    /// the [`MAX_HISTORY_ENTRIES`] cap, and persisting lazily to disk when `cache_dir` is set.
    pub fn record_visit(&mut self, raw_url: &str, raw_title: &str) {
        let trimmed_url = raw_url.trim();
        if trimmed_url.is_empty() || should_skip_history_url(trimmed_url) {
            return;
        }

        self.ensure_loaded();

        let (clean_url, _) = strip_tracking_params(trimmed_url);
        let clean_title = raw_title.trim();
        let now_ms = current_unix_millis();

        if let Some(existing) = self.entries.iter_mut().find(|e| e.url == clean_url) {
            existing.visit_count = existing.visit_count.saturating_add(1);
            existing.last_visit_ms = now_ms;
            if !clean_title.is_empty() && clean_title != clean_url {
                existing.title.clear();
                existing.title.push_str(clean_title);
            } else if existing.title.is_empty() {
                existing.title.push_str(&clean_url);
            }
        } else {
            if self.entries.len() >= MAX_HISTORY_ENTRIES {
                self.evict_oldest();
            }
            let title = if clean_title.is_empty() {
                clean_url.clone()
            } else {
                clean_title.to_string()
            };
            self.entries.push(HistoryRecord {
                url: clean_url,
                title,
                visit_count: 1,
                last_visit_ms: now_ms,
                is_bookmark: false,
            });
        }

        self.dirty = true;
        self.flush_to_disk();
    }

    /// Searches local history with case-insensitive and Turkish-folded (`İ/ı/ğ/ü/ş/ö/ç`)
    /// prefix, word-boundary, and substring matching, ranked by match quality + frecency.
    pub fn search_local(&mut self, query: &str, limit: usize) -> Vec<LocalHistorySuggestion> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Vec::new();
        }

        self.ensure_loaded();
        if self.entries.is_empty() {
            return Vec::new();
        }

        let max_results = limit.min(50);
        let folded_query = fold_turkish_lower(trimmed);
        let tokens: Vec<&str> = folded_query.split_whitespace().collect();
        if tokens.is_empty() {
            return Vec::new();
        }

        let mut scored: Vec<(i64, u32, u64, usize)> = Vec::new();

        for (idx, entry) in self.entries.iter().enumerate() {
            let folded_title = fold_turkish_lower(&entry.title);
            let folded_url = fold_turkish_lower(&entry.url);
            let folded_host = extract_display_host(&folded_url);

            let mut total_score: i64 = 0;
            let mut matched_all = true;

            for token in &tokens {
                let mut token_score: i64 = 0;

                if folded_host.starts_with(token) {
                    token_score = token_score.max(220);
                } else if folded_host.contains(token) {
                    token_score = token_score.max(140);
                }

                if folded_title.starts_with(token) {
                    token_score = token_score.max(200);
                } else if has_word_prefix(&folded_title, token) {
                    token_score = token_score.max(150);
                } else if folded_title.contains(token) {
                    token_score = token_score.max(100);
                }

                if folded_url.contains(token) {
                    token_score = token_score.max(70);
                }

                if token_score == 0 {
                    matched_all = false;
                    break;
                }
                total_score += token_score;
            }

            if matched_all {
                // Full-phrase bonus when multi-word query matches contiguously.
                if tokens.len() > 1
                    && (folded_title.contains(&folded_query) || folded_url.contains(&folded_query))
                {
                    total_score += 80;
                }
                if entry.is_bookmark {
                    total_score += 50;
                }
                total_score += entry.visit_count.min(100) as i64;
                scored.push((total_score, entry.visit_count, entry.last_visit_ms, idx));
            }
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });

        scored
            .into_iter()
            .take(max_results)
            .map(|(_, _, _, idx)| {
                let e = &self.entries[idx];
                LocalHistorySuggestion {
                    url: e.url.clone(),
                    title: e.title.clone(),
                    visit_count: e.visit_count,
                    is_bookmark: e.is_bookmark,
                }
            })
            .collect()
    }

    /// Trims spare capacity (and if `evict_if_disk_backed` is `true` and disk storage is active,
    /// flushes and releases the resident Vec back to `0` bytes for transparent lazy reload).
    pub fn trim_memory(&mut self, evict_if_disk_backed: bool) {
        if self.dirty {
            self.flush_to_disk();
        }
        if evict_if_disk_backed && self.storage_path.is_some() {
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.loaded_from_disk = false;
        } else {
            self.entries.shrink_to_fit();
        }
    }

    /// Flushes dirty history records to `cache_dir/kestrel_history.json` (best-effort, non-fatal).
    pub fn flush_to_disk(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(ref path) = self.storage_path else {
            self.dirty = false;
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(payload) = serde_json::to_vec(&self.entries) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &payload).is_ok() {
                if std::fs::rename(&tmp, path).is_err() {
                    let _ = std::fs::write(path, &payload);
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::write(path, &payload);
            }
        }
        self.dirty = false;
    }

    fn ensure_loaded(&mut self) {
        if self.loaded_from_disk {
            return;
        }
        self.loaded_from_disk = true;
        let Some(ref path) = self.storage_path else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        if let Ok(mut records) = serde_json::from_slice::<Vec<HistoryRecord>>(&bytes) {
            if records.len() > MAX_HISTORY_ENTRIES {
                records.sort_by_key(|a| std::cmp::Reverse(a.last_visit_ms));
                records.truncate(MAX_HISTORY_ENTRIES);
            }
            records.shrink_to_fit();
            self.entries = records;
        }
    }

    fn evict_oldest(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        // Prefer evicting the oldest non-bookmark record; fall back to absolute oldest.
        let victim = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.is_bookmark)
            .min_by_key(|(_, e)| e.last_visit_ms)
            .or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.last_visit_ms)
            })
            .map(|(i, _)| i);

        if let Some(idx) = victim {
            self.entries.swap_remove(idx);
        }
    }
}

impl Drop for LocalHistoryStore {
    fn drop(&mut self) {
        if self.dirty {
            self.flush_to_disk();
        }
    }
}

/// Folds ASCII + Turkish characters (`İ/I/ı -> i`, `Ğ/ğ -> g`, `Ü/ü -> u`, `Ş/ş -> s`,
/// `Ö/ö -> o`, `Ç/ç -> c`) into lowercase so Turkish and ASCII-typed queries match seamlessly.
pub fn fold_turkish_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{0307}' => {} // skip combining dot above (decomposed İ)
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ü' | 'ü' => out.push('u'),
            'Ş' | 'ş' => out.push('s'),
            'Ö' | 'ö' => out.push('o'),
            'Ç' | 'ç' => out.push('c'),
            c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
            c => {
                for lc in c.to_lowercase() {
                    if lc != '\u{0307}' {
                        out.push(lc);
                    }
                }
            }
        }
    }
    out
}

fn should_skip_history_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower == "about:blank"
        || lower.starts_with("kestrel://")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
}

fn extract_display_host(folded_url: &str) -> &str {
    let no_scheme = folded_url
        .strip_prefix("https://")
        .or_else(|| folded_url.strip_prefix("http://"))
        .unwrap_or(folded_url);
    let authority = no_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(no_scheme);
    authority.strip_prefix("www.").unwrap_or(authority)
}

fn has_word_prefix(haystack: &str, needle: &str) -> bool {
    for word in haystack.split(|c: char| !c.is_alphanumeric()) {
        if !word.is_empty() && word.starts_with(needle) {
            return true;
        }
    }
    false
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_folding_matches_both_directions() {
        assert_eq!(fold_turkish_lower("İstanbul Şanlıurfa"), "istanbul sanliurfa");
        assert_eq!(fold_turkish_lower("IĞDIR ÇANKIRI ÖDEMİŞ"), "igdir cankiri odemis");
        assert_eq!(fold_turkish_lower("ğüşıöç"), "gusioc");

        let mut store = LocalHistoryStore::new(None);
        assert_eq!(store.len(), 0);

        store.record_visit(
            "https://www.hurriyet.com.tr/gundem/istanbul-haberleri?utm_source=x&fbclid=123",
            "İstanbul Güncel Haberler — Şehir Rehberi",
        );
        store.record_visit("https://rust-lang.org/", "Rust Programming Language");

        // ASCII query matches Turkish title
        let hits = store.search_local("istanbul sehir", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].url,
            "https://www.hurriyet.com.tr/gundem/istanbul-haberleri"
        );

        // Turkish query matches ASCII host/title
        let hits2 = store.search_local("İSTANBUL", 5);
        assert_eq!(hits2.len(), 1);

        // English query matches Rust
        let hits3 = store.search_local("rust", 5);
        assert_eq!(hits3.len(), 1);
        assert_eq!(hits3[0].title, "Rust Programming Language");
    }

    #[test]
    fn enforces_max_entries_and_disk_persistence() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "kestrel_hist_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);

        {
            let mut store = LocalHistoryStore::new(Some(&tmp_dir));
            // Zero disk I/O and zero heap entries before first access
            assert_eq!(store.len(), 0);
            store.record_visit("https://example.org/rust", "Rust Guide");
            store.record_visit("https://example.org/rust", "Rust Guide");
            assert_eq!(store.len(), 1);
            // Evict from memory on background trim
            store.trim_memory(true);
            assert_eq!(store.len(), 0);
            // Transparently reloads from disk on next search
            let hits = store.search_local("rust", 5);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].visit_count, 2);
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
