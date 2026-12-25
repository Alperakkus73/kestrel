//! Anti-spam, AI-slop, and static document quality scoring (`QualityScorer`),
//! plus freshness decay and language preference boosts.

use ahash::AHashMap;
use kestrel_types::CrawledDocument;

use crate::analyzer::{normalize_lang_tag, KestrelTokenizer};

/// Minimum static document quality multiplier.
pub const MIN_QUALITY_SCORE: f32 = 0.1;
/// Maximum static document quality multiplier.
pub const MAX_QUALITY_SCORE: f32 = 1.5;

/// Detailed multiplicative breakdown of a document's static quality score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualityBreakdown {
    /// Final clamped quality multiplier in `[0.1, 1.5]`.
    pub final_score: f32,
    pub content_length_factor: f32,
    pub keyword_stuffing_factor: f32,
    pub link_farm_factor: f32,
    pub url_and_https_factor: f32,
    pub boilerplate_factor: f32,
    pub structure_and_authority_factor: f32,
    /// Shannon entropy (bits) of the document's body token distribution.
    pub token_entropy_bits: f32,
    /// Fraction of body tokens accounted for by the single most frequent token.
    pub max_term_ratio: f32,
}

/// Stateless anti-spam & static document quality scorer.
pub struct QualityScorer;

impl QualityScorer {
    /// Computes the clamped static quality score in `[0.1, 1.5]`.
    pub fn score(doc: &CrawledDocument) -> f32 {
        Self::analyze(doc).final_score
    }

    /// Computes both the final quality score and detailed per-signal breakdown.
    pub fn analyze(doc: &CrawledDocument) -> QualityBreakdown {
        let body = doc.body_text.trim();
        let body_chars = body.chars().count();
        let title = doc.title.trim();
        let title_chars = title.chars().count();
        let canonical = doc.canonical_url.as_deref().unwrap_or(&doc.url).trim();

        // 1. Thin content vs rich prose
        let content_length_factor = if body_chars < 50 {
            0.35
        } else if body_chars < 150 {
            0.55
        } else if body_chars >= 400 {
            1.08
        } else {
            1.0
        };

        // Tokenize body for entropy, repetition, link density, and boilerplate analysis
        let body_tokens: Vec<String> = KestrelTokenizer::surface_terms(body, Some(&doc.lang))
            .into_iter()
            .filter(|t| t.chars().count() >= 2)
            .collect();
        let word_count = body_tokens.len();

        // 2. Keyword stuffing (Shannon entropy + top-term concentration + title stuffing)
        let (keyword_stuffing_factor, token_entropy_bits, max_term_ratio) =
            evaluate_keyword_stuffing(&body_tokens, title);

        // 3. Link farm detection (excessive outgoing links vs body length)
        let link_farm_factor = evaluate_link_farm(doc.outgoing_links.len(), word_count);

        // 4. URL spam & HTTPS heuristics
        let url_and_https_factor = evaluate_url_and_https(canonical, &doc.domain);

        // 5. Boilerplate & AI-slop repetition detector
        let boilerplate_factor = evaluate_boilerplate_and_slop(body, &body_tokens);

        // 6. Clean structure + authoritative domain boost
        let mut structure_and_authority_factor = 1.0f32;
        let has_clean_title = (8..=100).contains(&title_chars);
        let has_meta = doc.meta_description.trim().chars().count() >= 25;
        let has_headings = !doc.headings.is_empty() && doc.headings.len() <= 25;
        if has_clean_title && (has_meta || has_headings) && body_chars >= 150 {
            structure_and_authority_factor *= 1.12;
        } else if title_chars == 0 {
            structure_and_authority_factor *= 0.80;
        }
        if is_authoritative_domain(&doc.domain) {
            structure_and_authority_factor *= 1.12;
        }

        let raw = content_length_factor
            * keyword_stuffing_factor
            * link_farm_factor
            * url_and_https_factor
            * boilerplate_factor
            * structure_and_authority_factor;

        let final_score = raw.clamp(MIN_QUALITY_SCORE, MAX_QUALITY_SCORE);

        QualityBreakdown {
            final_score,
            content_length_factor,
            keyword_stuffing_factor,
            link_farm_factor,
            url_and_https_factor,
            boilerplate_factor,
            structure_and_authority_factor,
            token_entropy_bits,
            max_term_ratio,
        }
    }
}

fn evaluate_keyword_stuffing(body_tokens: &[String], title: &str) -> (f32, f32, f32) {
    let mut factor = 1.0f32;
    let total = body_tokens.len();

    let (entropy_bits, max_ratio, top3_ratio, unique_ratio) = if total == 0 {
        (0.0f32, 0.0f32, 0.0f32, 0.0f32)
    } else {
        let mut freq: AHashMap<&str, usize> = AHashMap::with_capacity(total.min(512));
        for t in body_tokens {
            *freq.entry(t.as_str()).or_insert(0) += 1;
        }
        let total_f = total as f64;
        let mut entropy = 0.0f64;
        let mut counts: Vec<usize> = Vec::with_capacity(freq.len());
        for &c in freq.values() {
            counts.push(c);
            let p = (c as f64) / total_f;
            entropy -= p * p.log2();
        }
        counts.sort_unstable_by(|a, b| b.cmp(a));
        let max_c = counts[0] as f32 / total as f32;
        let top3_c: usize = counts.iter().take(3).sum();
        let top3 = top3_c as f32 / total as f32;
        let uniq = freq.len() as f32 / total as f32;
        (entropy as f32, max_c, top3, uniq)
    };

    if total >= 15 {
        // Severe single-keyword stuffing (e.g. repeating one word >20% of entire page)
        if max_ratio > 0.22 {
            factor *= 0.22;
        } else if max_ratio > 0.14 {
            factor *= 0.48;
        }

        // Top-3 term monopoly (e.g. "buy cheap shoes" repeated endlessly)
        if top3_ratio > 0.55 {
            factor *= 0.30;
        } else if top3_ratio > 0.40 {
            factor *= 0.60;
        }

        // Abnormal low Shannon entropy for a non-trivial text body
        if total >= 25 && entropy_bits < 2.6 {
            factor *= 0.32;
        } else if total >= 25 && entropy_bits < 3.4 {
            factor *= 0.65;
        }

        // Extremely low vocabulary diversity on medium-length pages
        if (25..=400).contains(&total) && unique_ratio < 0.22 {
            factor *= 0.45;
        }
    }

    // Check title keyword stuffing (same token repeated >= 3 times or spammy length)
    let title_tokens = KestrelTokenizer::surface_terms(title, None);
    if title_tokens.len() >= 4 {
        let mut tf: AHashMap<&str, usize> = AHashMap::new();
        let mut max_title_tf = 0usize;
        for t in &title_tokens {
            if t.chars().count() >= 3 {
                let c = tf.entry(t.as_str()).or_insert(0);
                *c += 1;
                max_title_tf = max_title_tf.max(*c);
            }
        }
        if max_title_tf >= 3 {
            factor *= 0.55;
        }
    }
    if title.chars().count() > 140 {
        factor *= 0.78;
    }

    (factor, entropy_bits, max_ratio)
}

fn evaluate_link_farm(outgoing_link_count: usize, word_count: usize) -> f32 {
    if outgoing_link_count < 15 {
        return 1.0;
    }
    let links_per_100_words = (outgoing_link_count as f32 * 100.0) / (word_count.max(1) as f32);
    if outgoing_link_count >= 40 && links_per_100_words > 35.0 {
        0.25
    } else if outgoing_link_count >= 20 && links_per_100_words > 20.0 {
        0.50
    } else if outgoing_link_count >= 15 && links_per_100_words > 14.0 {
        0.75
    } else {
        1.0
    }
}

fn evaluate_url_and_https(canonical_url: &str, domain: &str) -> f32 {
    let mut factor = 1.0f32;

    if canonical_url.starts_with("https://") {
        factor *= 1.06;
    } else if canonical_url.starts_with("http://") {
        factor *= 0.85;
    }

    if canonical_url.len() > 180 {
        factor *= 0.82;
    }

    if let Ok(parsed) = url::Url::parse(canonical_url) {
        let depth = parsed
            .path_segments()
            .map(|segs| segs.filter(|s| !s.is_empty()).count())
            .unwrap_or(0);
        if depth > 7 {
            factor *= 0.75;
        } else if depth > 5 {
            factor *= 0.88;
        }

        let query_param_count = parsed.query_pairs().count();
        if query_param_count > 5 {
            factor *= 0.72;
        } else if query_param_count > 3 {
            factor *= 0.86;
        }
    }

    let dom_lower = domain.trim().to_ascii_lowercase();
    let hyphen_count = dom_lower.chars().filter(|&c| c == '-').count();
    let digit_count = dom_lower.chars().filter(|c| c.is_ascii_digit()).count();
    if hyphen_count >= 4 || dom_lower.len() > 45 {
        factor *= 0.72;
    } else if hyphen_count >= 3 && digit_count >= 3 {
        factor *= 0.78;
    }

    factor
}

fn evaluate_boilerplate_and_slop(body: &str, body_tokens: &[String]) -> f32 {
    let mut factor = 1.0f32;

    // 1. Repeated 4-gram spam/AI-template loop detection
    if body_tokens.len() >= 24 {
        let mut fourgrams: AHashMap<u64, usize> = AHashMap::with_capacity(body_tokens.len());
        let mut repeated_4grams = 0usize;
        let mut buf = String::with_capacity(96);
        for w in body_tokens.windows(4) {
            buf.clear();
            buf.push_str(&w[0]);
            buf.push(' ');
            buf.push_str(&w[1]);
            buf.push(' ');
            buf.push_str(&w[2]);
            buf.push(' ');
            buf.push_str(&w[3]);
            let h = xxhash_rust::xxh3::xxh3_64(buf.as_bytes());
            let c = fourgrams.entry(h).or_insert(0);
            *c += 1;
            if *c == 3 {
                repeated_4grams += 1;
            }
        }
        let repeat_density = repeated_4grams as f32 / (body_tokens.len() as f32 / 10.0).max(1.0);
        if repeat_density > 0.35 {
            factor *= 0.45;
        } else if repeat_density > 0.18 {
            factor *= 0.72;
        }
    }

    // 2. Boilerplate cookie/JS-wall dominance on short pages
    if body.len() < 500 {
        let lower = body.to_ascii_lowercase();
        let boilerplate_phrases = [
            "accept all cookies",
            "we use cookies",
            "enable javascript",
            "all rights reserved",
            "privacy policy",
            "terms of service",
            "subscribe to our newsletter",
            "cerez politikasi",
            "çerez politikası",
        ];
        let hits = boilerplate_phrases
            .iter()
            .filter(|&&p| lower.contains(p))
            .count();
        if hits >= 2 && body.len() < 300 {
            factor *= 0.55;
        } else if hits >= 3 {
            factor *= 0.65;
        }
    }

    // 3. Keyword-list wall without normal sentence structure
    if body_tokens.len() >= 35 {
        let sentence_breaks = body
            .chars()
            .filter(|&c| matches!(c, '.' | '!' | '?' | '。' | '！' | '？'))
            .count();
        if sentence_breaks == 0 {
            factor *= 0.72;
        }
    }

    factor
}

fn is_authoritative_domain(domain: &str) -> bool {
    let d = domain.trim().to_ascii_lowercase();
    if d.is_empty() {
        return false;
    }
    if d.ends_with(".edu")
        || d.ends_with(".gov")
        || d.ends_with(".org")
        || d.contains(".edu.")
        || d.contains(".gov.")
        || d.contains(".ac.")
    {
        return true;
    }
    const TRUSTED_ROOTS: &[&str] = &[
        "wikipedia.org",
        "mozilla.org",
        "rust-lang.org",
        "kernel.org",
        "w3.org",
        "ietf.org",
        "openstreetmap.org",
        "docs.rs",
    ];
    TRUSTED_ROOTS
        .iter()
        .any(|root| d == *root || d.ends_with(&format!(".{root}")))
}

/// Smooth freshness decay multiplier in `[0.85, 1.15]`.
///
/// Recent documents (< 7 days) get up to `+15%`, gently decaying over months so classic
/// evergreen pages retain `0.85x` instead of being suppressed.
pub fn freshness_boost(fetched_at_unix: u64, now_unix: u64) -> f32 {
    if fetched_at_unix == 0 || now_unix == 0 {
        return 1.0;
    }
    let age_secs = now_unix.saturating_sub(fetched_at_unix) as f64;
    let age_days = age_secs / 86_400.0;
    // Half-life ~ 90 days across the [0.85, 1.15] window
    let decay = (-age_days / 120.0).exp();
    (0.85 + 0.30 * decay) as f32
}

/// Soft language match boost (`1.25` when primary subtags match, `0.85` on mismatch, `1.0` neutral).
pub fn lang_boost(doc_lang: &str, preferred_lang: Option<&str>) -> f32 {
    let Some(pref) = preferred_lang.filter(|s| !s.trim().is_empty()) else {
        return 1.0;
    };
    let doc_primary = normalize_lang_tag(doc_lang);
    let pref_primary = normalize_lang_tag(pref);
    if doc_primary.is_empty() || pref_primary.is_empty() {
        return 1.0;
    }
    if doc_primary == pref_primary {
        1.25
    } else {
        0.85
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_clean_doc() -> CrawledDocument {
        CrawledDocument {
            url: "https://docs.rust-lang.org/book/ch04-01-ownership.html".into(),
            canonical_url: None,
            domain: "docs.rust-lang.org".into(),
            title: "Understanding Ownership - The Rust Programming Language".into(),
            meta_description: "Ownership is Rust's most unique feature enabling memory safety guarantees without garbage collection.".into(),
            headings: vec!["What Is Ownership?".into(), "Memory and Allocation".into()],
            body_text: "Ownership is a set of rules that govern how a Rust program manages memory. \
                All programs have to manage the way they use a computer's memory while running. \
                Some languages have garbage collection that regularly looks for no-longer-used memory \
                as the program runs; in other languages, the programmer must explicitly allocate and \
                free the memory. Rust uses a third approach: memory is managed through a system of \
                ownership with a set of rules that the compiler checks at compile time.".into(),
            outgoing_links: vec![
                "https://docs.rust-lang.org/book/ch04-02-references.html".into(),
                "https://rust-lang.org".into(),
            ],
            lang: "en".into(),
            content_hash: 0,
            simhash: 0,
            status_code: 200,
            fetched_at_unix: 1_760_000_000,
            content_length: 480,
        }
    }

    #[test]
    fn clean_authoritative_page_scores_high() {
        let doc = base_clean_doc();
        let bd = QualityScorer::analyze(&doc);
        assert!(
            bd.final_score >= 1.2,
            "expected clean authoritative page >= 1.2, got {:?}",
            bd
        );
    }

    #[test]
    fn keyword_stuffed_spam_page_heavily_penalized() {
        let mut spam = base_clean_doc();
        spam.url = "http://cheap-rust-buy-rust-now-123.biz/a/b/c/d/e/f/g?a=1&b=2&c=3&d=4&e=5&f=6".into();
        spam.domain = "cheap-rust-buy-rust-now-123.biz".into();
        spam.title = "Rust Ownership Rust Ownership Rust Ownership Buy Rust Now".into();
        spam.meta_description = String::new();
        spam.headings = vec![];
        spam.body_text = "rust ownership ".repeat(60);
        spam.outgoing_links = (0..50)
            .map(|i| format!("http://spam-link-{i}.biz/buy"))
            .collect();

        let clean_score = QualityScorer::score(&base_clean_doc());
        let spam_bd = QualityScorer::analyze(&spam);
        assert!(
            spam_bd.final_score <= 0.25,
            "expected spam <= 0.25, got {:?}",
            spam_bd
        );
        assert!(clean_score > spam_bd.final_score * 5.0);
    }

    #[test]
    fn thin_content_penalized() {
        let mut thin = base_clean_doc();
        thin.domain = "randomblog.net".into();
        thin.body_text = "Short note.".into();
        let bd = QualityScorer::analyze(&thin);
        assert!(bd.final_score < 0.6, "expected thin page < 0.6, got {:?}", bd);
    }
}
