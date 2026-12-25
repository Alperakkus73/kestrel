//! SSRF (Server-Side Request Forgery) protection with async DNS validation
//! and `reqwest::dns::Resolve` connect-time pinning to defeat DNS rebinding.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use thiserror::Error;
use url::{Host, Url};

/// Errors produced by [`SsrfGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SsrfError {
    #[error("URL is missing a valid host")]
    MissingHost,
    #[error("hostname `{host}` is blocked by SSRF policy: {reason}")]
    BlockedHost { host: String, reason: &'static str },
    #[error("IP address `{ip}` for host `{host}` is blocked by SSRF policy: {reason}")]
    BlockedIp {
        host: String,
        ip: IpAddr,
        reason: &'static str,
    },
    #[error("DNS resolution failed for `{host}`: {detail}")]
    DnsResolutionFailed { host: String, detail: String },
}

/// Configuration for [`SsrfGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SsrfConfig {
    /// **TEST HARNESS ONLY**: permits loopback (`127.0.0.0/8`, `::1`, `localhost`)
    /// when running in-process mock-internet integration tests. Must ALWAYS be
    /// `false` in production deployments!
    pub allow_loopback_for_tests: bool,
}

/// Async DNS validator and `reqwest` resolver blocking loopback, RFC 1918 private,
/// link-local, CGNAT, multicast, and cloud metadata endpoints.
#[derive(Debug, Clone)]
pub struct SsrfGuard {
    config: SsrfConfig,
}

impl Default for SsrfGuard {
    fn default() -> Self {
        Self::new(SsrfConfig::default())
    }
}

impl SsrfGuard {
    pub fn new(config: SsrfConfig) -> Self {
        Self { config }
    }

    pub fn allow_loopback_for_tests(&self) -> bool {
        self.config.allow_loopback_for_tests
    }

    /// Synchronously validate an IP address against the SSRF blocklist.
    pub fn validate_ip(&self, host: &str, ip: IpAddr) -> Result<(), SsrfError> {
        if let Some(reason) = is_ip_blocked(ip, self.config.allow_loopback_for_tests) {
            return Err(SsrfError::BlockedIp {
                host: host.to_string(),
                ip,
                reason,
            });
        }
        Ok(())
    }

    /// Synchronously validate a hostname before issuing a DNS lookup.
    pub fn validate_hostname(&self, host: &str) -> Result<(), SsrfError> {
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if lower.is_empty() {
            return Err(SsrfError::MissingHost);
        }

        // Explicitly block well-known internal/cloud metadata hostnames.
        if lower == "metadata.google.internal"
            || lower == "metadata.goog"
            || lower == "metadata"
            || lower == "instance-data"
            || lower.ends_with(".internal")
            || lower.ends_with(".local")
            || lower.ends_with(".localhost")
        {
            return Err(SsrfError::BlockedHost {
                host: host.to_string(),
                reason: "internal or metadata hostname",
            });
        }

        if lower == "localhost" && !self.config.allow_loopback_for_tests {
            return Err(SsrfError::BlockedHost {
                host: host.to_string(),
                reason: "loopback hostname",
            });
        }

        Ok(())
    }

    /// Resolve a hostname asynchronously and verify that **every** returned IP address
    /// is globally routable and permitted by SSRF policy.
    pub async fn resolve_and_check(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>, SsrfError> {
        // Strip IPv6 brackets if present.
        let clean_host = host.trim_start_matches('[').trim_end_matches(']');

        // Direct IP literal check (no DNS needed).
        if let Ok(ip) = clean_host.parse::<IpAddr>() {
            self.validate_ip(clean_host, ip)?;
            return Ok(vec![SocketAddr::new(ip, port)]);
        }

        self.validate_hostname(clean_host)?;

        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((clean_host, port))
            .await
            .map_err(|e| SsrfError::DnsResolutionFailed {
                host: clean_host.to_string(),
                detail: e.to_string(),
            })?
            .collect();

        if addrs.is_empty() {
            return Err(SsrfError::DnsResolutionFailed {
                host: clean_host.to_string(),
                detail: "DNS returned zero addresses".into(),
            });
        }

        // Reject the entire host if ANY resolved A/AAAA record points to a blocked range.
        for addr in &addrs {
            self.validate_ip(clean_host, addr.ip())?;
        }

        Ok(addrs)
    }

    /// Validate a parsed `url::Url` by checking its host and resolving DNS.
    pub async fn check_url(&self, url: &Url) -> Result<Vec<SocketAddr>, SsrfError> {
        let port = url.port_or_known_default().unwrap_or(80);
        match url.host() {
            Some(Host::Ipv4(ip)) => {
                let ip_addr = IpAddr::V4(ip);
                self.validate_ip(&ip.to_string(), ip_addr)?;
                Ok(vec![SocketAddr::new(ip_addr, port)])
            }
            Some(Host::Ipv6(ip)) => {
                let ip_addr = IpAddr::V6(ip);
                self.validate_ip(&ip.to_string(), ip_addr)?;
                Ok(vec![SocketAddr::new(ip_addr, port)])
            }
            Some(Host::Domain(domain)) => self.resolve_and_check(domain, port).await,
            None => Err(SsrfError::MissingHost),
        }
    }

    /// Build a concrete `reqwest::dns::Resolve` implementation that validates every DNS
    /// resolution at connect time to prevent DNS-rebinding TOCTOU attacks.
    pub fn into_reqwest_resolver(self: Arc<Self>) -> Arc<SsrfDnsResolver> {
        Arc::new(SsrfDnsResolver { guard: self })
    }
}

impl Resolve for SsrfGuard {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = self.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = guard
                .resolve_and_check(&host, 0)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Returns `Some(reason)` if `ip` belongs to a blocked SSRF range.
pub fn is_ip_blocked(ip: IpAddr, allow_loopback_for_tests: bool) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => is_ipv4_blocked(v4, allow_loopback_for_tests),
        IpAddr::V6(v6) => is_ipv6_blocked(v6, allow_loopback_for_tests),
    }
}

fn is_ipv4_blocked(ip: Ipv4Addr, allow_loopback_for_tests: bool) -> Option<&'static str> {
    let o = ip.octets();

    // Explicit cloud metadata endpoint (AWS / GCP / Azure IMDS: 169.254.169.254).
    if o == [169, 254, 169, 254] {
        return Some("cloud metadata endpoint (169.254.169.254)");
    }

    // 0.0.0.0/8 ("this network" / unspecified)
    if o[0] == 0 {
        return Some("unspecified / current network (0.0.0.0/8)");
    }

    // 127.0.0.0/8 (loopback)
    if o[0] == 127 {
        return if allow_loopback_for_tests {
            None
        } else {
            Some("loopback range (127.0.0.0/8)")
        };
    }

    // 10.0.0.0/8 (RFC 1918 private)
    if o[0] == 10 {
        return Some("RFC 1918 private network (10.0.0.0/8)");
    }

    // 172.16.0.0/12 (RFC 1918 private)
    if o[0] == 172 && (16..=31).contains(&o[1]) {
        return Some("RFC 1918 private network (172.16.0.0/12)");
    }

    // 192.168.0.0/16 (RFC 1918 private)
    if o[0] == 192 && o[1] == 168 {
        return Some("RFC 1918 private network (192.168.0.0/16)");
    }

    // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        return Some("CGNAT shared address space (100.64.0.0/10)");
    }

    // 169.254.0.0/16 (RFC 3927 link-local)
    if o[0] == 169 && o[1] == 254 {
        return Some("link-local range (169.254.0.0/16)");
    }

    // 192.0.0.0/24 (IETF protocol assignments)
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return Some("IETF protocol assignments (192.0.0.0/24)");
    }

    // Documentation TEST-NETs: 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
    if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        return Some("documentation TEST-NET range");
    }

    // 198.18.0.0/15 (benchmarking)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return Some("benchmarking range (198.18.0.0/15)");
    }

    // 224.0.0.0/4 (multicast)
    if (224..=239).contains(&o[0]) {
        return Some("multicast range (224.0.0.0/4)");
    }

    // 240.0.0.0/4 (reserved / broadcast)
    if o[0] >= 240 {
        return Some("reserved / broadcast range (240.0.0.0/4)");
    }

    None
}

fn is_ipv6_blocked(ip: Ipv6Addr, allow_loopback_for_tests: bool) -> Option<&'static str> {
    // Unwrap IPv4-mapped IPv6 addresses (::ffff:a.b.c.d) to prevent SSRF bypasses.
    if let Some(mapped_v4) = ip.to_ipv4_mapped() {
        return is_ipv4_blocked(mapped_v4, allow_loopback_for_tests);
    }

    let segs = ip.segments();

    // Unspecified (::)
    if ip.is_unspecified() {
        return Some("IPv6 unspecified (::)");
    }

    // Loopback (::1)
    if ip.is_loopback() {
        return if allow_loopback_for_tests {
            None
        } else {
            Some("IPv6 loopback (::1)")
        };
    }

    // NAT64 well-known prefix 64:ff9b::/96 -> check embedded IPv4!
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_ipv4_blocked(embedded, allow_loopback_for_tests);
    }

    // Deprecated IPv4-compatible IPv6 (::a.b.c.d)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_ipv4_blocked(embedded, allow_loopback_for_tests);
    }

    // Unique Local Addresses (fc00::/7)
    if (segs[0] & 0xfe00) == 0xfc00 {
        return Some("IPv6 unique local private range (fc00::/7)");
    }

    // Link-local (fe80::/10)
    if (segs[0] & 0xffc0) == 0xfe80 {
        return Some("IPv6 link-local range (fe80::/10)");
    }

    // Deprecated site-local (fec0::/10)
    if (segs[0] & 0xffc0) == 0xfec0 {
        return Some("IPv6 site-local range (fec0::/10)");
    }

    // Multicast (ff00::/8)
    if (segs[0] & 0xff00) == 0xff00 {
        return Some("IPv6 multicast range (ff00::/8)");
    }

    // Documentation (2001:db8::/32)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return Some("IPv6 documentation range (2001:db8::/32)");
    }

    None
}

/// Custom `reqwest` DNS resolver backed by [`SsrfGuard`].
pub struct SsrfDnsResolver {
    guard: Arc<SsrfGuard>,
}

impl Resolve for SsrfDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = Arc::clone(&self.guard);
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = guard
                .resolve_and_check(&host, 0)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_loopback_private_link_local_cgnat_metadata_and_ipv6() {
        let guard = SsrfGuard::default();

        let blocked_urls = [
            "http://127.0.0.1/",
            "http://127.0.1.5:8080/admin",
            "http://10.0.0.1/internal",
            "http://172.16.0.1/",
            "http://172.31.255.254/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://100.127.255.254/",
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.1.2/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://localhost:8080/",
        ];

        for raw in blocked_urls {
            let url = Url::parse(raw).unwrap();
            let res = guard.check_url(&url).await;
            assert!(res.is_err(), "expected SSRF guard to block `{raw}`");
        }
    }

    #[tokio::test]
    async fn allows_public_ip_literals_and_loopback_only_when_explicitly_enabled() {
        let prod_guard = SsrfGuard::default();
        assert!(prod_guard
            .check_url(&Url::parse("https://93.184.216.34/").unwrap())
            .await
            .is_ok());
        assert!(prod_guard
            .check_url(&Url::parse("https://[2606:2800:220:1:248:1893:25c8:1946]/").unwrap())
            .await
            .is_ok());
        assert!(prod_guard
            .check_url(&Url::parse("http://127.0.0.1:9999/").unwrap())
            .await
            .is_err());

        let test_guard = SsrfGuard::new(SsrfConfig {
            allow_loopback_for_tests: true,
        });
        assert!(test_guard
            .check_url(&Url::parse("http://127.0.0.1:9999/").unwrap())
            .await
            .is_ok());
        assert!(test_guard
            .check_url(&Url::parse("http://[::1]:9999/").unwrap())
            .await
            .is_ok());
        // Even with allow_loopback_for_tests, private/metadata IPs stay strictly blocked!
        assert!(test_guard
            .check_url(&Url::parse("http://10.0.0.1/").unwrap())
            .await
            .is_err());
        assert!(test_guard
            .check_url(&Url::parse("http://169.254.169.254/latest/meta-data/").unwrap())
            .await
            .is_err());
    }
}
