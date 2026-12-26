//! RFC 6265 / 6265bis Cookie Jar with privacy-first third-party blocking & CHIPS partitioning.
//!
//! By default ([`ThirdPartyCookiePolicy::Block`]), third-party cookies are neither stored
//! nor transmitted, neutralizing cross-site tracking while keeping first-party logins working.
//! Alternatively, [`ThirdPartyCookiePolicy::Partitioned`] isolates third-party cookies per
//! top-level eTLD+1 site (CHIPS-style) so embedded state cannot correlate users across sites.

use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_types::ResourceType;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::util::{
    is_public_suffix, is_same_site_hosts, now_unix_ms, now_unix_secs, parse_http_date,
    registrable_domain,
};

/// RFC 6265bis `SameSite` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

/// Strategy for handling cookies on cross-site (third-party) requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThirdPartyCookiePolicy {
    /// Reject setting and sending cookies on third-party requests (default for Kestrel privacy).
    #[default]
    Block,
    /// Partition third-party cookies by top-level site (eTLD+1) so state never leaks cross-site.
    Partitioned,
    /// Allow third-party cookies subject only to standard `SameSite` and `Secure` rules.
    Allow,
}

/// Configuration for [`CookieStore`].
#[derive(Debug, Clone)]
pub struct CookieStoreConfig {
    pub third_party_policy: ThirdPartyCookiePolicy,
    pub max_cookies_per_domain: usize,
    pub max_total_cookies: usize,
}

impl Default for CookieStoreConfig {
    fn default() -> Self {
        Self {
            third_party_policy: ThirdPartyCookiePolicy::Block,
            max_cookies_per_domain: 50,
            max_total_cookies: 3000,
        }
    }
}

/// Stored RFC 6265 cookie representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
    pub partitioned: bool,
    /// Unix timestamp in seconds when the cookie expires (`None` = session cookie).
    pub expires_at_unix: Option<u64>,
    pub created_at_ms: u64,
    pub last_accessed_ms: u64,
    /// Top-level eTLD+1 site key when partitioned under CHIPS / `ThirdPartyCookiePolicy::Partitioned`.
    pub partition_key: Option<String>,
}

impl Cookie {
    /// Returns `true` if this cookie is expired at `now_unix`.
    #[inline]
    pub fn is_expired_at(&self, now_unix: u64) -> bool {
        self.expires_at_unix.is_some_and(|exp| now_unix >= exp)
    }

    fn matches_domain(&self, request_host_lower: &str) -> bool {
        if self.host_only {
            request_host_lower == self.domain
        } else {
            domain_matches(request_host_lower, &self.domain)
        }
    }

    fn matches_path(&self, request_path: &str) -> bool {
        path_matches(request_path, &self.path)
    }
}

/// Outcome of attempting to store a `Set-Cookie` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CookieStoreOutcome {
    Stored,
    Deleted,
    BlockedThirdParty,
    RejectedInvalid(String),
}

/// Snapshot of [`CookieStore`] privacy and storage metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CookieStats {
    pub stored_count: usize,
    pub blocked_third_party_set: u64,
    pub blocked_third_party_send: u64,
    pub partitioned_stored: u64,
    pub expired_pruned: u64,
}

#[derive(Debug, Default)]
struct CookieCounters {
    blocked_third_party_set: AtomicU64,
    blocked_third_party_send: AtomicU64,
    partitioned_stored: AtomicU64,
    expired_pruned: AtomicU64,
}

/// Thread-safe RFC 6265 cookie jar with built-in third-party blocking / partitioning.
pub struct CookieStore {
    config: CookieStoreConfig,
    cookies: RwLock<Vec<Cookie>>,
    counters: CookieCounters,
}

impl Default for CookieStore {
    fn default() -> Self {
        Self::new(CookieStoreConfig::default())
    }
}

impl CookieStore {
    /// Creates a new [`CookieStore`] with the given policy and capacity limits.
    pub fn new(config: CookieStoreConfig) -> Self {
        Self {
            config,
            cookies: RwLock::new(Vec::new()),
            counters: CookieCounters::default(),
        }
    }

    /// Returns the active third-party cookie policy.
    pub fn third_party_policy(&self) -> ThirdPartyCookiePolicy {
        self.config.third_party_policy
    }

    /// Parses and stores a `Set-Cookie` response header for `request_url` under optional `top_level_url`.
    pub fn store_from_header(
        &self,
        request_url: &Url,
        top_level_url: Option<&Url>,
        set_cookie_header: &str,
    ) -> CookieStoreOutcome {
        self.store_from_header_at(
            request_url,
            top_level_url,
            set_cookie_header,
            now_unix_secs(),
            now_unix_ms(),
        )
    }

    /// Deterministic-timestamp version of [`Self::store_from_header`] for unit testing.
    pub fn store_from_header_at(
        &self,
        request_url: &Url,
        top_level_url: Option<&Url>,
        set_cookie_header: &str,
        now_unix: u64,
        now_ms: u64,
    ) -> CookieStoreOutcome {
        let Some(req_host_raw) = request_url.host_str() else {
            return CookieStoreOutcome::RejectedInvalid("request URL has no host".into());
        };
        let req_host = req_host_raw.trim_end_matches('.').to_ascii_lowercase();
        let is_https = is_secure_scheme(request_url.scheme());

        let top_host = top_level_url
            .and_then(Url::host_str)
            .map(|h| h.trim_end_matches('.'));
        let is_third_party = top_host.is_some_and(|th| !is_same_site_hosts(&req_host, th));

        let mut parsed = match parse_set_cookie(set_cookie_header, request_url, &req_host, now_unix, now_ms) {
            Ok(c) => c,
            Err(reason) => return CookieStoreOutcome::RejectedInvalid(reason),
        };

        // Enforce `__Secure-` and `__Host-` cookie prefixes (RFC 6265bis).
        if parsed.name.starts_with("__Secure-") && (!parsed.secure || !is_https) {
            return CookieStoreOutcome::RejectedInvalid(
                "__Secure- cookie requires Secure attribute over HTTPS".into(),
            );
        }
        if parsed.name.starts_with("__Host-")
            && (!parsed.secure || !is_https || !parsed.host_only || parsed.path != "/")
        {
            return CookieStoreOutcome::RejectedInvalid(
                "__Host- cookie requires Secure over HTTPS, host-only domain, and Path=/".into(),
            );
        }

        // Enforce SameSite=None requires Secure.
        if parsed.same_site == SameSite::None && !parsed.secure {
            return CookieStoreOutcome::RejectedInvalid(
                "SameSite=None requires Secure attribute".into(),
            );
        }

        // Enforce CHIPS `Partitioned` requires `Secure`.
        if parsed.partitioned && !parsed.secure {
            return CookieStoreOutcome::RejectedInvalid(
                "Partitioned cookie requires Secure attribute".into(),
            );
        }

        // Apply third-party cookie isolation policy.
        if is_third_party {
            match self.config.third_party_policy {
                ThirdPartyCookiePolicy::Block => {
                    self.counters
                        .blocked_third_party_set
                        .fetch_add(1, Ordering::Relaxed);
                    return CookieStoreOutcome::BlockedThirdParty;
                }
                ThirdPartyCookiePolicy::Partitioned => {
                    if let Some(th) = top_host {
                        parsed.partition_key = Some(registrable_domain(th).to_ascii_lowercase());
                        parsed.partitioned = true;
                        self.counters
                            .partitioned_stored
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                ThirdPartyCookiePolicy::Allow => {
                    if parsed.partitioned {
                        if let Some(th) = top_host {
                            parsed.partition_key = Some(registrable_domain(th).to_ascii_lowercase());
                            self.counters
                                .partitioned_stored
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        } else if parsed.partitioned {
            // Even first-party `Partitioned` cookies are keyed by top-level site.
            let site_host = top_host.unwrap_or(&req_host);
            parsed.partition_key = Some(registrable_domain(site_host).to_ascii_lowercase());
        }

        let mut jar = self.cookies.write();

        // Prune expired entries first.
        let before_len = jar.len();
        jar.retain(|c| !c.is_expired_at(now_unix));
        let pruned = before_len.saturating_sub(jar.len());
        if pruned > 0 {
            self.counters
                .expired_pruned
                .fetch_add(pruned as u64, Ordering::Relaxed);
        }

        // Find existing cookie with matching `(name, domain, path, partition_key)`.
        let existing_pos = jar.iter().position(|c| {
            c.name == parsed.name
                && c.domain == parsed.domain
                && c.path == parsed.path
                && c.partition_key == parsed.partition_key
        });

        // If `Max-Age <= 0` or past `Expires`, delete existing cookie.
        if parsed.is_expired_at(now_unix) {
            if let Some(idx) = existing_pos {
                jar.remove(idx);
            }
            return CookieStoreOutcome::Deleted;
        }

        if let Some(idx) = existing_pos {
            parsed.created_at_ms = jar[idx].created_at_ms;
            jar[idx] = parsed;
        } else {
            // Enforce per-domain limit.
            let domain_count = jar.iter().filter(|c| c.domain == parsed.domain).count();
            if domain_count >= self.config.max_cookies_per_domain {
                if let Some((evict_idx, _)) = jar
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.domain == parsed.domain)
                    .min_by_key(|(_, c)| c.last_accessed_ms)
                {
                    jar.remove(evict_idx);
                }
            }

            // Enforce global limit.
            while jar.len() >= self.config.max_total_cookies {
                if let Some((evict_idx, _)) = jar
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, c)| c.last_accessed_ms)
                {
                    jar.remove(evict_idx);
                } else {
                    break;
                }
            }

            jar.push(parsed);
        }

        CookieStoreOutcome::Stored
    }

    /// Computes the `Cookie` request header value for an outgoing HTTP request, honoring
    /// `Secure`, `SameSite`, domain/path matching, expiration, and third-party blocking/partitioning.
    pub fn cookie_header_for_request(
        &self,
        request_url: &Url,
        top_level_url: Option<&Url>,
        resource_type: ResourceType,
        is_safe_method: bool,
    ) -> Option<String> {
        self.cookie_header_for_request_at(
            request_url,
            top_level_url,
            resource_type,
            is_safe_method,
            now_unix_secs(),
            now_unix_ms(),
        )
    }

    /// Deterministic-timestamp version of [`Self::cookie_header_for_request`] for testing.
    pub fn cookie_header_for_request_at(
        &self,
        request_url: &Url,
        top_level_url: Option<&Url>,
        resource_type: ResourceType,
        is_safe_method: bool,
        now_unix: u64,
        now_ms: u64,
    ) -> Option<String> {
        let req_host = request_url
            .host_str()?
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let req_path = request_url.path();
        let is_https = is_secure_scheme(request_url.scheme());

        let top_host = top_level_url
            .and_then(Url::host_str)
            .map(|h| h.trim_end_matches('.'));
        let is_third_party = top_host.is_some_and(|th| !is_same_site_hosts(&req_host, th));
        let top_level_site = top_host.map(|th| registrable_domain(th).to_ascii_lowercase());

        let is_top_level_nav = resource_type == ResourceType::Document;

        // If third-party cookies are globally blocked on subresource requests, check quickly.
        // Note: top-level cross-site navigation (`GET` clicking a link to site B) IS a first-party
        // load of site B where `SameSite=Lax` cookies ARE expected to be sent.
        if is_third_party && !is_top_level_nav && self.config.third_party_policy == ThirdPartyCookiePolicy::Block {
            // Check whether any cookie would otherwise have matched so telemetry reflects real blocks.
            let jar = self.cookies.read();
            let would_match = jar.iter().any(|c| {
                !c.is_expired_at(now_unix)
                    && (!c.secure || is_https)
                    && c.matches_domain(&req_host)
                    && c.matches_path(req_path)
            });
            if would_match {
                self.counters
                    .blocked_third_party_send
                    .fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }

        let mut jar = self.cookies.write();
        let mut matched_indices: Vec<usize> = Vec::new();

        for (idx, c) in jar.iter().enumerate() {
            if c.is_expired_at(now_unix) {
                continue;
            }
            if c.secure && !is_https {
                continue;
            }
            if !c.matches_domain(&req_host) || !c.matches_path(req_path) {
                continue;
            }

            // Partition check.
            if let Some(ref pk) = c.partition_key {
                let effective_site = top_level_site
                    .as_deref()
                    .unwrap_or_else(|| registrable_domain(&req_host));
                if !pk.eq_ignore_ascii_case(effective_site) {
                    continue;
                }
            } else if is_third_party
                && !is_top_level_nav
                && self.config.third_party_policy == ThirdPartyCookiePolicy::Partitioned
            {
                // Unpartitioned first-party cookie must not leak into third-party contexts under Partitioned mode.
                self.counters
                    .blocked_third_party_send
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }

            // SameSite enforcement (RFC 6265bis).
            if is_third_party {
                match c.same_site {
                    SameSite::Strict => continue,
                    SameSite::Lax => {
                        if !(is_top_level_nav && is_safe_method) {
                            continue;
                        }
                    }
                    SameSite::None => {
                        if !is_https {
                            continue;
                        }
                    }
                }
            }

            matched_indices.push(idx);
        }

        if matched_indices.is_empty() {
            return None;
        }

        // Update access timestamps.
        for &idx in &matched_indices {
            jar[idx].last_accessed_ms = now_ms;
        }

        // RFC 6265 §5.4 ordering: longer path first, then earlier creation timestamp.
        matched_indices.sort_by(|&a, &b| {
            jar[b]
                .path
                .len()
                .cmp(&jar[a].path.len())
                .then_with(|| jar[a].created_at_ms.cmp(&jar[b].created_at_ms))
        });

        let pairs: Vec<String> = matched_indices
            .into_iter()
            .map(|idx| format!("{}={}", jar[idx].name, jar[idx].value))
            .collect();
        Some(pairs.join("; "))
    }

    /// Returns cookies visible to JavaScript (`document.cookie`), excluding all `HttpOnly` cookies.
    pub fn cookie_header_for_script(&self, document_url: &Url) -> Option<String> {
        self.cookie_header_for_script_at(document_url, now_unix_secs())
    }

    /// Deterministic-timestamp version of [`Self::cookie_header_for_script`] for testing.
    pub fn cookie_header_for_script_at(
        &self,
        document_url: &Url,
        now_unix: u64,
    ) -> Option<String> {
        let req_host = document_url
            .host_str()?
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let req_path = document_url.path();
        let is_https = is_secure_scheme(document_url.scheme());
        let site = registrable_domain(&req_host);

        let jar = self.cookies.read();
        let mut matched: Vec<&Cookie> = jar
            .iter()
            .filter(|c| {
                !c.http_only
                    && !c.is_expired_at(now_unix)
                    && (!c.secure || is_https)
                    && c.matches_domain(&req_host)
                    && c.matches_path(req_path)
                    && c.partition_key
                        .as_deref()
                        .is_none_or(|pk| pk.eq_ignore_ascii_case(site))
            })
            .collect();

        if matched.is_empty() {
            return None;
        }
        matched.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
        });
        Some(
            matched
                .into_iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// Clears all stored cookies.
    pub fn clear(&self) {
        self.cookies.write().clear();
    }

    /// Removes all cookies matching `host` (exact or parent domain).
    pub fn clear_for_host(&self, host: &str) {
        let h = host.trim_end_matches('.').to_ascii_lowercase();
        self.cookies
            .write()
            .retain(|c| !c.matches_domain(&h));
    }

    /// Returns the number of currently stored (non-pruned) cookies.
    pub fn len(&self) -> usize {
        self.cookies.read().len()
    }

    /// Returns `true` if no cookies are stored.
    pub fn is_empty(&self) -> bool {
        self.cookies.read().is_empty()
    }

    /// Removes expired cookies and shrinks excess backing storage. Returns number removed.
    pub fn prune_expired(&self) -> usize {
        let now = now_unix_secs();
        let mut jar = self.cookies.write();
        let before = jar.len();
        jar.retain(|c| !c.is_expired_at(now));
        let removed = before.saturating_sub(jar.len());
        if removed > 0 {
            self.counters
                .expired_pruned
                .fetch_add(removed as u64, Ordering::Relaxed);
        }
        if jar.capacity() > jar.len().saturating_mul(2).max(16) {
            jar.shrink_to_fit();
        }
        removed
    }

    /// Returns the estimated heap + struct RAM footprint of this [`CookieStore`] in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let jar = self.cookies.read();
        let items: usize = jar
            .iter()
            .map(|c| {
                c.name.capacity()
                    + c.value.capacity()
                    + c.domain.capacity()
                    + c.path.capacity()
                    + c.partition_key.as_ref().map_or(0, String::capacity)
            })
            .sum();
        std::mem::size_of::<Self>() + jar.capacity() * std::mem::size_of::<Cookie>() + items
    }

    /// Returns a snapshot of cookie jar counts and privacy-blocking telemetry.
    pub fn stats(&self) -> CookieStats {
        CookieStats {
            stored_count: self.len(),
            blocked_third_party_set: self
                .counters
                .blocked_third_party_set
                .load(Ordering::Relaxed),
            blocked_third_party_send: self
                .counters
                .blocked_third_party_send
                .load(Ordering::Relaxed),
            partitioned_stored: self.counters.partitioned_stored.load(Ordering::Relaxed),
            expired_pruned: self.counters.expired_pruned.load(Ordering::Relaxed),
        }
    }
}

fn parse_set_cookie(
    header: &str,
    request_url: &Url,
    req_host_lower: &str,
    now_unix: u64,
    now_ms: u64,
) -> Result<Cookie, String> {
    let mut parts = header.split(';');
    let name_val = parts
        .next()
        .ok_or_else(|| "empty Set-Cookie header".to_string())?
        .trim();
    let (raw_name, raw_value) = name_val
        .split_once('=')
        .ok_or_else(|| "Set-Cookie missing '=' separator".to_string())?;
    let name = raw_name.trim();
    let value = raw_value.trim();

    if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err("invalid cookie name".into());
    }
    if value.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7f) {
        return Err("invalid control character in cookie value".into());
    }

    let mut domain = req_host_lower.to_string();
    let mut host_only = true;
    let mut path = default_path(request_url.path());
    let mut secure = false;
    let mut http_only = false;
    let mut same_site = SameSite::Lax;
    let mut partitioned = false;
    let mut expires_at: Option<u64> = None;
    let mut max_age_override: Option<u64> = None;

    for raw_attr in parts {
        let attr = raw_attr.trim();
        if attr.is_empty() {
            continue;
        }
        let (k, v) = match attr.split_once('=') {
            Some((key, val)) => (key.trim(), Some(val.trim())),
            None => (attr, None),
        };

        if k.eq_ignore_ascii_case("secure") {
            secure = true;
        } else if k.eq_ignore_ascii_case("httponly") {
            http_only = true;
        } else if k.eq_ignore_ascii_case("partitioned") {
            partitioned = true;
        } else if k.eq_ignore_ascii_case("samesite") {
            if let Some(sv) = v {
                if sv.eq_ignore_ascii_case("strict") {
                    same_site = SameSite::Strict;
                } else if sv.eq_ignore_ascii_case("lax") {
                    same_site = SameSite::Lax;
                } else if sv.eq_ignore_ascii_case("none") {
                    same_site = SameSite::None;
                }
            }
        } else if k.eq_ignore_ascii_case("path") {
            if let Some(pv) = v {
                if pv.starts_with('/') {
                    path = pv.to_string();
                }
            }
        } else if k.eq_ignore_ascii_case("domain") {
            if let Some(dv) = v {
                let cleaned = dv.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase();
                if cleaned.is_empty() {
                    continue;
                }
                if is_public_suffix(&cleaned) {
                    return Err(format!("rejected public-suffix cookie Domain={cleaned}"));
                }
                if !domain_matches(req_host_lower, &cleaned) {
                    return Err(format!(
                        "Domain={cleaned} does not match request host {req_host_lower}"
                    ));
                }
                domain = cleaned;
                host_only = false;
            }
        } else if k.eq_ignore_ascii_case("max-age") {
            if let Some(mv) = v {
                if let Ok(secs) = mv.parse::<i64>() {
                    if secs <= 0 {
                        max_age_override = Some(0);
                    } else {
                        max_age_override = Some(now_unix.saturating_add(secs as u64));
                    }
                }
            }
        } else if k.eq_ignore_ascii_case("expires") {
            if let Some(ev) = v {
                if let Some(ts) = parse_http_date(ev) {
                    expires_at = Some(ts);
                }
            }
        }
    }

    // RFC 6265 §5.3: `Max-Age` takes precedence over `Expires`.
    let final_expires = max_age_override.or(expires_at);

    Ok(Cookie {
        name: name.to_string(),
        value: value.to_string(),
        domain,
        host_only,
        path,
        secure,
        http_only,
        same_site,
        partitioned,
        expires_at_unix: final_expires,
        created_at_ms: now_ms,
        last_accessed_ms: now_ms,
        partition_key: None,
    })
}

fn is_secure_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss")
}

/// RFC 6265 §5.1.3 domain-matching algorithm.
fn domain_matches(request_host: &str, cookie_domain: &str) -> bool {
    if request_host == cookie_domain {
        return true;
    }
    if request_host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    request_host.len() > cookie_domain.len()
        && request_host.ends_with(cookie_domain)
        && request_host.as_bytes()[request_host.len() - cookie_domain.len() - 1] == b'.'
}

/// RFC 6265 §5.1.4 default-path calculation.
fn default_path(request_path: &str) -> String {
    if !request_path.starts_with('/') {
        return "/".to_string();
    }
    let Some(last_slash) = request_path.rfind('/') else {
        return "/".to_string();
    };
    if last_slash == 0 {
        "/".to_string()
    } else {
        request_path[..last_slash].to_string()
    }
}

/// RFC 6265 §5.1.4 path-matching algorithm.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if request_path.starts_with(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        if request_path.as_bytes().get(cookie_path.len()) == Some(&b'/') {
            return true;
        }
    }
    false
}
