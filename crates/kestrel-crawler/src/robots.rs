//! RFC 9309 `robots.txt` parser, rule evaluator (longest-match precedence, `*` wildcard,
//! `$` end-of-URL anchor, `Crawl-delay`, `Sitemap`), and per-origin LRU TTL cache.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ahash::AHashMap;
use kestrel_types::{KestrelError, KestrelResult};
use lru::LruCache;
use parking_lot::Mutex;
use url::Url;

use crate::ssrf::SsrfGuard;
use crate::url_norm::build_origin;

/// Default maximum `robots.txt` payload size per RFC 9309 §2.5 (512 KiB).
pub const MAX_ROBOTS_BYTES: usize = 512 * 1024;

/// Maximum `Crawl-delay` honored to prevent malicious crawl stalls.
const MAX_CRAWL_DELAY_SECS: f64 = 60.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RobotsRule {
    pattern: String,
    allow: bool,
}

/// Parsed RFC 9309 ruleset for a specific user-agent on an origin.
#[derive(Debug, Clone, PartialEq)]
pub struct RobotsRules {
    rules: Vec<RobotsRule>,
    crawl_delay: Option<Duration>,
    sitemaps: Vec<String>,
}

impl RobotsRules {
    /// Policy permitting all paths (used on 4xx `robots.txt` per RFC 9309 §2.3.1.3).
    pub fn allow_all() -> Self {
        Self {
            rules: Vec::new(),
            crawl_delay: None,
            sitemaps: Vec::new(),
        }
    }

    /// Policy disallowing all paths (used on 5xx/unavailable `robots.txt` per RFC 9309 §2.3.1.4).
    pub fn disallow_all() -> Self {
        Self {
            rules: vec![RobotsRule {
                pattern: "/".to_string(),
                allow: false,
            }],
            crawl_delay: None,
            sitemaps: Vec::new(),
        }
    }

    /// Parse a `robots.txt` document for `user_agent` (e.g., `"KestrelBot"`),
    /// preferring exact/product-token matches and falling back to `*`.
    pub fn parse(content: &str, user_agent: &str) -> Self {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let ua_lower = user_agent.to_ascii_lowercase();

        #[derive(Default)]
        struct Group {
            agents: Vec<String>,
            rules: Vec<RobotsRule>,
            crawl_delay: Option<Duration>,
        }

        let mut groups: Vec<Group> = Vec::new();
        let mut sitemaps: Vec<String> = Vec::new();
        let mut current = Group::default();
        let mut seen_rule_in_group = false;

        for raw_line in content.split(['\n', '\r']) {
            // Strip comments starting at `#`.
            let line = match raw_line.find('#') {
                Some(idx) => &raw_line[..idx],
                None => raw_line,
            }
            .trim();

            if line.is_empty() {
                continue;
            }

            let Some((raw_field, raw_val)) = line.split_once(':') else {
                continue;
            };
            let field = raw_field.trim().to_ascii_lowercase();
            let value = raw_val.trim();

            match field.as_str() {
                "user-agent" => {
                    if value.is_empty() {
                        continue;
                    }
                    if seen_rule_in_group {
                        if !current.agents.is_empty() {
                            groups.push(current);
                        }
                        current = Group::default();
                        seen_rule_in_group = false;
                    }
                    current.agents.push(value.to_ascii_lowercase());
                }
                "allow" => {
                    seen_rule_in_group = true;
                    if !value.is_empty() {
                        current.rules.push(RobotsRule {
                            pattern: value.to_string(),
                            allow: true,
                        });
                    }
                }
                "disallow" => {
                    seen_rule_in_group = true;
                    // Per RFC 9309: an empty `Disallow:` directive allows all paths.
                    if !value.is_empty() {
                        current.rules.push(RobotsRule {
                            pattern: value.to_string(),
                            allow: false,
                        });
                    }
                }
                "crawl-delay" => {
                    seen_rule_in_group = true;
                    if let Ok(secs) = value.parse::<f64>() {
                        if secs.is_finite() && secs >= 0.0 {
                            let clamped = secs.min(MAX_CRAWL_DELAY_SECS);
                            current.crawl_delay = Some(Duration::from_secs_f64(clamped));
                        }
                    }
                }
                "sitemap" if !value.is_empty() && !sitemaps.iter().any(|s| s == value) => {
                    sitemaps.push(value.to_string());
                }
                _ => {
                    // Ignore unknown extensions per RFC 9309 §2.2.
                }
            }
        }

        if !current.agents.is_empty() {
            groups.push(current);
        }

        // RFC 9309 §2.2.1: prefer specific user-agent match(es); fall back to `*`.
        let mut specific_rules = Vec::new();
        let mut specific_delay: Option<Duration> = None;
        let mut matched_specific = false;

        let mut wildcard_rules = Vec::new();
        let mut wildcard_delay: Option<Duration> = None;

        for group in groups {
            let matches_specific = group.agents.iter().any(|a| agent_matches(a, &ua_lower));
            let matches_wildcard = group.agents.iter().any(|a| a == "*");

            if matches_specific {
                matched_specific = true;
                specific_rules.extend(group.rules);
                if let Some(d) = group.crawl_delay {
                    specific_delay = Some(specific_delay.map_or(d, |prev| prev.max(d)));
                }
            } else if matches_wildcard {
                wildcard_rules.extend(group.rules);
                if let Some(d) = group.crawl_delay {
                    wildcard_delay = Some(wildcard_delay.map_or(d, |prev| prev.max(d)));
                }
            }
        }

        if matched_specific {
            Self {
                rules: specific_rules,
                crawl_delay: specific_delay,
                sitemaps,
            }
        } else {
            Self {
                rules: wildcard_rules,
                crawl_delay: wildcard_delay,
                sitemaps,
            }
        }
    }

    /// Evaluate whether a path-and-query string (e.g., `/blog/post?id=1`) is allowed
    /// using RFC 9309 longest-match precedence (ties broken in favor of `Allow`).
    pub fn is_allowed(&self, path_and_query: &str) -> bool {
        let normalized_target = if path_and_query.starts_with('/') {
            path_and_query.to_string()
        } else {
            format!("/{path_and_query}")
        };

        let mut best_match: Option<(usize, bool)> = None;

        for rule in &self.rules {
            if pattern_matches(&rule.pattern, &normalized_target) {
                let len = rule.pattern.len();
                best_match = match best_match {
                    None => Some((len, rule.allow)),
                    Some((best_len, best_allow)) => {
                        if len > best_len {
                            Some((len, rule.allow))
                        } else if len == best_len {
                            // RFC 9309 §2.2.2: least restrictive rule (Allow) wins on tie.
                            Some((best_len, best_allow || rule.allow))
                        } else {
                            Some((best_len, best_allow))
                        }
                    }
                };
            }
        }

        best_match.is_none_or(|(_, allow)| allow)
    }

    /// Evaluate a full `url::Url`.
    pub fn is_url_allowed(&self, url: &Url) -> bool {
        let pq = path_and_query_of(url);
        self.is_allowed(&pq)
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay
    }

    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }
}

/// Product token matching per RFC 9309: `kestrelbot` matches `kestrelbot` or `kestrelbot/0.1`.
fn agent_matches(rule_agent: &str, our_agent_lower: &str) -> bool {
    if rule_agent == "*" || rule_agent.is_empty() {
        return false;
    }
    let rule_token = rule_agent.split('/').next().unwrap_or(rule_agent);
    let our_token = our_agent_lower
        .split('/')
        .next()
        .unwrap_or(our_agent_lower);
    rule_token == our_token
}

fn path_and_query_of(url: &Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    }
}

/// Non-backtracking RFC 9309 pattern matcher supporting `*` wildcards and `$` end anchor.
///
/// Runs in O(N * M) worst-case time with O(1) memory, completely immune to ReDoS.
fn pattern_matches(pattern: &str, target: &str) -> bool {
    let (anchored_end, pat_str) = match pattern.strip_suffix('$') {
        Some(stripped) => (true, stripped),
        None => (false, pattern),
    };

    let p = pat_str.as_bytes();
    let t = target.as_bytes();

    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if !anchored_end && pi == p.len() {
            return true;
        }
        if pi < p.len() && p[pi] == b'*' {
            // Collapse consecutive `*` wildcards.
            while pi < p.len() && p[pi] == b'*' {
                pi += 1;
            }
            if pi == p.len() && !anchored_end {
                return true;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    // Consume trailing wildcards in the pattern.
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }

    if anchored_end {
        pi == p.len() && ti == t.len()
    } else {
        pi == p.len()
    }
}

/// Decision returned by [`RobotsEngine::check`].
#[derive(Debug, Clone)]
pub struct RobotsDecision {
    pub allowed: bool,
    pub crawl_delay: Option<Duration>,
    pub sitemaps: Vec<String>,
    pub from_cache: bool,
}

#[derive(Debug, Clone)]
struct CachedRobots {
    rules: RobotsRules,
    expires_at: Instant,
}

/// Configuration for [`RobotsEngine`].
#[derive(Debug, Clone)]
pub struct RobotsConfig {
    /// Product token matched against `User-agent:` directives (default: `"KestrelBot"`).
    pub user_agent: String,
    /// Maximum cached origins in the LRU cache (default: `10_000`).
    pub cache_capacity: usize,
    /// Cache TTL for successful / 4xx responses (default: 6 hours).
    pub cache_ttl: Duration,
    /// Shorter TTL for transient 5xx/network errors (default: 15 minutes).
    pub error_ttl: Duration,
    /// Timeout for fetching `/robots.txt` (default: 10 seconds).
    pub fetch_timeout: Duration,
}

impl Default for RobotsConfig {
    fn default() -> Self {
        Self {
            user_agent: "KestrelBot".to_string(),
            cache_capacity: 10_000,
            cache_ttl: Duration::from_secs(6 * 3600),
            error_ttl: Duration::from_secs(15 * 60),
            fetch_timeout: Duration::from_secs(10),
        }
    }
}

/// Asynchronous RFC 9309 `robots.txt` engine with per-origin LRU TTL caching
/// and in-flight request coalescing.
pub struct RobotsEngine {
    config: RobotsConfig,
    client: reqwest::Client,
    ssrf: Arc<SsrfGuard>,
    cache: Mutex<LruCache<String, CachedRobots>>,
    /// Per-origin async mutex so concurrent workers on a new domain fetch `/robots.txt` once.
    origin_locks: Mutex<AHashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl RobotsEngine {
    pub fn new(config: RobotsConfig, client: reqwest::Client, ssrf: Arc<SsrfGuard>) -> Self {
        let cap = NonZeroUsize::new(config.cache_capacity.max(1)).expect("non-zero capacity");
        Self {
            config,
            client,
            ssrf,
            cache: Mutex::new(LruCache::new(cap)),
            origin_locks: Mutex::new(AHashMap::new()),
        }
    }

    /// Manually insert parsed rules into the origin cache (useful for testing/preloading).
    pub fn insert_cached(&self, origin: &str, rules: RobotsRules) {
        let mut cache = self.cache.lock();
        cache.put(
            origin.to_string(),
            CachedRobots {
                rules,
                expires_at: Instant::now() + self.config.cache_ttl,
            },
        );
    }

    /// Current number of cached origins.
    pub fn cache_len(&self) -> usize {
        self.cache.lock().len()
    }

    /// Check whether `url` is allowed by its origin's `robots.txt`, fetching and caching
    /// `/robots.txt` once per origin if not already cached (or expired).
    pub async fn check(&self, url: &Url) -> KestrelResult<RobotsDecision> {
        let origin = build_origin(url);
        let pq = path_and_query_of(url);

        if let Some(rules) = self.get_cached(&origin) {
            return Ok(RobotsDecision {
                allowed: rules.is_allowed(&pq),
                crawl_delay: rules.crawl_delay(),
                sitemaps: rules.sitemaps().to_vec(),
                from_cache: true,
            });
        }

        // Coalesce concurrent fetches for the same origin.
        let origin_lock = {
            let mut locks = self.origin_locks.lock();
            Arc::clone(
                locks
                    .entry(origin.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let _guard = origin_lock.lock().await;

        // Re-check cache after acquiring per-origin lock.
        if let Some(rules) = self.get_cached(&origin) {
            return Ok(RobotsDecision {
                allowed: rules.is_allowed(&pq),
                crawl_delay: rules.crawl_delay(),
                sitemaps: rules.sitemaps().to_vec(),
                from_cache: true,
            });
        }

        let (rules, ttl) = self.fetch_origin_robots(&origin).await?;
        {
            let mut cache = self.cache.lock();
            cache.put(
                origin,
                CachedRobots {
                    rules: rules.clone(),
                    expires_at: Instant::now() + ttl,
                },
            );
        }

        Ok(RobotsDecision {
            allowed: rules.is_allowed(&pq),
            crawl_delay: rules.crawl_delay(),
            sitemaps: rules.sitemaps().to_vec(),
            from_cache: false,
        })
    }

    fn get_cached(&self, origin: &str) -> Option<RobotsRules> {
        let mut cache = self.cache.lock();
        if let Some(entry) = cache.get(origin) {
            if Instant::now() < entry.expires_at {
                return Some(entry.rules.clone());
            }
        }
        cache.pop(origin);
        None
    }

    async fn fetch_origin_robots(&self, origin: &str) -> KestrelResult<(RobotsRules, Duration)> {
        let robots_url_str = format!("{origin}/robots.txt");
        let mut current_url = Url::parse(&robots_url_str).map_err(|e| KestrelError::InvalidUrl {
            url: robots_url_str.clone(),
            reason: e.to_string(),
        })?;

        // Follow up to 5 redirects per RFC 9309 §2.3.1.2, verifying SSRF at each hop.
        for _hop in 0..=5 {
            self.ssrf
                .check_url(&current_url)
                .await
                .map_err(|e| KestrelError::Network(e.to_string()))?;

            let resp = match self
                .client
                .get(current_url.clone())
                .timeout(self.config.fetch_timeout)
                .send()
                .await
            {
                Ok(r) => r,
                Err(_) => {
                    // RFC 9309 §2.3.1.4: unreachable -> temporarily disallow.
                    return Ok((RobotsRules::disallow_all(), self.config.error_ttl));
                }
            };

            let status = resp.status();
            if status.is_redirection() {
                if let Some(loc) = resp.headers().get(http::header::LOCATION) {
                    if let Ok(loc_str) = loc.to_str() {
                        if let Ok(next_url) = current_url.join(loc_str) {
                            if next_url.scheme() == "http" || next_url.scheme() == "https" {
                                current_url = next_url;
                                continue;
                            }
                        }
                    }
                }
                return Ok((RobotsRules::allow_all(), self.config.cache_ttl));
            }

            if status.is_success() {
                let mut body = Vec::with_capacity(4096);
                let mut resp = resp;
                while let Ok(Some(chunk)) = resp.chunk().await {
                    let remaining = MAX_ROBOTS_BYTES.saturating_sub(body.len());
                    if remaining == 0 {
                        break;
                    }
                    let take = chunk.len().min(remaining);
                    body.extend_from_slice(&chunk[..take]);
                }
                let text = String::from_utf8_lossy(&body);
                let rules = RobotsRules::parse(&text, &self.config.user_agent);
                return Ok((rules, self.config.cache_ttl));
            }

            // RFC 9309 §2.3.1.3: 4xx (except 429) means no crawl restrictions.
            if status.is_client_error() && status != http::StatusCode::TOO_MANY_REQUESTS {
                return Ok((RobotsRules::allow_all(), self.config.cache_ttl));
            }

            // RFC 9309 §2.3.1.4: 5xx or 429 -> temporarily unavailable (disallow briefly).
            return Ok((RobotsRules::disallow_all(), self.config.error_ttl));
        }

        // Too many redirects -> treat as unavailable/allow-all per RFC 9309 guidance.
        Ok((RobotsRules::allow_all(), self.config.error_ttl))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_specific_user_agent_and_falls_back_to_wildcard() {
        let txt = r#"
# Global rules
User-agent: *
Disallow: /private/
Crawl-delay: 2

User-agent: KestrelBot
Disallow: /admin/
Allow: /admin/public/
Crawl-delay: 0.5
Sitemap: https://example.com/sitemap.xml
Sitemap: https://example.com/sitemap-news.xml
"#;
        let kestrel = RobotsRules::parse(txt, "KestrelBot");
        // KestrelBot group overrides `*` group: `/private/` is allowed for KestrelBot!
        assert!(kestrel.is_allowed("/private/page"));
        assert!(!kestrel.is_allowed("/admin/secret"));
        assert!(kestrel.is_allowed("/admin/public/info"));
        assert_eq!(kestrel.crawl_delay(), Some(Duration::from_millis(500)));
        assert_eq!(
            kestrel.sitemaps(),
            &[
                "https://example.com/sitemap.xml".to_string(),
                "https://example.com/sitemap-news.xml".to_string()
            ]
        );

        let other = RobotsRules::parse(txt, "OtherBot");
        assert!(!other.is_allowed("/private/page"));
        assert!(other.is_allowed("/admin/secret"));
        assert_eq!(other.crawl_delay(), Some(Duration::from_secs(2)));
        assert_eq!(other.sitemaps().len(), 2);
    }

    #[test]
    fn supports_longest_match_wildcards_end_anchor_and_tie_breaking() {
        let txt = r#"
User-agent: *
Disallow: /docs/
Allow: /docs/public/
Disallow: /docs/public/*.pdf$
Disallow: /*?session=
Allow: /search$
Disallow: /search
"#;
        let rules = RobotsRules::parse(txt, "KestrelBot");

        assert!(!rules.is_allowed("/docs/internal"));
        assert!(rules.is_allowed("/docs/public/index.html"));
        // Wildcard + end anchor `$`
        assert!(!rules.is_allowed("/docs/public/manual.pdf"));
        assert!(rules.is_allowed("/docs/public/manual.pdf?download=0"));
        // Query wildcard
        assert!(!rules.is_allowed("/page?session=123"));
        assert!(rules.is_allowed("/page?q=rust"));
        // Exact end anchor `/search$` (length 8) beats `/search` (length 7)
        assert!(rules.is_allowed("/search"));
        assert!(!rules.is_allowed("/search?q=foo"));
        assert!(!rules.is_allowed("/search/advanced"));

        // Tie breaking: equal length Allow vs Disallow -> Allow wins (RFC 9309 §2.2.2)
        let tie = RobotsRules::parse(
            "User-agent: *\nDisallow: /same\nAllow: /same\n",
            "KestrelBot",
        );
        assert!(tie.is_allowed("/same"));
        assert!(tie.is_allowed("/same/child"));
    }

    #[test]
    fn empty_disallow_allows_everything_and_handles_redos_patterns() {
        let rules = RobotsRules::parse("User-agent: *\nDisallow:\n", "KestrelBot");
        assert!(rules.is_allowed("/anything"));

        // Ensure pathological wildcard pattern completes instantly without exponential backtracking.
        let evil = "User-agent: *\nDisallow: /*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b$\n";
        let evil_rules = RobotsRules::parse(evil, "KestrelBot");
        let path = format!("/{}", "a".repeat(64));
        assert!(evil_rules.is_allowed(&path));
    }
}
