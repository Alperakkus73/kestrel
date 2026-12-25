use std::net::{Ipv4Addr, Ipv6Addr};

use crate::browser::NavAction;

/// Known schemes treated as direct navigation targets in the omnibox.
const EXPLICIT_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "kestrel://",
    "about:",
    "data:",
    "file://",
];

/// Classifies raw omnibox input into either a direct URL navigation (`NavAction::LoadUrl`)
/// or a Kestrel search engine query (`NavAction::SearchQuery`).
///
/// Rules:
/// - Empty or whitespace-only input returns `NavAction::SearchQuery("")`.
/// - Explicit schemes (`http://`, `https://`, `kestrel://`, `about:`, `data:`, `file://`)
///   return `NavAction::LoadUrl` directly (case-insensitive scheme detection).
/// - Any input containing whitespace (after trimming) is treated as a search query.
/// - `localhost`, IPv4 addresses, and bracketed IPv6 literals default to `http://`.
/// - Valid domain-like hostnames (containing at least one dot and a valid ASCII alphabetic TLD
///   of length >= 2, optionally with `:port` and `/path`) default to `https://`.
/// - Everything else is classified as a search query.
pub fn classify_omnibox_input(raw: &str) -> NavAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return NavAction::SearchQuery(String::new());
    }

    let lower = trimmed.to_ascii_lowercase();
    for scheme in EXPLICIT_SCHEMES {
        if lower.starts_with(scheme) {
            return NavAction::LoadUrl(trimmed.to_string());
        }
    }

    // Any embedded whitespace means the user is typing a query, not a bare URL.
    if trimmed.chars().any(char::is_whitespace) {
        return NavAction::SearchQuery(trimmed.to_string());
    }

    // Extract authority before the first path/query/fragment delimiter.
    let authority_end = trimmed
        .find(['/', '?', '#'])
        .unwrap_or(trimmed.len());
    let authority = &trimmed[..authority_end];
    if authority.is_empty() {
        return NavAction::SearchQuery(trimmed.to_string());
    }

    // Strip optional userinfo (`user@host`).
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return NavAction::SearchQuery(trimmed.to_string());
    }

    // Bracketed IPv6 literal, e.g. `[::1]` or `[::1]:8080`.
    if let Some(rest) = host_port.strip_prefix('[') {
        if let Some((ip_str, after_bracket)) = rest.split_once(']') {
            let port_valid = after_bracket.is_empty()
                || after_bracket
                    .strip_prefix(':')
                    .is_some_and(is_valid_port);
            if port_valid && ip_str.parse::<Ipv6Addr>().is_ok() {
                return NavAction::LoadUrl(format!("http://{trimmed}"));
            }
        }
        return NavAction::SearchQuery(trimmed.to_string());
    }

    // Split optional `:port`.
    let (host, port_opt) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };

    if let Some(port) = port_opt {
        if !is_valid_port(port) {
            return NavAction::SearchQuery(trimmed.to_string());
        }
    }

    // `localhost` -> http://
    if host.eq_ignore_ascii_case("localhost") {
        return NavAction::LoadUrl(format!("http://{trimmed}"));
    }

    // IPv4 literal -> http://
    if host.parse::<Ipv4Addr>().is_ok() {
        return NavAction::LoadUrl(format!("http://{trimmed}"));
    }

    // Domain name validation: at least two labels, valid hostname characters, valid TLD.
    if is_probable_domain(host) {
        return NavAction::LoadUrl(format!("https://{trimmed}"));
    }

    NavAction::SearchQuery(trimmed.to_string())
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_probable_domain(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }

    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }

    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
            return false;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
    }

    // Last label (TLD) must be >= 2 ASCII letters OR valid Punycode (`xn--...`).
    let tld = labels[labels.len() - 1];
    let is_punycode_tld = tld.len() > 4
        && tld[..4].eq_ignore_ascii_case("xn--")
        && tld[4..].bytes().all(|b| b.is_ascii_alphanumeric());
    let is_alpha_tld = tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic());

    is_alpha_tld || is_punycode_tld
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_schemes_are_loaded_as_urls() {
        assert_eq!(
            classify_omnibox_input("https://rust-lang.org"),
            NavAction::LoadUrl("https://rust-lang.org".into())
        );
        assert_eq!(
            classify_omnibox_input("  HTTP://Example.com/test  "),
            NavAction::LoadUrl("HTTP://Example.com/test".into())
        );
        assert_eq!(
            classify_omnibox_input("kestrel://home"),
            NavAction::LoadUrl("kestrel://home".into())
        );
        assert_eq!(
            classify_omnibox_input("about:blank"),
            NavAction::LoadUrl("about:blank".into())
        );
    }

    #[test]
    fn bare_domains_upgrade_to_https() {
        assert_eq!(
            classify_omnibox_input("example.com"),
            NavAction::LoadUrl("https://example.com".into())
        );
        assert_eq!(
            classify_omnibox_input("en.wikipedia.org/wiki/Rust_(programming_language)"),
            NavAction::LoadUrl("https://en.wikipedia.org/wiki/Rust_(programming_language)".into())
        );
        assert_eq!(
            classify_omnibox_input("docs.rs:443/taffy/latest"),
            NavAction::LoadUrl("https://docs.rs:443/taffy/latest".into())
        );
        assert_eq!(
            classify_omnibox_input("sub-domain.example.co.uk/path?a=1#top"),
            NavAction::LoadUrl("https://sub-domain.example.co.uk/path?a=1#top".into())
        );
    }

    #[test]
    fn localhost_and_ips_upgrade_to_http() {
        assert_eq!(
            classify_omnibox_input("localhost"),
            NavAction::LoadUrl("http://localhost".into())
        );
        assert_eq!(
            classify_omnibox_input("localhost:8080/search?q=rust"),
            NavAction::LoadUrl("http://localhost:8080/search?q=rust".into())
        );
        assert_eq!(
            classify_omnibox_input("127.0.0.1:3000"),
            NavAction::LoadUrl("http://127.0.0.1:3000".into())
        );
        assert_eq!(
            classify_omnibox_input("[::1]:8080/health"),
            NavAction::LoadUrl("http://[::1]:8080/health".into())
        );
    }

    #[test]
    fn search_queries_are_classified_correctly() {
        assert_eq!(
            classify_omnibox_input("rust browser engine"),
            NavAction::SearchQuery("rust browser engine".into())
        );
        assert_eq!(
            classify_omnibox_input("example.com login"),
            NavAction::SearchQuery("example.com login".into())
        );
        assert_eq!(
            classify_omnibox_input("3.14159"),
            NavAction::SearchQuery("3.14159".into())
        );
        assert_eq!(
            classify_omnibox_input("rust"),
            NavAction::SearchQuery("rust".into())
        );
        assert_eq!(
            classify_omnibox_input(".gitignore"),
            NavAction::SearchQuery(".gitignore".into())
        );
        assert_eq!(
            classify_omnibox_input("foo..bar.com"),
            NavAction::SearchQuery("foo..bar.com".into())
        );
        assert_eq!(
            classify_omnibox_input("   "),
            NavAction::SearchQuery(String::new())
        );
    }
}
