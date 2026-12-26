//! Global web security policies: HSTS upgrades, Mixed-Content defense, CORS validation,
//! CSP Level 3 parsing/enforcement, and SSRF private-IP protection.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ahash::AHashMap;
use kestrel_types::{KestrelError, KestrelResult, ResourceType};
use parking_lot::RwLock;
use url::Url;

use crate::util::now_unix_secs;

/// Mixed-content handling strategy when an HTTPS document loads an HTTP subresource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MixedContentMode {
    /// Block all active mixed content (`script`, `style`, `font`, `xhr`) and auto-upgrade
    /// passive mixed content (`image`, `media`) to HTTPS (modern browser default).
    #[default]
    AutoUpgradePassive,
    /// Strictly block both active and passive mixed content.
    StrictBlock,
    /// Emit warnings without blocking or upgrading.
    WarnOnly,
}

/// Decision produced by mixed-content evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MixedContentDecision {
    Allow,
    UpgradeToHttps(Url),
    Warn,
    Block { reason: String },
}

/// Configuration for [`SecurityPolicy`].
#[derive(Debug, Clone)]
pub struct SecurityPolicyConfig {
    /// Enable HSTS upgrades learned from `Strict-Transport-Security` headers.
    pub hsts_enabled: bool,
    /// Seed HSTS with a compact built-in preload list of major global HTTPS-only domains.
    pub hsts_preload: bool,
    /// Force upgrading all `http://` navigations to `https://` ("HTTPS-Only Mode").
    pub https_only_mode: bool,
    /// Strategy for HTTP subresources loaded from HTTPS documents.
    pub mixed_content_mode: MixedContentMode,
    /// Block connections to private, loopback, link-local, CGNAT, and cloud-metadata IPs.
    pub ssrf_protection: bool,
}

impl Default for SecurityPolicyConfig {
    fn default() -> Self {
        Self {
            hsts_enabled: true,
            hsts_preload: true,
            https_only_mode: false,
            mixed_content_mode: MixedContentMode::AutoUpgradePassive,
            ssrf_protection: false,
        }
    }
}

impl SecurityPolicyConfig {
    /// Hardened configuration suitable for untrusted crawling / server-side fetching.
    pub fn strict_ssrf() -> Self {
        Self {
            ssrf_protection: true,
            mixed_content_mode: MixedContentMode::StrictBlock,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HstsEntry {
    expires_at_unix: u64,
    include_subdomains: bool,
    preloaded: bool,
}

/// Parsed CORS preflight / fetch request descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorsRequest {
    pub origin: String,
    pub method: String,
    pub request_headers: Vec<String>,
    pub credentials: bool,
}

/// Outcome of validating a CORS response or preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorsDecision {
    Allowed { max_age_secs: Option<u64> },
    Denied { reason: String },
}

impl CorsDecision {
    #[inline]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

/// Parsed CSP source expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CspSource {
    None,
    SelfOrigin,
    UnsafeInline,
    UnsafeEval,
    StrictDynamic,
    Wildcard,
    Nonce(String),
    Hash { algo: String, digest: String },
    /// Scheme-only source such as `https:`, `data:`, `blob:`.
    Scheme(String),
    /// Host source such as `https://cdn.example.com:8443/js/` or `*.example.com`.
    Host {
        scheme: Option<String>,
        host: String,
        wildcard_subdomain: bool,
        port: Option<CspPort>,
        path: Option<String>,
    },
}

/// Port matcher inside a CSP host source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CspPort {
    Any,
    Exact(u16),
}

/// Parsed Content Security Policy (CSP Level 3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CspPolicy {
    directives: AHashMap<String, Vec<CspSource>>,
    upgrade_insecure_requests: bool,
    block_all_mixed_content: bool,
}

impl CspPolicy {
    /// Parses a single `Content-Security-Policy` header value.
    pub fn parse(header: &str) -> Self {
        let mut policy = Self::default();
        for raw_dir in header.split(';') {
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut tokens = trimmed.split_whitespace();
            let Some(name_raw) = tokens.next() else {
                continue;
            };
            let name = name_raw.to_ascii_lowercase();

            if name == "upgrade-insecure-requests" {
                policy.upgrade_insecure_requests = true;
                continue;
            }
            if name == "block-all-mixed-content" {
                policy.block_all_mixed_content = true;
                continue;
            }

            // Per CSP3 §2.2.1, duplicate directives in the same policy are ignored (first wins).
            if policy.directives.contains_key(&name) {
                continue;
            }

            let sources: Vec<CspSource> = tokens.filter_map(parse_csp_source).collect();
            policy.directives.insert(name, sources);
        }
        policy
    }

    /// Extracts all `Content-Security-Policy` headers from an HTTP header list.
    pub fn parse_from_headers(headers: &[(String, String)]) -> Vec<Self> {
        headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-security-policy"))
            .map(|(_, v)| Self::parse(v))
            .collect()
    }

    /// Returns the parsed source list for a directive name (e.g. `"script-src"`).
    pub fn directive(&self, name: &str) -> Option<&[CspSource]> {
        self.directives
            .get(&name.to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// Returns `true` if `upgrade-insecure-requests` is present.
    #[inline]
    pub fn has_upgrade_insecure_requests(&self) -> bool {
        self.upgrade_insecure_requests
    }

    /// Returns `true` if `block-all-mixed-content` is present.
    #[inline]
    pub fn has_block_all_mixed_content(&self) -> bool {
        self.block_all_mixed_content
    }

    /// Evaluates whether `resource_url` of type `resource_type` is permitted when loaded by `page_url`.
    pub fn allows_resource(
        &self,
        page_url: &Url,
        resource_url: &Url,
        resource_type: ResourceType,
    ) -> bool {
        let directive_name = match resource_type {
            ResourceType::Script => "script-src",
            ResourceType::Stylesheet => "style-src",
            ResourceType::Image => "img-src",
            ResourceType::Font => "font-src",
            ResourceType::Media => "media-src",
            ResourceType::Xhr => "connect-src",
            ResourceType::Document => return true,
            ResourceType::Other => "default-src",
        };

        let Some(sources) = self
            .directives
            .get(directive_name)
            .or_else(|| self.directives.get("default-src"))
        else {
            return true;
        };

        if sources.is_empty() || sources.iter().any(|s| matches!(s, CspSource::None)) {
            return false;
        }

        sources
            .iter()
            .any(|src| csp_source_matches_url(src, page_url, resource_url))
    }

    /// Returns `true` if inline `<script>` execution is permitted (via `'unsafe-inline'` or matching nonce).
    pub fn allows_inline_script(&self, nonce: Option<&str>) -> bool {
        self.allows_inline("script-src", nonce)
    }

    /// Returns `true` if inline `<style>` / `style=""` is permitted (via `'unsafe-inline'` or matching nonce).
    pub fn allows_inline_style(&self, nonce: Option<&str>) -> bool {
        self.allows_inline("style-src", nonce)
    }

    fn allows_inline(&self, directive: &str, nonce: Option<&str>) -> bool {
        let Some(sources) = self
            .directives
            .get(directive)
            .or_else(|| self.directives.get("default-src"))
        else {
            return true;
        };
        if sources.iter().any(|s| matches!(s, CspSource::None)) {
            return false;
        }
        if let Some(n) = nonce {
            if sources
                .iter()
                .any(|s| matches!(s, CspSource::Nonce(expected) if expected == n))
            {
                return true;
            }
        }
        // Per CSP3, `'unsafe-inline'` is ignored if a nonce or hash is also specified.
        let has_nonce_or_hash = sources
            .iter()
            .any(|s| matches!(s, CspSource::Nonce(_) | CspSource::Hash { .. } | CspSource::StrictDynamic));
        if has_nonce_or_hash {
            return false;
        }
        sources.iter().any(|s| matches!(s, CspSource::UnsafeInline))
    }
}

/// Evaluates a list of `Content-Security-Policy` policies (all policies must allow).
pub fn csp_set_allows_resource(
    policies: &[CspPolicy],
    page_url: &Url,
    resource_url: &Url,
    resource_type: ResourceType,
) -> bool {
    policies
        .iter()
        .all(|p| p.allows_resource(page_url, resource_url, resource_type))
}

/// Thread-safe security policy engine managing HSTS state, Mixed-Content rules,
/// CORS checks, CSP helpers, and SSRF IP/host defenses.
pub struct SecurityPolicy {
    config: SecurityPolicyConfig,
    hsts: RwLock<AHashMap<String, HstsEntry>>,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self::new(SecurityPolicyConfig::default())
    }
}

impl SecurityPolicy {
    /// Creates a new [`SecurityPolicy`] with optional built-in HSTS preload entries.
    pub fn new(config: SecurityPolicyConfig) -> Self {
        let mut hsts = AHashMap::new();
        if config.hsts_enabled && config.hsts_preload {
            const PRELOAD_DOMAINS: &[&str] = &[
                "google.com",
                "github.com",
                "cloudflare.com",
                "wikipedia.org",
                "mozilla.org",
                "android.com",
                "apple.com",
                "stripe.com",
                "paypal.com",
                "dropbox.com",
                "proton.me",
                "signal.org",
            ];
            for &domain in PRELOAD_DOMAINS {
                hsts.insert(
                    domain.to_string(),
                    HstsEntry {
                        expires_at_unix: u64::MAX,
                        include_subdomains: true,
                        preloaded: true,
                    },
                );
            }
        }
        Self {
            config,
            hsts: RwLock::new(hsts),
        }
    }

    /// Returns the active [`SecurityPolicyConfig`].
    pub fn config(&self) -> &SecurityPolicyConfig {
        &self.config
    }

    /// Returns whether SSRF private-IP blocking is enabled.
    #[inline]
    pub fn is_ssrf_protected(&self) -> bool {
        self.config.ssrf_protection
    }

    /// Records a `Strict-Transport-Security` header received over HTTPS (RFC 6797).
    pub fn record_hsts_header(&self, response_url: &Url, header_value: &str) {
        self.record_hsts_header_at(response_url, header_value, now_unix_secs());
    }

    /// Deterministic-timestamp version of [`Self::record_hsts_header`] for unit testing.
    pub fn record_hsts_header_at(&self, response_url: &Url, header_value: &str, now_unix: u64) {
        if !self.config.hsts_enabled || !response_url.scheme().eq_ignore_ascii_case("https") {
            return;
        }
        let Some(host_raw) = response_url.host_str() else {
            return;
        };
        let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
        // RFC 6797 §8.1: ignore HSTS on IP address literals.
        if host.is_empty() || host.parse::<IpAddr>().is_ok() {
            return;
        }

        let mut max_age: Option<u64> = None;
        let mut include_subdomains = false;

        for part in header_value.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim().eq_ignore_ascii_case("max-age") {
                    let clean = v.trim().trim_matches('"');
                    if let Ok(secs) = clean.parse::<u64>() {
                        max_age = Some(secs);
                    }
                }
            } else if trimmed.eq_ignore_ascii_case("includesubdomains") {
                include_subdomains = true;
            }
        }

        let Some(max_age_secs) = max_age else {
            return;
        };

        let mut table = self.hsts.write();
        if max_age_secs == 0 {
            table.remove(&host);
        } else {
            table.insert(
                host,
                HstsEntry {
                    expires_at_unix: now_unix.saturating_add(max_age_secs),
                    include_subdomains,
                    preloaded: false,
                },
            );
        }
    }

    /// Returns `true` if `host` is currently covered by an active HSTS policy.
    pub fn is_hsts_host(&self, host: &str) -> bool {
        self.is_hsts_host_at(host, now_unix_secs())
    }

    /// Deterministic-timestamp version of [`Self::is_hsts_host`].
    pub fn is_hsts_host_at(&self, host: &str, now_unix: u64) -> bool {
        if !self.config.hsts_enabled {
            return false;
        }
        let h = host.trim_end_matches('.').to_ascii_lowercase();
        if h.is_empty() || h.parse::<IpAddr>().is_ok() {
            return false;
        }
        let table = self.hsts.read();
        if let Some(entry) = table.get(&h) {
            if entry.expires_at_unix > now_unix {
                return true;
            }
        }
        // Check ancestor domains with `includeSubDomains`.
        let mut rest = h.as_str();
        while let Some(dot) = rest.find('.') {
            rest = &rest[dot + 1..];
            if let Some(entry) = table.get(rest) {
                if entry.include_subdomains && entry.expires_at_unix > now_unix {
                    return true;
                }
            }
        }
        false
    }

    /// Upgrades an `http://` URL to `https://` if covered by HSTS or `https_only_mode`.
    pub fn apply_hsts_upgrade(&self, url: &Url) -> Url {
        self.apply_hsts_upgrade_at(url, now_unix_secs())
    }

    /// Deterministic-timestamp version of [`Self::apply_hsts_upgrade`].
    pub fn apply_hsts_upgrade_at(&self, url: &Url, now_unix: u64) -> Url {
        if !url.scheme().eq_ignore_ascii_case("http") {
            return url.clone();
        }
        let should_upgrade = self.config.https_only_mode
            || url
                .host_str()
                .is_some_and(|h| self.is_hsts_host_at(h, now_unix));
        if !should_upgrade {
            return url.clone();
        }
        upgrade_url_to_https(url)
    }

    /// Clears dynamically learned HSTS entries while preserving preloaded entries.
    pub fn clear_dynamic_hsts(&self) {
        let mut table = self.hsts.write();
        table.retain(|_, v| v.preloaded);
        table.shrink_to_fit();
    }

    /// Removes expired non-preloaded HSTS entries. Returns the number of entries pruned.
    pub fn prune_expired_hsts(&self) -> usize {
        let now = now_unix_secs();
        let mut table = self.hsts.write();
        let before = table.len();
        table.retain(|_, v| v.preloaded || v.expires_at_unix > now);
        before.saturating_sub(table.len())
    }

    /// Returns the estimated heap + struct RAM footprint of this [`SecurityPolicy`] in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let table = self.hsts.read();
        let key_bytes: usize = table.keys().map(String::capacity).sum();
        std::mem::size_of::<Self>()
            + table.capacity() * (std::mem::size_of::<String>() + std::mem::size_of::<HstsEntry>() + 8)
            + key_bytes
    }

    /// Evaluates W3C Mixed-Content policy for a subresource requested by `page_url`.
    pub fn check_mixed_content(
        &self,
        page_url: &Url,
        resource_url: &Url,
        resource_type: ResourceType,
    ) -> MixedContentDecision {
        if !page_url.scheme().eq_ignore_ascii_case("https") {
            return MixedContentDecision::Allow;
        }
        if !resource_url.scheme().eq_ignore_ascii_case("http") {
            return MixedContentDecision::Allow;
        }
        if resource_type == ResourceType::Document {
            return MixedContentDecision::Allow;
        }

        let is_passive = matches!(resource_type, ResourceType::Image | ResourceType::Media);
        match self.config.mixed_content_mode {
            MixedContentMode::StrictBlock => MixedContentDecision::Block {
                reason: format!(
                    "blocked mixed content ({resource_type:?}): {resource_url} on HTTPS page {page_url}"
                ),
            },
            MixedContentMode::AutoUpgradePassive => {
                if is_passive {
                    MixedContentDecision::UpgradeToHttps(upgrade_url_to_https(resource_url))
                } else {
                    MixedContentDecision::Block {
                        reason: format!(
                            "blocked active mixed content ({resource_type:?}): {resource_url}"
                        ),
                    }
                }
            }
            MixedContentMode::WarnOnly => MixedContentDecision::Warn,
        }
    }

    /// Validates that a URL has an allowed network scheme (`http`/`https`) and passes
    /// hostname/IP-literal SSRF checks when `ssrf_protection` is enabled.
    pub fn validate_request_url(&self, url: &Url) -> KestrelResult<()> {
        match url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(KestrelError::InvalidUrl {
                    url: url.to_string(),
                    reason: format!("unsupported network scheme `{other}`"),
                });
            }
        }

        let Some(host) = url.host_str() else {
            return Err(KestrelError::InvalidUrl {
                url: url.to_string(),
                reason: "URL is missing a host".into(),
            });
        };

        if !self.config.ssrf_protection {
            return Ok(());
        }

        let clean = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase();

        if clean == "localhost"
            || clean.ends_with(".localhost")
            || clean == "metadata.google.internal"
            || clean == "metadata.internal"
            || clean == "instance-data"
        {
            return Err(KestrelError::Network(format!(
                "SSRF protection blocked restricted host `{host}`"
            )));
        }

        if let Ok(ip) = clean.parse::<IpAddr>() {
            if is_private_or_reserved_ip(ip) {
                return Err(KestrelError::Network(format!(
                    "SSRF protection blocked private/reserved IP `{ip}`"
                )));
            }
        }

        Ok(())
    }

    /// Validates resolved IP addresses against SSRF private/loopback/link-local rules.
    pub fn validate_resolved_ips(&self, host: &str, ips: &[IpAddr]) -> KestrelResult<()> {
        if !self.config.ssrf_protection {
            return Ok(());
        }
        for &ip in ips {
            if is_private_or_reserved_ip(ip) {
                return Err(KestrelError::Network(format!(
                    "SSRF protection blocked host `{host}` resolving to private/reserved IP `{ip}`"
                )));
            }
        }
        Ok(())
    }
}

/// Returns `true` if `ip` belongs to loopback, RFC 1918 private, link-local / cloud metadata,
/// CGNAT, multicast, unspecified, documentation, or IPv4-mapped private ranges.
pub fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_v4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_v6(v6),
    }
}

fn is_private_or_reserved_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0 // 0.0.0.0/8 ("this network")
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 TEST-NET-1
        || (a == 198 && (18..=19).contains(&b)) // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 TEST-NET-3
        || a >= 240 // 240.0.0.0/4 reserved
}

fn is_private_or_reserved_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return is_private_or_reserved_v4(mapped_v4);
    }
    let segs = ip.segments();
    // Handle deprecated IPv4-compatible IPv6 (`::a.b.c.d`) except `::` and `::1`.
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        if is_private_or_reserved_v4(v4) {
            return true;
        }
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // fc00::/7 Unique Local
        || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 Link-Local
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 documentation
}

/// Returns `true` if two URLs share the exact same web origin (`scheme`, `host`, effective `port`).
pub fn is_same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Formats the Fetch `Origin` header value (`scheme://host[:port]`) for `url`.
pub fn format_origin(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let scheme = url.scheme();
    let default_port = match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    match url.port() {
        Some(p) if Some(p) != default_port => Some(format!("{scheme}://{host}:{p}")),
        _ => Some(format!("{scheme}://{host}")),
    }
}

/// Returns `true` if a cross-origin request qualifies as a Fetch "simple" request
/// that does NOT require an `OPTIONS` CORS preflight.
pub fn is_cors_simple_request(method: &str, headers: &[(String, String)]) -> bool {
    if !matches!(
        method.to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "POST"
    ) {
        return false;
    }

    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "accept" | "accept-language" | "content-language" | "range" => {}
            "content-type" => {
                let mime = value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(
                    mime.as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                ) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Validates CORS response headers (`Access-Control-Allow-Origin` & `Access-Control-Allow-Credentials`).
pub fn check_cors_response(
    request_origin: &str,
    response_headers: &[(String, String)],
    credentials: bool,
) -> CorsDecision {
    let allow_origin = find_header_ci(response_headers, "access-control-allow-origin");
    let Some(acao) = allow_origin else {
        return CorsDecision::Denied {
            reason: "missing Access-Control-Allow-Origin header".into(),
        };
    };
    let acao = acao.trim();

    if credentials {
        if acao == "*" {
            return CorsDecision::Denied {
                reason: "Access-Control-Allow-Origin '*' is invalid when credentials are included"
                    .into(),
            };
        }
        if acao != request_origin {
            return CorsDecision::Denied {
                reason: format!(
                    "Access-Control-Allow-Origin '{acao}' does not match origin '{request_origin}'"
                ),
            };
        }
        let acac = find_header_ci(response_headers, "access-control-allow-credentials");
        if acac.map(str::trim) != Some("true") {
            return CorsDecision::Denied {
                reason: "missing Access-Control-Allow-Credentials: true".into(),
            };
        }
    } else if acao != "*" && acao != request_origin {
        return CorsDecision::Denied {
            reason: format!(
                "Access-Control-Allow-Origin '{acao}' does not match origin '{request_origin}'"
            ),
        };
    }

    CorsDecision::Allowed { max_age_secs: None }
}

/// Validates a CORS preflight (`OPTIONS`) response against `request`.
pub fn check_cors_preflight(
    request: &CorsRequest,
    preflight_status: u16,
    response_headers: &[(String, String)],
) -> CorsDecision {
    if !(200..=299).contains(&preflight_status) {
        return CorsDecision::Denied {
            reason: format!("CORS preflight returned non-2xx status {preflight_status}"),
        };
    }

    let origin_check = check_cors_response(&request.origin, response_headers, request.credentials);
    if !origin_check.is_allowed() {
        return origin_check;
    }

    // Check Access-Control-Allow-Methods.
    let method_upper = request.method.to_ascii_uppercase();
    let is_safelisted_method = matches!(method_upper.as_str(), "GET" | "HEAD" | "POST");
    let allowed_methods: Vec<String> = find_all_headers_ci(response_headers, "access-control-allow-methods")
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();

    let method_ok = is_safelisted_method
        || allowed_methods.iter().any(|m| m == &method_upper)
        || (!request.credentials && allowed_methods.iter().any(|m| m == "*"));
    if !method_ok {
        return CorsDecision::Denied {
            reason: format!(
                "method `{method_upper}` not permitted by Access-Control-Allow-Methods"
            ),
        };
    }

    // Check Access-Control-Allow-Headers.
    if !request.request_headers.is_empty() {
        let allowed_headers: Vec<String> =
            find_all_headers_ci(response_headers, "access-control-allow-headers")
                .flat_map(|v| v.split(','))
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        let wildcard_headers = !request.credentials && allowed_headers.iter().any(|h| h == "*");

        for req_hdr in &request.request_headers {
            let h = req_hdr.trim().to_ascii_lowercase();
            if h.is_empty() {
                continue;
            }
            // Per Fetch spec, `Authorization` is never matched by `*`.
            let permitted = allowed_headers.iter().any(|a| a == &h)
                || (wildcard_headers && h != "authorization");
            if !permitted {
                return CorsDecision::Denied {
                    reason: format!(
                        "header `{h}` not permitted by Access-Control-Allow-Headers"
                    ),
                };
            }
        }
    }

    let max_age_secs = find_header_ci(response_headers, "access-control-max-age")
        .and_then(|v| v.trim().parse::<u64>().ok());

    CorsDecision::Allowed { max_age_secs }
}

fn upgrade_url_to_https(url: &Url) -> Url {
    let mut upgraded = url.clone();
    if upgraded.port() == Some(80) {
        let _ = upgraded.set_port(None);
    }
    let _ = upgraded.set_scheme("https");
    upgraded
}

fn find_header_ci<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn find_all_headers_ci<'a>(
    headers: &'a [(String, String)],
    name: &'a str,
) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn parse_csp_source(token: &str) -> Option<CspSource> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if t == "*" {
        return Some(CspSource::Wildcard);
    }
    if t.eq_ignore_ascii_case("'none'") {
        return Some(CspSource::None);
    }
    if t.eq_ignore_ascii_case("'self'") {
        return Some(CspSource::SelfOrigin);
    }
    if t.eq_ignore_ascii_case("'unsafe-inline'") {
        return Some(CspSource::UnsafeInline);
    }
    if t.eq_ignore_ascii_case("'unsafe-eval'") {
        return Some(CspSource::UnsafeEval);
    }
    if t.eq_ignore_ascii_case("'strict-dynamic'") {
        return Some(CspSource::StrictDynamic);
    }

    if let Some(inner) = t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if let Some(nonce) = inner.strip_prefix("nonce-") {
            return Some(CspSource::Nonce(nonce.to_string()));
        }
        for algo in ["sha256", "sha384", "sha512"] {
            if let Some(digest) = inner
                .get(..algo.len() + 1)
                .filter(|p| {
                    p[..algo.len()].eq_ignore_ascii_case(algo) && p.as_bytes()[algo.len()] == b'-'
                })
                .map(|_| &inner[algo.len() + 1..])
            {
                return Some(CspSource::Hash {
                    algo: algo.to_string(),
                    digest: digest.to_string(),
                });
            }
        }
        return None;
    }

    // Scheme source (`https:`, `data:`, `blob:`)
    if let Some(scheme) = t.strip_suffix(':') {
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Some(CspSource::Scheme(scheme.to_ascii_lowercase()));
        }
    }

    // Host source: `[scheme://][*.]host[:port][/path]`
    let (scheme, rest) = match t.find("://") {
        Some(idx) => (Some(t[..idx].to_ascii_lowercase()), &t[idx + 3..]),
        None => (None, t),
    };

    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], Some(rest[idx..].to_string())),
        None => (rest, None),
    };

    let (host_raw, port) = match host_port.rfind(':') {
        Some(idx) => {
            let p_str = &host_port[idx + 1..];
            if p_str == "*" {
                (&host_port[..idx], Some(CspPort::Any))
            } else if let Ok(p) = p_str.parse::<u16>() {
                (&host_port[..idx], Some(CspPort::Exact(p)))
            } else {
                (host_port, None)
            }
        }
        None => (host_port, None),
    };

    let (wildcard_subdomain, host) = match host_raw.strip_prefix("*.") {
        Some(h) => (true, h.to_ascii_lowercase()),
        None => (false, host_raw.to_ascii_lowercase()),
    };

    if host.is_empty() {
        return None;
    }

    Some(CspSource::Host {
        scheme,
        host,
        wildcard_subdomain,
        port,
        path,
    })
}

fn csp_source_matches_url(src: &CspSource, page_url: &Url, resource_url: &Url) -> bool {
    match src {
        CspSource::None
        | CspSource::UnsafeInline
        | CspSource::UnsafeEval
        | CspSource::StrictDynamic
        | CspSource::Nonce(_)
        | CspSource::Hash { .. } => false,
        CspSource::SelfOrigin => is_same_origin(page_url, resource_url),
        CspSource::Wildcard => {
            // Per CSP3 §6.7.2.5, `*` matches network schemes (not `data:`, `blob:`, `filesystem:`).
            matches!(
                resource_url.scheme(),
                "http" | "https" | "ws" | "wss"
            )
        }
        CspSource::Scheme(s) => {
            let res_scheme = resource_url.scheme();
            res_scheme.eq_ignore_ascii_case(s)
                || (s == "http" && res_scheme.eq_ignore_ascii_case("https"))
                || (s == "ws" && res_scheme.eq_ignore_ascii_case("wss"))
        }
        CspSource::Host {
            scheme,
            host,
            wildcard_subdomain,
            port,
            path,
        } => {
            // Scheme check: explicit scheme or page scheme (with http -> https upgrade allowed).
            let expected_scheme = scheme.as_deref().unwrap_or(page_url.scheme());
            let res_scheme = resource_url.scheme();
            let scheme_ok = res_scheme.eq_ignore_ascii_case(expected_scheme)
                || (expected_scheme.eq_ignore_ascii_case("http")
                    && res_scheme.eq_ignore_ascii_case("https"))
                || (expected_scheme.eq_ignore_ascii_case("ws")
                    && res_scheme.eq_ignore_ascii_case("wss"));
            if !scheme_ok {
                return false;
            }

            // Host check.
            let Some(res_host_raw) = resource_url.host_str() else {
                return false;
            };
            let res_host = res_host_raw.trim_end_matches('.').to_ascii_lowercase();
            let host_ok = if *wildcard_subdomain {
                res_host.len() > host.len()
                    && res_host.ends_with(host.as_str())
                    && res_host.as_bytes()[res_host.len() - host.len() - 1] == b'.'
            } else {
                res_host == *host
            };
            if !host_ok {
                return false;
            }

            // Port check.
            let port_ok = match port {
                Some(CspPort::Any) => true,
                Some(CspPort::Exact(p)) => resource_url.port_or_known_default() == Some(*p),
                None => {
                    // When port is omitted in CSP, match default port of resource scheme or same port as page.
                    let default_for_res = match res_scheme {
                        "http" | "ws" => Some(80),
                        "https" | "wss" => Some(443),
                        _ => None,
                    };
                    resource_url.port_or_known_default() == default_for_res
                        || resource_url.port_or_known_default() == page_url.port_or_known_default()
                }
            };
            if !port_ok {
                return false;
            }

            // Path check (CSP3 §6.7.2.4: trailing `/` matches prefix; otherwise exact match).
            if let Some(ref p) = path {
                let res_path = resource_url.path();
                if p.ends_with('/') {
                    res_path.starts_with(p.as_str())
                } else {
                    res_path == p.as_str()
                }
            } else {
                true
            }
        }
    }
}
