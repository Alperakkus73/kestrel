//! Pure-Rust DNS-over-HTTPS (DoH) resolver supporting RFC 8427 JSON (`application/dns-json`)
//! and RFC 8484 wire-format (`application/dns-message`) with TTL-bounded LRU caching.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroUsize;
use std::time::Duration;

use kestrel_types::{KestrelError, KestrelResult};
use lru::LruCache;
use parking_lot::Mutex;
use serde::Deserialize;

use crate::util::now_unix_secs;

/// Built-in or custom DNS-over-HTTPS endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DohProvider {
    Cloudflare,
    Google,
    Quad9,
    Custom(String),
}

impl DohProvider {
    /// Returns the HTTPS endpoint URL for this provider.
    pub fn endpoint(&self) -> &str {
        match self {
            Self::Cloudflare => "https://cloudflare-dns.com/dns-query",
            Self::Google => "https://dns.google/resolve",
            Self::Quad9 => "https://dns.quad9.net:5053/dns-query",
            Self::Custom(url) => url.as_str(),
        }
    }
}

/// DNS query record type supported by [`DohResolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DohRecordType {
    A = 1,
    AAAA = 28,
}

impl DohRecordType {
    fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::AAAA => "AAAA",
        }
    }
}

/// Single parsed DNS answer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DohRecord {
    pub ip: IpAddr,
    pub ttl: u32,
}

#[derive(Debug, Clone)]
struct CachedDnsEntry {
    ips: Vec<IpAddr>,
    expires_at_unix: u64,
}

#[derive(Debug, Deserialize)]
struct DohJsonResponse {
    #[serde(rename = "Status", default)]
    status: u16,
    #[serde(rename = "Answer", default)]
    answer: Vec<DohJsonAnswer>,
}

#[derive(Debug, Deserialize)]
struct DohJsonAnswer {
    #[serde(rename = "type", default)]
    record_type: u16,
    #[serde(rename = "TTL", default)]
    ttl: u32,
    #[serde(default)]
    data: String,
}

/// Async DNS-over-HTTPS resolver with built-in TTL-aware LRU caching.
pub struct DohResolver {
    endpoint: String,
    client: reqwest::Client,
    cache: Mutex<LruCache<String, CachedDnsEntry>>,
    cache_cap: NonZeroUsize,
    use_wire_format: bool,
}

impl DohResolver {
    /// Creates a new JSON-mode DoH resolver targeting `provider`.
    pub fn new(provider: DohProvider) -> KestrelResult<Self> {
        Self::with_options(provider.endpoint().to_string(), Duration::from_secs(5), 512, false)
    }

    /// Creates a DoH resolver with explicit endpoint, timeout, cache size, and wire/JSON mode.
    pub fn with_options(
        endpoint: String,
        timeout: Duration,
        cache_capacity: usize,
        use_wire_format: bool,
    ) -> KestrelResult<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .pool_max_idle_per_host(1)
            .pool_idle_timeout(Duration::from_secs(15))
            .user_agent("Kestrel-DoH/1.0")
            .build()
            .map_err(|e| KestrelError::Network(format!("failed to build DoH client: {e}")))?;
        let cap = NonZeroUsize::new(cache_capacity.max(16)).expect("non-zero cache capacity");
        Ok(Self {
            endpoint,
            client,
            cache: Mutex::new(LruCache::new(cap)),
            cache_cap: cap,
            use_wire_format,
        })
    }

    /// Returns the configured DoH endpoint URL.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Resolves `host` to IPv4 and/or IPv6 addresses, using the TTL cache when fresh.
    pub async fn resolve(&self, host: &str) -> KestrelResult<Vec<IpAddr>> {
        let clean = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.');
        if clean.is_empty() {
            return Err(KestrelError::InvalidUrl {
                url: host.to_string(),
                reason: "empty hostname for DoH lookup".into(),
            });
        }
        if let Ok(ip) = clean.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }

        let key = clean.to_ascii_lowercase();
        let now = now_unix_secs();
        {
            let mut cache = self.cache.lock();
            if let Some(entry) = cache.get(&key) {
                if entry.expires_at_unix > now {
                    return Ok(entry.ips.clone());
                }
            }
        }

        let mut records = self.query_record(&key, DohRecordType::A).await?;
        // Best-effort IPv6 lookup; do not fail if A records already succeeded.
        if let Ok(aaaa) = self.query_record(&key, DohRecordType::AAAA).await {
            records.extend(aaaa);
        }

        if records.is_empty() {
            return Err(KestrelError::Network(format!(
                "DoH lookup returned no A/AAAA records for `{key}`"
            )));
        }

        let min_ttl = records
            .iter()
            .map(|r| r.ttl)
            .min()
            .unwrap_or(60)
            .clamp(10, 3600) as u64;

        let mut ips = Vec::with_capacity(records.len());
        for rec in records {
            if !ips.contains(&rec.ip) {
                ips.push(rec.ip);
            }
        }

        self.cache.lock().put(
            key,
            CachedDnsEntry {
                ips: ips.clone(),
                expires_at_unix: now.saturating_add(min_ttl),
            },
        );
        Ok(ips)
    }

    /// Issues a single DoH record query (`A` or `AAAA`) to the configured endpoint.
    pub async fn query_record(
        &self,
        host: &str,
        record_type: DohRecordType,
    ) -> KestrelResult<Vec<DohRecord>> {
        if self.use_wire_format {
            let packet = encode_dns_query(host, record_type)?;
            let resp = self
                .client
                .post(&self.endpoint)
                .header(http::header::CONTENT_TYPE, "application/dns-message")
                .header(http::header::ACCEPT, "application/dns-message")
                .body(packet)
                .send()
                .await
                .map_err(|e| KestrelError::Network(format!("DoH wire request failed: {e}")))?;

            if !resp.status().is_success() {
                return Err(KestrelError::Network(format!(
                    "DoH server returned HTTP {}",
                    resp.status()
                )));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| KestrelError::Network(format!("DoH wire read failed: {e}")))?;
            decode_dns_response(&bytes)
        } else {
            let sep = if self.endpoint.contains('?') { '&' } else { '?' };
            let url = format!(
                "{}{sep}name={}&type={}",
                self.endpoint,
                host,
                record_type.as_str()
            );
            let resp = self
                .client
                .get(&url)
                .header(http::header::ACCEPT, "application/dns-json")
                .send()
                .await
                .map_err(|e| KestrelError::Network(format!("DoH JSON request failed: {e}")))?;

            if !resp.status().is_success() {
                return Err(KestrelError::Network(format!(
                    "DoH server returned HTTP {}",
                    resp.status()
                )));
            }

            let body: DohJsonResponse = resp
                .json()
                .await
                .map_err(|e| KestrelError::Serialization(format!("invalid DoH JSON: {e}")))?;

            if body.status != 0 {
                return Err(KestrelError::Network(format!(
                    "DoH DNS RCODE {} for `{host}`",
                    body.status
                )));
            }

            let target_type = record_type as u16;
            let mut out = Vec::new();
            for ans in body.answer {
                if ans.record_type != target_type {
                    continue;
                }
                if let Ok(ip) = ans.data.trim().parse::<IpAddr>() {
                    out.push(DohRecord { ip, ttl: ans.ttl });
                }
            }
            Ok(out)
        }
    }

    /// Clears the in-memory DoH response cache and releases internal bucket capacity.
    pub fn clear_cache(&self) {
        let mut guard = self.cache.lock();
        *guard = LruCache::new(self.cache_cap);
    }

    /// Returns the number of cached hostnames.
    pub fn cached_len(&self) -> usize {
        self.cache.lock().len()
    }

    /// Returns the estimated heap + struct RAM footprint of this [`DohResolver`] in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let guard = self.cache.lock();
        let entry_bytes: usize = guard
            .iter()
            .map(|(k, v)| {
                k.capacity()
                    + v.ips.capacity() * std::mem::size_of::<IpAddr>()
                    + std::mem::size_of::<CachedDnsEntry>()
                    + 64
            })
            .sum();
        std::mem::size_of::<Self>() + self.endpoint.capacity() + entry_bytes
    }
}

/// Encodes a minimal RFC 1035 / RFC 8484 DNS query packet for `host` and `record_type`.
pub fn encode_dns_query(host: &str, record_type: DohRecordType) -> KestrelResult<Vec<u8>> {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(KestrelError::InvalidUrl {
            url: host.to_string(),
            reason: "invalid DNS hostname length".into(),
        });
    }

    let mut buf = Vec::with_capacity(12 + trimmed.len() + 6);
    // Header: ID=0 (RFC 8484 recommends 0 for HTTP caching), RD=1 (0x0100), QDCOUNT=1
    buf.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(KestrelError::InvalidUrl {
                url: host.to_string(),
                reason: "invalid DNS label length".into(),
            });
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // Root label

    let qtype = (record_type as u16).to_be_bytes();
    buf.extend_from_slice(&qtype);
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN (1)
    Ok(buf)
}

/// Decodes A (IPv4) and AAAA (IPv6) answer records from an RFC 1035 wire-format DNS response.
pub fn decode_dns_response(packet: &[u8]) -> KestrelResult<Vec<DohRecord>> {
    if packet.len() < 12 {
        return Err(KestrelError::Parse("DNS response shorter than 12-byte header".into()));
    }
    let rcode = packet[3] & 0x0f;
    if rcode != 0 {
        return Err(KestrelError::Network(format!("DNS response RCODE={rcode}")));
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 4 > packet.len() {
            return Err(KestrelError::Parse("truncated DNS question".into()));
        }
        offset += 4; // QTYPE + QCLASS
    }

    let mut records = Vec::with_capacity(ancount);
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 10 > packet.len() {
            return Err(KestrelError::Parse("truncated DNS answer header".into()));
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let ttl = u32::from_be_bytes([
            packet[offset + 4],
            packet[offset + 5],
            packet[offset + 6],
            packet[offset + 7],
        ]);
        let rdlength = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
        offset += 10;

        if offset + rdlength > packet.len() {
            return Err(KestrelError::Parse("truncated DNS rdata".into()));
        }
        let rdata = &packet[offset..offset + rdlength];
        offset += rdlength;

        if rclass == 1 {
            if rtype == DohRecordType::A as u16 && rdlength == 4 {
                let ip = IpAddr::V4(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
                records.push(DohRecord { ip, ttl });
            } else if rtype == DohRecordType::AAAA as u16 && rdlength == 16 {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                let ip = IpAddr::V6(Ipv6Addr::from(octets));
                records.push(DohRecord { ip, ttl });
            }
        }
    }

    Ok(records)
}

fn skip_dns_name(packet: &[u8], mut offset: usize) -> KestrelResult<usize> {
    let mut jumps = 0u8;
    loop {
        if offset >= packet.len() {
            return Err(KestrelError::Parse("DNS name out of bounds".into()));
        }
        let len = packet[offset];
        if len == 0 {
            return Ok(offset + 1);
        }
        // Compression pointer (top two bits set: 0b1100_0000)
        if (len & 0xc0) == 0xc0 {
            if offset + 2 > packet.len() {
                return Err(KestrelError::Parse("truncated DNS compression pointer".into()));
            }
            return Ok(offset + 2);
        }
        if (len & 0xc0) != 0 {
            return Err(KestrelError::Parse("invalid DNS label prefix".into()));
        }
        offset += 1 + (len as usize);
        jumps += 1;
        if jumps > 128 {
            return Err(KestrelError::Parse("DNS name label limit exceeded".into()));
        }
    }
}
