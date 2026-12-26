//! Hybrid Android JNI bridge (`cdylib` + `rlib`) exposing Kestrel's ultra-low-RAM
//! AdBlock Shield, Cosmetic CSS engine, privacy Omnibox, offline Turkish-folded History,
//! lightweight Tab registry, and strictly lazy zero-copy Pure-Rust Lite engine to
//! `dev.kestrel.browser.KestrelEngine`.

pub mod history;
pub mod jni_bridge;
pub mod session;
pub mod telemetry;
pub mod text_measurer;

pub use history::{fold_turkish_lower, HistoryRecord, LocalHistoryStore, LocalHistorySuggestion};
pub use kestrel_types::{
    InputEvent, NavigationResult, PageMetrics, RenderedFrame, ResourceType, TabSummary, TapResult,
    Viewport,
};
pub use session::{
    block_category_to_code, resource_type_from_code, BrowserSession, HistoryEntry,
    HybridBrowserSession, SessionConfig, TabMeta, TabStore, ABOUT_PAGE_URL,
    DEFAULT_SEARCH_ENDPOINT, START_PAGE_URL,
};
pub use telemetry::{
    process_rss_bytes, process_rss_kb, LiteRenderResultJson, MemoryBreakdown, NavigationEnvelope,
    OmniboxResolutionJson, TabMetaJson, TapEnvelope, TelemetrySnapshotJson,
};
pub use text_measurer::FontTextMeasurer;
