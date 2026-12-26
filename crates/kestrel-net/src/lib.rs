//! Kestrel networking, privacy, security, and HTTP caching stack.
//!
//! 100% pure-Rust, zero-C++ implementation designed for mobile performance and memory efficiency:
//! - [`AdBlockEngine`]: Zero-allocation pre-flight ad, tracker, analytics, fingerprinting,
//!   and cookie-nag shield implementing [`kestrel_types::RequestFilter`].
//! - [`HttpCache`]: Persistent `redb` + `postcard` HTTP cache with RFC 9111 `Cache-Control`,
//!   `ETag`/`304 Not Modified`, `Last-Modified`, byte-capped LRU eviction, and automatic
//!   in-memory LRU fallback.
//! - [`CookieStore`]: RFC 6265/6265bis cookie jar with `Secure`, `HttpOnly`, `SameSite`,
//!   `Max-Age`/`Expires`, and third-party cookie blocking / CHIPS partitioning by default.
//! - [`SecurityPolicy`]: HSTS upgrades, Mixed-Content checks, CORS preflight/response validator,
//!   CSP Level 3 header parser/evaluator, and optional SSRF private-IP protection.
//! - [`DohResolver`]: Pure-Rust DNS-over-HTTPS helper supporting JSON & RFC 8484 wire format.
//! - [`KestrelNetClient`]: Pooled HTTP/2 + rustls TLS 1.3 async client with redirect-loop
//!   protection, streaming max response size caps, and concurrent `fetch_page_with_subresources`.

pub mod adblock;
pub mod cache;
pub mod client;
pub mod cookies;
pub mod cosmetic;
pub mod doh;
pub mod privacy;
pub mod security;
mod util;

pub use adblock::{
    AdBlockEngine, AdBlockStats, BlockCategory, CategoryStats, LoadRulesReport, ResourceTypeMask,
    ThirdPartyMode,
};
pub use cache::{CacheControl, CacheLookup, CacheStats, CachedResponse, HttpCache};
pub use client::{
    KestrelNetClient, NetClientConfig, PageBundle, RequestOptions, Subresource, DEFAULT_USER_AGENT,
};
pub use cookies::{
    Cookie, CookieStats, CookieStore, CookieStoreConfig, CookieStoreOutcome, SameSite,
    ThirdPartyCookiePolicy,
};
pub use cosmetic::CosmeticFilterEngine;
pub use doh::{decode_dns_response, encode_dns_query, DohProvider, DohRecord, DohRecordType, DohResolver};
pub use privacy::{is_tracking_param, strip_tracking_params};
pub use security::{
    check_cors_preflight, check_cors_response, csp_set_allows_resource, format_origin,
    is_cors_simple_request, is_private_or_reserved_ip, is_same_origin, CorsDecision, CorsRequest,
    CspPolicy, CspPort, CspSource, MixedContentDecision, MixedContentMode, SecurityPolicy,
    SecurityPolicyConfig,
};

pub use kestrel_types::{
    BlockDecision, HttpResponseData, KestrelError, KestrelResult, RequestFilter, ResourceType,
};
