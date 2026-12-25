//! Memory telemetry (`/proc/self/status` VmRSS + engine/renderer breakdowns) and
//! Kotlin-compatible JSON envelopes mirroring `dev.kestrel.browser.KestrelModels`.

use kestrel_types::{NavigationResult, PageMetrics, TabSummary, TapResult};
use serde::{Deserialize, Serialize};

/// Real-time memory footprint breakdown across DOM, renderer, font measurer, and OS RSS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemoryBreakdown {
    /// Sum of Arena DOM + style tree + DisplayList bytes across open tabs.
    pub dom_bytes: u64,
    /// Renderer framebuffer + clip mask + font/glyph cache + decoded image cache bytes.
    pub renderer_bytes: u64,
    /// Dedicated layout text measurer font tables.
    pub measurer_bytes: u64,
    /// Combined Kestrel engine heap estimate (`dom + renderer + measurer`).
    pub engine_bytes: u64,
    /// Live OS process resident set size (`VmRSS` from `/proc/self/status`), or `0` if unavailable.
    pub process_rss_bytes: u64,
    /// Combined non-double-counted headline footprint (`max(process_rss_bytes, engine_bytes)`).
    pub reported_bytes: u64,
}

impl MemoryBreakdown {
    pub fn compute(dom_bytes: usize, renderer_bytes: usize, measurer_bytes: usize) -> Self {
        let dom = dom_bytes as u64;
        let renderer = renderer_bytes as u64;
        let measurer = measurer_bytes as u64;
        let engine = dom.saturating_add(renderer).saturating_add(measurer);
        let rss = process_rss_bytes().unwrap_or(0);
        let reported = if rss > 0 { rss.max(engine) } else { engine };
        Self {
            dom_bytes: dom,
            renderer_bytes: renderer,
            measurer_bytes: measurer,
            engine_bytes: engine,
            process_rss_bytes: rss,
            reported_bytes: reported,
        }
    }
}

/// Reads the live resident set size (`VmRSS`) in bytes from `/proc/self/status` on Linux/Android.
pub fn process_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_vm_rss_bytes(&status)
}

/// Parses a `VmRSS:` line (in kB) from `/proc/self/status` content into bytes.
pub(crate) fn parse_vm_rss_bytes(proc_status: &str) -> Option<u64> {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return kb.checked_mul(1024);
        }
    }
    None
}

/// JSON envelope returned by `nativeNavigate` and `nativeReload`.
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

/// JSON envelope returned by `nativeTap`.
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
        }
    }
}

/// Enriched session telemetry snapshot returned by `nativeGetMetricsJson`.
///
/// Matches `dev.kestrel.browser.EngineMetricsSnapshot.parse` while embedding full
/// [`kestrel_types::PageMetrics`] and granular RAM breakdown fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMetricsSnapshot {
    pub title: String,
    pub final_url: String,
    pub width: u32,
    pub height: u32,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub ad_block_enabled: bool,
    pub active_tab_id: u32,
    pub tab_count: usize,
    pub dom_memory_bytes: u64,
    pub renderer_memory_bytes: u64,
    pub engine_memory_bytes: u64,
    pub process_rss_bytes: u64,
    pub metrics: PageMetrics,
}

/// Tab descriptor serialized in `nativeListTabsJson`.
///
/// Flattens [`kestrel_types::TabSummary`] and adds `blocked_requests` for Android's `TabInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabEntryJson {
    #[serde(flatten)]
    pub summary: TabSummary,
    pub blocked_requests: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_status_vm_rss() {
        let sample = "Name:\tkestrel\nVmPeak:\t  123456 kB\nVmRSS:\t   18432 kB\nThreads:\t2\n";
        assert_eq!(parse_vm_rss_bytes(sample), Some(18_432 * 1024));
        assert_eq!(parse_vm_rss_bytes("Name:\tkestrel\n"), None);
    }

    #[test]
    fn live_process_rss_is_positive_on_linux() {
        #[cfg(target_os = "linux")]
        {
            let rss = process_rss_bytes().expect("VmRSS available on Linux");
            assert!(rss > 0);
        }
    }
}
