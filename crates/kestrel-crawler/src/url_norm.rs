//! URL canonicalization, tracking-parameter removal, binary extension filtering,
//! and spider-trap loop detection.

use ahash::AHashMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::{Host, Url};
use xxhash_rust::xxh3::xxh3_64;

/// Configuration for [`UrlNormalizer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlNormalizerConfig {
    /// Maximum allowed length (in bytes) of the normalized URL. Default: `2048`.
    pub max_url_length: usize,
    /// Maximum number of non-empty path segments allowed. Default: `12`.
    pub max_path_depth: usize,
    /// Number of consecutive repetitions of a path-segment pattern that triggers
    /// spider-trap rejection (e.g., `/a/b/a/b/a/b` is 3 repetitions). Default: `3`.
    pub max_repeated_pattern_count: usize,
    /// Maximum non-consecutive occurrences of the exact same segment in one path. Default: `4`.
    pub max_same_segment_occurrences: usize,
    /// Maximum allowed query parameters after stripping tracking parameters. Default: `20`.
    pub max_query_params: usize,
}

impl Default for UrlNormalizerConfig {
    fn default() -> Self {
        Self {
            max_url_length: 2048,
            max_path_depth: 12,
            max_repeated_pattern_count: 3,
            max_same_segment_occurrences: 4,
            max_query_params: 20,
        }
    }
}

/// Reasons a candidate URL can be rejected by [`UrlNormalizer`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UrlRejectionReason {
    #[error("empty or malformed URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported scheme `{0}` (only http/https allowed)")]
    UnsupportedScheme(String),
    #[error("URL is missing a host")]
    MissingHost,
    #[error("URL length {len} exceeds maximum {max}")]
    TooLong { len: usize, max: usize },
    #[error("path depth {depth} exceeds maximum {max}")]
    PathTooDeep { depth: usize, max: usize },
    #[error("spider trap detected: repeated path pattern in `{0}`")]
    SpiderTrapLoop(String),
    #[error("query parameter count {count} exceeds maximum {max}")]
    TooManyQueryParams { count: usize, max: usize },
    #[error("non-HTML/binary file extension `.{0}` skipped")]
    BinaryExtension(String),
}

/// Canonicalized URL ready for deduplication, frontier queuing, and fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedUrl {
    /// Parsed `url::Url` in canonical form.
    pub url: Url,
    /// Canonical string representation (matching `url.as_str()`).
    pub canonical: String,
    /// Lowercased host string (without brackets for IPv6 or port).
    pub host: String,
    /// Normalized origin (`scheme://host[:non-default-port]`).
    pub origin: String,
    /// 64-bit XXH3 hash of `canonical` for O(1) deduplication.
    pub url_hash: u64,
}

/// Exact query parameter keys (lowercased) stripped as tracking/session noise.
const TRACKING_EXACT_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "gbraid",
    "wbraid",
    "dclid",
    "msclkid",
    "twclid",
    "ttclid",
    "li_fat_id",
    "yclid",
    "igshid",
    "ig_rid",
    "si",
    "ref",
    "ref_src",
    "ref_url",
    "referrer",
    "spm",
    "scid",
    "s_kwcid",
    "zanpid",
    "mkt_tok",
    "_ga",
    "_gl",
    "_ke",
    "vero_id",
    "vero_conv",
    "jsessionid",
    "phpsessid",
    "aspsessionid",
    "sessionid",
    "sid",
];

/// Query parameter prefixes (lowercased) stripped as tracking noise.
const TRACKING_PREFIX_PARAMS: &[&str] = &["utm_", "mc_", "pk_", "_hs", "oly_", "hsa_"];

/// File extensions (lowercased, without leading dot) skipped during regular HTML web crawling.
const SKIPPED_BINARY_EXTENSIONS: &[&str] = &[
    // Archives & installers
    "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar", "cab", "zst", "lz4", "exe", "msi",
    "dmg", "pkg", "deb", "rpm", "apk", "aab", "ipa", "iso", "img", "bin", "dll", "so", "dylib",
    "jar", "war", "wasm", "torrent",
    // Video & Audio
    "mp4", "m4v", "mkv", "avi", "mov", "wmv", "webm", "flv", "mpeg", "mpg", "3gp", "ts", "m3u8",
    "mp3", "wav", "ogg", "oga", "flac", "aac", "m4a", "wma", "opus", "mid", "midi",
    // Images & Fonts
    "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "bmp", "tif", "tiff", "avif", "heic",
    "heif", "psd", "ai", "eps", "woff", "woff2", "ttf", "otf", "eot",
    // Documents & Office binaries
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "epub", "mobi",
    "rtf", "csv", "parquet",
    // Non-document web assets
    "css", "js", "mjs", "cjs", "map", "swf",
];

/// Strict URL canonicalizer and spider-trap guard for Kestrel's crawler.
#[derive(Debug, Clone)]
pub struct UrlNormalizer {
    config: UrlNormalizerConfig,
}

impl Default for UrlNormalizer {
    fn default() -> Self {
        Self::new(UrlNormalizerConfig::default())
    }
}

impl UrlNormalizer {
    pub fn new(config: UrlNormalizerConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &UrlNormalizerConfig {
        &self.config
    }

    /// Normalize and validate an absolute URL string for standard web page crawling.
    pub fn normalize(&self, raw: &str) -> Result<NormalizedUrl, UrlRejectionReason> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(UrlRejectionReason::InvalidUrl("empty input".into()));
        }
        let parsed = Url::parse(trimmed)
            .map_err(|e| UrlRejectionReason::InvalidUrl(e.to_string()))?;
        self.normalize_parsed(parsed, false)
    }

    /// Resolve a potentially relative `href` against `base`, then normalize and validate it.
    pub fn normalize_with_base(
        &self,
        base: &Url,
        href: &str,
    ) -> Result<NormalizedUrl, UrlRejectionReason> {
        let trimmed = href.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return Err(UrlRejectionReason::InvalidUrl(
                "empty or fragment-only href".into(),
            ));
        }
        // Reject explicit non-HTTP schemes early before `base.join` interprets them.
        if let Some(colon_idx) = trimmed.find(':') {
            let prefix = &trimmed[..colon_idx];
            if !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
            {
                let scheme_lower = prefix.to_ascii_lowercase();
                if scheme_lower != "http" && scheme_lower != "https" {
                    return Err(UrlRejectionReason::UnsupportedScheme(scheme_lower));
                }
            }
        }
        let joined = base
            .join(trimmed)
            .map_err(|e| UrlRejectionReason::InvalidUrl(e.to_string()))?;
        self.normalize_parsed(joined, false)
    }

    /// Normalize a sitemap URL (permits `.xml` and `.xml.gz` while keeping scheme/length/host checks).
    pub fn normalize_sitemap_url(&self, raw: &str) -> Result<NormalizedUrl, UrlRejectionReason> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(UrlRejectionReason::InvalidUrl("empty sitemap URL".into()));
        }
        let parsed = Url::parse(trimmed)
            .map_err(|e| UrlRejectionReason::InvalidUrl(e.to_string()))?;
        self.normalize_parsed(parsed, true)
    }

    fn normalize_parsed(
        &self,
        mut url: Url,
        allow_sitemap_extensions: bool,
    ) -> Result<NormalizedUrl, UrlRejectionReason> {
        // 1. Strict scheme validation (http/https only).
        let scheme = url.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(UrlRejectionReason::UnsupportedScheme(scheme));
        }

        // 2. Host presence & lowercase canonicalization.
        let host_raw = match url.host() {
            Some(Host::Domain(d)) => {
                let lowered = d.trim_end_matches('.').to_ascii_lowercase();
                if lowered.is_empty() {
                    return Err(UrlRejectionReason::MissingHost);
                }
                lowered
            }
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => return Err(UrlRejectionReason::MissingHost),
        };
        if matches!(url.host(), Some(Host::Domain(_))) {
            url.set_host(Some(&host_raw))
                .map_err(|e| UrlRejectionReason::InvalidUrl(e.to_string()))?;
        }

        // 3. Strip userinfo (credentials must never leak into crawl frontier/index).
        if !url.username().is_empty() {
            let _ = url.set_username("");
        }
        if url.password().is_some() {
            let _ = url.set_password(None);
        }

        // 4. Strip default ports (80 for http, 443 for https).
        if let Some(port) = url.port() {
            if (scheme == "http" && port == 80) || (scheme == "https" && port == 443) {
                let _ = url.set_port(None);
            }
        }

        // 5. Remove fragment.
        url.set_fragment(None);

        // 6. Collapse duplicate slashes in path and ensure non-empty path starts with `/`.
        let collapsed_path = collapse_slashes(url.path());
        url.set_path(&collapsed_path);

        // 7. Extract path segments for depth, binary extension, and spider-trap checks.
        let segments: Vec<&str> = url
            .path()
            .split('/')
            .filter(|seg| !seg.is_empty())
            .collect();

        if segments.len() > self.config.max_path_depth {
            return Err(UrlRejectionReason::PathTooDeep {
                depth: segments.len(),
                max: self.config.max_path_depth,
            });
        }

        if let Some(last_seg) = segments.last() {
            if let Some(ext) = extract_extension(last_seg) {
                let skip = if allow_sitemap_extensions && (ext == "xml" || ext == "gz") {
                    false
                } else {
                    SKIPPED_BINARY_EXTENSIONS.contains(&ext.as_str())
                };
                if skip {
                    return Err(UrlRejectionReason::BinaryExtension(ext));
                }
            }
        }

        if has_spider_trap_loop(
            &segments,
            self.config.max_repeated_pattern_count,
            self.config.max_same_segment_occurrences,
        ) {
            return Err(UrlRejectionReason::SpiderTrapLoop(url.path().to_string()));
        }

        // 8. Strip tracking query parameters and sort remaining query parameters deterministically.
        if url.query().is_some() {
            let mut filtered: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| !is_tracking_param(k))
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();

            if filtered.len() > self.config.max_query_params {
                return Err(UrlRejectionReason::TooManyQueryParams {
                    count: filtered.len(),
                    max: self.config.max_query_params,
                });
            }

            if filtered.is_empty() {
                url.set_query(None);
            } else {
                filtered.sort();
                let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                for (k, v) in filtered {
                    serializer.append_pair(&k, &v);
                }
                let sorted_query = serializer.finish();
                url.set_query(Some(&sorted_query));
            }
        }

        // 9. Enforce maximum URL length cap.
        let canonical = url.as_str().to_string();
        if canonical.len() > self.config.max_url_length {
            return Err(UrlRejectionReason::TooLong {
                len: canonical.len(),
                max: self.config.max_url_length,
            });
        }

        let origin = build_origin(&url);
        let url_hash = xxh3_64(canonical.as_bytes());

        Ok(NormalizedUrl {
            url,
            canonical,
            host: host_raw,
            origin,
            url_hash,
        })
    }
}

/// Build the normalized origin string (`scheme://host[:port]`) for a parsed HTTP(S) URL.
pub fn build_origin(url: &Url) -> String {
    let scheme = url.scheme();
    let host_str = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{scheme}://{host_str}:{port}"),
        None => format!("{scheme}://{host_str}"),
    }
}

fn is_tracking_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if TRACKING_EXACT_PARAMS.contains(&lower.as_str()) {
        return true;
    }
    TRACKING_PREFIX_PARAMS
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn collapse_slashes(path: &str) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(path.len());
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

fn extract_extension(segment: &str) -> Option<String> {
    let dot_idx = segment.rfind('.')?;
    if dot_idx == 0 || dot_idx + 1 >= segment.len() {
        return None;
    }
    let ext = &segment[dot_idx + 1..];
    if ext.len() > 10 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Detects spider traps with repeated path segment cycles like `/a/b/a/b/a/b`,
/// `/a/a/a`, or excessive recurrence of the same path segment.
fn has_spider_trap_loop(
    segments: &[&str],
    max_repeated_pattern_count: usize,
    max_same_segment_occurrences: usize,
) -> bool {
    if segments.len() < 2 {
        return false;
    }

    let lowered: Vec<String> = segments.iter().map(|s| s.to_ascii_lowercase()).collect();

    // Check non-contiguous excessive repetition of any single segment.
    let mut counts: AHashMap<&str, usize> = AHashMap::with_capacity(lowered.len());
    for seg in &lowered {
        let count = counts.entry(seg.as_str()).or_insert(0);
        *count += 1;
        if *count >= max_same_segment_occurrences {
            return true;
        }
    }

    // Check contiguous repeating sub-sequences of length `pattern_len`.
    let n = lowered.len();
    let threshold = max_repeated_pattern_count.max(2);
    for pattern_len in 1..=(n / threshold) {
        for start in 0..=(n - pattern_len * threshold) {
            let pattern = &lowered[start..start + pattern_len];
            let mut repeats = 1usize;
            let mut cursor = start + pattern_len;
            while cursor + pattern_len <= n && &lowered[cursor..cursor + pattern_len] == pattern {
                repeats += 1;
                if repeats >= threshold {
                    return true;
                }
                cursor += pattern_len;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_host_default_port_fragment_and_tracking_params() {
        let norm = UrlNormalizer::default();
        let res = norm
            .normalize(
                "HTTPS://Example.COM:443/Docs//Guide/?utm_source=twitter&z=2&fbclid=abc&a=1&gclid=xyz&ref=home#section-2",
            )
            .expect("valid url");

        assert_eq!(res.canonical, "https://example.com/Docs/Guide/?a=1&z=2");
        assert_eq!(res.host, "example.com");
        assert_eq!(res.origin, "https://example.com");

        let http_res = norm
            .normalize("http://EXAMPLE.ORG:80/page?utm_campaign=spring")
            .expect("valid http");
        assert_eq!(http_res.canonical, "http://example.org/page");
        assert_eq!(http_res.origin, "http://example.org");

        // Non-default port must be preserved.
        let custom_port = norm
            .normalize("http://Example.org:8080/api/page#top")
            .expect("custom port");
        assert_eq!(custom_port.canonical, "http://example.org:8080/api/page");
        assert_eq!(custom_port.origin, "http://example.org:8080");
    }

    #[test]
    fn rejects_non_http_schemes_and_binary_extensions() {
        let norm = UrlNormalizer::default();
        assert!(matches!(
            norm.normalize("ftp://example.com/file.txt"),
            Err(UrlRejectionReason::UnsupportedScheme(_))
        ));
        assert!(matches!(
            norm.normalize("javascript:alert(1)"),
            Err(UrlRejectionReason::UnsupportedScheme(_))
        ));
        assert!(matches!(
            norm.normalize("https://example.com/downloads/archive.ZIP"),
            Err(UrlRejectionReason::BinaryExtension(ext)) if ext == "zip"
        ));
        assert!(matches!(
            norm.normalize("https://example.com/video/movie.mp4"),
            Err(UrlRejectionReason::BinaryExtension(ext)) if ext == "mp4"
        ));
        assert!(matches!(
            norm.normalize("https://example.com/app/setup.exe"),
            Err(UrlRejectionReason::BinaryExtension(ext)) if ext == "exe"
        ));
        // Standard HTML/PHP/extensionless URLs pass.
        assert!(norm.normalize("https://example.com/articles/rust.html").is_ok());
        assert!(norm.normalize("https://example.com/wiki/Istanbul").is_ok());
    }

    #[test]
    fn detects_spider_trap_loops_depth_and_max_length() {
        let norm = UrlNormalizer::default();

        // /a/b/a/b/a/b repeated loop trap
        assert!(matches!(
            norm.normalize("https://example.com/a/b/a/b/a/b"),
            Err(UrlRejectionReason::SpiderTrapLoop(_))
        ));
        // /x/x/x single-segment loop trap
        assert!(matches!(
            norm.normalize("https://example.com/calendar/next/next/next"),
            Err(UrlRejectionReason::SpiderTrapLoop(_))
        ));
        // Path too deep
        let deep = format!(
            "https://example.com/{}",
            (0..15).map(|i| format!("s{i}")).collect::<Vec<_>>().join("/")
        );
        assert!(matches!(
            norm.normalize(&deep),
            Err(UrlRejectionReason::PathTooDeep { .. })
        ));
        // Max URL length (> 2048)
        let long_url = format!("https://example.com/search?q={}", "a".repeat(2100));
        assert!(matches!(
            norm.normalize(&long_url),
            Err(UrlRejectionReason::TooLong { .. })
        ));
        // Normal legitimate path with 2 repetitions (e.g. /en/docs/en/guide is okay under threshold 3)
        assert!(norm
            .normalize("https://example.com/blog/2026/rust/async-crawler")
            .is_ok());
    }

    #[test]
    fn resolves_relative_links_and_rejects_mailto_or_javascript() {
        let norm = UrlNormalizer::default();
        let base = Url::parse("https://docs.example.com/en/v1/index.html").unwrap();
        let resolved = norm
            .normalize_with_base(&base, "../v2/guide.html?utm_medium=nav&b=2&a=1#intro")
            .unwrap();
        assert_eq!(
            resolved.canonical,
            "https://docs.example.com/en/v2/guide.html?a=1&b=2"
        );
        assert!(norm.normalize_with_base(&base, "mailto:hi@example.com").is_err());
        assert!(norm.normalize_with_base(&base, "javascript:void(0)").is_err());
        assert!(norm.normalize_with_base(&base, "#local-anchor").is_err());
    }
}
