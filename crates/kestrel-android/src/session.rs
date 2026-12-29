//! Ultra-low-RAM hybrid Android browser session (`HybridBrowserSession`) with strictly lazy
//! pure-Rust Ultra-Lite pipeline (`LiteRuntime`).
//!
//! # Memory Architecture
//! - **Idle State (`HybridBrowserSession::new`)**: allocates ONLY:
//!   - `Arc<AdBlockEngine>` (~68.8 KiB, zero-allocation lock-free hot-path reads)
//!   - `Arc<CosmeticFilterEngine>` (<2 KiB, static built-in YouTube/Reddit/generic rules)
//!   - `RwLock<TabStore>` (lightweight tab metadata ~1 KiB/tab)
//!   - `Mutex<LocalHistoryStore>` (0 heap bytes at startup; bounded 2,000 entries; lazy disk I/O)
//!   - `search_endpoint`, `cache_dir`, `viewport`
//!   - `lite: Mutex<Option<LiteRuntime>> = None` (**0 Tokio threads, 0 reqwest clients, 0 renderers,
//!     0 fonts, 0 image caches, 0 DOMs, 0 Boa JS contexts**)
//! - **Lazy Ultra-Lite Pipeline (`LiteRuntime`)**: materialized ONLY on `lite_navigate` or
//!   `lite_render_into_slice`, using a 1-worker Tokio runtime (512 KiB stack), mobile low-RAM
//!   `KestrelNetClient` sharing the same `Arc<AdBlockEngine>`, lazy `FontTextMeasurer`, and
//!   `KestrelRenderer::new_mobile_low_ram()` (`max_software_dpr = 1.5`, zero-copy
//!   `rasterize_into_slice`).
//! - **Instant Release (`lite_release` / `trim_memory(level >= 15)`)**: hibernates Boa JS,
//!   aggressively trims renderer + network caches, and drops `Option<LiteRuntime>` back to `None`
//!   (returning Lite RAM to **0 bytes** immediately).

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kestrel_engine::{
    escape_html, hydrate_html_if_needed, render_error_page_html, resolve_url, ArenaDom,
    BrowserEngine, EngineConfig, EnginePage, ExtractedScript, FetchHandler, FetchRequest,
    FetchResponse, JsConfig, TapOutcome,
};
use kestrel_net::{
    csp_set_allows_resource, strip_tracking_params, AdBlockEngine, BlockCategory, CookieStore,
    CosmeticFilterEngine, CspPolicy, HttpCache, KestrelNetClient, NetClientConfig, PageBundle,
    RequestOptions, SecurityPolicy, DEFAULT_USER_AGENT,
};
use kestrel_render::{ImageCache, KestrelRenderer, MOBILE_MAX_SOFTWARE_DPR};
use kestrel_types::{
    classify_omnibox_input, ImageData, ImageStore, KestrelError, KestrelResult, NavAction,
    NavigationResult, PageMetrics, ResourceType, SearchResponse, TapResult, Viewport,
};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::history::{LocalHistoryStore, LocalHistorySuggestion};
use crate::telemetry::{
    LiteRenderResultJson, MemoryBreakdown, NavigationEnvelope, OmniboxResolutionJson, TabMetaJson,
    TapEnvelope, TelemetrySnapshotJson,
};
use crate::text_measurer::FontTextMeasurer;

/// Canonical internal URL for the Kestrel start / new-tab page.
pub const START_PAGE_URL: &str = "kestrel://start";
/// Canonical internal URL for the Kestrel diagnostics & engine info page.
pub const ABOUT_PAGE_URL: &str = "kestrel://about";
/// Default search server endpoint used when none is specified.
pub const DEFAULT_SEARCH_ENDPOINT: &str = "http://10.0.2.2:8080";

const MAX_EXTERNAL_SCRIPTS: usize = 6;
const MAX_CONCURRENT_SCRIPTS: usize = 3;
const LITE_WORKER_STACK_BYTES: usize = 512 * 1024;

// Android ComponentCallbacks2 trim memory level thresholds.
const TRIM_LEVEL_RUNNING_LOW: i32 = 10;
const TRIM_LEVEL_RUNNING_CRITICAL: i32 = 15;
const TRIM_LEVEL_BACKGROUND: i32 = 40;

/// Configuration for creating a [`HybridBrowserSession`].
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub viewport: Viewport,
    pub search_endpoint: String,
    pub cache_dir: Option<PathBuf>,
    pub adblock_enabled: bool,
    pub dark_mode: bool,
    pub enable_js: bool,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            viewport: Viewport::new(360, 780, MOBILE_MAX_SOFTWARE_DPR),
            search_endpoint: DEFAULT_SEARCH_ENDPOINT.to_string(),
            cache_dir: None,
            adblock_enabled: true,
            dark_mode: false,
            enable_js: true,
            connect_timeout: Duration::from_secs(6),
            request_timeout: Duration::from_secs(15),
        }
    }
}

/// Converts an Android JNI `resourceType` integer (`0..=7`) into [`ResourceType`].
#[inline]
pub const fn resource_type_from_code(code: i32) -> ResourceType {
    match code {
        0 => ResourceType::Document,
        1 => ResourceType::Script,
        2 => ResourceType::Stylesheet,
        3 => ResourceType::Image,
        4 => ResourceType::Font,
        5 => ResourceType::Xhr,
        6 => ResourceType::Media,
        _ => ResourceType::Other,
    }
}

/// Converts a [`BlockCategory`] decision into a JNI status code (`0` = allow, `>0` = blocked).
#[inline]
pub const fn block_category_to_code(cat: Option<BlockCategory>) -> i32 {
    match cat {
        None => 0,
        Some(BlockCategory::Ads) => 1,
        Some(BlockCategory::Tracker) => 2,
        Some(BlockCategory::Analytics) => 3,
        Some(BlockCategory::Fingerprinting) => 4,
        Some(BlockCategory::CookieNag) => 5,
        Some(BlockCategory::Malware) => 6,
        Some(BlockCategory::Custom) => 7,
    }
}

/// Lightweight metadata entry for a browser tab (~1 KiB or less per tab).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMeta {
    pub id: u32,
    pub url: String,
    pub title: String,
    pub lite_mode: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub blocked_requests: u32,
}

impl TabMeta {
    fn new_start(id: u32, lite_mode: bool) -> Self {
        Self {
            id,
            url: START_PAGE_URL.to_string(),
            title: "Kestrel Start".to_string(),
            lite_mode,
            can_go_back: false,
            can_go_forward: false,
            blocked_requests: 0,
        }
    }

    fn heap_bytes(&self) -> usize {
        self.url.capacity() + self.title.capacity()
    }
}

/// Lightweight Rust-backed tab registry shared across Full-Web (hibernated) and Lite modes.
pub struct TabStore {
    tabs: Vec<TabMeta>,
    active_tab_id: u32,
    next_tab_id: u32,
}

impl TabStore {
    fn new() -> Self {
        // Starts at ID 0 to match `TabHibernationManager.kt`'s initial tab ID.
        Self {
            tabs: vec![TabMeta::new_start(0, false)],
            active_tab_id: 0,
            next_tab_id: 1,
        }
    }

    fn new_tab(&mut self, lite_mode: bool) -> u32 {
        while self.tabs.iter().any(|t| t.id == self.next_tab_id) {
            self.next_tab_id = self.next_tab_id.saturating_add(1);
        }
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        self.tabs.push(TabMeta::new_start(id, lite_mode));
        self.active_tab_id = id;
        id
    }

    fn switch_tab(&mut self, tab_id: u32) -> bool {
        if self.tabs.iter().any(|t| t.id == tab_id) {
            self.active_tab_id = tab_id;
            true
        } else {
            false
        }
    }

    fn close_tab(&mut self, tab_id: u32) -> bool {
        let Some(pos) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };

        if self.tabs.len() == 1 {
            // Reset sole tab in-place keeping its ID (mirrors `TabHibernationManager.closeTab`).
            let sole = &mut self.tabs[0];
            sole.url = START_PAGE_URL.to_string();
            sole.title = "Kestrel Start".to_string();
            sole.can_go_back = false;
            sole.can_go_forward = false;
            sole.blocked_requests = 0;
            self.active_tab_id = sole.id;
            return true;
        }

        let was_active = self.active_tab_id == tab_id;
        self.tabs.remove(pos);
        if was_active {
            let next_pos = pos.saturating_sub(1).min(self.tabs.len() - 1);
            self.active_tab_id = self.tabs[next_pos].id;
        }
        true
    }

    fn set_tab_meta(&mut self, tab_id: u32, url: &str, title: &str, lite_mode: bool) {
        let clean_url = if url.trim().is_empty() {
            START_PAGE_URL
        } else {
            url.trim()
        };
        let clean_title = if title.trim().is_empty() {
            if clean_url.eq_ignore_ascii_case(START_PAGE_URL) {
                "Kestrel Start"
            } else {
                clean_url
            }
        } else {
            title.trim()
        };

        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.url.clear();
            tab.url.push_str(clean_url);
            tab.title.clear();
            tab.title.push_str(clean_title);
            tab.lite_mode = lite_mode;
        } else {
            self.tabs.push(TabMeta {
                id: tab_id,
                url: clean_url.to_string(),
                title: clean_title.to_string(),
                lite_mode,
                can_go_back: false,
                can_go_forward: false,
                blocked_requests: 0,
            });
            if tab_id >= self.next_tab_id {
                self.next_tab_id = tab_id.saturating_add(1);
            }
        }
    }

    fn update_active_from_lite(
        &mut self,
        url: &str,
        title: &str,
        can_go_back: bool,
        can_go_forward: bool,
        blocked_requests: u32,
    ) {
        let active_id = self.active_tab_id;
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active_id) {
            tab.url = url.to_string();
            tab.title = title.to_string();
            tab.lite_mode = true;
            tab.can_go_back = can_go_back;
            tab.can_go_forward = can_go_forward;
            tab.blocked_requests = blocked_requests;
        }
    }

    fn list_json_entries(&self) -> Vec<TabMetaJson> {
        self.tabs
            .iter()
            .map(|t| {
                let is_active = t.id == self.active_tab_id;
                let is_start = t.url.eq_ignore_ascii_case(START_PAGE_URL);
                TabMetaJson {
                    id: t.id,
                    url: t.url.clone(),
                    title: t.title.clone(),
                    lite_mode: t.lite_mode,
                    active: is_active,
                    hibernated: !is_active && !is_start && !t.lite_mode,
                    can_go_back: t.can_go_back,
                    can_go_forward: t.can_go_forward,
                    blocked_requests: t.blocked_requests,
                }
            })
            .collect()
    }

    fn trim_memory(&mut self) {
        self.tabs.shrink_to_fit();
    }

    fn estimated_memory_bytes(&self) -> usize {
        let mut bytes =
            std::mem::size_of::<Self>() + self.tabs.capacity() * std::mem::size_of::<TabMeta>();
        for tab in &self.tabs {
            bytes += tab.heap_bytes();
        }
        bytes
    }
}

/// Single navigation entry inside Lite mode's back/forward history stack.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub scroll_x: f32,
    pub scroll_y: f32,
}

#[derive(Debug, Clone, Copy)]
enum HistoryMode {
    Push,
    RestoreAt {
        index: usize,
        scroll_x: f32,
        scroll_y: f32,
    },
}

struct LitePageState {
    page: EnginePage,
    final_url: String,
    status_code: u16,
    scroll_x: f32,
    scroll_y: f32,
    blocked_requests: u32,
    display_list_paint_ms: f64,
    last_raster_ms: f64,
    history: Vec<HistoryEntry>,
    history_index: usize,
    last_error: Option<String>,
}

impl LitePageState {
    fn new_from_page(page: EnginePage, final_url: String, status_code: u16) -> Self {
        let title = non_empty_title(&page.title, &final_url);
        let dl_paint_ms = page.metrics.paint_ms;
        Self {
            page,
            final_url: final_url.clone(),
            status_code,
            scroll_x: 0.0,
            scroll_y: 0.0,
            blocked_requests: 0,
            display_list_paint_ms: dl_paint_ms,
            last_raster_ms: 0.0,
            history: vec![HistoryEntry {
                url: final_url,
                title,
                scroll_x: 0.0,
                scroll_y: 0.0,
            }],
            history_index: 0,
            last_error: None,
        }
    }

    #[inline]
    fn can_go_back(&self) -> bool {
        self.history_index > 0
    }

    #[inline]
    fn can_go_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    #[inline]
    fn title(&self) -> String {
        non_empty_title(&self.page.title, &self.final_url)
    }

    fn clamp_scroll(&mut self, viewport: Viewport) {
        let max_x = (self.page.display_list.content_width - viewport.width as f32).max(0.0);
        let max_y = (self.page.content_height - viewport.height as f32).max(0.0);
        self.scroll_x = if self.scroll_x.is_finite() {
            self.scroll_x.clamp(0.0, max_x)
        } else {
            0.0
        };
        self.scroll_y = if self.scroll_y.is_finite() {
            self.scroll_y.clamp(0.0, max_y)
        } else {
            0.0
        };
    }

    fn effective_metrics(&self, mem_bytes: u64) -> PageMetrics {
        let mut m = self.page.metrics;
        m.paint_ms = self.display_list_paint_ms + self.last_raster_ms;
        m.blocked_requests = self.blocked_requests;
        m.dom_nodes = self.page.dom_node_count() as u32;
        m.estimated_memory_bytes = mem_bytes;
        m
    }

    fn estimated_memory_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.page.estimated_memory_bytes()
            + self.final_url.capacity()
            + self.history.capacity() * std::mem::size_of::<HistoryEntry>();
        for h in &self.history {
            bytes += h.url.capacity() + h.title.capacity();
        }
        if let Some(ref err) = self.last_error {
            bytes += err.capacity();
        }
        bytes
    }
}

struct LoadedPageArtifact {
    page: EnginePage,
    final_url: String,
    status_code: u16,
    action: &'static str,
    blocked_requests: u32,
    decoded_images: Vec<(String, Option<String>, ImageData)>,
    error: Option<String>,
}

/// Strictly lazy pure-Rust Ultra-Lite rendering & networking runtime.
///
/// Allocated ONLY when Lite mode actually navigates or renders, and completely dropped
/// (returning to `0` bytes) on [`HybridBrowserSession::lite_release`] or critical memory pressure.
struct LiteRuntime {
    runtime: Option<Runtime>,
    net: KestrelNetClient,
    engine: BrowserEngine,
    measurer: Arc<FontTextMeasurer>,
    renderer: KestrelRenderer,
    active_page: Option<LitePageState>,
    zoom: f32,
    dark_mode: bool,
}

/// Live [`FetchHandler`] connecting `kestrel-js` Web `fetch()` and dynamic ES module loading
/// in Lite Rust mode directly to [`KestrelNetClient`] (rustls HTTP/2 + AdBlock Shield + cookies).
struct LiteNetFetchHandler {
    net: KestrelNetClient,
    runtime_handle: RuntimeHandle,
}

impl LiteNetFetchHandler {
    fn new(net: KestrelNetClient, runtime_handle: RuntimeHandle) -> Self {
        Self {
            net,
            runtime_handle,
        }
    }
}

impl FetchHandler for LiteNetFetchHandler {
    fn fetch(&self, req: &FetchRequest) -> Result<FetchResponse, String> {
        let method = http::Method::from_bytes(req.method.as_bytes()).unwrap_or(http::Method::GET);
        let opts = RequestOptions {
            method,
            resource_type: ResourceType::Xhr,
            headers: req.headers.clone(),
            body: req.body.clone(),
            bypass_cache: false,
            max_bytes_override: Some(1024 * 1024),
            ..RequestOptions::default()
        };
        let client = self.net.clone();
        let url = req.url.clone();
        let fut = async move { client.fetch_with_options(&url, opts).await };
        let resp = if RuntimeHandle::try_current().is_ok() {
            let handle = self.runtime_handle.clone();
            std::thread::scope(|s| s.spawn(move || handle.block_on(fut)).join())
                .map_err(|_| "fetch worker thread panicked".to_string())?
        } else {
            self.runtime_handle.block_on(fut)
        }
        .map_err(|e| e.to_string())?;

        let status_text = http::StatusCode::from_u16(resp.status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("")
            .to_owned();
        Ok(FetchResponse {
            status: resp.status,
            status_text,
            url: resp.final_url,
            headers: resp.headers,
            body: resp.body,
        })
    }
}

impl LiteRuntime {
    fn new(
        adblock: Arc<AdBlockEngine>,
        cache_dir: Option<PathBuf>,
        dark_mode: bool,
        enable_js: bool,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> KestrelResult<Self> {
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(1)
            .thread_stack_size(LITE_WORKER_STACK_BYTES)
            .thread_name("kestrel-lite-io")
            .enable_all()
            .build()
            .map_err(|e| KestrelError::Other(format!("failed to create Lite Tokio runtime: {e}")))?;

        let mut net_cfg = NetClientConfig::mobile_low_ram()
            .with_user_agent(DEFAULT_USER_AGENT)
            .with_max_response_bytes(4 * 1024 * 1024)
            .with_adblock_enabled(adblock.is_enabled())
            .with_timeouts(connect_timeout, request_timeout);
        if let Some(dir) = cache_dir {
            net_cfg = net_cfg.with_cache_dir(dir);
        }

        let cache = match HttpCache::open(net_cfg.cache_dir.as_deref(), net_cfg.cache_max_bytes) {
            Ok(c) => Arc::new(c),
            Err(err) if net_cfg.cache_dir.is_some() => {
                tracing::warn!(
                    error = %err,
                    cache_dir = ?net_cfg.cache_dir,
                    "failed to open redb cache on disk; falling back to in-memory LRU cache"
                );
                net_cfg.cache_dir = None;
                Arc::new(HttpCache::open(None, net_cfg.cache_max_bytes)?)
            }
            Err(err) => return Err(err),
        };
        let cookies = Arc::new(CookieStore::new(net_cfg.cookie_config.clone()));
        let security = Arc::new(SecurityPolicy::new(net_cfg.security_config.clone()));

        let net =
            KestrelNetClient::with_components(net_cfg, adblock, cache, cookies, security, None)?;

        let fetch_handler: Arc<dyn FetchHandler> =
            Arc::new(LiteNetFetchHandler::new(net.clone(), runtime.handle().clone()));
        let measurer = Arc::new(FontTextMeasurer::new_lazy());
        let engine_cfg = EngineConfig {
            enable_js,
            dark_mode,
            js: JsConfig {
                fetch_handler: Some(fetch_handler),
                ..JsConfig::default()
            },
        };
        let engine = BrowserEngine::with_text_measurer(engine_cfg, Arc::clone(&measurer) as Arc<_>);
        let renderer = KestrelRenderer::new_mobile_low_ram();

        Ok(Self {
            runtime: Some(runtime),
            net,
            engine,
            measurer,
            renderer,
            active_page: None,
            zoom: 1.0,
            dark_mode,
        })
    }

    fn run_async<F>(&self, fut: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        let rt = self
            .runtime
            .as_ref()
            .expect("LiteRuntime Tokio runtime must be alive");
        if RuntimeHandle::try_current().is_ok() {
            // Avoid nested `block_on` panic when called inside an async Rust test.
            std::thread::scope(|s| {
                s.spawn(|| rt.block_on(fut))
                    .join()
                    .expect("kestrel-lite async bridge thread panicked")
            })
        } else {
            rt.block_on(fut)
        }
    }

    fn estimated_memory_bytes(&self, shared_adblock_bytes: usize) -> usize {
        let net_bytes = self
            .net
            .estimated_memory_bytes()
            .saturating_sub(shared_adblock_bytes);
        // `engine.estimated_memory_bytes()` already includes `measurer.estimated_memory_bytes()`.
        let engine_bytes = self.engine.estimated_memory_bytes();
        let renderer_bytes = self.renderer.estimated_memory_bytes();
        let page_bytes = self
            .active_page
            .as_ref()
            .map_or(0, LitePageState::estimated_memory_bytes);
        std::mem::size_of::<Self>() + net_bytes + engine_bytes + renderer_bytes + page_bytes
    }

    fn trim_moderate(&mut self, hibernate_js: bool) {
        self.net.trim_memory();
        self.renderer.trim_memory();
        self.measurer.trim_memory(false);
        if let Some(ref mut st) = self.active_page {
            st.page.trim_memory();
            if hibernate_js {
                st.page.hibernate_js();
            }
        }
    }

    fn hibernate_and_trim_aggressive(&mut self) {
        if let Some(ref mut st) = self.active_page {
            st.page.hibernate_js();
            st.page.trim_memory();
        }
        self.renderer.trim_memory_aggressive();
        self.measurer.trim_memory(true);
        self.net.trim_memory();
    }

    fn ensure_start_page(&mut self, viewport: Viewport) {
        if self.active_page.is_none() {
            let mut page = self.engine.load_start_page(viewport);
            page.url = START_PAGE_URL.to_string();
            self.active_page = Some(LitePageState::new_from_page(
                page,
                START_PAGE_URL.to_string(),
                200,
            ));
        }
    }

    fn load_input(
        &self,
        raw_input: &str,
        viewport: Viewport,
        search_endpoint: &str,
        tab_count: usize,
        idle_overhead_bytes: usize,
        shared_adblock_bytes: usize,
    ) -> LoadedPageArtifact {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            return self.load_start_page_artifact(viewport);
        }

        match classify_omnibox_input(trimmed) {
            NavAction::LoadUrl(url) => self.load_url_artifact(
                &url,
                viewport,
                search_endpoint,
                tab_count,
                idle_overhead_bytes,
                shared_adblock_bytes,
            ),
            NavAction::SearchQuery(query) => {
                if query.trim().is_empty() {
                    self.load_start_page_artifact(viewport)
                } else {
                    self.load_search_artifact(&query, 1, viewport, search_endpoint)
                }
            }
        }
    }

    fn load_url_artifact(
        &self,
        url: &str,
        viewport: Viewport,
        search_endpoint: &str,
        tab_count: usize,
        idle_overhead_bytes: usize,
        shared_adblock_bytes: usize,
    ) -> LoadedPageArtifact {
        let lower = url.trim().to_ascii_lowercase();

        if lower == "kestrel://start"
            || lower == "kestrel://start/"
            || lower == "kestrel://home"
            || lower == "kestrel://home/"
            || lower == "kestrel://newtab"
            || lower == "kestrel://newtab/"
        {
            return self.load_start_page_artifact(viewport);
        }

        if lower == "kestrel://about" || lower == "kestrel://about/" {
            return self.load_about_page_artifact(
                viewport,
                search_endpoint,
                tab_count,
                idle_overhead_bytes,
                shared_adblock_bytes,
            );
        }

        if lower.starts_with("kestrel://search") {
            let (query, page_num) = parse_kestrel_search_url(url);
            if query.trim().is_empty() {
                return self.load_start_page_artifact(viewport);
            }
            return self.load_search_artifact(&query, page_num, viewport, search_endpoint);
        }

        if lower == "about:blank" {
            let html = r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>about:blank</title></head><body style="background:#ffffff;margin:0"></body></html>"#;
            let page = self.engine.load_html("about:blank", html, &[], &[], viewport);
            return LoadedPageArtifact {
                page,
                final_url: "about:blank".to_string(),
                status_code: 200,
                action: "navigated",
                blocked_requests: 0,
                decoded_images: Vec::new(),
                error: None,
            };
        }

        if lower.starts_with("data:") {
            return self.load_data_url_artifact(url, viewport);
        }

        if lower.starts_with("http://") || lower.starts_with("https://") {
            let (clean_url, _) = strip_tracking_params(url);
            return self.load_http_artifact(&clean_url, viewport);
        }

        self.build_error_artifact(
            url,
            0,
            format!("Unsupported URL scheme or internal page: {url}"),
            viewport,
        )
    }

    fn load_start_page_artifact(&self, viewport: Viewport) -> LoadedPageArtifact {
        let mut page = self.engine.load_start_page(viewport);
        page.url = START_PAGE_URL.to_string();
        LoadedPageArtifact {
            page,
            final_url: START_PAGE_URL.to_string(),
            status_code: 200,
            action: "navigated",
            blocked_requests: 0,
            decoded_images: Vec::new(),
            error: None,
        }
    }

    fn load_about_page_artifact(
        &self,
        viewport: Viewport,
        search_endpoint: &str,
        tab_count: usize,
        idle_overhead_bytes: usize,
        shared_adblock_bytes: usize,
    ) -> LoadedPageArtifact {
        let ab_stats = self.net.adblock().stats();
        let cache_stats = self.net.cache().stats();
        let lite_bytes = self.estimated_memory_bytes(shared_adblock_bytes);
        let rss_bytes = crate::telemetry::process_rss_bytes().unwrap_or(0);
        let html = render_about_page_html(
            self.dark_mode,
            search_endpoint,
            viewport,
            tab_count,
            ab_stats.enabled,
            ab_stats.blocked_count,
            ab_stats.estimated_bytes_saved,
            cache_stats.entry_count,
            cache_stats.total_bytes,
            idle_overhead_bytes + lite_bytes,
            lite_bytes,
            rss_bytes,
        );
        let page = self
            .engine
            .load_html(ABOUT_PAGE_URL, &html, &[], &[], viewport);
        LoadedPageArtifact {
            page,
            final_url: ABOUT_PAGE_URL.to_string(),
            status_code: 200,
            action: "navigated",
            blocked_requests: 0,
            decoded_images: Vec::new(),
            error: None,
        }
    }

    fn load_data_url_artifact(&self, url: &str, viewport: Viewport) -> LoadedPageArtifact {
        let Some(rest) = url.get(5..) else {
            return self.build_error_artifact(url, 400, "Malformed data: URL".to_string(), viewport);
        };
        let Some((meta, payload)) = rest.split_once(',') else {
            return self.build_error_artifact(
                url,
                400,
                "Malformed data: URL missing comma separator".to_string(),
                viewport,
            );
        };
        let meta_lower = meta.to_ascii_lowercase();
        let is_base64 = meta_lower.ends_with(";base64") || meta_lower == "base64";
        let raw_bytes = if is_base64 {
            match decode_base64(payload.trim()) {
                Some(b) => b,
                None => {
                    return self.build_error_artifact(
                        url,
                        400,
                        "Invalid base64 payload in data: URL".to_string(),
                        viewport,
                    );
                }
            }
        } else {
            percent_decode_bytes(payload)
        };
        let body_text = String::from_utf8_lossy(&raw_bytes);
        let html = if meta_lower.is_empty()
            || meta_lower.starts_with("text/html")
            || meta_lower.starts_with(";base64")
        {
            body_text.into_owned()
        } else {
            wrap_plaintext_html("data: document", &body_text)
        };
        let page = self.engine.load_html(url, &html, &[], &[], viewport);
        LoadedPageArtifact {
            page,
            final_url: url.to_string(),
            status_code: 200,
            action: "navigated",
            blocked_requests: 0,
            decoded_images: Vec::new(),
            error: None,
        }
    }

    fn load_http_artifact(&self, url: &str, viewport: Viewport) -> LoadedPageArtifact {
        let net = self.net.clone();
        let req_url = url.to_string();

        let fetch_res: KestrelResult<PageBundle> =
            self.run_async(async move { net.fetch_page_with_subresources(&req_url).await });

        let bundle = match fetch_res {
            Ok(b) => b,
            Err(KestrelError::BlockedByShield {
                url: blocked_url,
                rule,
            }) => {
                let mut art = self.build_error_artifact(
                    &blocked_url,
                    403,
                    format!(
                        "Blocked by Kestrel Ad & Tracker Shield (matched rule: {rule}). You can pause the shield from the toolbar if you trust this destination."
                    ),
                    viewport,
                );
                art.blocked_requests = 1;
                return art;
            }
            Err(err) => {
                return self.build_error_artifact(url, 0, err.to_string(), viewport);
            }
        };

        let final_url = bundle.document.final_url.clone();
        let status_code = bundle.document.status;
        let mut total_fetch_ms = bundle.total_fetch_ms;
        let mut blocked_requests = bundle.blocked_urls.len() as u32;

        let ct_lower = bundle.document.content_type.to_ascii_lowercase();
        let is_html = ct_lower.is_empty()
            || ct_lower.contains("text/html")
            || ct_lower.contains("application/xhtml");
        let raw_html = if is_html {
            String::from_utf8_lossy(&bundle.document.body).into_owned()
        } else {
            let body_txt = String::from_utf8_lossy(&bundle.document.body);
            wrap_plaintext_html(&final_url, &body_txt)
        };

        let hydrated = if is_html {
            hydrate_html_if_needed(&final_url, &raw_html)
        } else {
            None
        };
        let (html_string, skip_ext_scripts, skip_ext_css) = match hydrated {
            Some(h) => {
                tracing::info!(hydrator = h.hydrator, url = %final_url, "Progressive SPA hydrator activated in Lite Rust");
                (h.html, h.skip_external_scripts, h.skip_external_stylesheets)
            }
            None => (raw_html, false, false),
        };

        let parse_start = Instant::now();
        let dom = ArenaDom::parse_html(&html_string);
        let parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;

        let base_url = dom.effective_base_url(&final_url);
        let external_script_urls: Vec<String> = if skip_ext_scripts {
            Vec::new()
        } else {
            dom.extract_scripts()
                .into_iter()
                .filter_map(|s| match s {
                    ExtractedScript::External { src, .. } => Some(resolve_url(&base_url, &src)),
                    ExtractedScript::Inline(_) => None,
                })
                .collect()
        };

        let external_scripts: Vec<String> = if is_html && !external_script_urls.is_empty() {
            let net = self.net.clone();
            let page_url_for_scripts = final_url.clone();
            let csp_policies = bundle.csp_policies.clone();
            let script_started = Instant::now();
            let (scripts, blocked_scripts) = self.run_async(async move {
                fetch_external_scripts(
                    &net,
                    &page_url_for_scripts,
                    external_script_urls,
                    &csp_policies,
                )
                .await
            });
            total_fetch_ms += script_started.elapsed().as_secs_f64() * 1000.0;
            blocked_requests = blocked_requests.saturating_add(blocked_scripts);
            scripts
        } else {
            Vec::new()
        };

        let css_strings: Vec<String> = if skip_ext_css {
            Vec::new()
        } else {
            bundle
                .stylesheets
                .iter()
                .map(|s| String::from_utf8_lossy(&s.response.body).into_owned())
                .collect()
        };
        let css_refs: Vec<&str> = css_strings.iter().map(String::as_str).collect();
        let script_refs: Vec<&str> = external_scripts.iter().map(String::as_str).collect();

        let mut page = self
            .engine
            .load_dom(&final_url, dom, &css_refs, &script_refs, viewport);

        let (eff_w, _) = self.renderer.effective_physical_size(viewport);
        let max_img_width = eff_w.clamp(360, 720);
        let mut decoded_images: Vec<(String, Option<String>, ImageData)> =
            Vec::with_capacity(bundle.images.len());
        let mut decoded_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for sub in &bundle.images {
            if sub.response.body.is_empty() {
                continue;
            }
            match ImageCache::decode_bytes(&sub.response.body, Some(max_img_width)) {
                Ok(img) => {
                    let alt_key = if sub.response.final_url != sub.url {
                        decoded_keys.insert(sub.response.final_url.clone());
                        Some(sub.response.final_url.clone())
                    } else {
                        None
                    };
                    decoded_keys.insert(sub.url.clone());
                    decoded_images.push((sub.url.clone(), alt_key, img));
                }
                Err(err) => {
                    tracing::debug!(url = %sub.url, error = %err, "skipping undecodable image");
                }
            }
        }

        // Decode inline `data:image/*` URLs AND collect newly discovered HTTP(S) image/poster URLs
        // (introduced by SPA hydration, Shadow DOM, or JS execution) for fast parallel fetching.
        let mut inline_decoded = 0usize;
        let mut extra_img_urls: Vec<String> = Vec::new();
        let mut extra_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for img_entry in page.dom().extract_images() {
            let trimmed = img_entry.src.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("data:image/") || trimmed.starts_with("DATA:image/") {
                if inline_decoded < 8 {
                    if let Some(img) = ImageCache::decode_data_url(trimmed, Some(max_img_width)) {
                        let key = resolve_url(&page.base_url, trimmed);
                        decoded_keys.insert(key.clone());
                        decoded_images.push((key, None, img));
                        inline_decoded += 1;
                    }
                }
                continue;
            }
            let resolved = resolve_url(&page.base_url, trimmed);
            if (resolved.starts_with("https://") || resolved.starts_with("http://"))
                && !decoded_keys.contains(&resolved)
                && extra_seen.insert(resolved.clone())
            {
                extra_img_urls.push(resolved);
                if extra_img_urls.len() >= 16 {
                    break;
                }
            }
        }

        if !extra_img_urls.is_empty() {
            let net = self.net.clone();
            let page_url_for_imgs = final_url.clone();
            let img_started = Instant::now();
            let (fetched_imgs, img_blocked) = self.run_async(async move {
                fetch_extra_images(&net, &page_url_for_imgs, extra_img_urls, max_img_width).await
            });
            total_fetch_ms += img_started.elapsed().as_secs_f64() * 1000.0;
            blocked_requests = blocked_requests.saturating_add(img_blocked);
            decoded_images.extend(fetched_imgs);
        }

        page.metrics.fetch_ms = total_fetch_ms;
        page.metrics.parse_ms = parse_ms;
        page.metrics.blocked_requests = blocked_requests;

        LoadedPageArtifact {
            page,
            final_url,
            status_code,
            action: "navigated",
            blocked_requests,
            decoded_images,
            error: None,
        }
    }

    fn load_search_artifact(
        &self,
        query: &str,
        page_num: u32,
        viewport: Viewport,
        search_endpoint: &str,
    ) -> LoadedPageArtifact {
        let display_url = build_kestrel_search_display_url(query, page_num);
        let endpoint = search_endpoint.trim().trim_end_matches('/');

        if endpoint.is_empty() {
            return self.build_error_artifact(
                &display_url,
                503,
                "Kestrel Search endpoint is not configured.".to_string(),
                viewport,
            );
        }

        let api_url = match build_search_api_url(endpoint, query, page_num) {
            Ok(u) => u,
            Err(err) => {
                return self.build_error_artifact(
                    &display_url,
                    400,
                    format!("Invalid Kestrel Search server URL `{endpoint}`: {err}"),
                    viewport,
                );
            }
        };

        let net = self.net.clone();
        let api_url_str = api_url.to_string();
        let fetch_res = self.run_async(async move {
            net.fetch_with_options(
                &api_url_str,
                RequestOptions {
                    resource_type: ResourceType::Xhr,
                    bypass_cache: true,
                    headers: vec![("accept".to_string(), "application/json".to_string())],
                    ..RequestOptions::default()
                },
            )
            .await
        });

        let resp = match fetch_res {
            Ok(r) => r,
            Err(err) => {
                return self.build_error_artifact(
                    &display_url,
                    503,
                    format!("Kestrel Search server at {endpoint} is unreachable ({err})."),
                    viewport,
                );
            }
        };

        if !(200..300).contains(&resp.status) {
            return self.build_error_artifact(
                &display_url,
                resp.status,
                format!(
                    "Kestrel Search server at {endpoint} returned HTTP {} for query \"{query}\".",
                    resp.status
                ),
                viewport,
            );
        }

        let search_resp: SearchResponse = match serde_json::from_slice(&resp.body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return self.build_error_artifact(
                    &display_url,
                    502,
                    format!("Invalid Kestrel Search JSON from {endpoint} ({err})."),
                    viewport,
                );
            }
        };

        let mut page = self.engine.load_serp(&search_resp, viewport);
        page.url = display_url.clone();
        page.metrics.fetch_ms = resp.fetch_ms;

        LoadedPageArtifact {
            page,
            final_url: display_url,
            status_code: 200,
            action: "search",
            blocked_requests: 0,
            decoded_images: Vec::new(),
            error: None,
        }
    }

    fn build_error_artifact(
        &self,
        url: &str,
        status_code: u16,
        message: String,
        viewport: Viewport,
    ) -> LoadedPageArtifact {
        let html = render_error_page_html(url, &message);
        let page = self.engine.load_html(url, &html, &[], &[], viewport);
        LoadedPageArtifact {
            page,
            final_url: url.to_string(),
            status_code,
            action: "error",
            blocked_requests: 0,
            decoded_images: Vec::new(),
            error: Some(message),
        }
    }

    fn commit_artifact(
        &mut self,
        mut artifact: LoadedPageArtifact,
        viewport: Viewport,
        history_mode: HistoryMode,
        shared_adblock_bytes: usize,
        idle_overhead_bytes: usize,
    ) -> NavigationEnvelope {
        for (primary_key, alt_key, img) in artifact.decoded_images.drain(..) {
            if let Some(alt) = alt_key {
                self.renderer.image_cache_mut().insert(alt, img.clone());
            }
            self.renderer.image_cache_mut().insert(primary_key, img);
        }

        if artifact.page.viewport != viewport {
            artifact.page.resize(viewport);
        }

        let dl_paint_ms = artifact.page.metrics.paint_ms;
        let title = non_empty_title(&artifact.page.title, &artifact.final_url);

        if let Some(ref mut prev) = self.active_page {
            // Release outgoing Boa JS context before swapping pages so old JS memory drops immediately.
            prev.page.hibernate_js();
            match history_mode {
                HistoryMode::Push => {
                    let cur_idx = prev.history_index;
                    if let Some(cur) = prev.history.get_mut(cur_idx) {
                        cur.scroll_x = prev.scroll_x;
                        cur.scroll_y = prev.scroll_y;
                    }
                    let same_as_current = prev
                        .history
                        .get(cur_idx)
                        .is_some_and(|e| e.url == artifact.final_url);
                    if same_as_current {
                        if let Some(cur) = prev.history.get_mut(cur_idx) {
                            cur.title = title.clone();
                        }
                    } else {
                        prev.history.truncate(cur_idx + 1);
                        prev.history.push(HistoryEntry {
                            url: artifact.final_url.clone(),
                            title: title.clone(),
                            scroll_x: 0.0,
                            scroll_y: 0.0,
                        });
                        prev.history_index = prev.history.len() - 1;
                    }
                    prev.scroll_x = 0.0;
                    prev.scroll_y = 0.0;
                }
                HistoryMode::RestoreAt {
                    index,
                    scroll_x,
                    scroll_y,
                } => {
                    if index < prev.history.len() {
                        prev.history_index = index;
                        prev.history[index].title = title.clone();
                    }
                    prev.scroll_x = scroll_x;
                    prev.scroll_y = scroll_y;
                }
            }
            prev.page = artifact.page;
            prev.final_url = artifact.final_url.clone();
            prev.status_code = artifact.status_code;
            prev.blocked_requests = artifact.blocked_requests;
            prev.display_list_paint_ms = dl_paint_ms;
            prev.last_raster_ms = 0.0;
            prev.last_error = artifact.error.clone();
            prev.clamp_scroll(viewport);
        } else {
            let mut st = LitePageState::new_from_page(
                artifact.page,
                artifact.final_url.clone(),
                artifact.status_code,
            );
            st.blocked_requests = artifact.blocked_requests;
            st.display_list_paint_ms = dl_paint_ms;
            st.last_error = artifact.error.clone();
            st.clamp_scroll(viewport);
            self.active_page = Some(st);
        }

        let lite_bytes = self.estimated_memory_bytes(shared_adblock_bytes);
        let total_rust = (idle_overhead_bytes + lite_bytes) as u64;
        let (eff_w, eff_h) = self.renderer.effective_physical_size(viewport);
        let st = self
            .active_page
            .as_ref()
            .expect("active_page initialized above");
        let metrics = st.effective_metrics(total_rust);
        let ok = artifact.error.is_none();

        NavigationEnvelope {
            navigation: NavigationResult {
                final_url: st.final_url.clone(),
                title: st.title(),
                status_code: st.status_code,
                metrics,
                error: artifact.error,
            },
            ok,
            action: artifact.action.to_string(),
            can_go_back: st.can_go_back(),
            can_go_forward: st.can_go_forward(),
            width: eff_w,
            height: eff_h,
        }
    }
}

impl Drop for LiteRuntime {
    fn drop(&mut self) {
        self.hibernate_and_trim_aggressive();
        if let Some(rt) = self.runtime.take() {
            if RuntimeHandle::try_current().is_ok() {
                // Safe non-blocking shutdown when dropped inside an async runtime context.
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(Duration::from_millis(100));
            }
        }
    }
}

/// Thread-safe (`Send + Sync`), ultra-low-idle-RAM hybrid Android browser session.
///
/// - Idle startup footprint is **<150 KiB** (typically ~71 KiB): ONLY `AdBlockEngine`,
///   `CosmeticFilterEngine`, `TabStore`, and empty `LocalHistoryStore`.
/// - Hot-path WebView interception (`should_block_request` & `get_cosmetic_css`) executes
///   directly on `Arc<AdBlockEngine>` / `Arc<CosmeticFilterEngine>` with **zero** contention
///   against the optional Lite mutex.
/// - Pure-Rust Ultra-Lite pipeline (`LiteRuntime`) is instantiated strictly on demand and
///   freed back to `0` bytes via [`Self::lite_release`] or [`Self::trim_memory`].
pub struct HybridBrowserSession {
    adblock: Arc<AdBlockEngine>,
    cosmetic: Arc<CosmeticFilterEngine>,
    tabs: RwLock<TabStore>,
    history: Mutex<LocalHistoryStore>,
    search_endpoint: RwLock<String>,
    cache_dir: Option<PathBuf>,
    viewport: RwLock<Viewport>,
    dark_mode: bool,
    enable_js: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
    lite: Mutex<Option<LiteRuntime>>,
    lite_active_flag: AtomicBool,
    last_lite_bytes: AtomicUsize,
}

/// Convenient alias preserving crate-level naming.
pub type BrowserSession = HybridBrowserSession;

impl HybridBrowserSession {
    /// Creates a strictly lazy hybrid session matching Android JNI `nativeCreateSession`.
    ///
    /// Performs **zero** Tokio thread spawning, **zero** font/renderer allocation, and **zero**
    /// disk I/O at creation time.
    pub fn new(
        width: u32,
        height: u32,
        dpr: f32,
        search_endpoint: impl Into<String>,
        cache_dir: impl Into<String>,
    ) -> KestrelResult<Self> {
        let raw_endpoint = search_endpoint.into();
        let trimmed_endpoint = raw_endpoint.trim().trim_end_matches('/').to_string();

        let raw_cache = cache_dir.into();
        let trimmed_cache = raw_cache.trim();
        let cache_path = if trimmed_cache.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed_cache))
        };

        let clamped_dpr = if dpr.is_finite() && dpr > 0.0 {
            dpr.clamp(0.5, MOBILE_MAX_SOFTWARE_DPR)
        } else {
            MOBILE_MAX_SOFTWARE_DPR
        };

        Self::with_config(SessionConfig {
            viewport: Viewport::new(width.max(1), height.max(1), clamped_dpr),
            search_endpoint: trimmed_endpoint,
            cache_dir: cache_path,
            ..SessionConfig::default()
        })
    }

    /// Creates a hybrid session from an explicit [`SessionConfig`].
    pub fn with_config(config: SessionConfig) -> KestrelResult<Self> {
        let adblock = Arc::new(AdBlockEngine::new());
        adblock.set_enabled(config.adblock_enabled);

        let cosmetic = Arc::new(CosmeticFilterEngine::new());
        cosmetic.set_enabled(config.adblock_enabled);

        let history = LocalHistoryStore::new(config.cache_dir.as_deref());
        let clamped_dpr = if config.viewport.dpr.is_finite() && config.viewport.dpr > 0.0 {
            config.viewport.dpr.clamp(0.5, MOBILE_MAX_SOFTWARE_DPR)
        } else {
            MOBILE_MAX_SOFTWARE_DPR
        };
        let viewport = Viewport::new(
            config.viewport.width.max(1),
            config.viewport.height.max(1),
            clamped_dpr,
        );
        let search_endpoint = config
            .search_endpoint
            .trim()
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            adblock,
            cosmetic,
            tabs: RwLock::new(TabStore::new()),
            history: Mutex::new(history),
            search_endpoint: RwLock::new(search_endpoint),
            cache_dir: config.cache_dir,
            viewport: RwLock::new(viewport),
            dark_mode: config.dark_mode,
            enable_js: config.enable_js,
            connect_timeout: config.connect_timeout,
            request_timeout: config.request_timeout,
            lite: Mutex::new(None),
            lite_active_flag: AtomicBool::new(false),
            last_lite_bytes: AtomicUsize::new(0),
        })
    }

    /// Returns a reference to the shared lock-free [`AdBlockEngine`].
    #[inline]
    pub fn adblock(&self) -> &Arc<AdBlockEngine> {
        &self.adblock
    }

    /// Returns a reference to the shared lock-free [`CosmeticFilterEngine`].
    #[inline]
    pub fn cosmetic(&self) -> &Arc<CosmeticFilterEngine> {
        &self.cosmetic
    }

    /// Returns `true` if the lazy Pure-Rust Ultra-Lite pipeline is currently instantiated.
    #[inline]
    pub fn is_lite_active(&self) -> bool {
        self.lite_active_flag.load(Ordering::Acquire)
    }

    /// Returns the currently configured Kestrel Search server endpoint.
    pub fn search_endpoint(&self) -> String {
        self.search_endpoint.read().clone()
    }

    /// Returns the current logical viewport.
    pub fn viewport(&self) -> Viewport {
        *self.viewport.read()
    }

    /// Returns the ID of the active tab.
    pub fn active_tab_id(&self) -> u32 {
        self.tabs.read().active_tab_id
    }

    // -------------------------------------------------------------------------
    // Hot-Path WebView Shield & Cosmetic CSS (ZERO Lite Mutex Contention!)
    // -------------------------------------------------------------------------

    /// Evaluates whether a request should be blocked (`0` = allow, `>0` = category code).
    ///
    /// Executes directly on `Arc<AdBlockEngine>::check_url_fast` with zero heap allocations
    /// and zero locks on `lite`, `tabs`, or `history`.
    #[inline]
    pub fn should_block_request(
        &self,
        url: &str,
        page_url: Option<&str>,
        resource_type: ResourceType,
    ) -> i32 {
        let page = page_url.filter(|s| !s.is_empty());
        block_category_to_code(self.adblock.check_url_fast(url, page, resource_type))
    }

    /// Returns site-specific + generic cosmetic ad-hiding CSS for `url` (or `""` if disabled).
    ///
    /// Executes directly on `Arc<CosmeticFilterEngine>` with zero locks on `lite`, `tabs`,
    /// or `history`.
    #[inline]
    pub fn get_cosmetic_css(&self, url: &str) -> String {
        self.cosmetic.cosmetic_css_for_url(url)
    }

    /// Enables or disables both network adblocking and cosmetic CSS injection atomically.
    #[inline]
    pub fn set_adblock_enabled(&self, enabled: bool) {
        self.adblock.set_enabled(enabled);
        self.cosmetic.set_enabled(enabled);
    }

    /// Returns whether the Ad & Tracker Shield is currently enabled.
    #[inline]
    pub fn is_adblock_enabled(&self) -> bool {
        self.adblock.is_enabled()
    }

    // -------------------------------------------------------------------------
    // Omnibox Classification, Tracking Parameter Stripping & Global Search
    // -------------------------------------------------------------------------

    /// Resolves raw omnibox input into an internal page, tracking-stripped URL, or global
    /// search engine URL (`kestrel`, `duckduckgo`, `brave`, `mojeek`, `startpage`, `google`).
    pub fn resolve_omnibox(&self, raw_input: &str, search_provider: &str) -> OmniboxResolutionJson {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            return OmniboxResolutionJson {
                action: "internal".to_string(),
                url: START_PAGE_URL.to_string(),
                query: String::new(),
                stripped_trackers: 0,
                used_kestrel_search: false,
            };
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower == "kestrel://start"
            || lower == "kestrel://start/"
            || lower == "kestrel://home"
            || lower == "kestrel://home/"
            || lower == "kestrel://newtab"
            || lower == "kestrel://newtab/"
        {
            return OmniboxResolutionJson {
                action: "internal".to_string(),
                url: START_PAGE_URL.to_string(),
                query: String::new(),
                stripped_trackers: 0,
                used_kestrel_search: false,
            };
        }

        if lower.starts_with("kestrel://") || lower == "about:blank" || lower.starts_with("about:")
        {
            return OmniboxResolutionJson {
                action: "internal".to_string(),
                url: if lower == "about:blank" {
                    "about:blank".to_string()
                } else {
                    trimmed.to_string()
                },
                query: String::new(),
                stripped_trackers: 0,
                used_kestrel_search: false,
            };
        }

        match classify_omnibox_input(trimmed) {
            NavAction::LoadUrl(url) => {
                let (cleaned, stripped) = strip_tracking_params(&url);
                OmniboxResolutionJson {
                    action: "url".to_string(),
                    url: cleaned,
                    query: String::new(),
                    stripped_trackers: stripped,
                    used_kestrel_search: false,
                }
            }
            NavAction::SearchQuery(query) => {
                if query.trim().is_empty() {
                    return OmniboxResolutionJson {
                        action: "internal".to_string(),
                        url: START_PAGE_URL.to_string(),
                        query: String::new(),
                        stripped_trackers: 0,
                        used_kestrel_search: false,
                    };
                }
                let endpoint = self.search_endpoint.read().clone();
                let (url, used_kestrel) = build_global_search_url(&query, search_provider, &endpoint);
                OmniboxResolutionJson {
                    action: "search".to_string(),
                    url,
                    query,
                    stripped_trackers: 0,
                    used_kestrel_search: used_kestrel,
                }
            }
        }
    }

    /// Serializes [`Self::resolve_omnibox`] to JSON matching `KestrelModels.OmniboxResolution`.
    pub fn resolve_omnibox_json(&self, raw_input: &str, search_provider: &str) -> String {
        let res = self.resolve_omnibox(raw_input, search_provider);
        serde_json::to_string(&res).unwrap_or_else(|_| {
            r#"{"action":"internal","url":"kestrel://start","query":"","stripped_trackers":0,"used_kestrel_search":false}"#.to_string()
        })
    }

    // -------------------------------------------------------------------------
    // Offline Local History & Autocomplete
    // -------------------------------------------------------------------------

    /// Records a visited URL + title in the bounded 2,000-entry offline history store.
    pub fn record_visit(&self, url: &str, title: &str) {
        self.history.lock().record_visit(url, title);
    }

    /// Searches local history with Turkish/Unicode-folded prefix & substring matching.
    pub fn search_local(&self, query: &str, limit: usize) -> Vec<LocalHistorySuggestion> {
        self.history.lock().search_local(query, limit)
    }

    /// Serializes [`Self::search_local`] as a JSON array matching `LocalSearchSuggestion.parseList`.
    pub fn search_local_json(&self, query: &str, limit: usize) -> String {
        let items = self.search_local(query, limit);
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string())
    }

    // -------------------------------------------------------------------------
    // Lightweight Tab Metadata Management (~1 KiB / tab)
    // -------------------------------------------------------------------------

    /// Creates a new tab metadata entry, makes it active, and returns its tab ID.
    pub fn new_tab(&self, lite_mode: bool) -> u32 {
        self.tabs.write().new_tab(lite_mode)
    }

    /// Switches the active tab ID. Returns `false` if `tab_id` does not exist.
    pub fn switch_tab(&self, tab_id: u32) -> bool {
        self.tabs.write().switch_tab(tab_id)
    }

    /// Closes a tab by ID (resetting the sole remaining tab in-place to `kestrel://start`).
    pub fn close_tab(&self, tab_id: u32) -> bool {
        self.tabs.write().close_tab(tab_id)
    }

    /// Updates (or upserts) metadata for `tab_id`.
    pub fn set_tab_meta(&self, tab_id: u32, url: &str, title: &str, lite_mode: bool) {
        self.tabs
            .write()
            .set_tab_meta(tab_id, url, title, lite_mode);
    }

    /// Returns all tab metadata entries matching `KestrelModels.TabInfo`.
    pub fn list_tabs(&self) -> Vec<TabMetaJson> {
        self.tabs.read().list_json_entries()
    }

    /// Serializes [`Self::list_tabs`] as a JSON array for `nativeListTabsJson`.
    pub fn list_tabs_json(&self) -> String {
        let entries = self.list_tabs();
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
    }

    // -------------------------------------------------------------------------
    // Telemetry & OS Memory Trimming
    // -------------------------------------------------------------------------

    /// Computes exact non-double-counted Rust heap & process `VmRSS` breakdown.
    pub fn memory_breakdown(&self) -> MemoryBreakdown {
        let adblock_bytes = self.adblock.estimated_memory_bytes();
        let cosmetic_bytes = self.cosmetic.estimated_memory_bytes();
        let history_bytes = self.history.lock().estimated_memory_bytes();
        let tabs_bytes = self.tabs.read().estimated_memory_bytes();
        let lite_bytes = self.measure_lite_bytes_nonblocking(adblock_bytes);
        MemoryBreakdown::compute(
            adblock_bytes,
            cosmetic_bytes,
            history_bytes,
            tabs_bytes,
            lite_bytes,
        )
    }

    /// Returns the total estimated Rust heap footprint in bytes across active subsystems.
    pub fn estimated_rust_bytes(&self) -> usize {
        self.memory_breakdown().rust_bytes as usize
    }

    /// Builds a hybrid telemetry snapshot matching `KestrelModels.TelemetrySnapshot` byte-for-byte.
    pub fn get_telemetry(&self) -> TelemetrySnapshotJson {
        let mem = self.memory_breakdown();
        let ab_stats = self.adblock.stats();
        let (active_tab_id, tab_count) = {
            let tabs = self.tabs.read();
            (tabs.active_tab_id, tabs.tabs.len())
        };
        let rss_kb = mem.process_rss_bytes / 1024;
        TelemetrySnapshotJson {
            rss_kb,
            rss_mb: rss_kb as f64 / 1024.0,
            rust_bytes: mem.rust_bytes,
            blocked_total: ab_stats.blocked_count,
            est_saved_kb: ab_stats.estimated_bytes_saved / 1024,
            active_tab_id,
            tab_count,
            lite_active: self.is_lite_active(),
            adblock_bytes: mem.adblock_bytes,
            cosmetic_bytes: mem.cosmetic_bytes,
            history_bytes: mem.history_bytes,
            tabs_bytes: mem.tabs_bytes,
            lite_bytes: mem.lite_bytes,
            ad_block_enabled: ab_stats.enabled,
        }
    }

    /// Serializes [`Self::get_telemetry`] for `nativeGetTelemetryJson`.
    pub fn get_telemetry_json(&self) -> String {
        let snap = self.get_telemetry();
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string())
    }

    /// Handles Android `onTrimMemory(level)` / `onLowMemory()`.
    ///
    /// - `level >= 15` (`TRIM_MEMORY_RUNNING_CRITICAL`, `UI_HIDDEN = 20`, `BACKGROUND = 40+`):
    ///   hibernates JS, trims caches aggressively, and **drops `Option<LiteRuntime>` back to
    ///   `None`** (returning Lite RAM to `0` bytes immediately).
    /// - `level < 15`: trims network caches, renderer caches, and DOM/layout spare capacity
    ///   (and hibernates JS at `level >= 10`) while keeping the Lite page ready.
    /// - Returns estimated Rust bytes freed (`i64 >= 0`).
    pub fn trim_memory(&self, level: i32) -> i64 {
        let before = self.estimated_rust_bytes();

        {
            let mut lite_guard = self.lite.lock();
            if level >= TRIM_LEVEL_RUNNING_CRITICAL {
                if let Some(mut lite) = lite_guard.take() {
                    lite.hibernate_and_trim_aggressive();
                    drop(lite);
                }
                self.lite_active_flag.store(false, Ordering::Release);
                self.last_lite_bytes.store(0, Ordering::Release);
            } else if let Some(ref mut lite) = *lite_guard {
                lite.trim_moderate(level >= TRIM_LEVEL_RUNNING_LOW);
                let ab_bytes = self.adblock.estimated_memory_bytes();
                let cur_lite = lite.estimated_memory_bytes(ab_bytes);
                self.last_lite_bytes.store(cur_lite, Ordering::Release);
            }
        }

        self.history
            .lock()
            .trim_memory(level >= TRIM_LEVEL_BACKGROUND);
        self.tabs.write().trim_memory();

        let after = self.estimated_rust_bytes();
        before.saturating_sub(after) as i64
    }

    // -------------------------------------------------------------------------
    // Pure-Rust Ultra-Lite Mode (Strictly Lazy + Zero-Copy DirectByteBuffer)
    // -------------------------------------------------------------------------

    /// Navigates the pure-Rust Ultra-Lite pipeline (lazily instantiating `LiteRuntime` on first
    /// call) and returns a [`NavigationEnvelope`].
    pub fn lite_navigate(&self, input: &str) -> NavigationEnvelope {
        let viewport = self.viewport();
        let search_endpoint = self.search_endpoint();
        let (tab_count, idle_overhead_bytes, adblock_bytes) = self.idle_accounting_snapshot();

        let mut lite_guard = self.lite.lock();
        let lite = match self.ensure_lite_locked(&mut lite_guard) {
            Ok(rt) => rt,
            Err(err) => {
                return NavigationEnvelope::error_fallback(input, err.to_string());
            }
        };

        let artifact = lite.load_input(
            input,
            viewport,
            &search_endpoint,
            tab_count,
            idle_overhead_bytes,
            adblock_bytes,
        );
        let env = lite.commit_artifact(
            artifact,
            viewport,
            HistoryMode::Push,
            adblock_bytes,
            idle_overhead_bytes,
        );
        let cur_lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
        self.last_lite_bytes.store(cur_lite_bytes, Ordering::Release);
        drop(lite_guard);

        self.tabs.write().update_active_from_lite(
            &env.navigation.final_url,
            &env.navigation.title,
            env.can_go_back,
            env.can_go_forward,
            env.navigation.metrics.blocked_requests,
        );

        env
    }

    /// Serializes [`Self::lite_navigate`] for `nativeLiteNavigate`.
    pub fn lite_navigate_json(&self, input: &str) -> String {
        let env = self.lite_navigate(input);
        serde_json::to_string(&env).unwrap_or_else(|_| {
            r#"{"ok":false,"action":"error","error":"JSON encode error"}"#.to_string()
        })
    }

    /// Updates viewport dimensions + DPR (clamped to `MOBILE_MAX_SOFTWARE_DPR = 1.5`).
    ///
    /// Does **not** eagerly initialize `LiteRuntime` when Lite is inactive; only re-layouts
    /// if a Lite page is already active.
    pub fn lite_resize(&self, width: u32, height: u32, dpr: f32) {
        let clamped_dpr = if dpr.is_finite() && dpr > 0.0 {
            dpr.clamp(0.5, MOBILE_MAX_SOFTWARE_DPR)
        } else {
            MOBILE_MAX_SOFTWARE_DPR
        };
        let vp = Viewport::new(width.max(1), height.max(1), clamped_dpr);
        *self.viewport.write() = vp;

        if !self.is_lite_active() {
            return;
        }
        let mut lite_guard = self.lite.lock();
        if let Some(ref mut lite) = *lite_guard {
            if let Some(ref mut st) = lite.active_page {
                if st.page.viewport != vp {
                    st.page.resize(vp);
                    st.display_list_paint_ms = st.page.metrics.paint_ms;
                    st.clamp_scroll(vp);
                }
            }
            let ab_bytes = self.adblock.estimated_memory_bytes();
            self.last_lite_bytes
                .store(lite.estimated_memory_bytes(ab_bytes), Ordering::Release);
        }
    }

    /// Scrolls the active Lite page by `(delta_x, delta_y)` CSS logical pixels with clamping.
    pub fn lite_scroll(&self, delta_x: f32, delta_y: f32) {
        if !self.is_lite_active() {
            return;
        }
        let dx = if delta_x.is_finite() { delta_x } else { 0.0 };
        let dy = if delta_y.is_finite() { delta_y } else { 0.0 };
        let vp = self.viewport();
        let mut lite_guard = self.lite.lock();
        if let Some(ref mut lite) = *lite_guard {
            if let Some(ref mut st) = lite.active_page {
                st.scroll_x += dx;
                st.scroll_y += dy;
                st.clamp_scroll(vp);
            }
        }
    }

    /// Handles a tap gesture in Lite mode at viewport-space CSS coordinates `(x, y)`.
    pub fn lite_tap(&self, x: f32, y: f32) -> TapEnvelope {
        if !x.is_finite() || !y.is_finite() || !self.is_lite_active() {
            return TapEnvelope::none_fallback();
        }

        let vp = self.viewport();
        let search_endpoint = self.search_endpoint();
        let (tab_count, idle_overhead_bytes, adblock_bytes) = self.idle_accounting_snapshot();

        let mut lite_guard = self.lite.lock();
        let Some(ref mut lite) = *lite_guard else {
            return TapEnvelope::none_fallback();
        };
        let Some(ref mut st) = lite.active_page else {
            return TapEnvelope::none_fallback();
        };

        let content_x = x + st.scroll_x;
        let scroll_y = st.scroll_y;
        let outcome = st.page.handle_tap(content_x, y, scroll_y);
        if matches!(
            outcome,
            TapOutcome::JsHandled { relayout: true, .. }
                | TapOutcome::Navigate { relayout: true, .. }
        ) {
            st.display_list_paint_ms = st.page.metrics.paint_ms;
            st.clamp_scroll(vp);
        }

        match outcome {
            TapOutcome::None => {
                let (eff_w, eff_h) = lite.renderer.effective_physical_size(vp);
                let lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
                let st = lite.active_page.as_ref().expect("active_page exists");
                TapEnvelope {
                    tap: TapResult {
                        hit_link: None,
                        navigated: false,
                        navigation: None,
                    },
                    ok: true,
                    action: "none".to_string(),
                    title: st.title(),
                    final_url: st.final_url.clone(),
                    can_go_back: st.can_go_back(),
                    can_go_forward: st.can_go_forward(),
                    width: eff_w,
                    height: eff_h,
                    metrics: st.effective_metrics((idle_overhead_bytes + lite_bytes) as u64),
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
            TapOutcome::JsHandled { .. } => {
                let (eff_w, eff_h) = lite.renderer.effective_physical_size(vp);
                let lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
                self.last_lite_bytes.store(lite_bytes, Ordering::Release);
                let st = lite.active_page.as_ref().expect("active_page exists");
                TapEnvelope {
                    tap: TapResult {
                        hit_link: None,
                        navigated: false,
                        navigation: None,
                    },
                    ok: true,
                    action: "js".to_string(),
                    title: st.title(),
                    final_url: st.final_url.clone(),
                    can_go_back: st.can_go_back(),
                    can_go_forward: st.can_go_forward(),
                    width: eff_w,
                    height: eff_h,
                    metrics: st.effective_metrics((idle_overhead_bytes + lite_bytes) as u64),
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
            TapOutcome::PlayMedia {
                src, poster, title, ..
            } => {
                let (eff_w, eff_h) = lite.renderer.effective_physical_size(vp);
                let lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
                let st = lite.active_page.as_ref().expect("active_page exists");
                TapEnvelope {
                    tap: TapResult {
                        hit_link: Some(src.clone()),
                        navigated: false,
                        navigation: None,
                    },
                    ok: true,
                    action: "play_media".to_string(),
                    title: st.title(),
                    final_url: st.final_url.clone(),
                    can_go_back: st.can_go_back(),
                    can_go_forward: st.can_go_forward(),
                    width: eff_w,
                    height: eff_h,
                    metrics: st.effective_metrics((idle_overhead_bytes + lite_bytes) as u64),
                    error: None,
                    media_url: Some(src),
                    media_poster: if poster.is_empty() { None } else { Some(poster) },
                    media_title: if title.is_empty() { None } else { Some(title) },
                    input_name: None,
                    input_value: None,
                    input_placeholder: None,
                    form_action: None,
                }
            }
            TapOutcome::FocusInput {
                name,
                value,
                placeholder,
                form_action,
                ..
            } => {
                let (eff_w, eff_h) = lite.renderer.effective_physical_size(vp);
                let lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
                let st = lite.active_page.as_ref().expect("active_page exists");
                TapEnvelope {
                    tap: TapResult {
                        hit_link: None,
                        navigated: false,
                        navigation: None,
                    },
                    ok: true,
                    action: "focus_input".to_string(),
                    title: st.title(),
                    final_url: st.final_url.clone(),
                    can_go_back: st.can_go_back(),
                    can_go_forward: st.can_go_forward(),
                    width: eff_w,
                    height: eff_h,
                    metrics: st.effective_metrics((idle_overhead_bytes + lite_bytes) as u64),
                    error: None,
                    media_url: None,
                    media_poster: None,
                    media_title: None,
                    input_name: Some(name),
                    input_value: Some(value),
                    input_placeholder: Some(placeholder),
                    form_action: Some(form_action),
                }
            }
            TapOutcome::Navigate { href, .. } => {
                let artifact = lite.load_input(
                    &href,
                    vp,
                    &search_endpoint,
                    tab_count,
                    idle_overhead_bytes,
                    adblock_bytes,
                );
                let nav_env = lite.commit_artifact(
                    artifact,
                    vp,
                    HistoryMode::Push,
                    adblock_bytes,
                    idle_overhead_bytes,
                );
                let cur_lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
                self.last_lite_bytes.store(cur_lite_bytes, Ordering::Release);
                drop(lite_guard);

                self.tabs.write().update_active_from_lite(
                    &nav_env.navigation.final_url,
                    &nav_env.navigation.title,
                    nav_env.can_go_back,
                    nav_env.can_go_forward,
                    nav_env.navigation.metrics.blocked_requests,
                );

                TapEnvelope {
                    tap: TapResult {
                        hit_link: Some(href),
                        navigated: true,
                        navigation: Some(nav_env.navigation.clone()),
                    },
                    ok: nav_env.ok,
                    action: "link".to_string(),
                    title: nav_env.navigation.title,
                    final_url: nav_env.navigation.final_url,
                    can_go_back: nav_env.can_go_back,
                    can_go_forward: nav_env.can_go_forward,
                    width: nav_env.width,
                    height: nav_env.height,
                    metrics: nav_env.navigation.metrics,
                    error: nav_env.navigation.error,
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
    }

    /// Serializes [`Self::lite_tap`] for `nativeLiteTap`.
    pub fn lite_tap_json(&self, x: f32, y: f32) -> String {
        let env = self.lite_tap(x, y);
        serde_json::to_string(&env)
            .unwrap_or_else(|_| r#"{"ok":true,"navigated":false,"action":"none"}"#.to_string())
    }

    /// Navigates backward in Lite mode's history stack. Returns `true` if navigated.
    pub fn lite_back(&self) -> bool {
        self.lite_step_history(-1)
    }

    /// Navigates forward in Lite mode's history stack. Returns `true` if navigated.
    pub fn lite_forward(&self) -> bool {
        self.lite_step_history(1)
    }

    /// Zero-copy direct-buffer rasterization directly into caller-owned `out_rgba` memory
    /// (e.g., Android JNI `ByteBuffer.allocateDirect` slice).
    ///
    /// Allocates **zero** intermediate `Vec<u8>` or internal `Pixmap` buffers.
    pub fn lite_render_into_slice(
        &self,
        out_rgba: &mut [u8],
        buf_w: u32,
        buf_h: u32,
    ) -> LiteRenderResultJson {
        if buf_w == 0 || buf_h == 0 {
            return LiteRenderResultJson::error("Invalid direct buffer dimensions");
        }
        let Some(min_bytes) = (buf_w as usize)
            .checked_mul(buf_h as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return LiteRenderResultJson::error("Direct buffer size overflow");
        };
        if out_rgba.len() < min_bytes {
            return LiteRenderResultJson::error(format!(
                "Direct buffer too small: got {} bytes, need at least {} bytes for {buf_w}x{buf_h}",
                out_rgba.len(),
                min_bytes
            ));
        }

        let vp = self.viewport();
        let (_, idle_overhead_bytes, adblock_bytes) = self.idle_accounting_snapshot();

        let mut lite_guard = self.lite.lock();
        let lite = match self.ensure_lite_locked(&mut lite_guard) {
            Ok(rt) => rt,
            Err(err) => return LiteRenderResultJson::error(err.to_string()),
        };

        // Compute a render viewport whose physical size is guaranteed <= (buf_w, buf_h).
        let render_vp = fit_viewport_to_buffer(&lite.renderer, vp, buf_w, buf_h);

        lite.ensure_start_page(render_vp);

        let empty_store = ImageStore::new();
        let LiteRuntime {
            ref mut active_page,
            ref mut renderer,
            zoom,
            ..
        } = *lite;

        let st = active_page.as_mut().expect("active_page initialized");
        if st.page.viewport.width != render_vp.width || st.page.viewport.height != render_vp.height {
            st.page.resize(render_vp);
            st.display_list_paint_ms = st.page.metrics.paint_ms;
            st.clamp_scroll(render_vp);
        }

        let (phys_w, phys_h) = match renderer.rasterize_into_slice(
            &st.page.display_list,
            &empty_store,
            render_vp,
            st.scroll_x,
            st.scroll_y,
            zoom,
            out_rgba,
        ) {
            Ok(dims) => dims,
            Err(err) => return LiteRenderResultJson::error(err.to_string()),
        };

        st.last_raster_ms = renderer.last_frame_stats().raster_ms;

        let lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
        self.last_lite_bytes.store(lite_bytes, Ordering::Release);
        let st = lite.active_page.as_ref().expect("active_page exists");
        let metrics = st.effective_metrics((idle_overhead_bytes + lite_bytes) as u64);

        LiteRenderResultJson {
            ok: true,
            width: phys_w,
            height: phys_h,
            metrics,
            error: None,
        }
    }

    /// Serializes [`Self::lite_render_into_slice`] for `nativeLiteRenderIntoBuffer`.
    pub fn lite_render_into_slice_json(
        &self,
        out_rgba: &mut [u8],
        buf_w: u32,
        buf_h: u32,
    ) -> String {
        let res = self.lite_render_into_slice(out_rgba, buf_w, buf_h);
        serde_json::to_string(&res).unwrap_or_else(|_| r#"{"ok":false}"#.to_string())
    }

    /// Immediately hibernates Boa JS, aggressively trims renderer/net caches, and drops
    /// `Option<LiteRuntime>` back to `None` (returning Lite RAM to **0 bytes**).
    pub fn lite_release(&self) {
        let mut lite_guard = self.lite.lock();
        if let Some(mut lite) = lite_guard.take() {
            lite.hibernate_and_trim_aggressive();
            drop(lite);
        }
        self.lite_active_flag.store(false, Ordering::Release);
        self.last_lite_bytes.store(0, Ordering::Release);
    }

    /// Returns document-space link hitboxes `(rect, href)` for the active Lite page (useful for tests).
    pub fn lite_link_hitboxes(&self) -> Vec<(kestrel_types::Rect, String)> {
        let lite_guard = self.lite.lock();
        let Some(ref lite) = *lite_guard else {
            return Vec::new();
        };
        let Some(ref st) = lite.active_page else {
            return Vec::new();
        };
        st.page
            .display_list
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                kestrel_types::DisplayCommand::LinkHitbox { rect, href, .. } => {
                    Some((*rect, href.clone()))
                }
                _ => None,
            })
            .collect()
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------

    fn ensure_lite_locked<'a>(
        &self,
        guard: &'a mut Option<LiteRuntime>,
    ) -> KestrelResult<&'a mut LiteRuntime> {
        if guard.is_none() {
            let rt = LiteRuntime::new(
                Arc::clone(&self.adblock),
                self.cache_dir.clone(),
                self.dark_mode,
                self.enable_js,
                self.connect_timeout,
                self.request_timeout,
            )?;
            let ab_bytes = self.adblock.estimated_memory_bytes();
            let lite_bytes = rt.estimated_memory_bytes(ab_bytes);
            *guard = Some(rt);
            self.lite_active_flag.store(true, Ordering::Release);
            self.last_lite_bytes.store(lite_bytes, Ordering::Release);
        }
        Ok(guard.as_mut().expect("LiteRuntime just initialized"))
    }

    fn lite_step_history(&self, delta: isize) -> bool {
        if !self.is_lite_active() {
            return false;
        }
        let vp = self.viewport();
        let search_endpoint = self.search_endpoint();
        let (tab_count, idle_overhead_bytes, adblock_bytes) = self.idle_accounting_snapshot();

        let mut lite_guard = self.lite.lock();
        let Some(ref mut lite) = *lite_guard else {
            return false;
        };

        let target = {
            let Some(ref mut st) = lite.active_page else {
                return false;
            };
            let target_idx = if delta < 0 {
                if !st.can_go_back() {
                    return false;
                }
                st.history_index - 1
            } else {
                if !st.can_go_forward() {
                    return false;
                }
                st.history_index + 1
            };
            let cur_idx = st.history_index;
            if let Some(cur) = st.history.get_mut(cur_idx) {
                cur.scroll_x = st.scroll_x;
                cur.scroll_y = st.scroll_y;
            }
            (target_idx, st.history[target_idx].clone())
        };

        let (target_idx, entry) = target;
        let artifact = lite.load_input(
            &entry.url,
            vp,
            &search_endpoint,
            tab_count,
            idle_overhead_bytes,
            adblock_bytes,
        );
        let env = lite.commit_artifact(
            artifact,
            vp,
            HistoryMode::RestoreAt {
                index: target_idx,
                scroll_x: entry.scroll_x,
                scroll_y: entry.scroll_y,
            },
            adblock_bytes,
            idle_overhead_bytes,
        );
        let cur_lite_bytes = lite.estimated_memory_bytes(adblock_bytes);
        self.last_lite_bytes.store(cur_lite_bytes, Ordering::Release);
        drop(lite_guard);

        self.tabs.write().update_active_from_lite(
            &env.navigation.final_url,
            &env.navigation.title,
            env.can_go_back,
            env.can_go_forward,
            env.navigation.metrics.blocked_requests,
        );
        true
    }

    fn idle_accounting_snapshot(&self) -> (usize, usize, usize) {
        let ab = self.adblock.estimated_memory_bytes();
        let cos = self.cosmetic.estimated_memory_bytes();
        let hist = self.history.lock().estimated_memory_bytes();
        let (tab_count, tabs_bytes) = {
            let tabs = self.tabs.read();
            (tabs.tabs.len(), tabs.estimated_memory_bytes())
        };
        (tab_count, ab + cos + hist + tabs_bytes, ab)
    }

    fn measure_lite_bytes_nonblocking(&self, shared_adblock_bytes: usize) -> usize {
        if !self.is_lite_active() {
            return 0;
        }
        if let Some(guard) = self.lite.try_lock() {
            let bytes = guard
                .as_ref()
                .map_or(0, |rt| rt.estimated_memory_bytes(shared_adblock_bytes));
            self.last_lite_bytes.store(bytes, Ordering::Release);
            bytes
        } else {
            self.last_lite_bytes.load(Ordering::Acquire)
        }
    }
}

// -----------------------------------------------------------------------------
// Global Search Provider Routing & Viewport Fitting Helpers
// -----------------------------------------------------------------------------

fn build_global_search_url(query: &str, provider: &str, kestrel_endpoint: &str) -> (String, bool) {
    match provider.trim().to_ascii_lowercase().as_str() {
        "kestrel" => {
            let ep = kestrel_endpoint.trim().trim_end_matches('/');
            if ep.starts_with("http://") || ep.starts_with("https://") {
                let base = format!("{ep}/search");
                (append_query_param(&base, "q", query), true)
            } else {
                (append_query_param("https://duckduckgo.com/", "q", query), false)
            }
        }
        "brave" => (
            append_query_param("https://search.brave.com/search", "q", query),
            false,
        ),
        "mojeek" => (
            append_query_param("https://www.mojeek.com/search", "q", query),
            false,
        ),
        "startpage" => (
            append_query_param("https://www.startpage.com/do/search", "q", query),
            false,
        ),
        "google" => (
            append_query_param("https://www.google.com/search", "q", query),
            false,
        ),
        // "duckduckgo" or any unknown/empty provider defaults to privacy-first DuckDuckGo.
        _ => (
            append_query_param("https://duckduckgo.com/", "q", query),
            false,
        ),
    }
}

fn append_query_param(base: &str, key: &str, value: &str) -> String {
    if let Ok(mut parsed) = Url::parse(base) {
        parsed.query_pairs_mut().append_pair(key, value);
        parsed.into()
    } else {
        let encoded: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
        format!("{base}?{key}={encoded}")
    }
}

/// Ensures `renderer.effective_physical_size(render_vp)` never exceeds `(buf_w, buf_h)`,
/// preventing 1px floating-point rounding mismatches against Kotlin's `DirectByteBuffer`.
fn fit_viewport_to_buffer(
    renderer: &KestrelRenderer,
    vp: Viewport,
    buf_w: u32,
    buf_h: u32,
) -> Viewport {
    let (phys_w, phys_h) = renderer.effective_physical_size(vp);
    if phys_w <= buf_w && phys_h <= buf_h {
        return vp;
    }

    let scale_w = (buf_w as f32) / (vp.width.max(1) as f32);
    let scale_h = (buf_h as f32) / (vp.height.max(1) as f32);
    let safe_dpr = scale_w.min(scale_h).clamp(0.5, MOBILE_MAX_SOFTWARE_DPR);
    let mut candidate = Viewport::new(vp.width.max(1), vp.height.max(1), safe_dpr);
    let (cw, ch) = renderer.effective_physical_size(candidate);
    if cw <= buf_w && ch <= buf_h {
        return candidate;
    }

    let eff = renderer.effective_dpr(safe_dpr);
    let fit_w = ((buf_w as f32) / eff).floor().max(1.0) as u32;
    let fit_h = ((buf_h as f32) / eff).floor().max(1.0) as u32;
    candidate = Viewport::new(fit_w, fit_h, eff);
    candidate
}

// -----------------------------------------------------------------------------
// Async Subresource, URL & HTML Helpers (Lite Mode)
// -----------------------------------------------------------------------------

async fn fetch_external_scripts(
    net: &KestrelNetClient,
    page_url: &str,
    script_urls: Vec<String>,
    csp_policies: &[CspPolicy],
) -> (Vec<String>, u32) {
    let slot_count = script_urls.len();
    let mut ordered = vec![String::new(); slot_count];
    let mut blocked_count: u32 = 0;

    let base_parsed = Url::parse(page_url).ok();
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_SCRIPTS));
    let mut join_set = JoinSet::new();

    for (idx, script_url) in script_urls.into_iter().take(MAX_EXTERNAL_SCRIPTS).enumerate() {
        if !(script_url.starts_with("http://") || script_url.starts_with("https://")) {
            continue;
        }
        if !csp_policies.is_empty() {
            if let (Some(ref base_u), Ok(sub_u)) = (&base_parsed, Url::parse(&script_url)) {
                if !csp_set_allows_resource(csp_policies, base_u, &sub_u, ResourceType::Script) {
                    blocked_count = blocked_count.saturating_add(1);
                    continue;
                }
            }
        }

        let client = net.clone();
        let page_ref = page_url.to_string();
        let permit_sem = Arc::clone(&sem);
        join_set.spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok();
            let res = client
                .fetch_with_options(
                    &script_url,
                    RequestOptions {
                        page_url: Some(page_ref),
                        resource_type: ResourceType::Script,
                        bypass_cache: false,
                        ..RequestOptions::default()
                    },
                )
                .await;
            (idx, res)
        });
    }

    while let Some(joined) = join_set.join_next().await {
        let Ok((idx, outcome)) = joined else {
            continue;
        };
        match outcome {
            Ok(resp) if (200..300).contains(&resp.status) => {
                ordered[idx] = String::from_utf8_lossy(&resp.body).into_owned();
            }
            Err(KestrelError::BlockedByShield { .. }) => {
                blocked_count = blocked_count.saturating_add(1);
            }
            _ => {}
        }
    }

    (ordered, blocked_count)
}

async fn fetch_extra_images(
    net: &KestrelNetClient,
    page_url: &str,
    urls: Vec<String>,
    max_img_width: u32,
) -> (Vec<(String, Option<String>, ImageData)>, u32) {
    let sem = Arc::new(Semaphore::new(4));
    let mut join_set = JoinSet::new();
    for url in urls.into_iter().take(16) {
        let permit_sem = Arc::clone(&sem);
        let net_c = net.clone();
        let page_u = page_url.to_owned();
        join_set.spawn(async move {
            let _permit = permit_sem.acquire_owned().await.ok()?;
            let res = net_c
                .fetch_resource(&url, Some(&page_u), ResourceType::Image)
                .await;
            Some((url, res))
        });
    }

    let mut out = Vec::new();
    let mut blocked_count = 0u32;
    while let Some(joined) = join_set.join_next().await {
        let Ok(Some((url, outcome))) = joined else {
            continue;
        };
        match outcome {
            Ok(resp) if !resp.body.is_empty() => {
                if let Ok(img) = ImageCache::decode_bytes(&resp.body, Some(max_img_width)) {
                    let alt_key = if resp.final_url != url {
                        Some(resp.final_url)
                    } else {
                        None
                    };
                    out.push((url, alt_key, img));
                }
            }
            Err(KestrelError::BlockedByShield { .. }) => {
                blocked_count = blocked_count.saturating_add(1);
            }
            _ => {}
        }
    }
    (out, blocked_count)
}

fn non_empty_title(raw: &str, fallback_url: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        fallback_url.to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_kestrel_search_display_url(query: &str, page: u32) -> String {
    let mut url = Url::parse("kestrel://search").expect("static kestrel search url");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query);
        if page > 1 {
            pairs.append_pair("page", &page.to_string());
        }
    }
    url.to_string()
}

fn build_search_api_url(endpoint: &str, query: &str, page: u32) -> Result<Url, url::ParseError> {
    let base = format!("{}/api/v1/search", endpoint.trim_end_matches('/'));
    let mut url = Url::parse(&base)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query);
        pairs.append_pair("page", &page.max(1).to_string());
        pairs.append_pair("per_page", "10");
    }
    Ok(url)
}

fn parse_kestrel_search_url(raw: &str) -> (String, u32) {
    let Ok(parsed) = Url::parse(raw) else {
        return (String::new(), 1);
    };
    let mut query = String::new();
    let mut page = 1u32;
    for (k, v) in parsed.query_pairs() {
        if k == "q" {
            query = v.into_owned();
        } else if k == "page" {
            if let Ok(p) = v.parse::<u32>() {
                page = p.max(1);
            }
        }
    }
    (query, page)
}

fn wrap_plaintext_html(title: &str, text: &str) -> String {
    let safe_title = escape_html(title);
    let safe_body = escape_html(text);
    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>{safe_title}</title>
<style>
body {{ margin: 0; padding: 14px; background: #ffffff; color: #111827; font-size: 13px; }}
pre {{ margin: 0; white-space: pre-wrap; font-family: monospace; line-height: 1.45; }}
</style>
</head><body><pre>{safe_body}</pre></body></html>"#
    )
}

#[allow(clippy::too_many_arguments)]
fn render_about_page_html(
    dark_mode: bool,
    search_endpoint: &str,
    viewport: Viewport,
    tab_count: usize,
    adblock_enabled: bool,
    blocked_total: u64,
    bytes_saved: u64,
    cache_entries: usize,
    cache_bytes: usize,
    rust_total_bytes: usize,
    lite_bytes: usize,
    rss_bytes: u64,
) -> String {
    let (bg, surface, border, text, muted, accent) = if dark_mode {
        ("#0b1120", "#111827", "#1f2937", "#f8fafc", "#94a3b8", "#60a5fa")
    } else {
        ("#f8fafc", "#ffffff", "#e2e8f0", "#0f172a", "#475569", "#2563eb")
    };
    let safe_endpoint = escape_html(search_endpoint);
    let shield_status = if adblock_enabled { "Active" } else { "Paused" };
    let rust_kb = rust_total_bytes as f64 / 1024.0;
    let lite_kb = lite_bytes as f64 / 1024.0;
    let rss_mb = rss_bytes as f64 / (1024.0 * 1024.0);
    let saved_kb = bytes_saved as f64 / 1024.0;
    let cache_kb = cache_bytes as f64 / 1024.0;

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>About Kestrel Browser</title>
<style>
body {{ margin: 0; padding: 16px; background: {bg}; color: {text}; font-size: 14px; line-height: 1.5; }}
.card {{ background: {surface}; border: 1px solid {border}; border-radius: 14px; padding: 16px; margin-bottom: 12px; }}
h1 {{ font-size: 22px; margin: 0 0 6px 0; }}
h2 {{ font-size: 14px; color: {muted}; margin: 0 0 8px 0; }}
p {{ margin: 4px 0; }}
.val {{ font-weight: 700; color: {accent}; }}
a.btn {{ display: inline-block; margin-top: 8px; padding: 8px 14px; background: {accent}; color: #ffffff; border-radius: 8px; font-weight: 700; text-decoration: none; }}
</style>
</head>
<body>
  <section class="card">
    <h1>Kestrel Hybrid Browser</h1>
    <p>Ultra-Low-RAM Rust Shield + Lazy Zero-Copy Lite Engine (v{ver})</p>
  </section>
  <section class="card">
    <h2>LIVE TELEMETRY</h2>
    <p>Viewport: <span class="val">{w}x{h} CSS @ {dpr:.2}x</span></p>
    <p>Open Tabs: <span class="val">{tab_count}</span></p>
    <p>Rust Heap: <span class="val">{rust_kb:.1} KiB</span> (Lite pipeline {lite_kb:.1} KiB)</p>
    <p>Process VmRSS: <span class="val">{rss_mb:.2} MiB</span></p>
    <p>Ad &amp; Tracker Shield: <span class="val">{shield_status}</span> ({blocked_total} blocked · {saved_kb:.1} KiB saved)</p>
    <p>HTTP Cache: <span class="val">{cache_entries} entries</span> ({cache_kb:.1} KiB)</p>
    <p>Kestrel Search Server: <span class="val">{safe_endpoint}</span></p>
    <a class="btn" href="kestrel://start">Back to Start Page</a>
  </section>
</body>
</html>"#,
        ver = env!("CARGO_PKG_VERSION"),
        w = viewport.width,
        h = viewport.height,
        dpr = viewport.dpr,
    )
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}
