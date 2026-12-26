//! Internal zero-allocation URL, domain/eTLD+1, and RFC 7231 HTTP-date helpers.

use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock timestamp in whole seconds since Unix epoch.
#[inline]
pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Current wall-clock timestamp in milliseconds since Unix epoch.
#[inline]
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Zero-allocation parsed view of an HTTP/HTTPS/WS URL for hot-path matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UrlSlice<'a> {
    pub host: &'a str,
    pub path_and_query: &'a str,
}

/// Extracts `(host, path_and_query)` from a URL string without heap allocation.
#[inline]
pub(crate) fn extract_url_slice(url: &str) -> Option<UrlSlice<'_>> {
    let after_scheme = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else if let Some(rest) = url.strip_prefix("//") {
        rest
    } else {
        let bytes = url.as_bytes();
        if let Some(idx) = find_bytes(bytes, b"://") {
            &url[idx + 3..]
        } else {
            // Reject non-network schemes like data:, blob:, javascript:, about:
            if let Some(colon) = memchr_byte(bytes, b':') {
                let prefix = &url[..colon];
                if prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
                {
                    return None;
                }
            }
            url
        }
    };

    if after_scheme.is_empty() {
        return None;
    }

    // Split authority from path/query/fragment.
    let auth_end = after_scheme
        .bytes()
        .position(|b| b == b'/' || b == b'?' || b == b'#')
        .unwrap_or(after_scheme.len());

    let authority = &after_scheme[..auth_end];
    let rest = &after_scheme[auth_end..];
    let path_and_query = match memchr_byte(rest.as_bytes(), b'#') {
        Some(hash_pos) => &rest[..hash_pos],
        None => rest,
    };

    // Strip optional userinfo (`user:pass@`).
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };

    // Strip optional `:port`, handling bracketed IPv6 literals `[::1]:8080`.
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let close = after_open.find(']')?;
        &after_open[..close]
    } else {
        match host_port.rfind(':') {
            Some(colon) => &host_port[..colon],
            None => host_port,
        }
    };

    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return None;
    }

    Some(UrlSlice {
        host,
        path_and_query,
    })
}

#[inline]
fn memchr_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

#[inline]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len() + 1;
    let mut i = 0;
    while i < limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Curated set of common two-label public suffixes (lowercase) for accurate eTLD+1 checks
/// without pulling in a megabyte-sized PSL bundle.
const TWO_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    "ac.jp",
    "ac.kr",
    "ac.nz",
    "ac.uk",
    "appspot.com",
    "cloudfront.net",
    "co.id",
    "co.il",
    "co.in",
    "co.jp",
    "co.kr",
    "co.nz",
    "co.th",
    "co.uk",
    "co.za",
    "com.ar",
    "com.au",
    "com.br",
    "com.cn",
    "com.co",
    "com.eg",
    "com.es",
    "com.hk",
    "com.mx",
    "com.my",
    "com.ng",
    "com.pe",
    "com.ph",
    "com.pk",
    "com.pl",
    "com.sa",
    "com.sg",
    "com.tr",
    "com.tw",
    "com.ua",
    "com.ve",
    "com.vn",
    "edu.au",
    "edu.br",
    "edu.cn",
    "edu.tr",
    "eu.org",
    "gen.tr",
    "github.io",
    "gov.au",
    "gov.br",
    "gov.cn",
    "gov.tr",
    "gov.uk",
    "herokuapp.com",
    "ne.jp",
    "net.au",
    "net.br",
    "net.cn",
    "net.in",
    "net.tr",
    "netlify.app",
    "or.jp",
    "or.kr",
    "org.au",
    "org.br",
    "org.cn",
    "org.in",
    "org.tr",
    "org.uk",
    "pages.dev",
    "vercel.app",
    "workers.dev",
];

#[inline]
fn is_known_two_label_suffix_ci(suffix: &str) -> bool {
    if suffix.len() > 32 {
        return false;
    }
    let mut buf = [0u8; 32];
    for (dst, src) in buf.iter_mut().zip(suffix.bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = match std::str::from_utf8(&buf[..suffix.len()]) {
        Ok(s) => s,
        Err(_) => return false,
    };
    TWO_LABEL_PUBLIC_SUFFIXES.binary_search(&lower).is_ok()
}

/// Returns `true` if `domain` is a bare TLD or known two-label public suffix
/// (used to reject supercookie `Domain=` attributes like `Domain=com` or `Domain=co.uk`).
pub(crate) fn is_public_suffix(domain: &str) -> bool {
    let trimmed = domain.trim_matches('.');
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        return false;
    }
    if !trimmed.contains('.') {
        // Single-label hosts except `localhost` are TLDs / public suffixes.
        return !trimmed.eq_ignore_ascii_case("localhost");
    }
    is_known_two_label_suffix_ci(trimmed)
}

/// Computes the registrable domain (eTLD+1) of `host` without heap allocation.
///
/// For IP literals or single-label hosts (`localhost`), returns the host itself.
pub(crate) fn registrable_domain(host: &str) -> &str {
    let h = host.trim_end_matches('.');
    if h.is_empty() || h.contains(':') || is_ipv4_literal(h) {
        return h;
    }

    // Locate the last three dot positions from the right.
    let bytes = h.as_bytes();
    let mut dots = [0usize; 3];
    let mut dot_count = 0usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == b'.' {
            dots[dot_count] = i;
            dot_count += 1;
            if dot_count == 3 {
                break;
            }
        }
    }

    if dot_count == 0 {
        return h;
    }
    if dot_count == 1 {
        return h;
    }

    // `last_two` starts right after the second-to-last dot (`dots[1]`).
    let last_two = &h[dots[1] + 1..];
    if is_known_two_label_suffix_ci(last_two) {
        if dot_count == 2 {
            h
        } else {
            &h[dots[2] + 1..]
        }
    } else {
        last_two
    }
}

#[inline]
fn is_ipv4_literal(s: &str) -> bool {
    let mut parts = 0u8;
    for part in s.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if part.parse::<u8>().is_err() {
            return false;
        }
        parts = parts.saturating_add(1);
    }
    parts == 4
}

/// Case-insensitive same-site check using eTLD+1 registrable domains (zero allocation).
#[inline]
pub(crate) fn is_same_site_hosts(host_a: &str, host_b: &str) -> bool {
    let a = host_a.trim_end_matches('.');
    let b = host_b.trim_end_matches('.');
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let reg_a = registrable_domain(a);
    let reg_b = registrable_domain(b);
    !reg_a.is_empty() && reg_a.eq_ignore_ascii_case(reg_b)
}

/// Returns `true` if `host` equals `suffix` or is a subdomain of `suffix` (case-insensitive, zero allocation).
#[inline]
pub(crate) fn host_matches_suffix(host: &str, suffix: &str) -> bool {
    let h = host.trim_end_matches('.');
    let s = suffix.trim_end_matches('.');
    if s.is_empty() || h.len() < s.len() {
        return false;
    }
    let tail = &h[h.len() - s.len()..];
    if !tail.eq_ignore_ascii_case(s) {
        return false;
    }
    h.len() == s.len() || h.as_bytes()[h.len() - s.len() - 1] == b'.'
}

/// Parses an RFC 7231 / RFC 6265 HTTP date into Unix epoch seconds.
///
/// Supports:
/// - IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
/// - RFC 850: `Sunday, 06-Nov-94 08:49:37 GMT`
/// - ANSI C `asctime()`: `Sun Nov  6 08:49:37 1994`
pub(crate) fn parse_http_date(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }

    // Try IMF-fixdate / RFC 850 (contains comma after weekday) or space-delimited tokens.
    let without_day_name = match s.find(',') {
        Some(idx) => s[idx + 1..].trim(),
        None => {
            // Possibly asctime: `Sun Nov  6 08:49:37 1994`
            let tokens: Vec<&str> = s.split_whitespace().collect();
            if tokens.len() == 5 {
                let month = parse_month(tokens[1])?;
                let day: u32 = tokens[2].parse().ok()?;
                let (h, m, sec) = parse_hms(tokens[3])?;
                let year: i64 = tokens[4].parse().ok()?;
                return to_unix_secs(year, month, day, h, m, sec);
            }
            s
        }
    };

    let tokens: Vec<&str> = without_day_name.split_whitespace().collect();
    if tokens.len() >= 4 {
        // IMF-fixdate: `06 Nov 1994 08:49:37 GMT`
        if let (Ok(day), Some(month), Ok(year)) = (
            tokens[0].parse::<u32>(),
            parse_month(tokens[1]),
            tokens[2].parse::<i64>(),
        ) {
            let (h, m, sec) = parse_hms(tokens[3])?;
            return to_unix_secs(normalize_year(year), month, day, h, m, sec);
        }
    }

    if tokens.len() >= 2 && tokens[0].contains('-') {
        // RFC 850: `06-Nov-94 08:49:37 GMT`
        let date_parts: Vec<&str> = tokens[0].split('-').collect();
        if date_parts.len() == 3 {
            let day: u32 = date_parts[0].parse().ok()?;
            let month = parse_month(date_parts[1])?;
            let raw_year: i64 = date_parts[2].parse().ok()?;
            let (h, m, sec) = parse_hms(tokens[1])?;
            return to_unix_secs(normalize_year(raw_year), month, day, h, m, sec);
        }
    }

    None
}

fn normalize_year(year: i64) -> i64 {
    if (0..=69).contains(&year) {
        2000 + year
    } else if (70..=99).contains(&year) {
        1900 + year
    } else {
        year
    }
}

fn parse_month(s: &str) -> Option<u32> {
    if s.len() < 3 {
        return None;
    }
    let m = &s[..3];
    if m.eq_ignore_ascii_case("jan") {
        Some(1)
    } else if m.eq_ignore_ascii_case("feb") {
        Some(2)
    } else if m.eq_ignore_ascii_case("mar") {
        Some(3)
    } else if m.eq_ignore_ascii_case("apr") {
        Some(4)
    } else if m.eq_ignore_ascii_case("may") {
        Some(5)
    } else if m.eq_ignore_ascii_case("jun") {
        Some(6)
    } else if m.eq_ignore_ascii_case("jul") {
        Some(7)
    } else if m.eq_ignore_ascii_case("aug") {
        Some(8)
    } else if m.eq_ignore_ascii_case("sep") {
        Some(9)
    } else if m.eq_ignore_ascii_case("oct") {
        Some(10)
    } else if m.eq_ignore_ascii_case("nov") {
        Some(11)
    } else if m.eq_ignore_ascii_case("dec") {
        Some(12)
    } else {
        None
    }
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some((h, m, sec.min(59)))
}

fn to_unix_secs(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add((hour as u64) * 3600 + (min as u64) * 60 + (sec as u64))?;
    Some(secs)
}

/// Howard Hinnant's civil calendar to days-since-1970-01-01 algorithm.
fn days_from_civil(mut y: i64, m: u32, d: u32) -> i64 {
    if m <= 2 {
        y -= 1;
    }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}
