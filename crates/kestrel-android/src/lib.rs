//! Android JNI bridge (`cdylib` + `rlib`) exposing Kestrel's pure-Rust mobile browser
//! engine (`BrowserSession` + multi-tab `TabState`) to `dev.kestrel.browser.KestrelEngine`.

pub mod jni_bridge;
pub mod session;
pub mod telemetry;
pub mod text_measurer;

pub use kestrel_types::{
    InputEvent, NavigationResult, PageMetrics, RenderedFrame, TabSummary, TapResult, Viewport,
};
pub use session::{BrowserSession, HistoryEntry, SessionConfig, TabState};
pub use telemetry::{
    process_rss_bytes, MemoryBreakdown, NavigationEnvelope, SessionMetricsSnapshot, TabEntryJson,
    TapEnvelope,
};
pub use text_measurer::FontTextMeasurer;
