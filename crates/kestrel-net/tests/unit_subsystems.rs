//! Comprehensive unit tests and lookup latency microbenchmark for `kestrel-net` subsystems:
//! `AdBlockEngine`, `HttpCache` (memory + persistent `redb`), `CookieStore`, `SecurityPolicy`,
//! and `DohResolver` wire-format codec.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kestrel_net::{
    check_cors_preflight, check_cors_response, decode_dns_response, encode_dns_query,
    is_cors_simple_request, is_private_or_reserved_ip, AdBlockEngine, BlockCategory,
    BlockDecision, CacheControl, CacheLookup, CookieStore, CookieStoreConfig, CookieStoreOutcome,
    CorsRequest, CspPolicy, DohRecordType, HttpCache, HttpResponseData, MixedContentDecision,
    MixedContentMode, RequestFilter, ResourceType, ResourceTypeMask, SecurityPolicy,
    SecurityPolicyConfig, ThirdPartyCookiePolicy, ThirdPartyMode,
};
use url::Url;

fn temp_cache_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "kestrel_net_test_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ))
}

fn make_response(url: &str, body: &[u8], headers: Vec<(&str, &str)>) -> HttpResponseData {
    HttpResponseData {
        url: url.to_string(),
        final_url: url.to_string(),
        status: 200,
        content_type: "text/html".to_string(),
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.to_vec(),
        fetch_ms: 1.0,
        from_cache: false,
    }
}

// =============================================================================
// 1. AdBlockEngine Tests + Microbenchmark
// =============================================================================

#[test]
fn adblock_builtin_global_categories_and_no_false_positives() {
    let engine = AdBlockEngine::new();
    assert!(engine.is_enabled());

    // Ads (exact + deep subdomain + case-insensitive)
    assert!(engine
        .check(
            "https://ads.sub.DOUBLECLICK.NET/pagead/view.js",
            Some("news.example.com"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(engine
        .check(
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            Some("blog.example.org"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(engine
        .check(
            "https://static.criteo.net/js/ld/ld.js",
            Some("shop.example.com"),
            ResourceType::Script
        )
        .is_blocked());

    // Trackers
    assert!(engine
        .check(
            "https://connect.facebook.net/en_US/fbevents.js",
            Some("store.example.com"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(engine
        .check(
            "https://sb.scorecardresearch.com/beacon.js",
            Some("media.example.com"),
            ResourceType::Script
        )
        .is_blocked());

    // Analytics
    assert!(engine
        .check(
            "https://www.google-analytics.com/g/collect?v=2",
            Some("docs.example.com"),
            ResourceType::Xhr
        )
        .is_blocked());
    assert!(engine
        .check(
            "https://static.hotjar.com/c/hotjar-1234.js",
            Some("app.example.com"),
            ResourceType::Script
        )
        .is_blocked());

    // Fingerprinting
    assert!(engine
        .check(
            "https://api.fpjs.io/v3/collect",
            Some("bank.example.com"),
            ResourceType::Xhr
        )
        .is_blocked());

    // Cookie-nag CMP scripts
    assert!(engine
        .check(
            "https://cdn.cookielaw.org/scripttemplates/otSDKStub.js",
            Some("eu-site.example.de"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(engine
        .check(
            "https://consent.cookiebot.com/uc.js",
            Some("eu-site.example.fr"),
            ResourceType::Script
        )
        .is_blocked());

    // Cryptominers
    assert!(engine
        .check(
            "https://coinhive.com/lib/coinhive.min.js",
            Some("sketchy.example.net"),
            ResourceType::Script
        )
        .is_blocked());

    // URL path patterns (third-party vs first-party)
    assert!(engine
        .check(
            "https://cdn.thirdparty.example/metrics/pixel.gif?id=9",
            Some("publisher.example.com"),
            ResourceType::Image
        )
        .is_blocked());
    // First-party `/pixel.gif` is allowed because pattern is third-party only.
    assert!(!engine
        .check(
            "https://publisher.example.com/pixel.gif",
            Some("publisher.example.com"),
            ResourceType::Image
        )
        .is_blocked());

    // Legitimate global websites must NOT be falsely blocked.
    for safe_url in [
        "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        "https://github.com/rust-lang/rust",
        "https://docs.rs/tokio/latest/tokio/",
        "https://notdoubleclick.net/app.js",
        "https://example.com/articles/web-analytics-guide",
        "https://cdn.example.co.uk/assets/main.css",
    ] {
        assert_eq!(
            engine.check(safe_url, Some("example.com"), ResourceType::Document),
            BlockDecision::Allow,
            "unexpectedly blocked safe URL: {safe_url}"
        );
    }

    let stats = engine.stats();
    assert_eq!(stats.blocked_count, 12);
    assert_eq!(stats.by_category.ads, 3);
    assert_eq!(stats.by_category.tracker, 3);
    assert_eq!(stats.by_category.analytics, 2);
    assert_eq!(stats.by_category.fingerprinting, 1);
    assert_eq!(stats.by_category.cookie_nag, 2);
    assert_eq!(stats.by_category.malware, 1);
    assert!(stats.estimated_bytes_saved > 500_000);
    assert!(stats.domain_rule_count >= 150);
    assert!(stats.pattern_rule_count >= 30);
}

#[test]
fn adblock_runtime_easylist_hosts_exceptions_and_toggle() {
    let engine = AdBlockEngine::new();
    let rules = r#"
! EasyList + Hosts mixed ruleset
[Adblock Plus 2.0]
example.com##.banner-ad
0.0.0.0 hostile-tracker.example metrics-sink.example # inline comment
127.0.0.1 localhost
||only-3p-script.example^$third-party,script
||site-scoped.example^$domain=news.example|~trusted.example
@@||allowed-sub.doubleclick.net^
/custom-telemetry/beacon$xmlhttprequest
@@/custom-telemetry/beacon?health=1
"#;
    let report = engine.load_rules(rules);
    assert_eq!(report.domain_rules_added, 4);
    assert_eq!(report.pattern_rules_added, 1);
    assert_eq!(report.exception_rules_added, 2);
    assert!(report.skipped_lines >= 4);

    // Hosts entries
    assert!(engine
        .check("https://sub.hostile-tracker.example/x", None, ResourceType::Xhr)
        .is_blocked());
    assert!(engine
        .check("https://metrics-sink.example/ping", None, ResourceType::Other)
        .is_blocked());
    // localhost must never be added from hosts file
    assert!(!engine
        .check("http://localhost:8080/", None, ResourceType::Document)
        .is_blocked());

    // $third-party,script modifier
    assert!(engine
        .check(
            "https://only-3p-script.example/sdk.js",
            Some("publisher.test"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(!engine
        .check(
            "https://only-3p-script.example/sdk.js",
            Some("only-3p-script.example"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(!engine
        .check(
            "https://only-3p-script.example/logo.png",
            Some("publisher.test"),
            ResourceType::Image
        )
        .is_blocked());

    // $domain= scoping
    assert!(engine
        .check(
            "https://site-scoped.example/x.js",
            Some("www.news.example"),
            ResourceType::Script
        )
        .is_blocked());
    assert!(!engine
        .check(
            "https://site-scoped.example/x.js",
            Some("trusted.example"),
            ResourceType::Script
        )
        .is_blocked());

    // Exception rules override built-in & custom blocks
    assert_eq!(
        engine.check(
            "https://allowed-sub.doubleclick.net/ok.js",
            Some("site.example"),
            ResourceType::Script
        ),
        BlockDecision::Allow
    );
    assert!(engine
        .check(
            "https://api.example.com/custom-telemetry/beacon",
            Some("example.com"),
            ResourceType::Xhr
        )
        .is_blocked());
    assert_eq!(
        engine.check(
            "https://api.example.com/custom-telemetry/beacon?health=1",
            Some("example.com"),
            ResourceType::Xhr
        ),
        BlockDecision::Allow
    );

    // Runtime disable/enable toggle
    engine.set_enabled(false);
    assert_eq!(
        engine.check(
            "https://doubleclick.net/ad.js",
            Some("news.example"),
            ResourceType::Script
        ),
        BlockDecision::Allow
    );
    engine.set_enabled(true);
    assert!(engine
        .check(
            "https://doubleclick.net/ad.js",
            Some("news.example"),
            ResourceType::Script
        )
        .is_blocked());

    // Runtime programmatic rules
    engine.add_block_domain("manual-block.test", BlockCategory::Ads);
    engine.add_block_pattern(
        "/promo-popup.js",
        BlockCategory::Ads,
        ResourceTypeMask::SCRIPT,
        ThirdPartyMode::Any,
    );
    assert!(engine
        .check("https://manual-block.test/a", None, ResourceType::Document)
        .is_blocked());
    assert!(engine
        .check("https://site.test/js/promo-popup.js", None, ResourceType::Script)
        .is_blocked());
    engine.add_allow_domain("manual-block.test");
    assert_eq!(
        engine.check("https://manual-block.test/a", None, ResourceType::Document),
        BlockDecision::Allow
    );
}

#[test]
fn adblock_lookup_microbenchmark_under_5_microseconds() {
    let engine = AdBlockEngine::new();
    let urls: &[(&str, Option<&str>, ResourceType)] = &[
        (
            "https://en.wikipedia.org/wiki/Mobile_browser",
            Some("en.wikipedia.org"),
            ResourceType::Document,
        ),
        (
            "https://cdn.example.org/assets/styles/main.v2.css",
            Some("example.org"),
            ResourceType::Stylesheet,
        ),
        (
            "https://ads.pubmatic.com/AdServer/js/pwt/123/pwt.js",
            Some("news.example.com"),
            ResourceType::Script,
        ),
        (
            "https://www.google-analytics.com/analytics.js",
            Some("shop.example.co.uk"),
            ResourceType::Script,
        ),
        (
            "https://images.unsplash.com/photo-1234567890?w=800&q=80",
            Some("blog.example.com"),
            ResourceType::Image,
        ),
        (
            "https://cdn.example.net/scripts/cookie-consent.js",
            Some("eu.example.org"),
            ResourceType::Script,
        ),
    ];

    // Warm up caches & branch predictors.
    for _ in 0..500 {
        for &(u, ph, rt) in urls {
            let _ = engine.check_category(u, ph, rt);
        }
    }

    let iterations = 10_000usize;
    let total_lookups = iterations * urls.len();
    let start = Instant::now();
    let mut blocked = 0usize;
    for _ in 0..iterations {
        for &(u, ph, rt) in urls {
            if engine.check_category(u, ph, rt).is_some() {
                blocked += 1;
            }
        }
    }
    let elapsed = start.elapsed();
    let avg_ns = elapsed.as_nanos() as f64 / total_lookups as f64;
    let avg_us = avg_ns / 1000.0;

    let start_trait = Instant::now();
    let mut blocked_trait = 0usize;
    for _ in 0..iterations {
        for &(u, ph, rt) in urls {
            if engine.check(u, ph, rt).is_blocked() {
                blocked_trait += 1;
            }
        }
    }
    let elapsed_trait = start_trait.elapsed();
    let avg_trait_ns = elapsed_trait.as_nanos() as f64 / total_lookups as f64;
    let avg_trait_us = avg_trait_ns / 1000.0;

    assert_eq!(blocked, iterations * 3);
    assert_eq!(blocked_trait, iterations * 3);
    eprintln!(
        "[bench] AdBlockEngine::check_category: {} lookups in {:?} -> {:.3} µs ({:.1} ns)/lookup",
        total_lookups, elapsed, avg_us, avg_ns
    );
    eprintln!(
        "[bench] RequestFilter::check:          {} lookups in {:?} -> {:.3} µs ({:.1} ns)/lookup",
        total_lookups, elapsed_trait, avg_trait_us, avg_trait_ns
    );
    // In release builds both run in well under 1 µs; allow headroom in unoptimized debug builds.
    let budget_us = if cfg!(debug_assertions) { 25.0 } else { 5.0 };
    assert!(
        avg_us < budget_us && avg_trait_us < budget_us,
        "AdBlock lookup averages ({avg_us:.3} µs / {avg_trait_us:.3} µs) exceeded budget {budget_us} µs"
    );
}

// =============================================================================
// 2. HttpCache Tests (In-Memory LRU + Persistent redb)
// =============================================================================

#[test]
fn http_cache_control_parsing_and_directives() {
    let cc = CacheControl::parse("public, max-age=3600, immutable");
    assert!(cc.public);
    assert!(cc.immutable);
    assert_eq!(cc.max_age, Some(3600));
    assert!(!cc.no_store);
    assert!(!cc.no_cache);

    let cc2 = CacheControl::parse("no-cache, no-store, must-revalidate, max-age=\"0\"");
    assert!(cc2.no_cache);
    assert!(cc2.no_store);
    assert!(cc2.must_revalidate);
    assert_eq!(cc2.max_age, Some(0));
}

#[test]
fn http_cache_memory_freshness_revalidation_and_lru_eviction() {
    let cache = HttpCache::in_memory(2048);
    assert!(!cache.is_persistent());

    let t0 = 1_760_000_000u64;
    let r1 = make_response(
        "https://example.com/a",
        &vec![b'a'; 600],
        vec![("cache-control", "max-age=60, immutable"), ("etag", "\"v1\"")],
    );
    assert!(cache.put_at(&r1, t0).unwrap());

    // Fresh at t0 + 30
    match cache.lookup_at("https://example.com/a", t0 + 30) {
        CacheLookup::Fresh(entry) => {
            assert!(entry.immutable);
            assert_eq!(entry.body.len(), 600);
        }
        other => panic!("expected Fresh, got {other:?}"),
    }

    // Stale at t0 + 65 -> StaleRevalidate with ETag
    match cache.lookup_at("https://example.com/a", t0 + 65) {
        CacheLookup::StaleRevalidate { etag, .. } => {
            assert_eq!(etag.as_deref(), Some("\"v1\""));
        }
        other => panic!("expected StaleRevalidate, got {other:?}"),
    }

    // 304 Not Modified refreshes freshness
    let refreshed = cache
        .refresh_on_304_at(
            "https://example.com/a",
            &[("cache-control".into(), "max-age=120".into())],
            t0 + 65,
        )
        .unwrap()
        .expect("entry refreshed");
    assert_eq!(refreshed.max_age_secs, Some(120));
    assert!(matches!(
        cache.lookup_at("https://example.com/a", t0 + 150),
        CacheLookup::Fresh(_)
    ));

    // no-store is never cached and removes existing cached representation
    let no_store_resp = make_response(
        "https://example.com/a",
        b"secret",
        vec![("cache-control", "no-store")],
    );
    assert!(!cache.put_at(&no_store_resp, t0 + 160).unwrap());
    assert!(matches!(
        cache.lookup_at("https://example.com/a", t0 + 160),
        CacheLookup::Miss
    ));

    // LRU eviction respects byte ceiling: insert 3 x 750B into 2048B cache.
    let e1 = make_response(
        "https://example.com/1",
        &vec![1u8; 750],
        vec![("cache-control", "max-age=300")],
    );
    let e2 = make_response(
        "https://example.com/2",
        &vec![2u8; 750],
        vec![("cache-control", "max-age=300")],
    );
    let e3 = make_response(
        "https://example.com/3",
        &vec![3u8; 750],
        vec![("cache-control", "max-age=300")],
    );
    assert!(cache.put_at(&e1, t0).unwrap());
    assert!(cache.put_at(&e2, t0).unwrap());
    // Touch e1 so e2 becomes least recently used.
    assert!(matches!(
        cache.lookup_at("https://example.com/1", t0 + 1),
        CacheLookup::Fresh(_)
    ));
    assert!(cache.put_at(&e3, t0 + 2).unwrap());

    assert!(matches!(
        cache.lookup_at("https://example.com/2", t0 + 3),
        CacheLookup::Miss
    ));
    assert!(matches!(
        cache.lookup_at("https://example.com/1", t0 + 3),
        CacheLookup::Fresh(_)
    ));
    assert!(matches!(
        cache.lookup_at("https://example.com/3", t0 + 3),
        CacheLookup::Fresh(_)
    ));
    assert!(cache.stats().evictions >= 1);
    assert!(cache.stats().total_bytes <= 2048);
}

#[test]
fn http_cache_persistent_redb_reopen_and_lru_eviction() {
    let dir = temp_cache_dir("redb_lru");
    let t0 = 1_760_000_000u64;

    {
        let cache = HttpCache::open_disk(&dir, 2048).unwrap();
        assert!(cache.is_persistent());

        let r1 = make_response(
            "https://disk.example/one",
            &vec![b'1'; 700],
            vec![
                ("cache-control", "max-age=600"),
                ("etag", "\"disk-1\""),
                ("last-modified", "Sun, 06 Nov 1994 08:49:37 GMT"),
            ],
        );
        let r2 = make_response(
            "https://disk.example/two",
            &vec![b'2'; 700],
            vec![("cache-control", "max-age=600")],
        );
        let r3 = make_response(
            "https://disk.example/three",
            &vec![b'3'; 700],
            vec![("cache-control", "max-age=600")],
        );

        assert!(cache.put_at(&r1, t0).unwrap());
        assert!(cache.put_at(&r2, t0).unwrap());
        // Access `one` so `two` becomes oldest in `LRU_TABLE`.
        assert!(matches!(
            cache.lookup_at("https://disk.example/one", t0 + 1),
            CacheLookup::Fresh(_)
        ));
        assert!(cache.put_at(&r3, t0 + 2).unwrap());

        assert!(cache.stats().evictions >= 1);
        assert!(cache.stats().total_bytes <= 2048);
    }

    // Reopen from disk — `one` and `three` must persist, `two` must remain evicted!
    {
        let reopened = HttpCache::open_disk(&dir, 2048).unwrap();
        assert!(matches!(
            reopened.lookup_at("https://disk.example/two", t0 + 10),
            CacheLookup::Miss
        ));
        match reopened.lookup_at("https://disk.example/one", t0 + 10) {
            CacheLookup::Fresh(entry) => {
                assert_eq!(entry.body, vec![b'1'; 700]);
                assert_eq!(entry.etag.as_deref(), Some("\"disk-1\""));
                assert_eq!(
                    entry.last_modified.as_deref(),
                    Some("Sun, 06 Nov 1994 08:49:37 GMT")
                );
            }
            other => panic!("expected persisted Fresh entry, got {other:?}"),
        }
        assert!(matches!(
            reopened.lookup_at("https://disk.example/three", t0 + 10),
            CacheLookup::Fresh(_)
        ));
        reopened.clear().unwrap();
        assert_eq!(reopened.stats().entry_count, 0);
        assert_eq!(reopened.stats().total_bytes, 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// =============================================================================
// 3. CookieStore Tests (RFC 6265 + Third-Party Blocking / CHIPS Partitioning)
// =============================================================================

#[test]
fn cookie_store_rfc6265_and_third_party_blocking_default() {
    let jar = CookieStore::default();
    assert_eq!(jar.third_party_policy(), ThirdPartyCookiePolicy::Block);

    let now = 1_760_000_000u64;
    let site_url = Url::parse("https://app.example.com/dashboard/home").unwrap();
    let tracker_url = Url::parse("https://track.adnet.org/pixel").unwrap();

    // First-party Set-Cookie with Secure, HttpOnly, SameSite=Strict, Max-Age
    assert_eq!(
        jar.store_from_header_at(
            &site_url,
            Some(&site_url),
            "sid=secret123; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=3600",
            now,
            100
        ),
        CookieStoreOutcome::Stored
    );
    assert_eq!(
        jar.store_from_header_at(
            &site_url,
            Some(&site_url),
            "prefs=dark; Path=/dashboard; Max-Age=3600",
            now,
            200
        ),
        CookieStoreOutcome::Stored
    );

    // Same-site HTTPS request gets both cookies ordered longest-path-first
    let hdr = jar
        .cookie_header_for_request_at(
            &site_url,
            Some(&site_url),
            ResourceType::Document,
            true,
            now + 10,
            300,
        )
        .expect("cookies present");
    assert_eq!(hdr, "prefs=dark; sid=secret123");

    // Plain HTTP request does NOT receive `Secure` cookie `sid`
    let http_url = Url::parse("http://app.example.com/dashboard/home").unwrap();
    let http_hdr = jar
        .cookie_header_for_request_at(
            &http_url,
            Some(&http_url),
            ResourceType::Document,
            true,
            now + 10,
            310,
        )
        .expect("non-secure cookie present");
    assert_eq!(http_hdr, "prefs=dark");

    // JS `document.cookie` omits `HttpOnly` cookie `sid`
    let js_cookies = jar.cookie_header_for_script_at(&site_url, now + 10).unwrap();
    assert_eq!(js_cookies, "prefs=dark");

    // Third-party Set-Cookie blocked by default!
    assert_eq!(
        jar.store_from_header_at(
            &tracker_url,
            Some(&site_url),
            "uid=evil999; Path=/; Secure; SameSite=None; Max-Age=86400",
            now,
            400
        ),
        CookieStoreOutcome::BlockedThirdParty
    );

    // Even if user previously visited tracker first-party, third-party subresource cannot send it!
    assert_eq!(
        jar.store_from_header_at(
            &tracker_url,
            Some(&tracker_url),
            "uid=fp_visit; Path=/; Secure; SameSite=None; Max-Age=86400",
            now,
            500
        ),
        CookieStoreOutcome::Stored
    );
    assert_eq!(
        jar.cookie_header_for_request_at(
            &tracker_url,
            Some(&site_url),
            ResourceType::Image,
            true,
            now + 20,
            600
        ),
        None
    );
    assert_eq!(jar.stats().blocked_third_party_set, 1);
    assert_eq!(jar.stats().blocked_third_party_send, 1);

    // Public suffix supercookie rejected
    assert!(matches!(
        jar.store_from_header_at(
            &site_url,
            Some(&site_url),
            "super=bad; Domain=com; Path=/",
            now,
            700
        ),
        CookieStoreOutcome::RejectedInvalid(_)
    ));

    // SameSite=None without Secure rejected
    assert!(matches!(
        jar.store_from_header_at(
            &site_url,
            Some(&site_url),
            "x=1; SameSite=None",
            now,
            710
        ),
        CookieStoreOutcome::RejectedInvalid(_)
    ));

    // Max-Age=0 deletes cookie immediately
    assert_eq!(
        jar.store_from_header_at(
            &site_url,
            Some(&site_url),
            "prefs=; Path=/dashboard; Max-Age=0",
            now + 30,
            800
        ),
        CookieStoreOutcome::Deleted
    );
    assert_eq!(
        jar.cookie_header_for_request_at(
            &site_url,
            Some(&site_url),
            ResourceType::Document,
            true,
            now + 31,
            810
        )
        .as_deref(),
        Some("sid=secret123")
    );
}

#[test]
fn cookie_store_chips_partitioning_isolates_cross_site_state() {
    let jar = CookieStore::new(CookieStoreConfig {
        third_party_policy: ThirdPartyCookiePolicy::Partitioned,
        ..CookieStoreConfig::default()
    });
    let now = 1_760_000_000u64;

    let site_a = Url::parse("https://news-a.example/article").unwrap();
    let site_b = Url::parse("https://shop-b.example/cart").unwrap();
    let embed = Url::parse("https://widget.embed.net/frame").unwrap();

    assert_eq!(
        jar.store_from_header_at(
            &embed,
            Some(&site_a),
            "wid=token_A; Path=/; Secure; SameSite=None; Max-Age=3600",
            now,
            10
        ),
        CookieStoreOutcome::Stored
    );
    assert_eq!(
        jar.store_from_header_at(
            &embed,
            Some(&site_b),
            "wid=token_B; Path=/; Secure; SameSite=None; Max-Age=3600",
            now,
            20
        ),
        CookieStoreOutcome::Stored
    );

    assert_eq!(
        jar.cookie_header_for_request_at(&embed, Some(&site_a), ResourceType::Xhr, true, now + 5, 30)
            .as_deref(),
        Some("wid=token_A")
    );
    assert_eq!(
        jar.cookie_header_for_request_at(&embed, Some(&site_b), ResourceType::Xhr, true, now + 5, 40)
            .as_deref(),
        Some("wid=token_B")
    );
    let site_c = Url::parse("https://unseen-c.example/").unwrap();
    assert_eq!(
        jar.cookie_header_for_request_at(&embed, Some(&site_c), ResourceType::Xhr, true, now + 5, 50),
        None
    );
}

// =============================================================================
// 4. SecurityPolicy Tests (HSTS, Mixed-Content, CORS, CSP, SSRF)
// =============================================================================

#[test]
fn security_policy_hsts_and_mixed_content() {
    let policy = SecurityPolicy::default();
    let now = 1_760_000_000u64;

    // Preloaded domain upgrades immediately
    let gh_http = Url::parse("http://api.github.com/repos").unwrap();
    assert_eq!(
        policy.apply_hsts_upgrade_at(&gh_http, now).as_str(),
        "https://api.github.com/repos"
    );

    // Dynamic HSTS learned over HTTPS with includeSubDomains
    let bank_https = Url::parse("https://bank.example/").unwrap();
    policy.record_hsts_header_at(&bank_https, "max-age=86400; includeSubDomains", now);
    assert_eq!(
        policy
            .apply_hsts_upgrade_at(&Url::parse("http://mobile.bank.example:80/pay").unwrap(), now + 10)
            .as_str(),
        "https://mobile.bank.example/pay"
    );
    // Expired after max-age
    assert_eq!(
        policy
            .apply_hsts_upgrade_at(&Url::parse("http://mobile.bank.example/pay").unwrap(), now + 90_000)
            .as_str(),
        "http://mobile.bank.example/pay"
    );
    // max-age=0 clears HSTS
    policy.record_hsts_header_at(&bank_https, "max-age=0", now + 20);
    assert!(!policy.is_hsts_host_at("bank.example", now + 21));

    // Mixed-Content (AutoUpgradePassive default): active blocked, passive upgraded
    let page = Url::parse("https://secure.example/").unwrap();
    let http_script = Url::parse("http://cdn.example/app.js").unwrap();
    let http_img = Url::parse("http://cdn.example/pic.jpg").unwrap();

    assert!(matches!(
        policy.check_mixed_content(&page, &http_script, ResourceType::Script),
        MixedContentDecision::Block { .. }
    ));
    assert_eq!(
        policy.check_mixed_content(&page, &http_img, ResourceType::Image),
        MixedContentDecision::UpgradeToHttps(Url::parse("https://cdn.example/pic.jpg").unwrap())
    );

    // StrictBlock blocks passive images too
    let strict = SecurityPolicy::new(SecurityPolicyConfig {
        mixed_content_mode: MixedContentMode::StrictBlock,
        ..SecurityPolicyConfig::default()
    });
    assert!(matches!(
        strict.check_mixed_content(&page, &http_img, ResourceType::Image),
        MixedContentDecision::Block { .. }
    ));
}

#[test]
fn security_policy_cors_validation() {
    assert!(is_cors_simple_request(
        "GET",
        &[("Accept".into(), "application/json".into())]
    ));
    assert!(!is_cors_simple_request(
        "DELETE",
        &[]
    ));
    assert!(!is_cors_simple_request(
        "POST",
        &[("Content-Type".into(), "application/json".into())]
    ));
    assert!(!is_cors_simple_request(
        "GET",
        &[("Authorization".into(), "Bearer tok".into())]
    ));

    // Wildcard allowed without credentials, denied WITH credentials
    let wildcard_hdrs = vec![("Access-Control-Allow-Origin".into(), "*".into())];
    assert!(check_cors_response("https://app.example", &wildcard_hdrs, false).is_allowed());
    assert!(!check_cors_response("https://app.example", &wildcard_hdrs, true).is_allowed());

    // Credentials require exact origin + Access-Control-Allow-Credentials: true
    let cred_hdrs = vec![
        ("Access-Control-Allow-Origin".into(), "https://app.example".into()),
        ("Access-Control-Allow-Credentials".into(), "true".into()),
        ("Access-Control-Allow-Methods".into(), "PUT, DELETE".into()),
        ("Access-Control-Allow-Headers".into(), "Content-Type, X-Custom".into()),
        ("Access-Control-Max-Age".into(), "600".into()),
    ];
    let preflight_ok = CorsRequest {
        origin: "https://app.example".into(),
        method: "PUT".into(),
        request_headers: vec!["X-Custom".into(), "Content-Type".into()],
        credentials: true,
    };
    assert_eq!(
        check_cors_preflight(&preflight_ok, 204, &cred_hdrs),
        kestrel_net::CorsDecision::Allowed {
            max_age_secs: Some(600)
        }
    );

    // Authorization header is NOT matched by wildcard `*` per Fetch spec
    let wildcard_preflight = vec![
        ("Access-Control-Allow-Origin".into(), "*".into()),
        ("Access-Control-Allow-Methods".into(), "*".into()),
        ("Access-Control-Allow-Headers".into(), "*".into()),
    ];
    let auth_req = CorsRequest {
        origin: "https://app.example".into(),
        method: "PUT".into(),
        request_headers: vec!["Authorization".into()],
        credentials: false,
    };
    assert!(!check_cors_preflight(&auth_req, 200, &wildcard_preflight).is_allowed());
}

#[test]
fn security_policy_csp_level3_parsing_and_enforcement() {
    let csp = CspPolicy::parse(
        "default-src 'self'; \
         script-src 'self' https://cdn.example.com 'nonce-abc123'; \
         style-src 'self' 'unsafe-inline' *.styles.example; \
         img-src * data:; \
         object-src 'none'; \
         upgrade-insecure-requests",
    );
    assert!(csp.has_upgrade_insecure_requests());

    let page = Url::parse("https://app.example.com/index.html").unwrap();

    // script-src checks
    assert!(csp.allows_resource(
        &page,
        &Url::parse("https://app.example.com/app.js").unwrap(),
        ResourceType::Script
    ));
    assert!(csp.allows_resource(
        &page,
        &Url::parse("https://cdn.example.com/lib.js").unwrap(),
        ResourceType::Script
    ));
    assert!(!csp.allows_resource(
        &page,
        &Url::parse("https://evil.example.net/xss.js").unwrap(),
        ResourceType::Script
    ));
    assert!(csp.allows_inline_script(Some("abc123")));
    assert!(!csp.allows_inline_script(Some("wrong")));
    assert!(!csp.allows_inline_script(None));

    // style-src wildcard subdomain checks
    assert!(csp.allows_resource(
        &page,
        &Url::parse("https://v2.styles.example/theme.css").unwrap(),
        ResourceType::Stylesheet
    ));
    assert!(!csp.allows_resource(
        &page,
        &Url::parse("https://evil-styles.example/theme.css").unwrap(),
        ResourceType::Stylesheet
    ));
    assert!(csp.allows_inline_style(None));

    // img-src `* data:` allows network URLs and data:, blocks blob:
    assert!(csp.allows_resource(
        &page,
        &Url::parse("https://images.anywhere.org/hero.webp").unwrap(),
        ResourceType::Image
    ));
    assert!(csp.allows_resource(
        &page,
        &Url::parse("data:image/png;base64,AAAA").unwrap(),
        ResourceType::Image
    ));
    assert!(!csp.allows_resource(
        &page,
        &Url::parse("blob:https://app.example.com/123").unwrap(),
        ResourceType::Image
    ));

    // connect-src falls back to default-src 'self'
    assert!(csp.allows_resource(
        &page,
        &Url::parse("https://app.example.com/api/v1").unwrap(),
        ResourceType::Xhr
    ));
    assert!(!csp.allows_resource(
        &page,
        &Url::parse("https://other.example.com/api/v1").unwrap(),
        ResourceType::Xhr
    ));
}

#[test]
fn security_policy_ssrf_private_ips_and_schemes() {
    let ssrf = SecurityPolicy::new(SecurityPolicyConfig::strict_ssrf());

    // Blocked private / loopback / link-local / CGNAT / IPv4-mapped IPv6 addresses
    let blocked_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
    ];
    for &ip in blocked_ips {
        assert!(is_private_or_reserved_ip(ip), "expected SSRF block for {ip}");
    }

    // Public global IPs allowed
    let public_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()),
    ];
    for &ip in public_ips {
        assert!(!is_private_or_reserved_ip(ip), "expected public IP {ip}");
    }

    // URL validation catches metadata, localhost, private literals, and non-HTTP schemes
    for bad in [
        "http://127.0.0.1:8080/admin",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::ffff:127.0.0.1]/",
        "http://localhost/secret",
        "http://metadata.google.internal/computeMetadata/v1/",
        "file:///etc/passwd",
        "gopher://127.0.0.1:6379/",
    ] {
        let u = Url::parse(bad).unwrap();
        assert!(
            ssrf.validate_request_url(&u).is_err(),
            "expected SSRF error for {bad}"
        );
    }

    let ok_url = Url::parse("https://example.com/").unwrap();
    assert!(ssrf.validate_request_url(&ok_url).is_ok());
}

// =============================================================================
// 5. DoH Wire-Format DNS Codec Tests
// =============================================================================

#[test]
fn doh_wire_format_encode_and_decode_a_and_aaaa() {
    let query = encode_dns_query("example.com", DohRecordType::A).unwrap();
    assert!(query.len() > 12);
    // QDCOUNT == 1
    assert_eq!(u16::from_be_bytes([query[4], query[5]]), 1);

    // Construct a synthetic valid RFC 1035 response with compression pointer (0xC0, 0x0C)
    // answering `example.com` -> A 93.184.216.34 (TTL=300) and AAAA 2606:2800:220:1::1 (TTL=120).
    let mut resp = query.clone();
    resp[2] = 0x81; // QR=1, RD=1
    resp[3] = 0x80; // RA=1, RCODE=0
    resp[6] = 0x00;
    resp[7] = 0x02; // ANCOUNT=2

    // Answer 1: A record
    resp.extend_from_slice(&[0xc0, 0x0c]); // Name pointer to offset 12
    resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE=A
    resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS=IN
    resp.extend_from_slice(&300u32.to_be_bytes()); // TTL=300
    resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH=4
    resp.extend_from_slice(&[93, 184, 216, 34]);

    // Answer 2: AAAA record
    let v6: Ipv6Addr = "2606:2800:220:1::1".parse().unwrap();
    resp.extend_from_slice(&[0xc0, 0x0c]);
    resp.extend_from_slice(&28u16.to_be_bytes()); // TYPE=AAAA
    resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS=IN
    resp.extend_from_slice(&120u32.to_be_bytes()); // TTL=120
    resp.extend_from_slice(&16u16.to_be_bytes()); // RDLENGTH=16
    resp.extend_from_slice(&v6.octets());

    let records = decode_dns_response(&resp).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].ip, IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)));
    assert_eq!(records[0].ttl, 300);
    assert_eq!(records[1].ip, IpAddr::V6(v6));
    assert_eq!(records[1].ttl, 120);
}
