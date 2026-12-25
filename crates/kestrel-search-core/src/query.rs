//! Global Query Intelligence:
//! - Advanced operator query parser (`site:`, `-site:`, `lang:`, `"exact phrase"`, `-exclude`)
//! - SymSpell-style delete-neighborhood typo correction ("Did you mean?")
//! - Prefix autocomplete suggestion index (`BTreeMap` range scan over folded keys)
//! - Query-biased, XSS-safe snippet generator with Turkish/diacritic-aware `<b>...</b>` highlights

use std::collections::BTreeMap;

use ahash::{AHashMap, AHashSet};
use xxhash_rust::xxh3::xxh3_64;

use crate::analyzer::{
    contains_turkish_specific_chars, fold_diacritics, is_cjk, lowercase_turkish_aware,
    normalize_fold_word, normalize_lang_tag, KestrelTokenizer,
};

/// Structured representation of a user search query with extracted operators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Positive free-text query terms (in original order).
    pub terms: Vec<String>,
    /// Positive exact phrase matches from `"..."`.
    pub exact_phrases: Vec<String>,
    /// Excluded single terms from `-word`.
    pub excluded_terms: Vec<String>,
    /// Excluded exact phrases from `-"phrase"`.
    pub excluded_phrases: Vec<String>,
    /// Required domain / host suffix filters from `site:example.com`.
    pub site_filters: Vec<String>,
    /// Excluded domain filters from `-site:spam.com`.
    pub excluded_sites: Vec<String>,
    /// Explicit strict language filter from `lang:tr`.
    pub lang_filter: Option<String>,
}

impl ParsedQuery {
    /// Parses raw user query text into operators, phrases, exclusions, and free terms.
    pub fn parse(raw: &str) -> Self {
        let mut parsed = Self::default();
        let bytes = raw.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;

        while i < len {
            // Skip whitespace
            while i < len && raw[i..].chars().next().is_some_and(char::is_whitespace) {
                i += raw[i..].chars().next().map_or(1, char::len_utf8);
            }
            if i >= len {
                break;
            }

            // Check leading '-' exclusion operator (only when followed by non-whitespace)
            let mut negated = false;
            if bytes[i] == b'-' && i + 1 < len {
                if let Some(next_ch) = raw[i + 1..].chars().next() {
                    if !next_ch.is_whitespace() {
                        negated = true;
                        i += 1;
                    }
                }
            }

            // Quoted exact phrase: "..." or -"..."
            if i < len && bytes[i] == b'"' {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b'"' {
                    i += 1;
                }
                let phrase = raw[start..i].trim();
                if i < len && bytes[i] == b'"' {
                    i += 1;
                }
                if !phrase.is_empty() {
                    if negated {
                        parsed.excluded_phrases.push(phrase.to_string());
                    } else {
                        parsed.exact_phrases.push(phrase.to_string());
                    }
                }
                continue;
            }

            // Unquoted token until next whitespace
            let start = i;
            while i < len {
                if let Some(ch) = raw[i..].chars().next() {
                    if ch.is_whitespace() {
                        break;
                    }
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            let token = &raw[start..i];
            if token.is_empty() {
                continue;
            }

            // Check operators: site:, lang:
            if let Some(rest) = strip_ascii_prefix_ci(token, "site:") {
                let dom = clean_site_operator(rest);
                if !dom.is_empty() {
                    if negated {
                        parsed.excluded_sites.push(dom);
                    } else {
                        parsed.site_filters.push(dom);
                    }
                }
                continue;
            }

            if !negated {
                if let Some(rest) = strip_ascii_prefix_ci(token, "lang:") {
                    let lang = normalize_lang_tag(rest);
                    if !lang.is_empty() {
                        parsed.lang_filter = Some(lang);
                    }
                    continue;
                }
            }

            if negated {
                parsed.excluded_terms.push(token.to_string());
            } else {
                parsed.terms.push(token.to_string());
            }
        }

        parsed
    }

    /// Returns `true` if there are no search terms, phrases, or filters at all.
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.exact_phrases.is_empty()
            && self.site_filters.is_empty()
            && self.lang_filter.is_none()
    }

    /// Reconstructs a normalized query string with replacement positive terms (for "Did you mean?").
    pub fn rebuild_with_terms(&self, new_terms: &[String]) -> String {
        let mut parts: Vec<String> = Vec::new();
        for s in &self.site_filters {
            parts.push(format!("site:{s}"));
        }
        for s in &self.excluded_sites {
            parts.push(format!("-site:{s}"));
        }
        if let Some(ref lang) = self.lang_filter {
            parts.push(format!("lang:{lang}"));
        }
        for t in new_terms {
            parts.push(t.clone());
        }
        for p in &self.exact_phrases {
            parts.push(format!("\"{p}\""));
        }
        for ex in &self.excluded_terms {
            parts.push(format!("-{ex}"));
        }
        for ex in &self.excluded_phrases {
            parts.push(format!("-\"{ex}\""));
        }
        parts.join(" ")
    }
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn clean_site_operator(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_scheme = strip_ascii_prefix_ci(trimmed, "https://")
        .or_else(|| strip_ascii_prefix_ci(trimmed, "http://"))
        .unwrap_or(trimmed);
    let host = no_scheme.split('/').next().unwrap_or(no_scheme);
    let host = host.split(':').next().unwrap_or(host);
    host.trim_start_matches("www.")
        .trim_matches('.')
        .to_ascii_lowercase()
}

// ============================================================================
// SymSpell-style Delete-Neighborhood Spell Checker ("Did you mean?")
// ============================================================================

const SYMSPELL_PREFIX_LEN: usize = 7;
const SYMSPELL_MAX_VOCAB: usize = 250_000;
const SYMSPELL_MAX_BUCKET: usize = 24;

/// Fast SymSpell symmetric-delete typo corrector over indexed corpus vocabulary.
#[derive(Debug, Default)]
pub struct SpellChecker {
    /// Compact vocabulary: `(folded_term, corpus_frequency)`.
    vocab: Vec<(String, u64)>,
    /// Exact lookup: `folded_term -> vocab_id`.
    term_to_id: AHashMap<String, u32>,
    /// Delete-neighborhood index: `xxh3_64(delete_variant) -> candidate vocab IDs`.
    deletes: AHashMap<u64, Vec<u32>>,
    max_edit_distance: usize,
}

impl SpellChecker {
    /// Creates an empty SymSpell dictionary with `max_edit_distance` (recommended: `2`).
    pub fn new(max_edit_distance: usize) -> Self {
        Self {
            vocab: Vec::new(),
            term_to_id: AHashMap::new(),
            deletes: AHashMap::new(),
            max_edit_distance: max_edit_distance.clamp(1, 2),
        }
    }

    /// Records a term occurrence into the dictionary (O(1) for already-known terms).
    pub fn add_term(&mut self, raw_term: &str, frequency: u64) {
        let term = normalize_fold_word(raw_term);
        let char_len = term.chars().count();
        if !(3..=32).contains(&char_len) {
            return;
        }
        // Skip pure numbers and CJK terms (SymSpell applies to alphabetic scripts)
        if term.chars().all(|c| c.is_ascii_digit()) || term.chars().any(is_cjk) {
            return;
        }

        if let Some(&id) = self.term_to_id.get(&term) {
            self.vocab[id as usize].1 = self.vocab[id as usize].1.saturating_add(frequency);
            return;
        }

        if self.vocab.len() >= SYMSPELL_MAX_VOCAB {
            return;
        }

        let id = self.vocab.len() as u32;
        self.vocab.push((term.clone(), frequency));
        self.term_to_id.insert(term.clone(), id);

        let prefix = utf8_prefix(&term, SYMSPELL_PREFIX_LEN);
        let mut del_hashes = AHashSet::new();
        generate_delete_hashes(prefix, self.max_edit_distance, &mut del_hashes);

        for h in del_hashes {
            let bucket = self.deletes.entry(h).or_default();
            if bucket.len() < SYMSPELL_MAX_BUCKET && !bucket.contains(&id) {
                bucket.push(id);
            }
        }
    }

    /// Indexes all distinct surface words from a document title and body into the dictionary.
    pub fn index_text(&mut self, text: &str, weight: u64) {
        let mut seen = AHashSet::new();
        for tok in KestrelTokenizer::surface_terms(text, None) {
            if seen.insert(tok.clone()) {
                self.add_term(&tok, weight);
            }
        }
    }

    /// Returns number of unique vocabulary entries currently indexed.
    #[inline]
    pub fn vocab_size(&self) -> usize {
        self.vocab.len()
    }

    /// Looks up the best spelling correction for a single word within `max_edit_distance`.
    /// Returns `Some((corrected_term, edit_distance, corpus_frequency))`.
    pub fn lookup(&self, raw_word: &str) -> Option<(String, usize, u64)> {
        let folded = normalize_fold_word(raw_word);
        let char_len = folded.chars().count();
        if char_len < 3 || folded.chars().any(is_cjk) || folded.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }

        if let Some(&id) = self.term_to_id.get(&folded) {
            let (ref word, freq) = self.vocab[id as usize];
            return Some((word.clone(), 0, freq));
        }

        let max_d = if char_len <= 4 {
            1
        } else {
            self.max_edit_distance
        };

        let prefix = utf8_prefix(&folded, SYMSPELL_PREFIX_LEN);
        let mut query_keys = AHashSet::new();
        query_keys.insert(xxh3_64(prefix.as_bytes()));
        generate_delete_hashes(prefix, max_d, &mut query_keys);

        let mut checked_ids = AHashSet::new();
        let mut best: Option<(u32, usize, u64)> = None;

        // Also check direct exact matches of query's deletes in `term_to_id`
        // (covers extra-character typos like "istannbul" -> "istanbul")
        let mut direct_deletes = Vec::new();
        generate_delete_strings(&folded, max_d, &mut direct_deletes);
        for d_str in &direct_deletes {
            if let Some(&id) = self.term_to_id.get(d_str) {
                if checked_ids.insert(id) {
                    let (ref cand, freq) = self.vocab[id as usize];
                    let dist = damerau_levenshtein(&folded, cand);
                    if dist <= max_d {
                        update_best(&mut best, id, dist, freq);
                    }
                }
            }
        }

        for h in query_keys {
            if let Some(bucket) = self.deletes.get(&h) {
                for &id in bucket {
                    if !checked_ids.insert(id) {
                        continue;
                    }
                    let (ref cand, freq) = self.vocab[id as usize];
                    let len_diff = folded.chars().count().abs_diff(cand.chars().count());
                    if len_diff > max_d {
                        continue;
                    }
                    let dist = damerau_levenshtein(&folded, cand);
                    if dist <= max_d {
                        update_best(&mut best, id, dist, freq);
                    }
                }
            }
        }

        best.map(|(id, dist, freq)| (self.vocab[id as usize].0.clone(), dist, freq))
    }

    /// Attempts to spell-correct positive query terms. Returns `Some(corrected_query)`
    /// only if at least one unknown/misspelled term was improved.
    pub fn correct_query(&self, parsed: &ParsedQuery) -> Option<String> {
        if parsed.terms.is_empty() || self.vocab.is_empty() {
            return None;
        }

        let mut changed = false;
        let mut corrected_terms = Vec::with_capacity(parsed.terms.len());

        for term in &parsed.terms {
            let folded = normalize_fold_word(term);
            if self.term_to_id.contains_key(&folded) {
                corrected_terms.push(term.clone());
                continue;
            }
            if let Some((suggestion, dist, _freq)) = self.lookup(term) {
                if dist > 0 && suggestion != folded {
                    corrected_terms.push(suggestion);
                    changed = true;
                    continue;
                }
            }
            corrected_terms.push(term.clone());
        }

        if changed {
            Some(parsed.rebuild_with_terms(&corrected_terms))
        } else {
            None
        }
    }
}

fn update_best(best: &mut Option<(u32, usize, u64)>, id: u32, dist: usize, freq: u64) {
    let better = match *best {
        None => true,
        Some((_, b_dist, b_freq)) => dist < b_dist || (dist == b_dist && freq > b_freq),
    };
    if better {
        *best = Some((id, dist, freq));
    }
}

fn utf8_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn generate_delete_hashes(word: &str, max_distance: usize, out: &mut AHashSet<u64>) {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() <= 1 || max_distance == 0 {
        return;
    }

    // Distance 1 deletes
    let mut d1_buf = String::with_capacity(word.len());
    for i in 0..chars.len() {
        d1_buf.clear();
        for (idx, &c) in chars.iter().enumerate() {
            if idx != i {
                d1_buf.push(c);
            }
        }
        out.insert(xxh3_64(d1_buf.as_bytes()));

        // Distance 2 deletes
        if max_distance >= 2 && chars.len() > 2 {
            let mut d2_buf = String::with_capacity(word.len());
            for j in (i + 1)..chars.len() {
                d2_buf.clear();
                for (idx, &c) in chars.iter().enumerate() {
                    if idx != i && idx != j {
                        d2_buf.push(c);
                    }
                }
                out.insert(xxh3_64(d2_buf.as_bytes()));
            }
        }
    }
}

fn generate_delete_strings(word: &str, max_distance: usize, out: &mut Vec<String>) {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() <= 1 || max_distance == 0 {
        return;
    }
    for i in 0..chars.len() {
        let mut s = String::with_capacity(word.len());
        for (idx, &c) in chars.iter().enumerate() {
            if idx != i {
                s.push(c);
            }
        }
        out.push(s);

        if max_distance >= 2 && chars.len() > 2 && chars.len() <= 16 {
            for j in (i + 1)..chars.len() {
                let mut s2 = String::with_capacity(word.len());
                for (idx, &c) in chars.iter().enumerate() {
                    if idx != i && idx != j {
                        s2.push(c);
                    }
                }
                out.push(s2);
            }
        }
    }
}

/// Optimal String Alignment (Damerau-Levenshtein) distance handling insertions, deletions,
/// substitutions, and adjacent character transpositions.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let stride = n + 1;
    let mut dp = vec![0usize; (m + 1) * stride];
    for i in 0..=m {
        dp[i * stride] = i;
    }
    for (j, slot) in dp.iter_mut().enumerate().take(n + 1) {
        *slot = j;
    }

    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let mut val = (dp[(i - 1) * stride + j] + 1)
                .min(dp[i * stride + (j - 1)] + 1)
                .min(dp[(i - 1) * stride + (j - 1)] + cost);
            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                val = val.min(dp[(i - 2) * stride + (j - 2)] + 1);
            }
            dp[i * stride + j] = val;
        }
    }

    dp[m * stride + n]
}

// ============================================================================
// Prefix Autocomplete Suggestion Index
// ============================================================================

const MAX_AUTOCOMPLETE_ENTRIES: usize = 100_000;

#[derive(Debug, Clone)]
struct SuggestEntry {
    display: String,
    score: f64,
}

/// Fast prefix autocomplete index over popular indexed page titles and phrases.
#[derive(Debug, Default)]
pub struct AutocompleteIndex {
    /// Keyed by folded lowercase whitespace-normalized string for diacritic-insensitive O(log N) prefix scans.
    entries: BTreeMap<String, SuggestEntry>,
}

impl AutocompleteIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a candidate suggestion string with an associated popularity/authority weight.
    pub fn record(&mut self, display: &str, weight: f64) {
        let cleaned = collapse_whitespace(display.trim());
        let char_len = cleaned.chars().count();
        if !(2..=96).contains(&char_len) {
            return;
        }
        let key = fold_phrase_key(&cleaned);
        if key.is_empty() {
            return;
        }

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.score += weight;
            return;
        }

        if self.entries.len() >= MAX_AUTOCOMPLETE_ENTRIES {
            return;
        }

        self.entries.insert(
            key,
            SuggestEntry {
                display: cleaned,
                score: weight,
            },
        );
    }

    /// Indexes a document title and its leading 2–3 word phrase prefixes.
    pub fn index_document_title(&mut self, title: &str, authority_weight: f64) {
        let cleaned = clean_title_for_suggest(title);
        if cleaned.is_empty() {
            return;
        }
        let w = authority_weight.max(0.5);
        self.record(&cleaned, w * 2.0);

        // Also index leading 2-word and 3-word phrases for rich prefix completions
        let words: Vec<&str> = cleaned.split_whitespace().collect();
        if words.len() >= 3 {
            self.record(&words[..2].join(" "), w * 1.2);
            self.record(&words[..3].join(" "), w * 1.5);
        }
    }

    /// Returns up to `limit` prefix-matching suggestions ranked by descending popularity.
    pub fn suggest(&self, prefix: &str, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let key_prefix = fold_phrase_key(prefix.trim());
        if key_prefix.is_empty() {
            return Vec::new();
        }

        let scan_cap = limit.saturating_mul(12).max(64);
        let mut candidates: Vec<(&str, f64)> = Vec::with_capacity(limit * 2);

        for (k, entry) in self.entries.range(key_prefix.clone()..) {
            if !k.starts_with(&key_prefix) {
                break;
            }
            candidates.push((entry.display.as_str(), entry.score));
            if candidates.len() >= scan_cap {
                break;
            }
        }

        candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.len().cmp(&b.0.len()))
        });

        let mut seen = AHashSet::with_capacity(limit);
        let mut results = Vec::with_capacity(limit);
        for (disp, _) in candidates {
            let dedup_key = fold_phrase_key(disp);
            if seen.insert(dedup_key) {
                results.push(disp.to_string());
                if results.len() >= limit {
                    break;
                }
            }
        }
        results
    }

    /// Number of stored suggestion entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn fold_phrase_key(s: &str) -> String {
    let turkish = contains_turkish_specific_chars(s);
    let lowered = lowercase_turkish_aware(s, turkish);
    let folded = fold_diacritics(&lowered);
    collapse_whitespace(&folded)
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn clean_title_for_suggest(title: &str) -> String {
    // Strip common site suffixes like " - Wikipedia", " | Example"
    let primary = title
        .split(" | ")
        .next()
        .unwrap_or(title)
        .split(" — ")
        .next()
        .unwrap_or(title)
        .split(" - ")
        .next()
        .unwrap_or(title);
    let cleaned = collapse_whitespace(primary.trim());
    if cleaned.chars().count() > 80 {
        utf8_prefix(&cleaned, 80).trim_end().to_string()
    } else {
        cleaned
    }
}

// ============================================================================
// Query-Biased Snippet Generator with XSS-safe `<b>...</b>` Highlighting
// ============================================================================

/// Generates query-biased, XSS-safe snippets with `<b>...</b>` highlighting around matched terms.
pub struct SnippetGenerator;

impl SnippetGenerator {
    /// Generates an HTML-safe snippet (max ~`max_chars` characters) centered on the best matching
    /// sentence(s) in `body` (or falling back to `meta_description`), wrapping matches in `<b>...</b>`.
    pub fn generate(
        body: &str,
        meta_description: &str,
        query_terms: &[String],
        exact_phrases: &[String],
        max_chars: usize,
    ) -> String {
        let max_chars = max_chars.max(60);
        let source = if !body.trim().is_empty() {
            body.trim()
        } else {
            meta_description.trim()
        };
        if source.is_empty() {
            return String::new();
        }

        // Collect normalized query match terms (folded surface + stems + phrase terms)
        let mut match_terms: AHashSet<String> = AHashSet::new();
        for t in query_terms {
            for (surf, stem) in KestrelTokenizer::analyze_query_terms(t, None) {
                if !surf.is_empty() {
                    match_terms.insert(surf);
                }
                if let Some(st) = stem {
                    match_terms.insert(st);
                }
            }
        }
        let mut folded_phrases: Vec<String> = Vec::with_capacity(exact_phrases.len());
        for p in exact_phrases {
            let fp = fold_phrase_key(p);
            if !fp.is_empty() {
                folded_phrases.push(fp);
            }
            for (surf, stem) in KestrelTokenizer::analyze_query_terms(p, None) {
                if !surf.is_empty() {
                    match_terms.insert(surf);
                }
                if let Some(st) = stem {
                    match_terms.insert(st);
                }
            }
        }

        let sentences = split_into_windows(source, max_chars);
        let mut best_idx = 0usize;
        let mut best_score = -1.0f32;

        for (idx, sent) in sentences.iter().enumerate() {
            let sent_folded = fold_phrase_key(sent);
            let mut matched_distinct = 0usize;
            let mut total_matches = 0usize;

            let sent_tokens = KestrelTokenizer::surface_terms(sent, None);
            let mut seen_match = AHashSet::new();
            for st in &sent_tokens {
                if term_matches_query(st, &match_terms) {
                    total_matches += 1;
                    if seen_match.insert(st.as_str()) {
                        matched_distinct += 1;
                    }
                }
            }

            let mut phrase_bonus = 0.0f32;
            for fp in &folded_phrases {
                if sent_folded.contains(fp.as_str()) {
                    phrase_bonus += 6.0;
                }
            }

            // Slight preference for earlier sentences on ties
            let position_bonus = 0.5 / (1.0 + idx as f32 * 0.25);
            let score = (matched_distinct as f32) * 3.0
                + (total_matches as f32) * 0.6
                + phrase_bonus
                + position_bonus;

            if score > best_score {
                best_score = score;
                best_idx = idx;
            }
        }

        let mut chosen = sentences[best_idx].to_string();
        // If best sentence is short and another follows, append the next sentence for context
        if chosen.chars().count() < max_chars / 2 && best_idx + 1 < sentences.len() {
            let combined = format!("{} {}", chosen, sentences[best_idx + 1]);
            chosen = combined;
        }

        // If body had zero query matches at all and meta_description is informative, prefer meta_description
        if best_score < 1.0 && !meta_description.trim().is_empty() && !body.trim().is_empty() {
            chosen = meta_description.trim().to_string();
        }

        let truncated = truncate_at_word_boundary(&chosen, max_chars);
        highlight_html_safe(&truncated, &match_terms)
    }
}

fn split_into_windows(text: &str, max_chars: usize) -> Vec<String> {
    let mut windows = Vec::new();
    let mut current = String::new();
    let mut char_count = 0usize;

    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            if !current.trim().is_empty() {
                windows.push(collapse_whitespace(&current));
                current.clear();
                char_count = 0;
            }
            continue;
        }
        current.push(ch);
        char_count += 1;

        let is_sentence_end = matches!(ch, '.' | '!' | '?' | '。' | '！' | '？');
        if (is_sentence_end && char_count >= 35) || char_count >= max_chars {
            let trimmed = collapse_whitespace(&current);
            if !trimmed.is_empty() {
                windows.push(trimmed);
            }
            current.clear();
            char_count = 0;
        }
    }
    let tail = collapse_whitespace(&current);
    if !tail.is_empty() {
        windows.push(tail);
    }
    if windows.is_empty() {
        windows.push(collapse_whitespace(text));
    }
    windows
}

fn truncate_at_word_boundary(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut = utf8_prefix(s, max_chars);
    if let Some(last_space) = cut.rfind(char::is_whitespace) {
        if last_space > cut.len() / 2 {
            return format!("{}…", cut[..last_space].trim_end());
        }
    }
    format!("{}…", cut.trim_end())
}

fn term_matches_query(token_folded: &str, query_terms: &AHashSet<String>) -> bool {
    if query_terms.contains(token_folded) {
        return true;
    }
    // Prefix stem-friendly highlight match (e.g. query "kitap" highlights "kitaplarımız")
    if token_folded.len() >= 4 {
        for qt in query_terms {
            if qt.len() >= 4 && token_folded.starts_with(qt.as_str()) {
                return true;
            }
        }
    }
    false
}

fn highlight_html_safe(snippet: &str, match_terms: &AHashSet<String>) -> String {
    if match_terms.is_empty() {
        return escape_html(snippet);
    }

    let mut out = String::with_capacity(snippet.len() + 64);
    let mut iter = snippet.char_indices().peekable();

    while let Some(&(start, ch)) = iter.peek() {
        if is_cjk(ch) {
            // Collect CJK run and highlight matching bigrams/chars cleanly
            let mut run: Vec<(usize, usize, char)> = Vec::new();
            while let Some(&(idx, c)) = iter.peek() {
                if is_cjk(c) {
                    iter.next();
                    run.push((idx, idx + c.len_utf8(), c));
                } else {
                    break;
                }
            }
            let mut flags = vec![false; run.len()];
            if run.len() == 1 {
                let s = run[0].2.to_string();
                if match_terms.contains(&s) {
                    flags[0] = true;
                }
            } else {
                for i in 0..run.len().saturating_sub(1) {
                    let mut bg = String::with_capacity(8);
                    bg.push(run[i].2);
                    bg.push(run[i + 1].2);
                    if match_terms.contains(&bg) {
                        flags[i] = true;
                        flags[i + 1] = true;
                    }
                }
            }

            let mut in_bold = false;
            for (idx, &(_, _, c)) in run.iter().enumerate() {
                if flags[idx] && !in_bold {
                    out.push_str("<b>");
                    in_bold = true;
                } else if !flags[idx] && in_bold {
                    out.push_str("</b>");
                    in_bold = false;
                }
                push_escaped_char(&mut out, c);
            }
            if in_bold {
                out.push_str("</b>");
            }
        } else if ch.is_alphanumeric() {
            let mut end = start;
            while let Some(&(idx, c)) = iter.peek() {
                if !is_cjk(c) && (c.is_alphanumeric() || matches!(c as u32, 0x0300..=0x036F)) {
                    iter.next();
                    end = idx + c.len_utf8();
                } else {
                    break;
                }
            }
            let raw_word = &snippet[start..end];
            let folded = normalize_fold_word(raw_word);
            if term_matches_query(&folded, match_terms) {
                out.push_str("<b>");
                escape_html_into(&mut out, raw_word);
                out.push_str("</b>");
            } else {
                escape_html_into(&mut out, raw_word);
            }
        } else {
            iter.next();
            push_escaped_char(&mut out, ch);
        }
    }

    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    escape_html_into(&mut out, s);
    out
}

fn escape_html_into(out: &mut String, s: &str) {
    for ch in s.chars() {
        push_escaped_char(out, ch);
    }
}

#[inline]
fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        _ => out.push(ch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_advanced_query_operators() {
        let pq = ParsedQuery::parse(
            r#"site:https://docs.rust-lang.org/ lang:TR "memory safety" ownership -garbage -"slow gc" -site:spam.biz"#,
        );
        assert_eq!(pq.site_filters, vec!["docs.rust-lang.org"]);
        assert_eq!(pq.excluded_sites, vec!["spam.biz"]);
        assert_eq!(pq.lang_filter.as_deref(), Some("tr"));
        assert_eq!(pq.exact_phrases, vec!["memory safety"]);
        assert_eq!(pq.terms, vec!["ownership"]);
        assert_eq!(pq.excluded_terms, vec!["garbage"]);
        assert_eq!(pq.excluded_phrases, vec!["slow gc"]);
    }

    #[test]
    fn symspell_corrects_typos_and_transpositions() {
        let mut sc = SpellChecker::new(2);
        sc.add_term("istanbul", 500);
        sc.add_term("hava", 300);
        sc.add_term("durumu", 250);
        sc.add_term("programming", 400);

        let pq = ParsedQuery::parse("istnabul hva durmu");
        let corrected = sc.correct_query(&pq);
        assert_eq!(corrected.as_deref(), Some("istanbul hava durumu"));

        let (word, dist, _) = sc.lookup("progamming").expect("lookup");
        assert_eq!(word, "programming");
        assert_eq!(dist, 1);
    }

    #[test]
    fn autocomplete_matches_folded_turkish_prefixes() {
        let mut ac = AutocompleteIndex::new();
        ac.index_document_title("İstanbul Hava Durumu - MGM", 10.0);
        ac.index_document_title("İstanbul Kültür Sanat Vakfı", 5.0);
        ac.index_document_title("Rust Programming Language", 8.0);

        let res = ac.suggest("istan", 5);
        assert!(!res.is_empty());
        assert_eq!(res[0], "İstanbul Hava Durumu");
    }

    #[test]
    fn snippet_highlights_turkish_and_escapes_html() {
        let body = "Bugün <script>alert(1)</script> İstanbul Hava Durumu oldukça güneşli ve açık olacak.";
        let snippet = SnippetGenerator::generate(
            body,
            "",
            &["istanbul".into(), "hava".into()],
            &[],
            180,
        );
        assert!(snippet.contains("<b>İstanbul</b>"), "snippet = {snippet}");
        assert!(snippet.contains("<b>Hava</b>"), "snippet = {snippet}");
        assert!(!snippet.contains("<script>"), "XSS not escaped: {snippet}");
        assert!(snippet.contains("&lt;script&gt;"));
    }
}
