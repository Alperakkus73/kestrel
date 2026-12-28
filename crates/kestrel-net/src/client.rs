//! High-performance async HTTP/2 + rustls networking client with integrated ad/tracker shield,
//! persistent `redb`/LRU HTTP cache, privacy-isolated cookie jar, security policies, DoH helper,
//! and concurrent mobile-capped subresource loader.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ahash::AHashSet;
use kestrel_types::{
    BlockDecision, HttpResponseData, KestrelError, KestrelResult, RequestFilter, ResourceType,
};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::adblock::AdBlockEngine;
use crate::cache::{CacheLookup, HttpCache};
use crate::cookies::{CookieStore, CookieStoreConfig, ThirdPartyCookiePolicy};
use crate::doh::{DohProvider, DohResolver};
use crate::security::{
    csp_set_allows_resource, CspPolicy, MixedContentDecision, SecurityPolicy, SecurityPolicyConfig,
};

/// Default modern Android 14 mobile User-Agent advertised by Kestrel so global web
/// origins (YouTube, Google, Reddit, Cloudflare) serve full mobile documents instead of
/// redirecting to legacy `/supported_browsers` gates.
pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

/// Configuration for [`KestrelNetClient`].
#[derive(Debug, Clone)]
pub struct NetClientConfig {
    pub user_agent: String,
    pub accept_language: String,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub pool_idle_timeout: Duration,
    pub pool_max_idle_per_host: usize,
    /// Maximum allowed response body size in bytes for main documents (prevents mobile OOM).
    pub max_response_bytes: usize,
    /// Maximum allowed response body size in bytes for fetched subresources (CSS/images).
    pub max_subresource_bytes: usize,
    /// Maximum HTTP redirect hops before aborting.
    pub max_redirects: usize,
    /// Persistent `redb` cache directory (`None` selects in-memory LRU for incognito / tests).
    pub cache_dir: Option<PathBuf>,
    /// Maximum byte budget for the HTTP cache before LRU eviction triggers.
    pub cache_max_bytes: usize,
    /// Whether the built-in ad/tracker shield starts enabled.
    pub adblock_enabled: bool,
    /// Cookie jar configuration (defaults to blocking third-party cookies).
    pub cookie_config: CookieStoreConfig,
    /// Global web security policy (HSTS, Mixed-Content, optional SSRF defense).
    pub security_config: SecurityPolicyConfig,
    /// Optional DNS-over-HTTPS provider (instantiated lazily on first DoH lookup).
    pub doh_provider: Option<DohProvider>,
    /// Maximum number of external stylesheets + images fetched by `fetch_page_with_subresources`.
    pub max_subresources: usize,
    /// Maximum concurrent subresource fetches (mobile radio & HTTP/2 friendly).
    pub max_concurrent_subresources: usize,
}

impl Default for NetClientConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_string(),
            accept_language: "en-US,en;q=0.9".to_string(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(20),
            pool_idle_timeout: Duration::from_secs(30),
            pool_max_idle_per_host: 4,
            max_response_bytes: 8 * 1024 * 1024,
            max_subresource_bytes: 2 * 1024 * 1024,
            max_redirects: 10,
            cache_dir: None,
            cache_max_bytes: 8 * 1024 * 1024,
            adblock_enabled: true,
            cookie_config: CookieStoreConfig::default(),
            security_config: SecurityPolicyConfig::default(),
            doh_provider: None,
            max_subresources: 24,
            max_concurrent_subresources: 6,
        }
    }
}

impl NetClientConfig {
    /// Ultra-low-RAM preset tuned for Android mobile devices:
    /// - 4 MiB HTTP cache ceiling
    /// - 2 MiB max main-document response body (1 MiB subresource cap)
    /// - Small idle connection pool (`pool_max_idle_per_host = 2`, `pool_idle_timeout = 15s`)
    /// - Compact cookie jar limits and lazy DoH initialization
    pub fn mobile_low_ram() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_string(),
            accept_language: "en-US,en;q=0.9".to_string(),
            connect_timeout: Duration::from_secs(8),
            request_timeout: Duration::from_secs(15),
            pool_idle_timeout: Duration::from_secs(15),
            pool_max_idle_per_host: 2,
            max_response_bytes: 2 * 1024 * 1024,
            max_subresource_bytes: 1024 * 1024,
            max_redirects: 10,
            cache_dir: None,
            cache_max_bytes: 4 * 1024 * 1024,
            adblock_enabled: true,
            cookie_config: CookieStoreConfig {
                third_party_policy: ThirdPartyCookiePolicy::Block,
                max_cookies_per_domain: 32,
                max_total_cookies: 1000,
            },
            security_config: SecurityPolicyConfig::default(),
            doh_provider: None,
            max_subresources: 16,
            max_concurrent_subresources: 4,
        }
    }

    pub fn with_user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    pub fn with_cache_max_bytes(mut self, bytes: usize) -> Self {
        self.cache_max_bytes = bytes;
        self
    }

    pub fn with_max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    pub fn with_max_subresource_bytes(mut self, bytes: usize) -> Self {
        self.max_subresource_bytes = bytes;
        self
    }

    pub fn with_max_redirects(mut self, hops: usize) -> Self {
        self.max_redirects = hops;
        self
    }

    pub fn with_timeouts(mut self, connect: Duration, request: Duration) -> Self {
        self.connect_timeout = connect;
        self.request_timeout = request;
        self
    }

    pub fn with_pool_limits(mut self, max_idle_per_host: usize, idle_timeout: Duration) -> Self {
        self.pool_max_idle_per_host = max_idle_per_host;
        self.pool_idle_timeout = idle_timeout;
        self
    }

    pub fn with_adblock_enabled(mut self, enabled: bool) -> Self {
        self.adblock_enabled = enabled;
        self
    }

    pub fn with_cookie_policy(mut self, policy: ThirdPartyCookiePolicy) -> Self {
        self.cookie_config.third_party_policy = policy;
        self
    }

    pub fn with_ssrf_protection(mut self, enabled: bool) -> Self {
        self.security_config.ssrf_protection = enabled;
        self
    }

    pub fn with_security_config(mut self, security_config: SecurityPolicyConfig) -> Self {
        self.security_config = security_config;
        self
    }

    pub fn with_doh(mut self, provider: DohProvider) -> Self {
        self.doh_provider = Some(provider);
        self
    }

    pub fn with_subresource_limits(mut self, max_total: usize, max_concurrent: usize) -> Self {
        self.max_subresources = max_total;
        self.max_concurrent_subresources = max_concurrent.max(1);
        self
    }
}

/// Per-request options for [`KestrelNetClient::fetch_with_options`].
#[derive(Debug, Clone)]
pub struct RequestOptions {
    pub method: http::Method,
    pub page_url: Option<String>,
    pub resource_type: ResourceType,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub bypass_cache: bool,
    pub max_bytes_override: Option<usize>,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            method: http::Method::GET,
            page_url: None,
            resource_type: ResourceType::Document,
            headers: Vec::new(),
            body: None,
            bypass_cache: false,
            max_bytes_override: None,
        }
    }
}

/// A fetched external page subresource (stylesheet or image).
#[derive(Debug, Clone)]
pub struct Subresource {
    pub url: String,
    pub resource_type: ResourceType,
    pub response: HttpResponseData,
}

/// Combined result of [`KestrelNetClient::fetch_page_with_subresources`].
#[derive(Debug, Clone)]
pub struct PageBundle {
    pub document: HttpResponseData,
    pub stylesheets: Vec<Subresource>,
    pub images: Vec<Subresource>,
    /// `(url, reason_or_rule)` entries blocked by `AdBlockEngine`, CSP, or mixed-content rules.
    pub blocked_urls: Vec<(String, String)>,
    /// `(url, error_message)` entries that failed to download (non-fatal to the page load).
    pub failed_urls: Vec<(String, String)>,
    /// Parsed `Content-Security-Policy` headers delivered on the main document.
    pub csp_policies: Vec<CspPolicy>,
    /// Wall-clock duration in milliseconds covering document + concurrent subresources.
    pub total_fetch_ms: f64,
}

/// Cheaply cloneable, thread-safe async networking engine for Kestrel.
#[derive(Clone)]
pub struct KestrelNetClient {
    http: reqwest::Client,
    config: Arc<NetClientConfig>,
    adblock: Arc<AdBlockEngine>,
    cache: Arc<HttpCache>,
    cookies: Arc<CookieStore>,
    security: Arc<SecurityPolicy>,
    doh: Arc<OnceLock<Option<Arc<DohResolver>>>>,
}

impl KestrelNetClient {
    /// Builds a new [`KestrelNetClient`] from `config`.
    ///
    /// [`DohResolver`] is initialized lazily via `OnceLock` on first use so idle clients
    /// do not allocate an extra TLS/HTTP client or DNS cache.
    pub fn new(config: NetClientConfig) -> KestrelResult<Self> {
        let adblock = Arc::new(AdBlockEngine::new());
        adblock.set_enabled(config.adblock_enabled);
        let cache = Arc::new(HttpCache::open(
            config.cache_dir.as_deref(),
            config.cache_max_bytes,
        )?);
        let cookies = Arc::new(CookieStore::new(config.cookie_config.clone()));
        let security = Arc::new(SecurityPolicy::new(config.security_config.clone()));
        Self::with_components(config, adblock, cache, cookies, security, None)
    }

    /// Builds a [`KestrelNetClient`] with default mobile-optimized configuration.
    pub fn with_defaults() -> KestrelResult<Self> {
        Self::new(NetClientConfig::default())
    }

    /// Builds a [`KestrelNetClient`] configured with [`NetClientConfig::mobile_low_ram()`].
    pub fn mobile_low_ram() -> KestrelResult<Self> {
        Self::new(NetClientConfig::mobile_low_ram())
    }

    /// Builds a [`KestrelNetClient`] reusing caller-provided shared subsystems.
    pub fn with_components(
        config: NetClientConfig,
        adblock: Arc<AdBlockEngine>,
        cache: Arc<HttpCache>,
        cookies: Arc<CookieStore>,
        security: Arc<SecurityPolicy>,
        doh: Option<Arc<DohResolver>>,
    ) -> KestrelResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .pool_idle_timeout(config.pool_idle_timeout)
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            // Redirects are handled manually so AdBlock, SSRF, HSTS, and Cookie isolation
            // are enforced on every single hop with explicit cycle detection.
            .redirect(reqwest::redirect::Policy::none())
            .gzip(true)
            .brotli(true)
            .deflate(true)
            .use_rustls_tls()
            .build()
            .map_err(|e| KestrelError::Network(format!("failed to initialize HTTP client: {e}")))?;

        let doh_cell = OnceLock::new();
        if let Some(resolver) = doh {
            let _ = doh_cell.set(Some(resolver));
        } else if config.doh_provider.is_none() {
            let _ = doh_cell.set(None);
        }

        Ok(Self {
            http,
            config: Arc::new(config),
            adblock,
            cache,
            cookies,
            security,
            doh: Arc::new(doh_cell),
        })
    }

    /// Returns a reference to the integrated [`AdBlockEngine`].
    #[inline]
    pub fn adblock(&self) -> &Arc<AdBlockEngine> {
        &self.adblock
    }

    /// Returns a reference to the integrated [`HttpCache`].
    #[inline]
    pub fn cache(&self) -> &Arc<HttpCache> {
        &self.cache
    }

    /// Returns a reference to the integrated [`CookieStore`].
    #[inline]
    pub fn cookies(&self) -> &Arc<CookieStore> {
        &self.cookies
    }

    /// Returns a reference to the integrated [`SecurityPolicy`].
    #[inline]
    pub fn security(&self) -> &Arc<SecurityPolicy> {
        &self.security
    }

    /// Returns the optional [`DohResolver`], lazily initializing it on first call if
    /// `config.doh_provider` is configured.
    #[inline]
    pub fn doh(&self) -> Option<&Arc<DohResolver>> {
        self.doh
            .get_or_init(|| {
                self.config
                    .doh_provider
                    .as_ref()
                    .and_then(|provider| DohResolver::new(provider.clone()).ok())
                    .map(Arc::new)
            })
            .as_ref()
    }

    /// Returns `true` if the lazy [`DohResolver`] has already been instantiated.
    #[inline]
    pub fn is_doh_initialized(&self) -> bool {
        self.doh.get().and_then(|opt| opt.as_ref()).is_some()
    }

    /// Returns the active [`NetClientConfig`].
    #[inline]
    pub fn config(&self) -> &NetClientConfig {
        &self.config
    }

    /// Toggles the ad/tracker shield at runtime.
    #[inline]
    pub fn set_adblock_enabled(&self, enabled: bool) {
        self.adblock.set_enabled(enabled);
    }

    /// Returns whether the ad/tracker shield is currently enabled.
    #[inline]
    pub fn is_adblock_enabled(&self) -> bool {
        self.adblock.is_enabled()
    }

    /// Immediately trims in-memory caches for mobile memory pressure (`Android onTrimMemory`):
    /// - Evicts the in-memory HTTP LRU cache (leaving persistent `redb` disk caches intact)
    /// - Clears the DoH DNS cache if DoH was initialized (never initializes DoH eagerly)
    /// - Prunes expired cookies and expired dynamic HSTS entries
    pub fn trim_memory(&self) {
        let _ = self.cache.trim_memory();
        if let Some(Some(doh)) = self.doh.get() {
            doh.clear_cache();
        }
        let _ = self.cookies.prune_expired();
        let _ = self.security.prune_expired_hsts();
    }

    /// Returns the estimated RAM footprint of all networking subsystems owned by this client
    /// (adblock engine, in-memory HTTP cache, cookie jar, HSTS store, and DoH cache if initialized).
    pub fn estimated_memory_bytes(&self) -> usize {
        let doh_bytes = self
            .doh
            .get()
            .and_then(|opt| opt.as_ref())
            .map_or(0, |d| d.estimated_memory_bytes());
        std::mem::size_of::<Self>()
            + self.adblock.estimated_memory_bytes()
            + self.cache.estimated_memory_bytes()
            + self.cookies.estimated_memory_bytes()
            + self.security.estimated_memory_bytes()
            + doh_bytes
    }

    /// Clears HTTP cache, cookies, dynamic HSTS state, and DoH cache.
    pub fn clear_browsing_data(&self) -> KestrelResult<()> {
        self.cache.clear()?;
        self.cookies.clear();
        self.security.clear_dynamic_hsts();
        if let Some(Some(doh)) = self.doh.get() {
            doh.clear_cache();
        }
        Ok(())
    }

    /// Fetches a top-level HTML/text document (`ResourceType::Document`).
    pub async fn fetch_document(&self, url: &str) -> KestrelResult<HttpResponseData> {
        self.fetch_with_options(url, RequestOptions::default()).await
    }

    /// Fetches a subresource (`Stylesheet`, `Image`, `Script`, `Font`, `Xhr`, etc.)
    /// associated with an optional top-level `page_url`.
    pub async fn fetch_resource(
        &self,
        url: &str,
        page_url: Option<&str>,
        resource_type: ResourceType,
    ) -> KestrelResult<HttpResponseData> {
        self.fetch_with_options(
            url,
            RequestOptions {
                page_url: page_url.map(ToOwned::to_owned),
                resource_type,
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// Sends an HTTP `POST` request with a JSON-serialized payload.
    pub async fn post_json<T: Serialize + ?Sized>(
        &self,
        url: &str,
        payload: &T,
    ) -> KestrelResult<HttpResponseData> {
        let body = serde_json::to_vec(payload)?;
        self.fetch_with_options(
            url,
            RequestOptions {
                method: http::Method::POST,
                resource_type: ResourceType::Xhr,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Some(body),
                bypass_cache: true,
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// Executes an HTTP request through Kestrel's full security, ad-blocking, caching,
    /// cookie-isolation, redirect-safety, and streaming size-cap pipeline.
    pub async fn fetch_with_options(
        &self,
        url: &str,
        options: RequestOptions,
    ) -> KestrelResult<HttpResponseData> {
        let started = Instant::now();
        let mut current_url = Url::parse(url).map_err(|e| KestrelError::InvalidUrl {
            url: url.to_string(),
            reason: e.to_string(),
        })?;

        let page_parsed = match options.page_url.as_deref() {
            Some(p) => Url::parse(p).ok(),
            None => None,
        };
        let page_host = page_parsed
            .as_ref()
            .and_then(Url::host_str)
            .map(ToOwned::to_owned);

        let max_bytes = options.max_bytes_override.unwrap_or_else(|| {
            if options.resource_type == ResourceType::Document {
                self.config.max_response_bytes
            } else {
                self.config.max_subresource_bytes
            }
        });

        let mut method = options.method.clone();
        let mut req_body = options.body.clone();
        let mut visited: AHashSet<String> = AHashSet::new();
        let mut hops = 0usize;

        loop {
            // 1. Apply HSTS / HTTPS-Only upgrade before touching the wire.
            current_url = self.security.apply_hsts_upgrade(&current_url);

            // 2. Validate scheme & static host/IP SSRF rules.
            self.security.validate_request_url(&current_url)?;

            // 3. Evaluate Mixed-Content when loading subresources on an HTTPS page.
            if let Some(ref p_url) = page_parsed {
                match self
                    .security
                    .check_mixed_content(p_url, &current_url, options.resource_type)
                {
                    MixedContentDecision::Allow | MixedContentDecision::Warn => {}
                    MixedContentDecision::UpgradeToHttps(upgraded) => {
                        current_url = upgraded;
                    }
                    MixedContentDecision::Block { reason } => {
                        return Err(KestrelError::Network(reason));
                    }
                }
            }

            // 4. PRE-FLIGHT AD/TRACKER SHIELD — blocks BEFORE DNS, TCP, or TLS handshake!
            if let BlockDecision::Block { rule } = self.adblock.check(
                current_url.as_str(),
                page_host.as_deref(),
                options.resource_type,
            ) {
                return Err(KestrelError::BlockedByShield {
                    url: current_url.to_string(),
                    rule,
                });
            }

            // 5. SSRF DNS resolution check (if enabled).
            if self.security.is_ssrf_protected() {
                self.verify_ssrf_dns(&current_url).await?;
            }

            let is_get = method == http::Method::GET;
            let is_safe = method == http::Method::GET || method == http::Method::HEAD;
            let cache_key = current_url.as_str().to_string();

            // 6. Check HTTP Cache for GET requests.
            let mut revalidation_headers: Vec<(http::header::HeaderName, String)> = Vec::new();
            if is_get && !options.bypass_cache {
                match self.cache.lookup(&cache_key) {
                    CacheLookup::Fresh(cached) => {
                        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                        let mut resp = cached.into_http_response(elapsed_ms);
                        resp.url = url.to_string();
                        return Ok(resp);
                    }
                    CacheLookup::StaleRevalidate {
                        etag,
                        last_modified,
                        ..
                    } => {
                        if let Some(et) = etag {
                            revalidation_headers.push((http::header::IF_NONE_MATCH, et));
                        }
                        if let Some(lm) = last_modified {
                            revalidation_headers.push((http::header::IF_MODIFIED_SINCE, lm));
                        }
                    }
                    CacheLookup::Miss => {}
                }
            }

            visited.insert(cache_key.clone());

            // 7. Build reqwest Request with cookies, Accept headers, and conditional validators.
            let mut req_builder = self.http.request(method.clone(), current_url.clone());

            let has_explicit_accept = options
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("accept"));
            if !has_explicit_accept {
                req_builder = req_builder.header(
                    http::header::ACCEPT,
                    default_accept_header(options.resource_type),
                );
            }

            let has_explicit_lang = options
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("accept-language"));
            if !has_explicit_lang {
                req_builder = req_builder.header(
                    http::header::ACCEPT_LANGUAGE,
                    &self.config.accept_language,
                );
            }

            if options.resource_type == ResourceType::Document {
                const DOC_BROWSER_HEADERS: &[(&str, &str)] = &[
                    ("sec-ch-ua", "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\""),
                    ("sec-ch-ua-mobile", "?1"),
                    ("sec-ch-ua-platform", "\"Android\""),
                    ("upgrade-insecure-requests", "1"),
                    ("sec-fetch-dest", "document"),
                    ("sec-fetch-mode", "navigate"),
                    ("sec-fetch-site", "none"),
                    ("sec-fetch-user", "?1"),
                ];
                for &(hdr_name, hdr_val) in DOC_BROWSER_HEADERS {
                    if !options
                        .headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case(hdr_name))
                    {
                        req_builder = req_builder.header(hdr_name, hdr_val);
                    }
                }
            }

            for (name, value) in &options.headers {
                req_builder = req_builder.header(name.as_str(), value.as_str());
            }

            for (name, value) in &revalidation_headers {
                req_builder = req_builder.header(name, value.as_str());
            }

            let has_explicit_cookie = options
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie"));
            if !has_explicit_cookie {
                let top_url_for_cookies = if options.resource_type == ResourceType::Document {
                    page_parsed.as_ref()
                } else {
                    page_parsed.as_ref().or(Some(&current_url))
                };
                if let Some(cookie_hdr) = self.cookies.cookie_header_for_request(
                    &current_url,
                    top_url_for_cookies,
                    options.resource_type,
                    is_safe,
                ) {
                    req_builder = req_builder.header(http::header::COOKIE, cookie_hdr);
                }
            }

            if let Some(ref body_bytes) = req_body {
                req_builder = req_builder.body(body_bytes.clone());
            }

            // 8. Execute request over pooled HTTP/2 / TLS 1.3 connection.
            let mut resp = req_builder.send().await.map_err(|e| {
                KestrelError::Network(format!("HTTP request to `{current_url}` failed: {e}"))
            })?;

            let status = resp.status().as_u16();
            let mut resp_headers: Vec<(String, String)> = Vec::with_capacity(resp.headers().len());
            let mut location_hdr: Option<String> = None;
            let mut content_type = String::new();

            let top_url_for_set_cookie = if options.resource_type == ResourceType::Document {
                Some(&current_url)
            } else {
                page_parsed.as_ref().or(Some(&current_url))
            };

            for (name, val) in resp.headers() {
                let Ok(val_str) = val.to_str() else {
                    continue;
                };
                let key = name.as_str().to_ascii_lowercase();
                if key == "set-cookie" {
                    let _ = self.cookies.store_from_header(
                        &current_url,
                        top_url_for_set_cookie,
                        val_str,
                    );
                } else if key == "strict-transport-security" {
                    self.security.record_hsts_header(&current_url, val_str);
                } else if key == "location" {
                    location_hdr = Some(val_str.to_string());
                } else if key == "content-type" {
                    content_type = val_str.to_string();
                }
                resp_headers.push((key, val_str.to_string()));
            }

            // 9. Handle HTTP Redirects with cycle + hop-limit protection.
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = location_hdr {
                    if hops >= self.config.max_redirects {
                        return Err(KestrelError::Network(format!(
                            "exceeded maximum redirects ({}) starting from `{url}`",
                            self.config.max_redirects
                        )));
                    }
                    let next_url = current_url.join(&loc).map_err(|e| KestrelError::InvalidUrl {
                        url: loc.clone(),
                        reason: format!("invalid redirect Location: {e}"),
                    })?;

                    if visited.contains(next_url.as_str()) {
                        return Err(KestrelError::Network(format!(
                            "redirect loop detected at `{next_url}`"
                        )));
                    }

                    // RFC 9110 §15.4: switch POST -> GET on 301/302/303 redirects.
                    if status == 303
                        || ((status == 301 || status == 302) && method == http::Method::POST)
                    {
                        method = http::Method::GET;
                        req_body = None;
                    }

                    current_url = next_url;
                    hops += 1;
                    continue;
                }
            }

            // 10. Handle `304 Not Modified` cache revalidation.
            if status == 304 && is_get && !options.bypass_cache {
                if let Some(refreshed) = self.cache.refresh_on_304(&cache_key, &resp_headers)? {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let mut out = refreshed.into_http_response(elapsed_ms);
                    out.url = url.to_string();
                    return Ok(out);
                }
            }

            // 11. Enforce response size cap before and during streaming body download.
            if let Some(content_len) = resp.content_length() {
                if content_len > max_bytes as u64 {
                    return Err(KestrelError::Network(format!(
                        "response from `{current_url}` ({content_len} bytes) exceeds max size cap ({max_bytes} bytes)"
                    )));
                }
            }

            let initial_cap = resp
                .content_length()
                .map(|c| (c as usize).min(max_bytes).min(256 * 1024))
                .unwrap_or(0);
            let mut body = Vec::with_capacity(initial_cap);
            while let Some(chunk) = resp.chunk().await.map_err(|e| {
                KestrelError::Network(format!("failed reading body from `{current_url}`: {e}"))
            })? {
                if body.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(KestrelError::Network(format!(
                        "streaming response from `{current_url}` exceeded max size cap ({max_bytes} bytes)"
                    )));
                }
                body.extend_from_slice(&chunk);
            }

            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let result = HttpResponseData {
                url: url.to_string(),
                final_url: current_url.to_string(),
                status,
                content_type,
                headers: resp_headers,
                body,
                fetch_ms: elapsed_ms,
                from_cache: false,
            };

            // 12. Persist cacheable GET response into HttpCache (keyed by final URL).
            if is_get && !options.bypass_cache {
                let mut cache_entry = result.clone();
                cache_entry.url = cache_key;
                let _ = self.cache.put(&cache_entry);
            }

            return Ok(result);
        }
    }

    /// Fetches an HTML document and concurrently downloads its external `<link rel="stylesheet">`
    /// and `<img src="...">` subresources up to mobile-safe caps while honoring `AdBlockEngine`,
    /// `Content-Security-Policy`, mixed-content policy, and `HttpCache`.
    pub async fn fetch_page_with_subresources(&self, url: &str) -> KestrelResult<PageBundle> {
        let started = Instant::now();
        let document = self.fetch_document(url).await?;
        let csp_policies = CspPolicy::parse_from_headers(&document.headers);

        let mut stylesheets = Vec::new();
        let mut images = Vec::new();
        let mut blocked_urls = Vec::new();
        let mut failed_urls = Vec::new();

        let looks_html = document.content_type.is_empty()
            || document
                .content_type
                .to_ascii_lowercase()
                .contains("text/html")
            || document
                .content_type
                .to_ascii_lowercase()
                .contains("application/xhtml");

        if looks_html && self.config.max_subresources > 0 && !document.body.is_empty() {
            if let Ok(base_url) = Url::parse(&document.final_url) {
                let html = String::from_utf8_lossy(&document.body);
                let refs = extract_subresource_refs(&html, &base_url, self.config.max_subresources);

                let semaphore = Arc::new(Semaphore::new(self.config.max_concurrent_subresources.max(1)));
                let mut join_set = JoinSet::new();

                for (order_idx, (sub_url, rt)) in refs.into_iter().enumerate() {
                    // Enforce document CSP before scheduling network I/O.
                    if !csp_policies.is_empty() {
                        if let Ok(parsed_sub) = Url::parse(&sub_url) {
                            if !csp_set_allows_resource(&csp_policies, &base_url, &parsed_sub, rt) {
                                blocked_urls.push((sub_url, "csp".to_string()));
                                continue;
                            }
                        }
                    }

                    let client = self.clone();
                    let page_final_url = document.final_url.clone();
                    let sem = Arc::clone(&semaphore);

                    join_set.spawn(async move {
                        let _permit = sem.acquire_owned().await.ok();
                        let res = client
                            .fetch_resource(&sub_url, Some(&page_final_url), rt)
                            .await;
                        (order_idx, sub_url, rt, res)
                    });
                }

                let mut css_ordered: Vec<(usize, Subresource)> = Vec::new();
                let mut img_ordered: Vec<(usize, Subresource)> = Vec::new();

                while let Some(joined) = join_set.join_next().await {
                    let Ok((idx, sub_url, rt, outcome)) = joined else {
                        continue;
                    };
                    match outcome {
                        Ok(response) => {
                            let asset = Subresource {
                                url: sub_url,
                                resource_type: rt,
                                response,
                            };
                            match rt {
                                ResourceType::Stylesheet => css_ordered.push((idx, asset)),
                                ResourceType::Image => img_ordered.push((idx, asset)),
                                _ => {}
                            }
                        }
                        Err(KestrelError::BlockedByShield { url, rule }) => {
                            blocked_urls.push((url, rule));
                        }
                        Err(err) => {
                            failed_urls.push((sub_url, err.to_string()));
                        }
                    }
                }

                css_ordered.sort_by_key(|(idx, _)| *idx);
                img_ordered.sort_by_key(|(idx, _)| *idx);
                stylesheets = css_ordered.into_iter().map(|(_, a)| a).collect();
                images = img_ordered.into_iter().map(|(_, a)| a).collect();
            }
        }

        let total_fetch_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(PageBundle {
            document,
            stylesheets,
            images,
            blocked_urls,
            failed_urls,
            csp_policies,
            total_fetch_ms,
        })
    }

    async fn verify_ssrf_dns(&self, url: &Url) -> KestrelResult<()> {
        let Some(host) = url.host_str() else {
            return Ok(());
        };
        let clean = host.trim_start_matches('[').trim_end_matches(']');
        if clean.parse::<std::net::IpAddr>().is_ok() {
            // Already verified by `validate_request_url`.
            return Ok(());
        }

        let ips: Vec<std::net::IpAddr> = if let Some(doh) = self.doh() {
            doh.resolve(clean).await?
        } else {
            let port = url.port_or_known_default().unwrap_or(80);
            let addrs = tokio::net::lookup_host((clean, port))
                .await
                .map_err(|e| KestrelError::Network(format!("DNS lookup failed for `{clean}`: {e}")))?;
            addrs.map(|sa| sa.ip()).collect()
        };

        self.security.validate_resolved_ips(clean, &ips)
    }
}

fn default_accept_header(rt: ResourceType) -> &'static str {
    match rt {
        ResourceType::Document => {
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
        }
        ResourceType::Stylesheet => "text/css,*/*;q=0.1",
        ResourceType::Image => "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.5",
        ResourceType::Script => "*/*",
        ResourceType::Font => "font/woff2,font/woff,font/ttf,*/*;q=0.5",
        ResourceType::Xhr => "application/json,text/plain,*/*",
        ResourceType::Media | ResourceType::Other => "*/*",
    }
}

/// Lightweight, zero-dependency HTML scanner extracting external `<link rel="stylesheet">`
/// and `<img src="...">` URLs without pulling an HTML parser into `kestrel-net`.
///
/// Prioritizes stylesheets before images so critical CSS is never dropped by `max_subresources`.
pub(crate) fn extract_subresource_refs(
    html: &str,
    document_url: &Url,
    max_subresources: usize,
) -> Vec<(String, ResourceType)> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut base_url = document_url.clone();

    let mut css_urls: Vec<String> = Vec::new();
    let mut img_urls: Vec<String> = Vec::new();
    let mut seen: AHashSet<String> = AHashSet::new();

    while i < len {
        // Seek next `<`.
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        i += rel_lt;

        // Skip HTML comments `<!-- ... -->`.
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end_rel) = find_subslice(&bytes[i + 4..], b"-->") {
                i += 4 + end_rel + 3;
            } else {
                break;
            }
            continue;
        }

        // Advance past `<` and parse tag name.
        let tag_start = i + 1;
        if tag_start >= len {
            break;
        }
        if matches!(bytes[tag_start], b'/' | b'!' | b'?') {
            i = skip_to_gt(bytes, tag_start);
            continue;
        }

        let mut name_end = tag_start;
        while name_end < len
            && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
        {
            name_end += 1;
        }
        let tag_name = &html[tag_start..name_end];
        let tag_close = find_tag_end(bytes, name_end);
        let attr_slice = &html[name_end..tag_close.min(len)];
        i = if tag_close < len { tag_close + 1 } else { len };

        // Skip raw-text `<script>...</script>` and `<style>...</style>` blocks so inline strings
        // containing `<img>` or `<link>` are never misread as real tags.
        if tag_name.eq_ignore_ascii_case("script") {
            i = skip_until_closing_tag(html, i, "</script");
            continue;
        }
        if tag_name.eq_ignore_ascii_case("style") {
            i = skip_until_closing_tag(html, i, "</style");
            continue;
        }

        if tag_name.eq_ignore_ascii_case("base") {
            if let Some(href) = find_html_attr(attr_slice, "href") {
                let decoded = decode_basic_html_entities(&href);
                if let Ok(resolved) = document_url.join(decoded.trim()) {
                    base_url = resolved;
                }
            }
            continue;
        }

        if tag_name.eq_ignore_ascii_case("link") {
            let rel = find_html_attr(attr_slice, "rel").unwrap_or_default();
            let has_stylesheet = rel
                .split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("stylesheet"));
            let is_alternate = rel
                .split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("alternate"));
            if has_stylesheet && !is_alternate {
                if let Some(href) = find_html_attr(attr_slice, "href") {
                    if let Some(resolved) = resolve_http_ref(&base_url, &href) {
                        if seen.insert(resolved.clone()) {
                            css_urls.push(resolved);
                        }
                    }
                }
            }
        } else if tag_name.eq_ignore_ascii_case("img") {
            if let Some(src) = find_html_attr(attr_slice, "src") {
                if let Some(resolved) = resolve_http_ref(&base_url, &src) {
                    if seen.insert(resolved.clone()) {
                        img_urls.push(resolved);
                    }
                }
            }
        }
    }

    let mut combined = Vec::with_capacity(max_subresources.min(css_urls.len() + img_urls.len()));
    for u in css_urls {
        if combined.len() >= max_subresources {
            break;
        }
        combined.push((u, ResourceType::Stylesheet));
    }
    for u in img_urls {
        if combined.len() >= max_subresources {
            break;
        }
        combined.push((u, ResourceType::Image));
    }
    combined
}

fn resolve_http_ref(base_url: &Url, raw: &str) -> Option<String> {
    let decoded = decode_basic_html_entities(raw);
    let trimmed = decoded.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
        || trimmed.starts_with("javascript:")
        || trimmed.starts_with('#')
    {
        return None;
    }
    let resolved = base_url.join(trimmed).ok()?;
    if matches!(resolved.scheme(), "http" | "https") {
        Some(resolved.into())
    } else {
        None
    }
}

fn decode_basic_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn skip_to_gt(bytes: &[u8], start: usize) -> usize {
    match bytes[start..].iter().position(|&b| b == b'>') {
        Some(rel) => start + rel + 1,
        None => bytes.len(),
    }
}

/// Finds the closing `>` of an HTML opening tag while respecting single/double quoted attributes.
fn find_tag_end(bytes: &[u8], mut i: usize) -> usize {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return i,
                _ => {}
            },
        }
        i += 1;
    }
    bytes.len()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn skip_until_closing_tag(html: &str, start: usize, closing_prefix_lower: &str) -> usize {
    let bytes = html.as_bytes();
    let needle = closing_prefix_lower.as_bytes();
    if bytes.len() < start + needle.len() {
        return bytes.len();
    }
    let mut i = start;
    while i + needle.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i..i + needle.len()]
                .iter()
                .zip(needle.iter())
                .all(|(&a, &b)| a.to_ascii_lowercase() == b)
        {
            return skip_to_gt(bytes, i + needle.len());
        }
        i += 1;
    }
    bytes.len()
}

/// Extracts an HTML attribute value (case-insensitive) from a tag's attribute substring.
fn find_html_attr(attrs: &str, target_name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name = &attrs[name_start..i];

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let value = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let v = &attrs[val_start..i];
                if i < len {
                    i += 1;
                }
                v
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                &attrs[val_start..i]
            }
        } else {
            ""
        };

        if name.eq_ignore_ascii_case(target_name) {
            return Some(value.to_string());
        }
    }
    None
}
