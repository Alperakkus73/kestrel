//! Boilerplate-free HTML5 content extractor powered by `html5ever` over a flat Arena DOM,
//! plus XML `sitemap.xml` / `<sitemapindex>` parser and 64-bit SimHash fingerprinting.

use std::borrow::Cow;
use std::cell::RefCell;

use ahash::AHashSet;
use html5ever::interface::{
    Attribute, ElemName, ElementFlags, NextParserState, NodeOrText, QualName, QuirksMode, TreeSink,
};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{parse_document, ParseOpts};
use kestrel_types::CrawledDocument;
use markup5ever::{LocalName, Namespace};
use url::Url;
use xxhash_rust::xxh3::xxh3_64;

/// Directives parsed from `<meta name="robots">` / `<meta name="kestrelbot">` or `X-Robots-Tag`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RobotsMeta {
    pub noindex: bool,
    pub nofollow: bool,
}

impl RobotsMeta {
    /// Merge two directive sets conservatively (if either specifies `noindex`/`nofollow`, honor it).
    pub fn merge(self, other: Self) -> Self {
        Self {
            noindex: self.noindex || other.noindex,
            nofollow: self.nofollow || other.nofollow,
        }
    }
}

/// Parse a comma/whitespace-separated robots directive value (e.g., `"noindex, nofollow"` or `"none"`).
pub fn parse_robots_directives(value: &str) -> RobotsMeta {
    let mut meta = RobotsMeta::default();
    for token in value.split([',', ';', ' ', '\t', '\r', '\n']) {
        let lower = token.trim().to_ascii_lowercase();
        match lower.as_str() {
            "noindex" => meta.noindex = true,
            "nofollow" => meta.nofollow = true,
            "none" => {
                meta.noindex = true;
                meta.nofollow = true;
            }
            _ => {}
        }
    }
    meta
}

/// An outgoing hyperlink extracted with its anchor text for PageRank and anchor-text indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLink {
    pub href: String,
    pub anchor_text: String,
    pub rel_nofollow: bool,
}

/// Structured content extracted from an HTML5 page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedPage {
    pub title: String,
    pub meta_description: String,
    pub canonical_url: Option<String>,
    pub lang: String,
    pub robots_meta: RobotsMeta,
    pub headings: Vec<String>,
    pub body_text: String,
    pub links: Vec<ExtractedLink>,
}

impl ExtractedPage {
    /// Convert this extracted page into a canonical [`CrawledDocument`] ready for indexing.
    pub fn into_crawled_document(
        &self,
        url: &str,
        domain: &str,
        status_code: u16,
        fetched_at_unix: u64,
        content_length: u64,
        normalized_outgoing_links: Vec<String>,
    ) -> CrawledDocument {
        let hash_input = if self.body_text.is_empty() {
            self.title.as_str()
        } else {
            self.body_text.as_str()
        };
        let content_hash = xxh3_64(hash_input.as_bytes());
        let simhash = compute_simhash(&self.title, &self.body_text);

        CrawledDocument {
            url: url.to_string(),
            canonical_url: self.canonical_url.clone(),
            domain: domain.to_string(),
            title: self.title.clone(),
            meta_description: self.meta_description.clone(),
            headings: self.headings.clone(),
            body_text: self.body_text.clone(),
            outgoing_links: normalized_outgoing_links,
            lang: self.lang.clone(),
            content_hash,
            simhash,
            status_code,
            fetched_at_unix,
            content_length,
        }
    }
}

/// Boilerplate-free HTML5 content & link extractor built on `html5ever`.
#[derive(Debug, Clone)]
pub struct ContentExtractor {
    /// Maximum characters retained in `body_text` per document (default: 200_000).
    pub max_body_chars: usize,
    /// Maximum outgoing links extracted per document (default: 500).
    pub max_links: usize,
    /// Maximum headings extracted per document (default: 64).
    pub max_headings: usize,
}

impl Default for ContentExtractor {
    fn default() -> Self {
        Self {
            max_body_chars: 200_000,
            max_links: 500,
            max_headings: 64,
        }
    }
}

impl ContentExtractor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse `html` using `html5ever` and extract boilerplate-free content, metadata,
    /// robots directives, headings, language, and `(href, anchor_text)` pairs.
    pub fn extract(&self, html: &str, page_url: &Url) -> ExtractedPage {
        let sink = ArenaSink::new();
        let dom = parse_document(sink, ParseOpts::default())
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .expect("in-memory HTML parsing cannot fail I/O");

        let mut title = String::new();
        let mut meta_description = String::new();
        let mut og_description = String::new();
        let mut canonical_url: Option<String> = None;
        let mut html_lang: Option<String> = None;
        let mut meta_lang: Option<String> = None;
        let mut base_url: Option<Url> = None;
        let mut robots_meta = RobotsMeta::default();

        // Pass 1: Collect document-level metadata (<html lang>, <base>, <title>, <meta>, <link>).
        for node in &dom.nodes {
            if let NodeData::Element {
                ref tag_lower,
                ref attrs,
                ..
            } = node.data
            {
                match tag_lower.as_str() {
                    "html" => {
                        if html_lang.is_none() {
                            if let Some(lang) = get_attr(attrs, "lang") {
                                if let Some(norm) = normalize_lang_tag(lang) {
                                    html_lang = Some(norm);
                                }
                            }
                        }
                    }
                    "base" => {
                        if base_url.is_none() {
                            if let Some(href) = get_attr(attrs, "href") {
                                if let Ok(resolved) = page_url.join(href.trim()) {
                                    base_url = Some(resolved);
                                }
                            }
                        }
                    }
                    "title" => {
                        if title.is_empty() {
                            let raw = dom.collect_plain_text(node.id);
                            let cleaned = collapse_whitespace(&raw);
                            if !cleaned.is_empty() {
                                title = cleaned;
                            }
                        }
                    }
                    "meta" => {
                        let content = get_attr(attrs, "content").unwrap_or("").trim();
                        if content.is_empty() {
                            continue;
                        }
                        if let Some(name) = get_attr(attrs, "name") {
                            let name_lower = name.trim().to_ascii_lowercase();
                            match name_lower.as_str() {
                                "description" if meta_description.is_empty() => {
                                    meta_description = collapse_whitespace(content);
                                }
                                "robots" | "kestrelbot" => {
                                    robots_meta = robots_meta.merge(parse_robots_directives(content));
                                }
                                _ => {}
                            }
                        }
                        if let Some(prop) = get_attr(attrs, "property") {
                            if prop.eq_ignore_ascii_case("og:description")
                                && og_description.is_empty()
                            {
                                og_description = collapse_whitespace(content);
                            }
                        }
                        if let Some(equiv) = get_attr(attrs, "http-equiv") {
                            if equiv.eq_ignore_ascii_case("content-language") && meta_lang.is_none()
                            {
                                if let Some(norm) = normalize_lang_tag(content) {
                                    meta_lang = Some(norm);
                                }
                            }
                        }
                    }
                    "link" if canonical_url.is_none() => {
                        if let Some(rel) = get_attr(attrs, "rel") {
                            let is_canonical = rel
                                .split_whitespace()
                                .any(|t| t.eq_ignore_ascii_case("canonical"));
                            if is_canonical {
                                if let Some(href) = get_attr(attrs, "href") {
                                    let effective_base = base_url.as_ref().unwrap_or(page_url);
                                    if let Ok(resolved) = effective_base.join(href.trim()) {
                                        if resolved.scheme() == "http"
                                            || resolved.scheme() == "https"
                                        {
                                            canonical_url = Some(resolved.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if meta_description.is_empty() {
            meta_description = og_description;
        }

        let effective_base = base_url.as_ref().unwrap_or(page_url);

        // Locate <body> (or fall back to root document node 0).
        let root_id = dom
            .nodes
            .iter()
            .find(|n| matches!(&n.data, NodeData::Element { tag_lower, .. } if tag_lower == "body"))
            .map(|n| n.id)
            .unwrap_or(0);

        // Pass 2: Extract boilerplate-free headings (h1-h3) and main body text.
        let mut headings: Vec<String> = Vec::new();
        let mut seen_headings: AHashSet<String> = AHashSet::new();
        let mut body_buf = String::with_capacity(2048);

        self.walk_content(
            &dom,
            root_id,
            &mut body_buf,
            &mut headings,
            &mut seen_headings,
        );

        let body_text = truncate_chars(&collapse_whitespace(&body_buf), self.max_body_chars);

        // Fallback title to first heading if `<title>` was missing.
        if title.is_empty() {
            if let Some(h1) = headings.first() {
                title = h1.clone();
            }
        }

        // Pass 3: Extract outgoing `(href, anchor_text)` pairs (skipping only script/style/template/svg).
        let mut links: Vec<ExtractedLink> = Vec::new();
        if !robots_meta.nofollow {
            let mut seen_link_keys: AHashSet<(String, String)> = AHashSet::new();
            self.walk_links(
                &dom,
                root_id,
                effective_base,
                &mut links,
                &mut seen_link_keys,
            );
        }

        let lang = html_lang
            .or(meta_lang)
            .unwrap_or_else(|| detect_language_heuristic(&title, &body_text));

        ExtractedPage {
            title,
            meta_description,
            canonical_url,
            lang,
            robots_meta,
            headings,
            body_text,
            links,
        }
    }

    fn walk_content(
        &self,
        dom: &ArenaDom,
        node_id: usize,
        body_buf: &mut String,
        headings: &mut Vec<String>,
        seen_headings: &mut AHashSet<String>,
    ) {
        if body_buf.len() >= self.max_body_chars.saturating_mul(4) {
            return;
        }
        let node = &dom.nodes[node_id];
        match &node.data {
            NodeData::Text(text) => {
                if !text.trim().is_empty() {
                    if !body_buf.is_empty() && !body_buf.ends_with(char::is_whitespace) {
                        body_buf.push(' ');
                    }
                    body_buf.push_str(text);
                }
            }
            NodeData::Element {
                tag_lower, attrs, ..
            } => {
                if is_boilerplate_element(tag_lower, attrs) {
                    return;
                }

                // Collect h1..h3 headings cleanly.
                if matches!(tag_lower.as_str(), "h1" | "h2" | "h3")
                    && headings.len() < self.max_headings
                {
                    let h_text = collapse_whitespace(&dom.collect_visible_text(node_id));
                    if !h_text.is_empty() && seen_headings.insert(h_text.clone()) {
                        headings.push(h_text);
                    }
                }

                let is_block = is_block_tag(tag_lower);
                if is_block && !body_buf.is_empty() && !body_buf.ends_with(' ') {
                    body_buf.push(' ');
                }

                for &child_id in &node.children {
                    self.walk_content(dom, child_id, body_buf, headings, seen_headings);
                }

                if is_block && !body_buf.is_empty() && !body_buf.ends_with(' ') {
                    body_buf.push(' ');
                }
            }
            NodeData::Document => {
                for &child_id in &node.children {
                    self.walk_content(dom, child_id, body_buf, headings, seen_headings);
                }
            }
            NodeData::Comment => {}
        }
    }

    fn walk_links(
        &self,
        dom: &ArenaDom,
        node_id: usize,
        base_url: &Url,
        links: &mut Vec<ExtractedLink>,
        seen_keys: &mut AHashSet<(String, String)>,
    ) {
        if links.len() >= self.max_links {
            return;
        }
        let node = &dom.nodes[node_id];
        match &node.data {
            NodeData::Element {
                tag_lower, attrs, ..
            } => {
                if is_non_link_container(tag_lower) || is_cookie_banner(attrs) {
                    return;
                }
                if tag_lower == "a" {
                    if let Some(raw_href) = get_attr(attrs, "href") {
                        let trimmed = raw_href.trim();
                        if !trimmed.is_empty() && !trimmed.starts_with('#') {
                            if let Ok(resolved) = base_url.join(trimmed) {
                                if resolved.scheme() == "http" || resolved.scheme() == "https" {
                                    let rel_nofollow = get_attr(attrs, "rel").is_some_and(|rel| {
                                        rel.split_whitespace()
                                            .any(|t| t.eq_ignore_ascii_case("nofollow"))
                                    });
                                    let mut anchor =
                                        collapse_whitespace(&dom.collect_visible_text(node_id));
                                    if anchor.is_empty() {
                                        if let Some(title_attr) = get_attr(attrs, "title") {
                                            anchor = collapse_whitespace(title_attr);
                                        }
                                    }
                                    let anchor = truncate_chars(&anchor, 200);
                                    let href_str = resolved.to_string();
                                    let key = (href_str.clone(), anchor.clone());
                                    if seen_keys.insert(key) {
                                        links.push(ExtractedLink {
                                            href: href_str,
                                            anchor_text: anchor,
                                            rel_nofollow,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    return;
                }
                for &child_id in &node.children {
                    self.walk_links(dom, child_id, base_url, links, seen_keys);
                }
            }
            NodeData::Document => {
                for &child_id in &node.children {
                    self.walk_links(dom, child_id, base_url, links, seen_keys);
                }
            }
            NodeData::Text(_) | NodeData::Comment => {}
        }
    }
}

/// Elements skipped when extracting main content (scripts, styles, nav, header, footer, aside, cookie banners).
fn is_boilerplate_element(tag: &str, attrs: &[(String, String)]) -> bool {
    if matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "canvas"
            | "iframe"
            | "object"
            | "embed"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "menu"
            | "head"
    ) {
        return true;
    }

    // Hidden attributes or inline CSS hiding.
    if has_attr(attrs, "hidden") {
        return true;
    }
    if let Some(aria_hidden) = get_attr(attrs, "aria-hidden") {
        if aria_hidden.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    if let Some(style) = get_attr(attrs, "style") {
        let compact: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if compact.contains("display:none") || compact.contains("visibility:hidden") {
            return true;
        }
    }

    // ARIA landmark roles corresponding to navigation/chrome.
    if let Some(role) = get_attr(attrs, "role") {
        let role_lower = role.trim().to_ascii_lowercase();
        if matches!(
            role_lower.as_str(),
            "navigation" | "banner" | "contentinfo" | "complementary"
        ) {
            return true;
        }
    }

    is_cookie_banner(attrs)
}

fn is_non_link_container(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "noscript" | "template" | "svg" | "head"
    )
}

const COOKIE_BANNER_MARKERS: &[&str] = &[
    "cookie-banner",
    "cookie_banner",
    "cookiebanner",
    "cookie-consent",
    "cookie_consent",
    "cookieconsent",
    "cookie-notice",
    "cookie-modal",
    "cookie-popup",
    "cookie-bar",
    "cookie-wall",
    "gdpr-banner",
    "gdpr-consent",
    "consent-banner",
    "consent-modal",
    "onetrust",
    "cc-banner",
    "cc-window",
];

fn is_cookie_banner(attrs: &[(String, String)]) -> bool {
    for key in ["id", "class", "data-testid"] {
        if let Some(val) = get_attr(attrs, key) {
            let lower = val.to_ascii_lowercase();
            if COOKIE_BANNER_MARKERS.iter().any(|m| lower.contains(m)) {
                return true;
            }
        }
    }
    false
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "br"
            | "hr"
            | "blockquote"
            | "pre"
            | "dt"
            | "dd"
            | "figcaption"
    )
}

fn get_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn has_attr(attrs: &[(String, String)], name: &str) -> bool {
    attrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn normalize_lang_tag(raw: &str) -> Option<String> {
    let first = raw.split([',', ';']).next()?.trim();
    let primary = first.split(['-', '_']).next()?.trim().to_ascii_lowercase();
    if (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(primary)
    } else {
        None
    }
}

fn detect_language_heuristic(title: &str, body: &str) -> String {
    let sample = format!("{title} {body}");
    let mut turkish_hits = 0usize;
    let mut kana_hits = 0usize;
    let mut hangul_hits = 0usize;
    let mut cyrillic_hits = 0usize;
    let mut arabic_hits = 0usize;
    let mut cjk_hits = 0usize;

    for ch in sample.chars().take(1500) {
        match ch {
            'ğ' | 'Ğ' | 'ş' | 'Ş' | 'ı' | 'İ' => turkish_hits += 1,
            '\u{3040}'..='\u{30ff}' => kana_hits += 1,
            '\u{ac00}'..='\u{d7af}' => hangul_hits += 1,
            '\u{0400}'..='\u{04ff}' => cyrillic_hits += 1,
            '\u{0600}'..='\u{06ff}' => arabic_hits += 1,
            '\u{4e00}'..='\u{9fff}' => cjk_hits += 1,
            _ => {}
        }
    }

    if kana_hits >= 3 {
        "ja".to_string()
    } else if hangul_hits >= 3 {
        "ko".to_string()
    } else if arabic_hits >= 5 {
        "ar".to_string()
    } else if cyrillic_hits >= 5 {
        "ru".to_string()
    } else if cjk_hits >= 5 {
        "zh".to_string()
    } else if turkish_hits >= 2 {
        "tr".to_string()
    } else {
        "en".to_string()
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(4096));
    let mut in_ws = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_ws {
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// Compute a deterministic 64-bit weighted token-shingle SimHash fingerprint.
pub fn compute_simhash(title: &str, body: &str) -> u64 {
    let mut weights = [0i64; 64];
    let mut tokens: Vec<String> = Vec::new();

    for word in title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
    {
        let lowered = word.to_lowercase();
        accumulate_simhash(&mut weights, xxh3_64(lowered.as_bytes()), 3);
        tokens.push(lowered);
    }

    for word in body
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .take(2048)
    {
        let lowered = word.to_lowercase();
        accumulate_simhash(&mut weights, xxh3_64(lowered.as_bytes()), 1);
        tokens.push(lowered);
    }

    // Add 3-token shingles for phrase-level near-duplicate sensitivity.
    for shingle in tokens.windows(3) {
        let joined = format!("{} {} {}", shingle[0], shingle[1], shingle[2]);
        accumulate_simhash(&mut weights, xxh3_64(joined.as_bytes()), 2);
    }

    let mut fingerprint = 0u64;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fingerprint |= 1u64 << bit;
        }
    }
    fingerprint
}

fn accumulate_simhash(weights: &mut [i64; 64], hash: u64, weight: i64) {
    for (bit, slot) in weights.iter_mut().enumerate() {
        if (hash >> bit) & 1 == 1 {
            *slot += weight;
        } else {
            *slot -= weight;
        }
    }
}

// ---------------------------------------------------------------------------
// Sitemap XML & Sitemap Index Parser
// ---------------------------------------------------------------------------

/// A single `<url>` entry parsed from a standard `sitemap.xml`.
#[derive(Debug, Clone, PartialEq)]
pub struct SitemapUrl {
    pub loc: String,
    pub lastmod: Option<String>,
    pub priority: Option<f32>,
}

/// Parsed XML sitemap result (either a `<urlset>` or a `<sitemapindex>`).
#[derive(Debug, Clone, PartialEq)]
pub enum SitemapDocument {
    UrlSet(Vec<SitemapUrl>),
    Index(Vec<String>),
}

/// Parse a `sitemap.xml` or `<sitemapindex>` XML document into discovered URLs or child sitemaps.
pub fn parse_sitemap_xml(xml: &str) -> SitemapDocument {
    let lower = xml.to_ascii_lowercase();
    if lower.contains("<sitemapindex") {
        let mut child_sitemaps = Vec::new();
        for block in extract_tag_blocks(xml, "sitemap") {
            if let Some(loc) = extract_tag_text(block, "loc") {
                let decoded = unescape_xml(&loc);
                let trimmed = decoded.trim();
                if !trimmed.is_empty() {
                    child_sitemaps.push(trimmed.to_string());
                }
            }
        }
        return SitemapDocument::Index(child_sitemaps);
    }

    let mut urls = Vec::new();
    for block in extract_tag_blocks(xml, "url") {
        if let Some(loc) = extract_tag_text(block, "loc") {
            let decoded = unescape_xml(&loc);
            let trimmed = decoded.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lastmod = extract_tag_text(block, "lastmod").map(|s| unescape_xml(s.trim()));
            let priority = extract_tag_text(block, "priority")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .filter(|p| p.is_finite() && (0.0..=1.0).contains(p));
            urls.push(SitemapUrl {
                loc: trimmed.to_string(),
                lastmod,
                priority,
            });
        }
    }

    // Fallback: if no `<url>` wrappers were matched, extract bare `<loc>` tags directly.
    if urls.is_empty() {
        for loc in extract_tag_blocks(xml, "loc") {
            let decoded = unescape_xml(strip_cdata(loc).trim());
            if !decoded.is_empty() {
                urls.push(SitemapUrl {
                    loc: decoded,
                    lastmod: None,
                    priority: None,
                });
            }
        }
    }

    SitemapDocument::UrlSet(urls)
}

fn extract_tag_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = xml.to_ascii_lowercase();
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_start) = lower[cursor..].find(&open_prefix) {
        let start = cursor + rel_start;
        let after_name = start + open_prefix.len();
        let next_byte = lower.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            cursor = after_name;
            continue;
        }
        let Some(rel_open_end) = lower[after_name..].find('>') else {
            break;
        };
        let content_start = after_name + rel_open_end + 1;
        let Some(rel_close) = lower[content_start..].find(&close_tag) else {
            break;
        };
        let content_end = content_start + rel_close;
        blocks.push(&xml[content_start..content_end]);
        cursor = content_end + close_tag.len();
    }

    blocks
}

fn extract_tag_text(block: &str, tag: &str) -> Option<String> {
    let inner = extract_tag_blocks(block, tag).into_iter().next()?;
    Some(strip_cdata(inner).trim().to_string())
}

fn strip_cdata(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("<![CDATA[") {
        if let Some(inner) = rest.strip_suffix("]]>") {
            return inner;
        }
    }
    trimmed
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

// ---------------------------------------------------------------------------
// Compact Arena DOM TreeSink for `html5ever 0.29`
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct OwnedElemName(QualName);

impl ElemName for OwnedElemName {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

enum NodeData {
    Document,
    Element {
        qual_name: QualName,
        tag_lower: String,
        attrs: Vec<(String, String)>,
        template_contents: Option<usize>,
        mathml_annotation_xml_integration_point: bool,
    },
    Text(String),
    Comment,
}

struct ArenaNode {
    id: usize,
    parent: Option<usize>,
    children: Vec<usize>,
    data: NodeData,
}

struct ArenaDom {
    nodes: Vec<ArenaNode>,
}

impl ArenaDom {
    fn collect_plain_text(&self, node_id: usize) -> String {
        let mut out = String::new();
        self.collect_text_recursive(node_id, false, &mut out);
        out
    }

    fn collect_visible_text(&self, node_id: usize) -> String {
        let mut out = String::new();
        self.collect_text_recursive(node_id, true, &mut out);
        out
    }

    fn collect_text_recursive(&self, node_id: usize, skip_hidden: bool, out: &mut String) {
        let node = &self.nodes[node_id];
        match &node.data {
            NodeData::Text(t) => {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) && !t.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(t);
            }
            NodeData::Element {
                tag_lower, attrs, ..
            } => {
                if skip_hidden
                    && (matches!(tag_lower.as_str(), "script" | "style" | "noscript" | "template")
                        || has_attr(attrs, "hidden"))
                {
                    return;
                }
                for &child_id in &node.children {
                    self.collect_text_recursive(child_id, skip_hidden, out);
                }
            }
            NodeData::Document => {
                for &child_id in &node.children {
                    self.collect_text_recursive(child_id, skip_hidden, out);
                }
            }
            NodeData::Comment => {}
        }
    }
}

struct ArenaSink {
    nodes: RefCell<Vec<ArenaNode>>,
}

impl ArenaSink {
    fn new() -> Self {
        Self {
            nodes: RefCell::new(vec![ArenaNode {
                id: 0,
                parent: None,
                children: Vec::new(),
                data: NodeData::Document,
            }]),
        }
    }

    fn alloc(&self, data: NodeData) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(ArenaNode {
            id,
            parent: None,
            children: Vec::new(),
            data,
        });
        id
    }

    fn detach_locked(nodes: &mut [ArenaNode], target: usize) {
        if let Some(parent_id) = nodes[target].parent.take() {
            if let Some(pos) = nodes[parent_id].children.iter().position(|&c| c == target) {
                nodes[parent_id].children.remove(pos);
            }
        }
    }
}

impl TreeSink for ArenaSink {
    type Handle = usize;
    type Output = ArenaDom;
    type ElemName<'a> = OwnedElemName;

    fn finish(self) -> Self::Output {
        ArenaDom {
            nodes: self.nodes.into_inner(),
        }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let nodes = self.nodes.borrow();
        match &nodes[*target].data {
            NodeData::Element { qual_name, .. } => OwnedElemName(qual_name.clone()),
            _ => panic!("elem_name called on non-element handle"),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let template_contents = if flags.template {
            Some(self.alloc(NodeData::Document))
        } else {
            None
        };
        let tag_lower = name.local.as_ref().to_ascii_lowercase();
        let attr_pairs: Vec<(String, String)> = attrs
            .into_iter()
            .map(|a| (a.name.local.as_ref().to_ascii_lowercase(), a.value.to_string()))
            .collect();

        self.alloc(NodeData::Element {
            qual_name: name,
            tag_lower,
            attrs: attr_pairs,
            template_contents,
            mathml_annotation_xml_integration_point: flags.mathml_annotation_xml_integration_point,
        })
    }

    fn create_comment(&self, _text: StrTendril) -> Self::Handle {
        self.alloc(NodeData::Comment)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.alloc(NodeData::Comment)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendNode(child_id) => {
                Self::detach_locked(&mut nodes, child_id);
                nodes[child_id].parent = Some(*parent);
                nodes[*parent].children.push(child_id);
            }
            NodeOrText::AppendText(text) => {
                if let Some(&last_child) = nodes[*parent].children.last() {
                    if let NodeData::Text(ref mut existing) = nodes[last_child].data {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(ArenaNode {
                    id,
                    parent: Some(*parent),
                    children: Vec::new(),
                    data: NodeData::Text(text.to_string()),
                });
                nodes[*parent].children.push(id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        let nodes = self.nodes.borrow();
        match &nodes[*target].data {
            NodeData::Element {
                template_contents: Some(id),
                ..
            } => *id,
            _ => panic!("get_template_contents called on non-template element"),
        }
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(parent_id) = nodes[*sibling].parent else {
            return;
        };
        let Some(pos) = nodes[parent_id].children.iter().position(|&c| c == *sibling) else {
            return;
        };

        match new_node {
            NodeOrText::AppendNode(child_id) => {
                Self::detach_locked(&mut nodes, child_id);
                // Re-locate sibling position in case detaching shifted indices in the same parent.
                let pos = nodes[parent_id]
                    .children
                    .iter()
                    .position(|&c| c == *sibling)
                    .unwrap_or(nodes[parent_id].children.len());
                nodes[child_id].parent = Some(parent_id);
                nodes[parent_id].children.insert(pos, child_id);
            }
            NodeOrText::AppendText(text) => {
                if pos > 0 {
                    let prev_id = nodes[parent_id].children[pos - 1];
                    if let NodeData::Text(ref mut existing) = nodes[prev_id].data {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(ArenaNode {
                    id,
                    parent: Some(parent_id),
                    children: Vec::new(),
                    data: NodeData::Text(text.to_string()),
                });
                nodes[parent_id].children.insert(pos, id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let NodeData::Element {
            attrs: ref mut existing,
            ..
        } = nodes[*target].data
        {
            for attr in attrs {
                let key = attr.name.local.as_ref().to_ascii_lowercase();
                if !existing.iter().any(|(k, _)| k == &key) {
                    existing.push((key, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        Self::detach_locked(&mut nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[*node].children);
        for child_id in children {
            nodes[child_id].parent = Some(*new_parent);
            nodes[*new_parent].children.push(child_id);
        }
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Self::Handle) -> bool {
        let nodes = self.nodes.borrow();
        matches!(
            &nodes[*handle].data,
            NodeData::Element {
                mathml_annotation_xml_integration_point: true,
                ..
            }
        )
    }

    fn complete_script(&self, _node: &Self::Handle) -> NextParserState {
        NextParserState::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_boilerplate_nav_header_footer_aside_script_style_and_cookie_banner() {
        let html = r#"<!doctype html>
<html lang="tr-TR">
<head>
  <title>İstanbul Teknoloji Rehberi</title>
  <meta name="description" content="Türkiye'de Rust ve mobil arama motoru geliştirme.">
  <link rel="canonical" href="https://example.tr/rehber">
  <style>.hero { color: red; }</style>
  <script>console.log("tracking payload");</script>
</head>
<body>
  <header>Site Üst Başlık Menüsü</header>
  <nav><a href="/ana-sayfa">Ana Sayfa</a> <a href="/hakkinda">Hakkında</a></nav>
  <div id="cookie-consent-banner" class="cookie-banner">Çerezleri kabul edin!</div>
  <main>
    <h1>Kestrel Arama Motoru</h1>
    <h2>Hızlı ve Bağımsız</h2>
    <p>İstanbul merkezli açık kaynak Rust tarayıcı ve arama motoru.</p>
    <a href="/belgeler/mimari">Mimari Belgeleri</a>
    <a href="/reklam" rel="nofollow">Sponsorlu Link</a>
  </main>
  <aside>Yan Menü Reklamları</aside>
  <footer>Telif Hakkı 2026</footer>
</body>
</html>"#;

        let extractor = ContentExtractor::default();
        let url = Url::parse("https://example.tr/rehber?utm_source=x").unwrap();
        let page = extractor.extract(html, &url);

        assert_eq!(page.title, "İstanbul Teknoloji Rehberi");
        assert_eq!(
            page.meta_description,
            "Türkiye'de Rust ve mobil arama motoru geliştirme."
        );
        assert_eq!(
            page.canonical_url.as_deref(),
            Some("https://example.tr/rehber")
        );
        assert_eq!(page.lang, "tr");
        assert!(!page.robots_meta.noindex);
        assert!(!page.robots_meta.nofollow);
        assert_eq!(
            page.headings,
            vec!["Kestrel Arama Motoru", "Hızlı ve Bağımsız"]
        );

        // Main content is preserved.
        assert!(page.body_text.contains("Kestrel Arama Motoru"));
        assert!(page.body_text.contains("İstanbul merkezli açık kaynak Rust"));

        // Boilerplate is completely stripped!
        assert!(!page.body_text.contains("Site Üst Başlık Menüsü"));
        assert!(!page.body_text.contains("Ana Sayfa"));
        assert!(!page.body_text.contains("Çerezleri kabul edin"));
        assert!(!page.body_text.contains("Yan Menü Reklamları"));
        assert!(!page.body_text.contains("Telif Hakkı 2026"));
        assert!(!page.body_text.contains("tracking payload"));
        assert!(!page.body_text.contains(".hero"));

        // Links & anchor text extracted with nofollow flag preserved.
        let arch_link = page
            .links
            .iter()
            .find(|l| l.href == "https://example.tr/belgeler/mimari")
            .expect("architecture link extracted");
        assert_eq!(arch_link.anchor_text, "Mimari Belgeleri");
        assert!(!arch_link.rel_nofollow);

        let sponsored = page
            .links
            .iter()
            .find(|l| l.href == "https://example.tr/reklam")
            .expect("sponsored link extracted");
        assert!(sponsored.rel_nofollow);
    }

    #[test]
    fn obeys_meta_robots_noindex_and_nofollow() {
        let html = r#"<html><head>
            <title>Secret Draft</title>
            <meta name="robots" content="noindex, nofollow">
        </head><body><p>Private content</p><a href="/next">Next</a></body></html>"#;

        let extractor = ContentExtractor::default();
        let url = Url::parse("https://example.com/draft").unwrap();
        let page = extractor.extract(html, &url);

        assert!(page.robots_meta.noindex);
        assert!(page.robots_meta.nofollow);
        assert!(page.links.is_empty(), "nofollow must suppress extracted links");
    }

    #[test]
    fn parses_sitemap_urlset_and_sitemap_index() {
        let urlset_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/a?x=1&amp;y=2</loc>
    <lastmod>2026-12-20</lastmod>
    <priority>0.9</priority>
  </url>
  <url>
    <loc><![CDATA[https://example.com/b]]></loc>
  </url>
</urlset>"#;

        match parse_sitemap_xml(urlset_xml) {
            SitemapDocument::UrlSet(urls) => {
                assert_eq!(urls.len(), 2);
                assert_eq!(urls[0].loc, "https://example.com/a?x=1&y=2");
                assert_eq!(urls[0].lastmod.as_deref(), Some("2026-12-20"));
                assert_eq!(urls[0].priority, Some(0.9));
                assert_eq!(urls[1].loc, "https://example.com/b");
            }
            other => panic!("expected UrlSet, got {other:?}"),
        }

        let index_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>https://example.com/sitemap-en.xml</loc></sitemap>
  <sitemap><loc>https://example.com/sitemap-tr.xml</loc></sitemap>
</sitemapindex>"#;

        match parse_sitemap_xml(index_xml) {
            SitemapDocument::Index(children) => {
                assert_eq!(
                    children,
                    vec![
                        "https://example.com/sitemap-en.xml",
                        "https://example.com/sitemap-tr.xml"
                    ]
                );
            }
            other => panic!("expected Index, got {other:?}"),
        }
    }
}
