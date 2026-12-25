//! Multilingual & Turkish-aware Tantivy analyzer (`KestrelTokenizer`).
//!
//! Features:
//! - Unicode NFKC normalization (handles full-width ASCII, ligatures, composed/decomposed forms).
//! - Turkish-safe lowercasing (`İ -> i`, `I -> ı` in Turkish mode, `I\u{0307} -> i` always).
//! - Global diacritic & ASCII-companion folding (`ş->s`, `ğ->g`, `ç->c`, `ü->u`, `ö->o`, `ı->i`,
//!   `é->e`, `ñ->n`, `ä->a`, `ß->ss`, `ł->l`, `ø->o`, etc.) so ASCII queries seamlessly match
//!   native accented text (e.g. `"istanbul hava durumu"` matches `"İstanbul Hava Durumu"`).
//! - Snowball stemming across 18 languages via `rust-stemmers` (English, Turkish, German, French,
//!   Spanish, Russian, Arabic, Italian, Portuguese, Dutch, Swedish, Norwegian, Danish, Finnish,
//!   Hungarian, Romanian, Greek, Tamil).
//! - Overlapping CJK bigram tokenization (Han, Hiragana, Katakana, Hangul) with single-char
//!   unigram fallback for East Asian global web content.

use std::borrow::Cow;

use rust_stemmers::{Algorithm, Stemmer};
use tantivy::tokenizer::{PreTokenizedString, Token, TokenStream, Tokenizer};
use unicode_normalization::UnicodeNormalization;

/// Registered Tantivy tokenizer name for Kestrel multilingual text fields.
pub const KESTREL_TOKENIZER_NAME: &str = "kestrel_text";

/// Maximum byte length for any emitted token (well below Tantivy's u16 limit).
const MAX_TOKEN_BYTES: usize = 128;

/// Supported language codes for language-aware stemming and Turkish casing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageCode {
    Arabic,
    Danish,
    Dutch,
    English,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
    /// East Asian / CJK or other languages without Snowball stemmers.
    Other,
}

impl LanguageCode {
    /// Parses a BCP-47 / ISO 639-1 language tag (e.g. `"tr"`, `"tr-TR"`, `"en_US"`, `"de"`).
    pub fn from_tag(tag: &str) -> Self {
        let primary = normalize_lang_tag(tag);
        match primary.as_str() {
            "ar" => Self::Arabic,
            "da" => Self::Danish,
            "nl" => Self::Dutch,
            "en" => Self::English,
            "fi" => Self::Finnish,
            "fr" => Self::French,
            "de" => Self::German,
            "el" => Self::Greek,
            "hu" => Self::Hungarian,
            "it" => Self::Italian,
            "no" | "nb" | "nn" => Self::Norwegian,
            "pt" => Self::Portuguese,
            "ro" => Self::Romanian,
            "ru" => Self::Russian,
            "es" => Self::Spanish,
            "sv" => Self::Swedish,
            "ta" => Self::Tamil,
            "tr" => Self::Turkish,
            _ => Self::Other,
        }
    }

    /// Maps this language code to its Snowball stemming algorithm, if supported.
    pub fn stemmer_algorithm(self) -> Option<Algorithm> {
        match self {
            Self::Arabic => Some(Algorithm::Arabic),
            Self::Danish => Some(Algorithm::Danish),
            Self::Dutch => Some(Algorithm::Dutch),
            Self::English => Some(Algorithm::English),
            Self::Finnish => Some(Algorithm::Finnish),
            Self::French => Some(Algorithm::French),
            Self::German => Some(Algorithm::German),
            Self::Greek => Some(Algorithm::Greek),
            Self::Hungarian => Some(Algorithm::Hungarian),
            Self::Italian => Some(Algorithm::Italian),
            Self::Norwegian => Some(Algorithm::Norwegian),
            Self::Portuguese => Some(Algorithm::Portuguese),
            Self::Romanian => Some(Algorithm::Romanian),
            Self::Russian => Some(Algorithm::Russian),
            Self::Spanish => Some(Algorithm::Spanish),
            Self::Swedish => Some(Algorithm::Swedish),
            Self::Tamil => Some(Algorithm::Tamil),
            Self::Turkish => Some(Algorithm::Turkish),
            Self::Other => None,
        }
    }

    /// Returns `true` when Turkish `İ -> i` / `I -> ı` casing rules should be used.
    #[inline]
    pub fn is_turkish(self) -> bool {
        matches!(self, Self::Turkish)
    }
}

/// Normalizes a BCP-47 language tag into a lowercase ISO 639-1 primary subtag (e.g. `"tr-TR"` -> `"tr"`).
pub fn normalize_lang_tag(tag: &str) -> String {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let primary = trimmed.split(['-', '_']).next().unwrap_or(trimmed);
    primary.to_ascii_lowercase()
}

/// Configuration for [`KestrelTokenizer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizerConfig {
    /// Optional explicit language for stemming and Turkish-aware lowercasing.
    /// When `None`, script heuristics auto-detect Turkish/German/Russian/Arabic/etc.
    /// and default to English stemming for plain ASCII text.
    pub language: Option<LanguageCode>,
    /// Whether to emit companion Snowball-stemmed tokens at the same position as folded surface tokens.
    pub emit_stems: bool,
    /// Whether to fold Latin diacritics (and Turkish `ı/İ/ş/ğ/ç/ö/ü`) to ASCII companions.
    pub fold_diacritics: bool,
    /// Whether to segment CJK runs into overlapping bigrams.
    pub cjk_bigrams: bool,
}

impl Default for TokenizerConfig {
    fn default() -> Self {
        Self {
            language: None,
            emit_stems: true,
            fold_diacritics: true,
            cjk_bigrams: true,
        }
    }
}

/// Custom multilingual & Turkish-perfect Tantivy [`Tokenizer`].
#[derive(Debug, Clone)]
pub struct KestrelTokenizer {
    config: TokenizerConfig,
}

impl Default for KestrelTokenizer {
    fn default() -> Self {
        Self::new(TokenizerConfig::default())
    }
}

impl KestrelTokenizer {
    /// Creates a new tokenizer with the given configuration.
    pub fn new(config: TokenizerConfig) -> Self {
        Self { config }
    }

    /// Creates a tokenizer pinned to a specific language tag (e.g. `"tr"`, `"en"`, `"de"`).
    pub fn for_language(lang_tag: &str) -> Self {
        let lang = LanguageCode::from_tag(lang_tag);
        Self::new(TokenizerConfig {
            language: Some(lang),
            ..TokenizerConfig::default()
        })
    }

    /// Creates a folding-only (non-stemming) tokenizer for exact/surface matching.
    pub fn folded_only() -> Self {
        Self::new(TokenizerConfig {
            language: None,
            emit_stems: false,
            fold_diacritics: true,
            cjk_bigrams: true,
        })
    }

    /// Tokenizes `text` into a `Vec<Token>`, optionally overridden with a document language tag.
    pub fn tokenize_with_lang(&self, text: &str, lang_tag: Option<&str>) -> Vec<Token> {
        let lang = lang_tag
            .filter(|s| !s.trim().is_empty())
            .map(LanguageCode::from_tag)
            .or(self.config.language);

        let effective_lang = lang.unwrap_or_else(|| detect_script_language(text));
        let turkish_mode = effective_lang.is_turkish() || contains_turkish_specific_chars(text);
        let stemmer = if self.config.emit_stems {
            effective_lang.stemmer_algorithm().map(Stemmer::create)
        } else {
            None
        };

        tokenize_internal(
            text,
            turkish_mode,
            stemmer.as_ref(),
            self.config.fold_diacritics,
            self.config.cjk_bigrams,
        )
    }

    /// Builds a Tantivy [`PreTokenizedString`] using language-aware stemming + diacritic folding.
    ///
    /// Emits both the folded surface form and (when distinct) the folded Snowball stem at the
    /// exact same token position so both exact inflected searches, ASCII-folded searches,
    /// stem searches, and `PhraseQuery` work seamlessly across all languages in one shared index.
    pub fn pre_tokenize(text: &str, lang_tag: Option<&str>) -> PreTokenizedString {
        let tokenizer = Self::default();
        let tokens = tokenizer.tokenize_with_lang(text, lang_tag);
        PreTokenizedString {
            text: text.to_string(),
            tokens,
        }
    }

    /// Tokenizes a URL into searchable host and path terms (stripping scheme and noise).
    pub fn tokenize_url(url_str: &str) -> String {
        let mut out = String::with_capacity(url_str.len());
        if let Ok(parsed) = url::Url::parse(url_str) {
            if let Some(host) = parsed.host_str() {
                for part in host.split('.') {
                    if !part.is_empty() && part != "www" {
                        if !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(part);
                    }
                }
            }
            for seg in parsed.path().split(|c: char| !c.is_alphanumeric()) {
                if seg.len() >= 2 && !is_url_noise_ext(seg) {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(seg);
                }
            }
        } else {
            for seg in url_str.split(|c: char| !c.is_alphanumeric()) {
                if seg.len() >= 2 && seg != "http" && seg != "https" && seg != "www" {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(seg);
                }
            }
        }
        out
    }

    /// Extracts folded surface terms (without duplicate stems) for indexing into
    /// spellcheck dictionaries, SimHash shingling, and snippet matching.
    pub fn surface_terms(text: &str, lang_tag: Option<&str>) -> Vec<String> {
        let cfg = TokenizerConfig {
            language: lang_tag
                .filter(|s| !s.trim().is_empty())
                .map(LanguageCode::from_tag),
            emit_stems: false,
            fold_diacritics: true,
            cjk_bigrams: true,
        };
        let tok = Self::new(cfg);
        tok.tokenize_with_lang(text, lang_tag)
            .into_iter()
            .map(|t| t.text)
            .collect()
    }

    /// Extracts `(folded_surface, optional_folded_stem)` pairs per token position for query building.
    pub fn analyze_query_terms(text: &str, lang_tag: Option<&str>) -> Vec<(String, Option<String>)> {
        let lang = lang_tag
            .filter(|s| !s.trim().is_empty())
            .map(LanguageCode::from_tag)
            .unwrap_or_else(|| detect_script_language(text));
        let turkish_mode = lang.is_turkish() || contains_turkish_specific_chars(text);
        let stemmer = lang.stemmer_algorithm().map(Stemmer::create);

        let tokens = tokenize_internal(text, turkish_mode, stemmer.as_ref(), true, true);
        let mut grouped: Vec<(usize, String, Option<String>)> = Vec::new();
        for tok in tokens {
            if let Some(last) = grouped.last_mut() {
                if last.0 == tok.position {
                    if last.1 != tok.text {
                        last.2 = Some(tok.text);
                    }
                    continue;
                }
            }
            grouped.push((tok.position, tok.text, None));
        }
        grouped.into_iter().map(|(_, s, st)| (s, st)).collect()
    }
}

/// Token stream produced by [`KestrelTokenizer`].
pub struct KestrelTokenStream {
    tokens: Vec<Token>,
    index: usize,
}

impl TokenStream for KestrelTokenStream {
    fn advance(&mut self) -> bool {
        if self.index < self.tokens.len() {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn token(&self) -> &Token {
        &self.tokens[self.index - 1]
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.index - 1]
    }
}

impl Tokenizer for KestrelTokenizer {
    type TokenStream<'a> = KestrelTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        let tokens = self.tokenize_with_lang(text, None);
        KestrelTokenStream { tokens, index: 0 }
    }
}

/// Turkish-aware lowercasing:
/// - `'İ'` (U+0130) always maps to `'i'` (without leaving a dangling combining dot).
/// - `'I'` followed by combining dot above `'\u{0307}'` always maps to `'i'`.
/// - `'I'` maps to `'ı'` when `turkish_mode` is `true`, otherwise `'i'`.
pub fn lowercase_turkish_aware(input: &str, turkish_mode: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'İ' => out.push('i'),
            'I' => {
                if matches!(chars.peek(), Some('\u{0307}')) {
                    chars.next();
                    out.push('i');
                } else if turkish_mode {
                    out.push('ı');
                } else {
                    out.push('i');
                }
            }
            _ => {
                for lc in ch.to_lowercase() {
                    // Strip spurious combining dot above produced if any capital dotted I slipped in
                    if lc == '\u{0307}' && out.ends_with('i') {
                        continue;
                    }
                    out.push(lc);
                }
            }
        }
    }
    out
}

/// Folds Latin diacritics, Turkish characters (`ı/İ/ş/ğ/ç/ö/ü`), ligatures (`ß->ss`, `æ->ae`,
/// `œ->oe`), and Arabic/Cyrillic phonetic marks into clean ASCII/normalized companion forms.
pub fn fold_diacritics(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            // Fast path for plain ASCII
            'a'..='z' | '0'..='9' => out.push(ch),
            'A'..='Z' => out.push(ch.to_ascii_lowercase()),
            // Turkish explicit mappings
            'ı' | 'İ' => out.push('i'),
            'ş' | 'Ş' => out.push('s'),
            'ğ' | 'Ğ' => out.push('g'),
            'ç' | 'Ç' => out.push('c'),
            'ü' | 'Ü' => out.push('u'),
            'ö' | 'Ö' => out.push('o'),
            // Common European Latin ligatures & special letters
            'ß' | 'ẞ' => out.push_str("ss"),
            'æ' | 'Æ' => out.push_str("ae"),
            'œ' | 'Œ' => out.push_str("oe"),
            'þ' | 'Þ' => out.push_str("th"),
            'ł' | 'Ł' => out.push('l'),
            'ø' | 'Ø' => out.push('o'),
            'đ' | 'Đ' | 'ð' | 'Ð' => out.push('d'),
            // Cyrillic ё -> е
            'ё' | 'Ё' => out.push('е'),
            // Arabic alef/yeh normalization & harakat removal
            'أ' | 'إ' | 'آ' | 'ٱ' => out.push('ا'),
            'ى' => out.push('ي'),
            '\u{064B}'..='\u{065F}' | '\u{0670}' => {}
            _ if is_combining_mark(ch) => {}
            _ if is_latin_char(ch) => {
                for decomposed in ch.nfd() {
                    if !is_combining_mark(decomposed) {
                        for lc in decomposed.to_lowercase() {
                            if !is_combining_mark(lc) {
                                out.push(lc);
                            }
                        }
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Normalizes and folds a single word (NFKC -> Turkish-aware lowercase -> diacritic fold).
pub fn normalize_fold_word(word: &str) -> String {
    let nfkc: String = word.nfkc().collect();
    let turkish = contains_turkish_specific_chars(&nfkc);
    let lower = lowercase_turkish_aware(&nfkc, turkish);
    fold_diacritics(&lower)
}

/// Returns `true` if `ch` belongs to CJK Unified Ideographs, Hiragana, Katakana, or Hangul.
#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x3400..=0x4DBF // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF // CJK Extension B
    )
}

/// Returns `true` if `ch` is a Unicode combining diacritical mark.
#[inline]
fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF
        | 0xFE20..=0xFE2F
    )
}

/// Returns `true` for Latin-script Unicode ranges (excluding basic ASCII handled in fast path).
#[inline]
fn is_latin_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00C0..=0x024F | 0x1E00..=0x1EFF | 0x2C60..=0x2C7F | 0xA720..=0xA7FF
    )
}

/// Returns `true` if text contains Turkish-specific characters (`İ`, `ı`, `ş`, `Ş`, `ğ`, `Ğ`).
pub fn contains_turkish_specific_chars(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, 'İ' | 'ı' | 'ş' | 'Ş' | 'ğ' | 'Ğ'))
}

/// Lightweight script/diacritic heuristic used when no explicit language tag is provided.
pub fn detect_script_language(text: &str) -> LanguageCode {
    let mut turkish_hits = 0usize;
    let mut german_hits = 0usize;
    let mut spanish_hits = 0usize;
    let mut french_hits = 0usize;
    let mut cyrillic_hits = 0usize;
    let mut arabic_hits = 0usize;
    let mut cjk_hits = 0usize;
    let mut greek_hits = 0usize;

    for ch in text.chars() {
        match ch {
            'İ' | 'ı' | 'ş' | 'Ş' | 'ğ' | 'Ğ' => turkish_hits += 2,
            'ç' | 'Ç' => {
                turkish_hits += 1;
                french_hits += 1;
            }
            'ö' | 'Ö' | 'ü' | 'Ü' => {
                turkish_hits += 1;
                german_hits += 1;
            }
            'ä' | 'Ä' | 'ß' | 'ẞ' => german_hits += 2,
            'ñ' | 'Ñ' | '¿' | '¡' => spanish_hits += 2,
            'é' | 'è' | 'ê' | 'ë' | 'à' | 'ù' | 'œ' | 'Œ' => french_hits += 1,
            '\u{0400}'..='\u{04FF}' => cyrillic_hits += 1,
            '\u{0600}'..='\u{06FF}' => arabic_hits += 1,
            '\u{0370}'..='\u{03FF}' => greek_hits += 1,
            c if is_cjk(c) => cjk_hits += 1,
            _ => {}
        }
    }

    if cjk_hits > 0 && cjk_hits >= cyrillic_hits && cjk_hits >= arabic_hits {
        return LanguageCode::Other;
    }
    if cyrillic_hits > 0 && cyrillic_hits >= arabic_hits {
        return LanguageCode::Russian;
    }
    if arabic_hits > 0 {
        return LanguageCode::Arabic;
    }
    if greek_hits > 0 {
        return LanguageCode::Greek;
    }
    if turkish_hits >= 2 && turkish_hits >= german_hits {
        return LanguageCode::Turkish;
    }
    if german_hits >= 2 && german_hits > turkish_hits {
        return LanguageCode::German;
    }
    if spanish_hits >= 2 {
        return LanguageCode::Spanish;
    }
    if french_hits >= 2 {
        return LanguageCode::French;
    }
    LanguageCode::English
}

fn is_url_noise_ext(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "html" | "htm" | "php" | "asp" | "aspx" | "jsp" | "index" | "default" | "com" | "org" | "net"
    )
}

fn tokenize_internal(
    text: &str,
    turkish_mode: bool,
    stemmer: Option<&Stemmer>,
    do_fold: bool,
    do_cjk_bigrams: bool,
) -> Vec<Token> {
    let mut tokens = Vec::with_capacity(text.len() / 5 + 4);
    let mut position = 0usize;

    let mut iter = text.char_indices().peekable();
    while let Some(&(start, ch)) = iter.peek() {
        if is_cjk(ch) {
            // Collect contiguous CJK run with exact byte offsets
            let mut run: Vec<(usize, usize, char)> = Vec::new();
            while let Some(&(idx, c)) = iter.peek() {
                if is_cjk(c) {
                    iter.next();
                    run.push((idx, idx + c.len_utf8(), c));
                } else {
                    break;
                }
            }
            if do_cjk_bigrams && run.len() >= 2 {
                for pair in run.windows(2) {
                    let mut bigram = String::with_capacity(8);
                    bigram.push(pair[0].2);
                    bigram.push(pair[1].2);
                    tokens.push(Token {
                        offset_from: pair[0].0,
                        offset_to: pair[1].1,
                        position,
                        text: bigram,
                        position_length: 1,
                    });
                    position += 1;
                }
            } else {
                for (from, to, c) in run {
                    tokens.push(Token {
                        offset_from: from,
                        offset_to: to,
                        position,
                        text: c.to_string(),
                        position_length: 1,
                    });
                    position += 1;
                }
            }
        } else if ch.is_alphanumeric() || is_combining_mark(ch) {
            let mut end = start;
            while let Some(&(idx, c)) = iter.peek() {
                if !is_cjk(c) && (c.is_alphanumeric() || is_combining_mark(c)) {
                    iter.next();
                    end = idx + c.len_utf8();
                } else {
                    break;
                }
            }

            let slice = &text[start..end];
            // Fast path for pure ASCII lowercase alphanumeric words
            let nfkc: Cow<'_, str> = if slice.is_ascii() {
                Cow::Borrowed(slice)
            } else {
                Cow::Owned(slice.nfkc().collect::<String>())
            };

            let lowered = lowercase_turkish_aware(&nfkc, turkish_mode);
            let surface = if do_fold {
                fold_diacritics(&lowered)
            } else {
                lowered.clone()
            };

            if surface.is_empty() || surface.len() > MAX_TOKEN_BYTES {
                continue;
            }

            tokens.push(Token {
                offset_from: start,
                offset_to: end,
                position,
                text: surface.clone(),
                position_length: 1,
            });

            if let Some(stemmer) = stemmer {
                // Only stem alphabetic words of length >= 3 (avoid mangling numbers / 2-letter codes)
                if lowered.chars().count() >= 3 && lowered.chars().all(|c| c.is_alphabetic()) {
                    let stemmed_raw = stemmer.stem(&lowered);
                    let stemmed = if do_fold {
                        fold_diacritics(&stemmed_raw)
                    } else {
                        stemmed_raw.into_owned()
                    };
                    if !stemmed.is_empty()
                        && stemmed.len() <= MAX_TOKEN_BYTES
                        && stemmed != surface
                    {
                        tokens.push(Token {
                            offset_from: start,
                            offset_to: end,
                            position,
                            text: stemmed,
                            position_length: 1,
                        });
                    }
                }
            }

            position += 1;
        } else {
            iter.next();
        }
    }

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_lowercasing_and_diacritic_folding() {
        assert_eq!(lowercase_turkish_aware("İSTANBUL", true), "istanbul");
        assert_eq!(lowercase_turkish_aware("IĞDIR", true), "ığdır");
        assert_eq!(fold_diacritics(&lowercase_turkish_aware("İSTANBUL", true)), "istanbul");
        assert_eq!(fold_diacritics(&lowercase_turkish_aware("IĞDIR", true)), "igdir");
        assert_eq!(
            normalize_fold_word("Şanlıurfa"),
            "sanliurfa"
        );
        assert_eq!(normalize_fold_word("Çiçek"), "cicek");
        assert_eq!(normalize_fold_word("Güneş"), "gunes");
        assert_eq!(normalize_fold_word("Öğrenci"), "ogrenci");
        assert_eq!(normalize_fold_word("café"), "cafe");
        assert_eq!(normalize_fold_word("España"), "espana");
        assert_eq!(normalize_fold_word("Straße"), "strasse");
    }

    #[test]
    fn nfkc_fullwidth_and_ligatures() {
        let tok = KestrelTokenizer::folded_only();
        let tokens = tok.tokenize_with_lang("Ｒｕｓｔ ﬁle", Some("en"));
        let texts: Vec<_> = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, vec!["rust", "file"]);
    }

    #[test]
    fn turkish_stemming_emits_surface_and_stem_at_same_position() {
        let tok = KestrelTokenizer::default();
        let tokens = tok.tokenize_with_lang("İstanbul kitaplarımız", Some("tr"));
        assert!(tokens.iter().any(|t| t.text == "istanbul" && t.position == 0));
        let pos1: Vec<_> = tokens
            .iter()
            .filter(|t| t.position == 1)
            .map(|t| t.text.as_str())
            .collect();
        assert!(pos1.contains(&"kitaplarimiz"), "got {pos1:?}");
        assert!(pos1.contains(&"kitap"), "got {pos1:?}");
    }

    #[test]
    fn cjk_bigram_tokenization() {
        let tok = KestrelTokenizer::default();
        let tokens = tok.tokenize_with_lang("東京都渋谷区 Rust 本", Some("ja"));
        let texts: Vec<_> = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["東京", "京都", "都渋", "渋谷", "谷区", "rust", "本"]
        );
    }

    #[test]
    fn german_and_english_stemming() {
        let tok = KestrelTokenizer::default();
        let de = tok.tokenize_with_lang("Häuser", Some("de"));
        let de_texts: Vec<_> = de.iter().map(|t| t.text.as_str()).collect();
        assert!(de_texts.contains(&"hauser"));
        assert!(de_texts.contains(&"haus"));

        let en = tok.tokenize_with_lang("running engines", Some("en"));
        let en_texts: Vec<_> = en.iter().map(|t| t.text.as_str()).collect();
        assert!(en_texts.contains(&"running"));
        assert!(en_texts.contains(&"run"));
    }
}
