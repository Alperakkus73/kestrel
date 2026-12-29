//! Memory telemetry (`/proc/self/status` VmRSS + hybrid Rust breakdown) and
//! Kotlin-compatible JSON envelopes matching `dev.kestrel.browser.KestrelModels` byte-for-byte.

use kestrel_types::{NavigationResult, PageMetrics, TapResult};
use serde::{Deserialize, Serialize};

/// Real-time memory footprint breakdown across idle hybrid subsystems, optional Lite pipeline,
/// and OS process `VmRSS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemoryBreakdown {
    /// Compiled `AdBlockEngine` domain trie + Aho-Corasick pattern automaton bytes.
    pub adblock_bytes: u64,
    /// `CosmeticFilterEngine` bytes (built-in static selectors + optional custom rules).
    pub cosmetic_bytes: u64,
    /// Bounded local visit history store bytes.
    pub history_bytes: u64,
    /// Lightweight tab metadata table bytes (~1 KiB/tab).
    pub tabs_bytes: u64,
    /// Optional pure-Rust Ultra-Lite pipeline bytes (`0` when Lite is inactive/released).
    pub lite_bytes: u64,
    /// Total estimated Rust heap across all active Kestrel subsystems.
    pub rust_bytes: u64,
    /// Live OS process resident set size (`VmRSS` from `/proc/self/status`), or `0` if unavailable.
    pub process_rss_bytes: u64,
}

impl MemoryBreakdown {
    pub fn compute(
        adblock_bytes: usize,
        cosmetic_bytes: usize,
        history_bytes: usize,
        tabs_bytes: usize,
        lite_bytes: usize,
    ) -> Self {
        let ab = adblock_bytes as u64;
        let cos = cosmetic_bytes as u64;
        let hist = history_bytes as u64;
        let tabs = tabs_bytes as u64;
        let lite = lite_bytes as u64;
        let rust = ab
            .saturating_add(cos)
            .saturating_add(hist)
            .saturating_add(tabs)
            .saturating_add(lite);
        let rss = process_rss_bytes().unwrap_or(0);
        Self {
            adblock_bytes: ab,
            cosmetic_bytes: cos,
            history_bytes: hist,
            tabs_bytes: tabs,
            lite_bytes: lite,
            rust_bytes: rust,
            process_rss_bytes: rss,
        }
    }
}

/// Reads the live resident set size (`VmRSS`) in KiB from `/proc/self/status` on Linux/Android.
pub fn process_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_vm_rss_kb(&status)
}

/// Reads the live resident set size (`VmRSS`) in bytes from `/proc/self/status` on Linux/Android.
pub fn process_rss_bytes() -> Option<u64> {
    process_rss_kb().and_then(|kb| kb.checked_mul(1024))
}

/// Parses a `VmRSS:` line (in kB) from `/proc/self/status` content into KiB.
pub(crate) fn parse_vm_rss_kb(proc_status: &str) -> Option<u64> {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

/// Process + Rust hybrid telemetry snapshot returned by `nativeGetTelemetryJson`.
///
/// Field names match `dev.kestrel.browser.TelemetrySnapshot.parse` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshotJson {
    pub rss_kb: u64,
    pub rss_mb: f64,
    pub rust_bytes: u64,
    pub blocked_total: u64,
    pub est_saved_kb: u64,
    pub active_tab_id: u32,
    pub tab_count: usize,
    pub lite_active: bool,
    // Granular subsystem breakdown for diagnostics and Rust unit tests
    pub adblock_bytes: u64,
    pub cosmetic_bytes: u64,
    pub history_bytes: u64,
    pub tabs_bytes: u64,
    pub lite_bytes: u64,
    pub ad_block_enabled: bool,
}

/// Omnibox classification + tracking-parameter stripping JSON returned by `nativeResolveOmnibox`.
///
/// Field names match `dev.kestrel.browser.OmniboxResolution.parse` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniboxResolutionJson {
    /// `"internal"` | `"url"` | `"search"`
    pub action: String,
    pub url: String,
    pub query: String,
    pub stripped_trackers: usize,
    pub used_kestrel_search: bool,
}

/// Tab descriptor serialized in `nativeListTabsJson`.
///
/// Field names match `dev.kestrel.browser.TabInfo.parseList` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMetaJson {
    pub id: u32,
    pub url: String,
    pub title: String,
    pub lite_mode: bool,
    pub active: bool,
    pub hibernated: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub blocked_requests: u32,
}

/// Zero-copy direct-buffer render result returned by `nativeLiteRenderIntoBuffer`.
///
/// Field names match `dev.kestrel.browser.LiteRenderResult.parse` byte-for-byte.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiteRenderResultJson {
    pub ok: bool,
    pub width: u32,
    pub height: u32,
    pub metrics: PageMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LiteRenderResultJson {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            width: 0,
            height: 0,
            metrics: PageMetrics::default(),
            error: Some(message.into()),
        }
    }
}

/// JSON envelope returned by `nativeLiteNavigate`.
///
/// Flattens [`kestrel_types::NavigationResult`] so callers can deserialize either
/// `kestrel_types::NavigationResult` or Android `KestrelModels.NavigationResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavigationEnvelope {
    #[serde(flatten)]
    pub navigation: NavigationResult,
    pub ok: bool,
    pub action: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub width: u32,
    pub height: u32,
}

impl NavigationEnvelope {
    pub fn error_fallback(url: impl Into<String>, message: impl Into<String>) -> Self {
        let msg = message.into();
        Self {
            navigation: NavigationResult {
                final_url: url.into(),
                title: "Error — Kestrel".to_string(),
                status_code: 0,
                metrics: PageMetrics::default(),
                error: Some(msg),
            },
            ok: false,
            action: "error".to_string(),
            can_go_back: false,
            can_go_forward: false,
            width: 0,
            height: 0,
        }
    }
}

/// JSON envelope returned by `nativeLiteTap`.
///
/// Flattens [`kestrel_types::TapResult`] so callers can deserialize either
/// `kestrel_types::TapResult` or Android `KestrelModels.NavigationResult`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TapEnvelope {
    #[serde(flatten)]
    pub tap: TapResult,
    pub ok: bool,
    pub action: String,
    pub title: String,
    pub final_url: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub width: u32,
    pub height: u32,
    pub metrics: PageMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_action: Option<String>,
}

impl TapEnvelope {
    pub fn none_fallback() -> Self {
        Self {
            tap: TapResult {
                hit_link: None,
                navigated: false,
                navigation: None,
            },
            ok: true,
            action: "none".to_string(),
            title: String::new(),
            final_url: String::new(),
            can_go_back: false,
            can_go_forward: false,
            width: 0,
            height: 0,
            metrics: PageMetrics::default(),
            error: None,
            media_url: None,
            media_poster: None,
            media_title: None,
            input_name: None,
            input_value: None,
            input_placeholder: None,
            form_action: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_status_vm_rss() {
        let sample = "Name:\tkestrel\nVmPeak:\t  123456 kB\nVmRSS:\t   18432 kB\nThreads:\t2\n";
        assert_eq!(parse_vm_rss_kb(sample), Some(18_432));
        assert_eq!(parse_vm_rss_kb("Name:\tkestrel\n"), None);
    }

    #[test]
    fn live_process_rss_is_positive_on_linux() {
        #[cfg(target_os = "linux")]
        {
            let rss_kb = process_rss_kb().expect("VmRSS available on Linux");
            assert!(rss_kb > 0);
            let rss_bytes = process_rss_bytes().expect("VmRSS bytes available on Linux");
            assert!(rss_bytes >= rss_kb * 1024 - 1024 * 1024);
        }
    }
}
