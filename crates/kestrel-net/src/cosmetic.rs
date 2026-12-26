//! Lightweight, zero-breakage CSS cosmetic ad & cookie-nag filter engine for WebView injection.
//!
//! [`CosmeticFilterEngine`] generates compact, valid CSS rulesets tailored to the active page host
//! (e.g. YouTube, Reddit, and generic global ad/consent elements) while strictly avoiding broad
//! selectors that could hide `<video>`, `<main>`, `<article>`, navigation bars, or player controls.
//!
//! Built-in selectors are stored in static memory (`0` heap bytes until custom rules are added),
//! and modern `:has(...)` selectors are emitted in separate CSS rule blocks so older Android
//! System WebView versions still apply all standard CSS3 hiding rules cleanly.

use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::RwLock;

use crate::util::{extract_url_slice, host_matches_suffix};

/// Generic, non-breaking ad-slot and cookie-banner selectors safe across the global web.
///
/// Never matches `<video>`, `<main>`, `<article>`, `<nav>`, `<header>`, or `<footer>`.
const GENERIC_SELECTORS: &[&str] = &[
    // Google AdSense / GPT / DoubleClick slots
    "ins.adsbygoogle",
    ".adsbygoogle",
    "[data-ad-slot]",
    "[data-ad-client]",
    "[data-ad-unit]",
    "[data-google-query-id]",
    "iframe[src*=\"doubleclick.net\"]",
    "iframe[src*=\"googlesyndication.com\"]",
    "iframe[id^=\"google_ads_iframe\"]",
    "div[id^=\"google_ads_iframe\"]",
    "div[id^=\"div-gpt-ad\"]",
    // Native ad widgets (Taboola, Outbrain, MGID) & Turkish ad slots
    ".taboola-widget",
    "#taboola-below-article-thumbnails",
    ".trc_related_container",
    ".OUTBRAIN",
    "[data-widget-id^=\"OUTBRAIN\"]",
    ".mgid-widget",
    "[id*=\"reklamstore\"]",
    "[class*=\"admatic\"]",
    // Cookie-consent banners & CMP overlays
    "[id*=\"cookie-banner\"]",
    "[class*=\"cookie-banner\"]",
    "[id*=\"cookie-consent\"]",
    "[class*=\"cookie-consent\"]",
    "#onetrust-banner-sdk",
    "#onetrust-consent-sdk",
    "#CybotCookiebotDialog",
    "#qc-cmp2-container",
    ".fc-consent-root",
    ".didomi-popup-container",
    "#didomi-host",
];

/// YouTube desktop (`www.youtube.com`) and mobile (`m.youtube.com`) standard CSS3 ad selectors.
///
/// Explicitly preserves `<video>`, `.html5-main-video`, `.ytp-chrome-bottom`, player controls,
/// search, and comments.
const YOUTUBE_STANDARD_SELECTORS: &[&str] = &[
    "ytd-ad-slot-renderer",
    "ytd-in-feed-ad-layout-renderer",
    "ytd-banner-promo-renderer",
    "ytd-statement-banner-renderer",
    "ytd-promoted-sparkles-web-renderer",
    "ytd-promoted-video-renderer",
    "ytd-display-ad-renderer",
    "ytd-companion-slot-renderer",
    "ytd-action-companion-ad-renderer",
    "ytd-player-legacy-desktop-watch-ads-renderer",
    "ytm-promoted-sparkles-web-renderer",
    "ytm-promoted-sparkles-text-search-renderer",
    "ytm-companion-ad-renderer",
    "ytm-ad-slot-renderer",
    "ad-slot-renderer",
    "#masthead-ad",
    "#player-ads",
    "#merch-shelf",
    ".ad-showing .ytp-ad-overlay-container",
    ".ytp-ad-overlay-container",
    ".ytp-ad-text-overlay",
    ".ytp-ad-message-container",
    ".ytp-featured-product",
];

/// YouTube CSS4 `:has()` selectors emitted in isolated rule blocks for backward compatibility
/// with older Android System WebViews.
const YOUTUBE_HAS_SELECTORS: &[&str] = &[
    "ytd-rich-item-renderer:has(> #content > ytd-ad-slot-renderer)",
    "tp-yt-paper-dialog:has(ytd-enforcement-message-view-model)",
];

/// Reddit (Shreddit mobile/desktop + Old Reddit) promoted-post & ad container selectors.
///
/// Explicitly preserves real `shreddit-post`, `shreddit-comment`, media players, and navigation.
const REDDIT_STANDARD_SELECTORS: &[&str] = &[
    "shreddit-ad-post",
    "shreddit-comments-page-ad",
    "shreddit-dynamic-ad-link",
    "shreddit-feed-ad",
    "shreddit-sidebar-ad",
    "[data-testid=\"promoted-post\"]",
    "[data-before-content=\"advertisement\"]",
    ".promotedlink",
    ".thing.promoted",
    "shreddit-async-loader[bundlename=\"feed_ad\"]",
    "faceplate-tracker[noun=\"ad\"]",
];

#[derive(Debug, Default)]
struct CustomCosmeticRules {
    generic: Vec<Box<str>>,
    by_host: Vec<(Box<str>, Box<str>)>,
}

impl CustomCosmeticRules {
    fn heap_bytes(&self) -> usize {
        let generic_bytes = self.generic.capacity() * std::mem::size_of::<Box<str>>()
            + self.generic.iter().map(|s| s.len()).sum::<usize>();
        let host_bytes = self.by_host.capacity() * std::mem::size_of::<(Box<str>, Box<str>)>()
            + self
                .by_host
                .iter()
                .map(|(h, s)| h.len() + s.len())
                .sum::<usize>();
        generic_bytes + host_bytes
    }
}

/// Thread-safe CSS cosmetic filter engine for Android WebView & pure-Rust page rendering.
#[derive(Debug)]
pub struct CosmeticFilterEngine {
    enabled: AtomicBool,
    include_builtins: bool,
    custom: RwLock<CustomCosmeticRules>,
}

impl Default for CosmeticFilterEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CosmeticFilterEngine {
    /// Creates a [`CosmeticFilterEngine`] pre-loaded with curated, zero-breakage generic,
    /// YouTube, and Reddit cosmetic hiding rules.
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            include_builtins: true,
            custom: RwLock::new(CustomCosmeticRules::default()),
        }
    }

    /// Creates an empty [`CosmeticFilterEngine`] with no built-in rules.
    pub fn empty() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            include_builtins: false,
            custom: RwLock::new(CustomCosmeticRules::default()),
        }
    }

    /// Enables or disables cosmetic CSS generation at runtime.
    #[inline]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Returns whether cosmetic filtering is currently enabled.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Registers an additional generic CSS selector hidden across all hosts.
    pub fn add_generic_selector(&self, selector: impl Into<String>) {
        let raw = selector.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.custom.write();
        if !guard.generic.iter().any(|s| s.as_ref() == trimmed) {
            guard.generic.push(trimmed.into());
        }
    }

    /// Registers a CSS selector scoped to `host_suffix` (and all of its subdomains).
    pub fn add_host_selector(&self, host_suffix: impl Into<String>, selector: impl Into<String>) {
        let raw_host = host_suffix.into();
        let raw_sel = selector.into();
        let host_clean = raw_host.trim().trim_matches('.').to_ascii_lowercase();
        let sel_clean = raw_sel.trim();
        if host_clean.is_empty() || sel_clean.is_empty() {
            return;
        }
        let mut guard = self.custom.write();
        if !guard
            .by_host
            .iter()
            .any(|(h, s)| h.as_ref() == host_clean && s.as_ref() == sel_clean)
        {
            guard.by_host.push((host_clean.into(), sel_clean.into()));
        }
    }

    /// Returns `true` if `host` (or URL) has site-specific cosmetic rules in addition to generic ones.
    pub fn has_site_specific_rules(&self, host: &str) -> bool {
        let Some(clean_host) = normalize_host_input(host) else {
            return false;
        };
        if self.include_builtins
            && (host_matches_suffix(clean_host, "youtube.com")
                || host_matches_suffix(clean_host, "reddit.com"))
        {
            return true;
        }
        let custom = self.custom.read();
        custom
            .by_host
            .iter()
            .any(|(suffix, _)| host_matches_suffix(clean_host, suffix))
    }

    /// Returns the flat list of active CSS selectors that apply to `host`.
    pub fn selectors_for_host(&self, host: &str) -> Vec<String> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let clean_host = normalize_host_input(host);
        let mut out: Vec<String> = Vec::new();

        if self.include_builtins {
            out.extend(GENERIC_SELECTORS.iter().map(|&s| s.to_string()));
            if let Some(h) = clean_host {
                if host_matches_suffix(h, "youtube.com") {
                    out.extend(YOUTUBE_STANDARD_SELECTORS.iter().map(|&s| s.to_string()));
                    out.extend(YOUTUBE_HAS_SELECTORS.iter().map(|&s| s.to_string()));
                } else if host_matches_suffix(h, "reddit.com") {
                    out.extend(REDDIT_STANDARD_SELECTORS.iter().map(|&s| s.to_string()));
                }
            }
        }

        let custom = self.custom.read();
        out.extend(custom.generic.iter().map(|s| s.to_string()));
        if let Some(h) = clean_host {
            for (suffix, sel) in &custom.by_host {
                if host_matches_suffix(h, suffix) {
                    out.push(sel.to_string());
                }
            }
        }

        out
    }

    /// Generates clean, compact CSS hiding rules ready to inject into a WebView `<style>` element
    /// for `host` (accepts either a bare hostname like `"m.youtube.com"` or a full URL).
    ///
    /// Returns an empty string when disabled or when no rules apply.
    pub fn cosmetic_css_for_host(&self, host: &str) -> String {
        if !self.is_enabled() {
            return String::new();
        }
        let clean_host = normalize_host_input(host);
        let custom = self.custom.read();

        let mut standard_generic: Vec<&str> = Vec::new();
        let mut standard_site: Vec<&str> = Vec::new();
        let mut isolated_advanced: Vec<&str> = Vec::new();

        if self.include_builtins {
            standard_generic.extend_from_slice(GENERIC_SELECTORS);
            if let Some(h) = clean_host {
                if host_matches_suffix(h, "youtube.com") {
                    standard_site.extend_from_slice(YOUTUBE_STANDARD_SELECTORS);
                    isolated_advanced.extend_from_slice(YOUTUBE_HAS_SELECTORS);
                } else if host_matches_suffix(h, "reddit.com") {
                    standard_site.extend_from_slice(REDDIT_STANDARD_SELECTORS);
                }
            }
        }

        for sel in &custom.generic {
            if is_advanced_selector(sel) {
                isolated_advanced.push(sel);
            } else {
                standard_generic.push(sel);
            }
        }

        if let Some(h) = clean_host {
            for (suffix, sel) in &custom.by_host {
                if host_matches_suffix(h, suffix) {
                    if is_advanced_selector(sel) {
                        isolated_advanced.push(sel);
                    } else {
                        standard_site.push(sel);
                    }
                }
            }
        }

        if standard_generic.is_empty() && standard_site.is_empty() && isolated_advanced.is_empty() {
            return String::new();
        }

        // Pre-estimate exact buffer capacity to avoid reallocations on WebView page finish.
        let est_cap = standard_generic.iter().map(|s| s.len() + 2).sum::<usize>()
            + standard_site.iter().map(|s| s.len() + 2).sum::<usize>()
            + isolated_advanced.iter().map(|s| s.len() + 34).sum::<usize>()
            + 96;
        let mut css = String::with_capacity(est_cap);

        append_hide_block(&mut css, &standard_generic);
        append_hide_block(&mut css, &standard_site);
        for adv in isolated_advanced {
            if !css.is_empty() {
                css.push('\n');
            }
            css.push_str(adv);
            css.push_str(" { display: none !important; }");
        }

        css
    }

    /// Convenience wrapper extracting the hostname from a full URL and returning its cosmetic CSS.
    pub fn cosmetic_css_for_url(&self, url: &str) -> String {
        match extract_url_slice(url) {
            Some(slice) => self.cosmetic_css_for_host(slice.host),
            None => String::new(),
        }
    }

    /// Returns the total number of built-in + custom cosmetic selectors loaded.
    pub fn rule_count(&self) -> usize {
        let builtin = if self.include_builtins {
            GENERIC_SELECTORS.len()
                + YOUTUBE_STANDARD_SELECTORS.len()
                + YOUTUBE_HAS_SELECTORS.len()
                + REDDIT_STANDARD_SELECTORS.len()
        } else {
            0
        };
        let custom = self.custom.read();
        builtin + custom.generic.len() + custom.by_host.len()
    }

    /// Returns the estimated RAM footprint of this [`CosmeticFilterEngine`] in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let custom = self.custom.read();
        std::mem::size_of::<Self>() + custom.heap_bytes()
    }
}

#[inline]
fn normalize_host_input(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") || trimmed.contains('/') || trimmed.contains('?') {
        extract_url_slice(trimmed).map(|s| s.host)
    } else {
        let without_port = match trimmed.rfind(':') {
            Some(idx) if !trimmed.starts_with('[') => &trimmed[..idx],
            _ => trimmed,
        };
        let clean = without_port.trim_end_matches('.');
        if clean.is_empty() {
            None
        } else {
            Some(clean)
        }
    }
}

#[inline]
fn is_advanced_selector(selector: &str) -> bool {
    selector.contains(":has(") || selector.contains(":is(") || selector.contains(":where(")
}

fn append_hide_block(css: &mut String, selectors: &[&str]) {
    if selectors.is_empty() {
        return;
    }
    if !css.is_empty() {
        css.push('\n');
    }
    for (idx, sel) in selectors.iter().enumerate() {
        if idx > 0 {
            css.push_str(", ");
        }
        css.push_str(sel);
    }
    css.push_str(" { display: none !important; }");
}
