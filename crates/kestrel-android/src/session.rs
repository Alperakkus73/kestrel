//! Thread-safe, multi-tab pure-Rust mobile browser session (`BrowserSession` + `TabState`).
//!
//! Wires together:
//! - [`kestrel_net::KestrelNetClient`] (`redb` disk cache, pre-flight AdBlock Shield, mobile UA,
//!   concurrent CSS + image + script subresource fetching)
//! - [`kestrel_engine::BrowserEngine`] (with [`FontTextMeasurer`] backed by `kestrel-render`'s
//!   `FontEngine` for pixel-accurate mobile text wrapping)
//! - [`kestrel_render::KestrelRenderer`] + [`kestrel_render::ImageCache`] (viewport-culled
//!   `tiny-skia` rasterization with DPR + pinch-to-zoom scaling)

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kestrel_engine::{
    escape_html, render_error_page_html, resolve_url, ArenaDom, BrowserEngine, EngineConfig,
    EnginePage, ExtractedScript, TapOutcome,
};
use kestrel_net::{
    csp_set_allows_resource, CspPolicy, KestrelNetClient, NetClientConfig, PageBundle,
    RequestOptions, DEFAULT_USER_AGENT,
};
use kestrel_render::{ImageCache, KestrelRenderer, RendererConfig};
use kestrel_types::{
    classify_omnibox_input, ImageData, ImageStore, KestrelError, KestrelResult, NavAction,
    NavigationResult, PageMetrics, RenderedFrame, ResourceType, SearchResponse, TabSummary,
    TapResult, Viewport,
};
use parking_lot::Mutex;
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

use crate::telemetry::{
    MemoryBreakdown, NavigationEnvelope, SessionMetricsSnapshot, TabEntryJson, TapEnvelope,
};
use crate::text_measurer::FontTextMeasurer;

/// Canonical internal URL for the Kestrel start / new-tab page.
pub const START_PAGE_URL: &str = "kestrel://start";
/// Canonical internal URL for the Kestrel diagnostics & engine info page.
pub const ABOUT_PAGE_URL: &str = "kestrel://about";
/// Default search server endpoint used when none is specified.
pub const DEFAULT_SEARCH_ENDPOINT: &str = "http://10.0.2.2:8080";

const MAX_EXTERNAL_SCRIPTS: usize = 8;
const MAX_CONCURRENT_SCRIPTS: usize = 4;

/// Configuration for creating a [`BrowserSession`].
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
    pub cache_max_bytes: usize,
    pub image_cache_max_bytes: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            viewport: Viewport::default(),
            search_endpoint: DEFAULT_SEARCH_ENDPOINT.to_string(),
            cache_dir: None,
            adblock_enabled: true,
            dark_mode: false,
            enable_js: true,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
            cache_max_bytes: 32 * 1024 * 1024,
            image_cache_max_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Single navigation entry inside a tab's back/forward history stack.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub scroll_x: f32,
    pub scroll_y: f32,
}

/// Complete live state for a single browser tab.
pub struct TabState {
    pub id: u32,
    pub page: EnginePage,
    pub final_url: String,
    pub status_code: u16,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub blocked_requests: u32,
    pub display_list_paint_ms: f64,
    pub last_raster_ms: f64,
    pub history: Vec<HistoryEntry>,
    pub history_index: usize,
    pub last_error: Option<String>,
}

impl TabState {
    fn new_start(id: u32, engine: &BrowserEngine, viewport: Viewport) -> Self {
        let mut page = engine.load_start_page(viewport);
        page.url = START_PAGE_URL.to_string();
        let title = non_empty_title(&page.title, START_PAGE_URL);
        let dl_paint_ms = page.metrics.paint_ms;
        Self {
            id,
            page,
            final_url: START_PAGE_URL.to_string(),
            status_code: 200,
            scroll_x: 0.0,
            scroll_y: 0.0,
            blocked_requests: 0,
            display_list_paint_ms: dl_paint_ms,
            last_raster_ms: 0.0,
            history: vec![HistoryEntry {
                url: START_PAGE_URL.to_string(),
                title,
                scroll_x: 0.0,
                scroll_y: 0.0,
            }],
            history_index: 0,
            last_error: None,
        }
    }

    #[inline]
    pub fn can_go_back(&self) -> bool {
        self.history_index > 0
    }

    #[inline]
    pub fn can_go_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    #[inline]
    pub fn title(&self) -> String {
        non_empty_title(&self.page.title, &self.final_url)
    }

    /// Clamps `(scroll_x, scroll_y)` strictly within `0..=max_scroll` for the given viewport.
    pub fn clamp_scroll(&mut self, viewport: Viewport) {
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
}

struct SessionState {
    viewport: Viewport,
    zoom: f32,
    tabs: Vec<TabState>,
    active_tab_id: u32,
    next_tab_id: u32,
    renderer: KestrelRenderer,
    last_frame_width: u32,
    last_frame_height: u32,
}

impl SessionState {
    fn active_tab(&self) -> &TabState {
        self.tabs
            .iter()
            .find(|t| t.id == self.active_tab_id)
            .unwrap_or_else(|| &self.tabs[0])
    }

    fn active_tab_mut(&mut self) -> &mut TabState {
        let active_id = self.active_tab_id;
        if let Some(pos) = self.tabs.iter().position(|t| t.id == active_id) {
            &mut self.tabs[pos]
        } else {
            self.active_tab_id = self.tabs[0].id;
            &mut self.tabs[0]
        }
    }

    fn tab_mut_by_id(&mut self, tab_id: u32) -> Option<&mut TabState> {
        self.tabs.iter_mut().find(|t| t.id == tab_id)
    }

    fn total_dom_memory_bytes(&self) -> usize {
        self.tabs
            .iter()
            .map(|t| t.page.estimated_memory_bytes())
            .sum()
    }
}

#[derive(Debug, Clone, Copy)]
enum HistoryMode {
    Push,
    ReplaceCurrent,
    RestoreAt {
        index: usize,
        scroll_x: f32,
        scroll_y: f32,
    },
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

/// Complete, thread-safe (`Send + Sync`), multi-tab pure-Rust Kestrel mobile browser session.
pub struct BrowserSession {
    runtime: Runtime,
    net: KestrelNetClient,
    engine: BrowserEngine,
    measurer: Arc<FontTextMeasurer>,
    search_endpoint: String,
    dark_mode: bool,
    state: Mutex<SessionState>,
}

impl BrowserSession {
    /// Creates a new mobile browser session using Android JNI constructor parameters.
    pub fn new(
        width: u32,
        height: u32,
        dpr: f32,
        search_endpoint: impl Into<String>,
        cache_dir: impl Into<String>,
    ) -> KestrelResult<Self> {
        let raw_endpoint = search_endpoint.into();
        let trimmed_endpoint = raw_endpoint.trim();
        let normalized_endpoint = if trimmed_endpoint.is_empty() {
            DEFAULT_SEARCH_ENDPOINT.to_string()
        } else {
            trimmed_endpoint.trim_end_matches('/').to_string()
        };

        let raw_cache = cache_dir.into();
        let trimmed_cache = raw_cache.trim();
        let cache_path = if trimmed_cache.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed_cache))
        };

        Self::with_config(SessionConfig {
            viewport: Viewport::new(width, height, dpr),
            search_endpoint: normalized_endpoint,
            cache_dir: cache_path,
            ..SessionConfig::default()
        })
    }

    /// Creates a new mobile browser session from an explicit [`SessionConfig`].
    pub fn with_config(config: SessionConfig) -> KestrelResult<Self> {
        let viewport = Viewport::new(config.viewport.width, config.viewport.height, config.viewport.dpr);

        // Single-threaded epoll Tokio runtime: zero extra idle OS threads / stacks on mobile,
        // while still multiplexing concurrent HTTP/2 + subresource fetches via JoinSet.
        let runtime = RuntimeBuilder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| KestrelError::Other(format!("failed to create Tokio runtime: {e}")))?;

        let mut net_cfg = NetClientConfig::default()
            .with_user_agent(DEFAULT_USER_AGENT)
            .with_adblock_enabled(config.adblock_enabled)
            .with_timeouts(config.connect_timeout, config.request_timeout)
            .with_cache_max_bytes(config.cache_max_bytes);
        if let Some(ref dir) = config.cache_dir {
            net_cfg = net_cfg.with_cache_dir(dir.clone());
        }

        // Open redb disk cache when configured; fall back cleanly to in-memory LRU if
        // the storage directory is read-only or temporarily unavailable on Android.
        let net = match KestrelNetClient::new(net_cfg.clone()) {
            Ok(client) => client,
            Err(err) if net_cfg.cache_dir.is_some() => {
                tracing::warn!(
                    error = %err,
                    cache_dir = ?net_cfg.cache_dir,
                    "failed to open redb cache on disk; falling back to in-memory LRU cache"
                );
                net_cfg.cache_dir = None;
                KestrelNetClient::new(net_cfg)?
            }
            Err(err) => return Err(err),
        };

        let measurer = Arc::new(FontTextMeasurer::new());
        let engine_cfg = EngineConfig {
            enable_js: config.enable_js,
            dark_mode: config.dark_mode,
            ..EngineConfig::default()
        };
        let engine = BrowserEngine::with_text_measurer(engine_cfg, Arc::clone(&measurer) as Arc<_>);

        let renderer_cfg = RendererConfig {
            image_cache_max_bytes: config.image_cache_max_bytes,
            ..RendererConfig::default()
        };
        let renderer = KestrelRenderer::with_config(renderer_cfg);

        let initial_tab = TabState::new_start(1, &engine, viewport);
        let state = SessionState {
            viewport,
            zoom: 1.0,
            tabs: vec![initial_tab],
            active_tab_id: 1,
            next_tab_id: 2,
            renderer,
            last_frame_width: viewport.physical_width(),
            last_frame_height: viewport.physical_height(),
        };

        let search_endpoint = config
            .search_endpoint
            .trim()
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            runtime,
            net,
            engine,
            measurer,
            search_endpoint,
            dark_mode: config.dark_mode,
            state: Mutex::new(state),
        })
    }

    /// Returns a reference to the underlying [`KestrelNetClient`].
    #[inline]
    pub fn net_client(&self) -> &KestrelNetClient {
        &self.net
    }

    /// Returns the currently configured Kestrel Search server endpoint.
    #[inline]
    pub fn search_endpoint(&self) -> &str {
        &self.search_endpoint
    }

    /// Returns the current logical viewport.
    pub fn viewport(&self) -> Viewport {
        self.state.lock().viewport
    }

    /// Returns the ID of the active tab.
    pub fn active_tab_id(&self) -> u32 {
        self.state.lock().active_tab_id
    }

    /// Returns the current pinch-zoom factor.
    pub fn zoom(&self) -> f32 {
        self.state.lock().zoom
    }

    /// Sets the pinch-zoom factor (clamped to `0.5..=5.0`).
    pub fn set_zoom(&self, zoom: f32) {
        if zoom.is_finite() && zoom > 0.0 {
            self.state.lock().zoom = zoom.clamp(0.5, 5.0);
        }
    }

    /// Navigates the active tab according to omnibox classification (`LoadUrl` or `SearchQuery`).
    pub fn navigate(&self, input: &str) -> NavigationResult {
        self.navigate_envelope(input).navigation
    }

    /// Navigates the active tab and returns the enriched Kotlin/JNI [`NavigationEnvelope`].
    pub fn navigate_envelope(&self, input: &str) -> NavigationEnvelope {
        let (target_tab_id, viewport) = {
            let st = self.state.lock();
            (st.active_tab_id, st.viewport)
        };
        let artifact = self.load_omnibox_input(input, viewport, false);
        self.commit_loaded_page(target_tab_id, artifact, HistoryMode::Push)
    }

    /// Serializes [`Self::navigate_envelope`] to JSON for JNI transport.
    pub fn navigate_json(&self, input: &str) -> String {
        let env = self.navigate_envelope(input);
        serde_json::to_string(&env)
            .unwrap_or_else(|_| r#"{"ok":false,"action":"error","error":"JSON encode error"}"#.into())
    }

    /// Reloads the active tab's current URL (bypassing the HTTP cache for network URLs).
    pub fn reload(&self) -> NavigationResult {
        self.reload_envelope().navigation
    }

    /// Reloads the active tab and returns the enriched Kotlin/JNI [`NavigationEnvelope`].
    pub fn reload_envelope(&self) -> NavigationEnvelope {
        let (target_tab_id, viewport, current_url) = {
            let st = self.state.lock();
            let tab = st.active_tab();
            (tab.id, st.viewport, tab.final_url.clone())
        };
        let artifact = self.load_omnibox_input(&current_url, viewport, true);
        self.commit_loaded_page(target_tab_id, artifact, HistoryMode::ReplaceCurrent)
    }

    /// Serializes [`Self::reload_envelope`] to JSON for JNI transport.
    pub fn reload_json(&self) -> String {
        let env = self.reload_envelope();
        serde_json::to_string(&env)
            .unwrap_or_else(|_| r#"{"ok":false,"action":"error","error":"JSON encode error"}"#.into())
    }

    /// Updates the viewport dimensions + DPR and re-layouts the active tab.
    pub fn resize(&self, width: u32, height: u32, dpr: f32) {
        let vp = Viewport::new(width, height, dpr);
        let mut st = self.state.lock();
        if st.viewport == vp {
            return;
        }
        st.viewport = vp;
        st.last_frame_width = vp.physical_width();
        st.last_frame_height = vp.physical_height();
        let tab = st.active_tab_mut();
        tab.page.resize(vp);
        tab.display_list_paint_ms = tab.page.metrics.paint_ms;
        tab.clamp_scroll(vp);
    }

    /// Scrolls the active tab by `(delta_x, delta_y)` logical CSS pixels with `0..=max_scroll` clamping.
    pub fn scroll(&self, delta_x: f32, delta_y: f32) {
        let dx = if delta_x.is_finite() { delta_x } else { 0.0 };
        let dy = if delta_y.is_finite() { delta_y } else { 0.0 };
        let mut st = self.state.lock();
        let vp = st.viewport;
        let tab = st.active_tab_mut();
        tab.scroll_x += dx;
        tab.scroll_y += dy;
        tab.clamp_scroll(vp);
    }

    /// Handles a tap gesture at viewport-space CSS logical coordinates `(x, y)`.
    ///
    /// - `TapOutcome::Navigate { href, .. }` automatically navigates the active tab to `href`.
    /// - `TapOutcome::JsHandled { .. }` runs JS click handlers and re-layouts mutated DOM in place.
    pub fn tap(&self, x: f32, y: f32) -> TapResult {
        self.tap_envelope(x, y).tap
    }

    /// Handles a tap gesture and returns the enriched Kotlin/JNI [`TapEnvelope`].
    pub fn tap_envelope(&self, x: f32, y: f32) -> TapEnvelope {
        if !x.is_finite() || !y.is_finite() {
            return self.make_tap_none_envelope();
        }

        let outcome = {
            let mut st = self.state.lock();
            let vp = st.viewport;
            let tab = st.active_tab_mut();
            let content_x = x + tab.scroll_x;
            let scroll_y = tab.scroll_y;
            let out = tab.page.handle_tap(content_x, y, scroll_y);
            if matches!(
                out,
                TapOutcome::JsHandled { relayout: true, .. }
                    | TapOutcome::Navigate { relayout: true, .. }
            ) {
                tab.display_list_paint_ms = tab.page.metrics.paint_ms;
                tab.clamp_scroll(vp);
            }
            out
        };

        match outcome {
            TapOutcome::None => self.make_tap_none_envelope(),
            TapOutcome::JsHandled { .. } => {
                let st = self.state.lock();
                let mem = self.compute_memory_locked(&st);
                let tab = st.active_tab();
                TapEnvelope {
                    tap: TapResult {
                        hit_link: None,
                        navigated: false,
                        navigation: None,
                    },
                    ok: true,
                    action: "js".to_string(),
                    title: tab.title(),
                    final_url: tab.final_url.clone(),
                    can_go_back: tab.can_go_back(),
                    can_go_forward: tab.can_go_forward(),
                    width: st.viewport.physical_width(),
                    height: st.viewport.physical_height(),
                    metrics: tab.effective_metrics(mem.reported_bytes),
                    error: None,
                }
            }
            TapOutcome::Navigate { href, .. } => {
                let nav_env = self.navigate_envelope(&href);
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
                }
            }
        }
    }

    /// Serializes [`Self::tap_envelope`] to JSON for JNI transport.
    pub fn tap_json(&self, x: f32, y: f32) -> String {
        let env = self.tap_envelope(x, y);
        serde_json::to_string(&env)
            .unwrap_or_else(|_| r#"{"ok":true,"navigated":false,"action":"none"}"#.into())
    }

    /// Navigates backward in the active tab's history stack. Returns `true` if navigation occurred.
    pub fn back(&self) -> bool {
        let target = {
            let mut st = self.state.lock();
            let vp = st.viewport;
            let tab = st.active_tab_mut();
            if !tab.can_go_back() {
                return false;
            }
            // Save scroll position for the entry we are leaving.
            let cur_idx = tab.history_index;
            if let Some(cur) = tab.history.get_mut(cur_idx) {
                cur.scroll_x = tab.scroll_x;
                cur.scroll_y = tab.scroll_y;
            }
            let prev_idx = cur_idx - 1;
            let entry = tab.history[prev_idx].clone();
            (tab.id, vp, prev_idx, entry)
        };

        let (tab_id, viewport, prev_idx, entry) = target;
        let artifact = self.load_omnibox_input(&entry.url, viewport, false);
        self.commit_loaded_page(
            tab_id,
            artifact,
            HistoryMode::RestoreAt {
                index: prev_idx,
                scroll_x: entry.scroll_x,
                scroll_y: entry.scroll_y,
            },
        );
        true
    }

    /// Navigates forward in the active tab's history stack. Returns `true` if navigation occurred.
    pub fn forward(&self) -> bool {
        let target = {
            let mut st = self.state.lock();
            let vp = st.viewport;
            let tab = st.active_tab_mut();
            if !tab.can_go_forward() {
                return false;
            }
            let cur_idx = tab.history_index;
            if let Some(cur) = tab.history.get_mut(cur_idx) {
                cur.scroll_x = tab.scroll_x;
                cur.scroll_y = tab.scroll_y;
            }
            let next_idx = cur_idx + 1;
            let entry = tab.history[next_idx].clone();
            (tab.id, vp, next_idx, entry)
        };

        let (tab_id, viewport, next_idx, entry) = target;
        let artifact = self.load_omnibox_input(&entry.url, viewport, false);
        self.commit_loaded_page(
            tab_id,
            artifact,
            HistoryMode::RestoreAt {
                index: next_idx,
                scroll_x: entry.scroll_x,
                scroll_y: entry.scroll_y,
            },
        );
        true
    }

    /// Rasterizes the active tab's current scrolled viewport into straight RGBA8888 pixels.
    pub fn render_rgba(&self) -> Vec<u8> {
        match self.render_frame() {
            Ok(frame) => frame.rgba,
            Err(err) => {
                tracing::error!(error = %err, "kestrel render_rgba failed");
                Vec::new()
            }
        }
    }

    /// Rasterizes the active tab's current scrolled viewport into a complete [`RenderedFrame`].
    pub fn render_frame(&self) -> KestrelResult<RenderedFrame> {
        let empty_store = ImageStore::new();
        let mut st = self.state.lock();
        let vp = st.viewport;
        let zoom = st.zoom;

        // Ensure the active tab's layout matches the current viewport before rasterizing.
        {
            let tab = st.active_tab_mut();
            if tab.page.viewport != vp {
                tab.page.resize(vp);
                tab.display_list_paint_ms = tab.page.metrics.paint_ms;
                tab.clamp_scroll(vp);
            }
        }

        let active_id = st.active_tab_id;
        let tab_idx = st
            .tabs
            .iter()
            .position(|t| t.id == active_id)
            .unwrap_or(0);

        let SessionState {
            ref mut tabs,
            ref mut renderer,
            ref mut last_frame_width,
            ref mut last_frame_height,
            ..
        } = *st;

        let tab = &mut tabs[tab_idx];
        let mut frame = renderer.rasterize_frame_scrolled(
            &tab.page.display_list,
            &empty_store,
            vp,
            tab.scroll_x,
            tab.scroll_y,
            zoom,
        )?;
        let raster_ms = renderer.last_frame_stats().raster_ms;
        tab.last_raster_ms = raster_ms;
        *last_frame_width = frame.width;
        *last_frame_height = frame.height;

        let title = tab.title();
        let final_url = tab.final_url.clone();

        let mem = self.compute_memory_locked(&st);
        let tab = st.active_tab();
        frame.metrics = tab.effective_metrics(mem.reported_bytes);
        frame.title = title;
        frame.final_url = final_url;
        Ok(frame)
    }

    /// Returns the active tab's [`PageMetrics`] including real DOM + renderer + process RSS memory.
    pub fn get_metrics(&self) -> PageMetrics {
        self.get_metrics_snapshot().metrics
    }

    /// Returns the full session telemetry snapshot matching Android's `EngineMetricsSnapshot`.
    pub fn get_metrics_snapshot(&self) -> SessionMetricsSnapshot {
        let st = self.state.lock();
        let mem = self.compute_memory_locked(&st);
        let tab = st.active_tab();
        let metrics = tab.effective_metrics(mem.reported_bytes);
        SessionMetricsSnapshot {
            title: tab.title(),
            final_url: tab.final_url.clone(),
            width: st.last_frame_width.max(st.viewport.physical_width()),
            height: st.last_frame_height.max(st.viewport.physical_height()),
            scroll_x: tab.scroll_x,
            scroll_y: tab.scroll_y,
            can_go_back: tab.can_go_back(),
            can_go_forward: tab.can_go_forward(),
            ad_block_enabled: self.net.is_adblock_enabled(),
            active_tab_id: tab.id,
            tab_count: st.tabs.len(),
            dom_memory_bytes: mem.dom_bytes,
            renderer_memory_bytes: mem.renderer_bytes + mem.measurer_bytes,
            engine_memory_bytes: mem.engine_bytes,
            process_rss_bytes: mem.process_rss_bytes,
            metrics,
        }
    }

    /// Serializes [`Self::get_metrics_snapshot`] to JSON for JNI transport.
    pub fn get_metrics_json(&self) -> String {
        let snap = self.get_metrics_snapshot();
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string())
    }

    /// Opens a new tab loaded with `kestrel://start`, makes it active, and returns its tab ID.
    pub fn new_tab(&self) -> u32 {
        let mut st = self.state.lock();
        let id = st.next_tab_id;
        st.next_tab_id = st.next_tab_id.saturating_add(1);
        let vp = st.viewport;
        let tab = TabState::new_start(id, &self.engine, vp);
        st.tabs.push(tab);
        st.active_tab_id = id;
        id
    }

    /// Switches the active tab to `tab_id`. Returns `false` if `tab_id` does not exist.
    pub fn switch_tab(&self, tab_id: u32) -> bool {
        let mut st = self.state.lock();
        let vp = st.viewport;
        let Some(pos) = st.tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };
        st.active_tab_id = tab_id;
        let tab = &mut st.tabs[pos];
        if tab.page.viewport != vp {
            tab.page.resize(vp);
            tab.display_list_paint_ms = tab.page.metrics.paint_ms;
            tab.clamp_scroll(vp);
        }
        true
    }

    /// Closes tab `tab_id`. If the last remaining tab is closed, automatically opens a fresh
    /// `kestrel://start` tab so the browser session always maintains a valid active tab.
    pub fn close_tab(&self, tab_id: u32) -> bool {
        let mut st = self.state.lock();
        let Some(pos) = st.tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };
        let was_active = st.active_tab_id == tab_id;
        st.tabs.remove(pos);

        if st.tabs.is_empty() {
            let new_id = st.next_tab_id;
            st.next_tab_id = st.next_tab_id.saturating_add(1);
            let vp = st.viewport;
            let fresh = TabState::new_start(new_id, &self.engine, vp);
            st.tabs.push(fresh);
            st.active_tab_id = new_id;
        } else if was_active {
            let next_pos = pos.min(st.tabs.len() - 1);
            let vp = st.viewport;
            st.active_tab_id = st.tabs[next_pos].id;
            let tab = &mut st.tabs[next_pos];
            if tab.page.viewport != vp {
                tab.page.resize(vp);
                tab.display_list_paint_ms = tab.page.metrics.paint_ms;
                tab.clamp_scroll(vp);
            }
        }
        true
    }

    /// Returns lightweight summaries of all open tabs.
    pub fn list_tabs(&self) -> Vec<TabSummary> {
        let st = self.state.lock();
        st.tabs
            .iter()
            .map(|t| TabSummary {
                id: t.id,
                title: t.title(),
                url: t.final_url.clone(),
                active: t.id == st.active_tab_id,
                can_go_back: t.can_go_back(),
                can_go_forward: t.can_go_forward(),
            })
            .collect()
    }

    /// Serializes all open tabs (including per-tab `blocked_requests`) as a JSON array.
    pub fn list_tabs_json(&self) -> String {
        let entries: Vec<TabEntryJson> = {
            let st = self.state.lock();
            st.tabs
                .iter()
                .map(|t| TabEntryJson {
                    summary: TabSummary {
                        id: t.id,
                        title: t.title(),
                        url: t.final_url.clone(),
                        active: t.id == st.active_tab_id,
                        can_go_back: t.can_go_back(),
                        can_go_forward: t.can_go_forward(),
                    },
                    blocked_requests: t.blocked_requests,
                })
                .collect()
        };
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
    }

    /// Toggles the pre-flight Ad & Tracker Shield on or off at runtime.
    pub fn set_adblock_enabled(&self, enabled: bool) {
        self.net.set_adblock_enabled(enabled);
    }

    /// Returns whether the Ad & Tracker Shield is currently enabled.
    pub fn is_adblock_enabled(&self) -> bool {
        self.net.is_adblock_enabled()
    }

    /// Returns document-space interactive hitboxes (`(rect, href)`) on the active tab.
    pub fn active_link_hitboxes(&self) -> Vec<(kestrel_types::Rect, String)> {
        let st = self.state.lock();
        let tab = st.active_tab();
        tab.page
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
    // Internal Navigation, Search, Subresource & Memory Helpers
    // -------------------------------------------------------------------------

    fn compute_memory_locked(&self, st: &SessionState) -> MemoryBreakdown {
        MemoryBreakdown::compute(
            st.total_dom_memory_bytes(),
            st.renderer.estimated_memory_bytes(),
            self.measurer.estimated_memory_bytes(),
        )
    }

    fn make_tap_none_envelope(&self) -> TapEnvelope {
        let st = self.state.lock();
        let mem = self.compute_memory_locked(&st);
        let tab = st.active_tab();
        TapEnvelope {
            tap: TapResult {
                hit_link: None,
                navigated: false,
                navigation: None,
            },
            ok: true,
            action: "none".to_string(),
            title: tab.title(),
            final_url: tab.final_url.clone(),
            can_go_back: tab.can_go_back(),
            can_go_forward: tab.can_go_forward(),
            width: st.viewport.physical_width(),
            height: st.viewport.physical_height(),
            metrics: tab.effective_metrics(mem.reported_bytes),
            error: None,
        }
    }

    fn run_async<F>(&self, fut: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        if RuntimeHandle::try_current().is_ok() {
            // Avoid "Cannot start a runtime from within a runtime" when called inside async tests.
            std::thread::scope(|s| {
                s.spawn(|| self.runtime.block_on(fut))
                    .join()
                    .expect("kestrel async bridge worker panicked")
            })
        } else {
            self.runtime.block_on(fut)
        }
    }

    fn load_omnibox_input(
        &self,
        raw_input: &str,
        viewport: Viewport,
        bypass_cache: bool,
    ) -> LoadedPageArtifact {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            return self.load_start_page_artifact(viewport);
        }

        match classify_omnibox_input(trimmed) {
            NavAction::LoadUrl(url) => self.load_url_artifact(&url, viewport, bypass_cache),
            NavAction::SearchQuery(query) => {
                if query.trim().is_empty() {
                    self.load_start_page_artifact(viewport)
                } else {
                    self.load_search_artifact(&query, 1, viewport)
                }
            }
        }
    }

    fn load_url_artifact(
        &self,
        url: &str,
        viewport: Viewport,
        bypass_cache: bool,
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
            return self.load_about_page_artifact(viewport);
        }

        if lower.starts_with("kestrel://search") {
            let (query, page_num) = parse_kestrel_search_url(url);
            if query.trim().is_empty() {
                return self.load_start_page_artifact(viewport);
            }
            return self.load_search_artifact(&query, page_num, viewport);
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
            return self.load_http_artifact(url, viewport, bypass_cache);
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

    fn load_about_page_artifact(&self, viewport: Viewport) -> LoadedPageArtifact {
        let (tab_count, mem) = {
            let st = self.state.lock();
            (st.tabs.len(), self.compute_memory_locked(&st))
        };
        let ab_stats = self.net.adblock().stats();
        let cache_stats = self.net.cache().stats();

        let html = render_about_page_html(
            self.dark_mode,
            &self.search_endpoint,
            viewport,
            tab_count,
            ab_stats.enabled,
            ab_stats.blocked_count,
            ab_stats.estimated_bytes_saved,
            cache_stats.entry_count,
            cache_stats.total_bytes,
            mem,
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

    fn load_http_artifact(
        &self,
        url: &str,
        viewport: Viewport,
        bypass_cache: bool,
    ) -> LoadedPageArtifact {
        let net = self.net.clone();
        let req_url = url.to_string();

        // Step 1: Fetch main document + concurrent CSS & image subresources.
        let fetch_res = self.run_async(async move {
            if bypass_cache {
                fetch_bundle_bypass_cache(&net, &req_url).await
            } else {
                net.fetch_page_with_subresources(&req_url).await
            }
        });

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

        // Decode HTML (or cleanly wrap text/plain & application/json responses).
        let ct_lower = bundle.document.content_type.to_ascii_lowercase();
        let is_html = ct_lower.is_empty()
            || ct_lower.contains("text/html")
            || ct_lower.contains("application/xhtml");
        let html_string = if is_html {
            String::from_utf8_lossy(&bundle.document.body).into_owned()
        } else {
            let body_txt = String::from_utf8_lossy(&bundle.document.body);
            wrap_plaintext_html(&final_url, &body_txt)
        };

        // Step 2: Parse HTML once into compact flat ArenaDom.
        let parse_start = Instant::now();
        let dom = ArenaDom::parse_html(&html_string);
        let parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;

        // Step 3: Fetch external <script src="..."> subresources concurrently (enforcing AdBlock + CSP).
        let base_url = dom.effective_base_url(&final_url);
        let external_script_urls: Vec<String> = dom
            .extract_scripts()
            .into_iter()
            .filter_map(|s| match s {
                ExtractedScript::External { src, .. } => Some(resolve_url(&base_url, &src)),
                ExtractedScript::Inline(_) => None,
            })
            .collect();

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
                    bypass_cache,
                )
                .await
            });
            total_fetch_ms += script_started.elapsed().as_secs_f64() * 1000.0;
            blocked_requests = blocked_requests.saturating_add(blocked_scripts);
            scripts
        } else {
            Vec::new()
        };

        // Step 4: Decode fetched images on CPU outside any mutex, downscaling to mobile width.
        let max_img_width = viewport.physical_width().max(390);
        let mut decoded_images: Vec<(String, Option<String>, ImageData)> =
            Vec::with_capacity(bundle.images.len());
        for sub in &bundle.images {
            if sub.response.body.is_empty() {
                continue;
            }
            match ImageCache::decode_bytes(&sub.response.body, Some(max_img_width)) {
                Ok(img) => {
                    let alt_key = if sub.response.final_url != sub.url {
                        Some(sub.response.final_url.clone())
                    } else {
                        None
                    };
                    decoded_images.push((sub.url.clone(), alt_key, img));
                }
                Err(err) => {
                    tracing::debug!(url = %sub.url, error = %err, "skipping undecodable image");
                }
            }
        }

        // Step 5: Assemble external CSS stylesheets in document order and run Engine pipeline.
        let css_strings: Vec<String> = bundle
            .stylesheets
            .iter()
            .map(|s| String::from_utf8_lossy(&s.response.body).into_owned())
            .collect();
        let css_refs: Vec<&str> = css_strings.iter().map(String::as_str).collect();
        let script_refs: Vec<&str> = external_scripts.iter().map(String::as_str).collect();

        let mut page = self
            .engine
            .load_dom(&final_url, dom, &css_refs, &script_refs, viewport);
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
    ) -> LoadedPageArtifact {
        let display_url = build_kestrel_search_display_url(query, page_num);
        let endpoint = self.search_endpoint.trim().trim_end_matches('/');

        if endpoint.is_empty() {
            return self.build_error_artifact(
                &display_url,
                503,
                "Kestrel Search endpoint is not configured. Open Settings to set your Kestrel Search server URL (e.g., http://10.0.2.2:8080).".to_string(),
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
                    format!(
                        "Kestrel Search server at {endpoint} is offline or unreachable ({err}). Start `kestrel-searchd` or update the Search Server endpoint in Settings."
                    ),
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
                    format!(
                        "Kestrel Search server at {endpoint} returned an invalid search response ({err})."
                    ),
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

    fn commit_loaded_page(
        &self,
        target_tab_id: u32,
        mut artifact: LoadedPageArtifact,
        history_mode: HistoryMode,
    ) -> NavigationEnvelope {
        let mut st = self.state.lock();

        // Populate renderer's byte-capped LRU ImageCache with freshly decoded images.
        for (primary_key, alt_key, img) in artifact.decoded_images.drain(..) {
            if let Some(alt) = alt_key {
                st.renderer.image_cache_mut().insert(alt, img.clone());
            }
            st.renderer.image_cache_mut().insert(primary_key, img);
        }

        // Ensure page layout matches the latest viewport in case a resize happened mid-flight.
        let vp = st.viewport;
        if artifact.page.viewport != vp {
            artifact.page.resize(vp);
        }

        let dl_paint_ms = artifact.page.metrics.paint_ms;
        let title = non_empty_title(&artifact.page.title, &artifact.final_url);

        if let Some(tab) = st.tab_mut_by_id(target_tab_id) {
            match history_mode {
                HistoryMode::Push => {
                    let cur_idx = tab.history_index;
                    if let Some(cur) = tab.history.get_mut(cur_idx) {
                        cur.scroll_x = tab.scroll_x;
                        cur.scroll_y = tab.scroll_y;
                    }
                    let same_as_current = tab
                        .history
                        .get(cur_idx)
                        .is_some_and(|e| e.url == artifact.final_url);
                    if same_as_current {
                        if let Some(cur) = tab.history.get_mut(cur_idx) {
                            cur.title = title.clone();
                        }
                    } else {
                        tab.history.truncate(cur_idx + 1);
                        tab.history.push(HistoryEntry {
                            url: artifact.final_url.clone(),
                            title: title.clone(),
                            scroll_x: 0.0,
                            scroll_y: 0.0,
                        });
                        tab.history_index = tab.history.len() - 1;
                    }
                    tab.scroll_x = 0.0;
                    tab.scroll_y = 0.0;
                }
                HistoryMode::ReplaceCurrent => {
                    let cur_idx = tab.history_index;
                    if let Some(cur) = tab.history.get_mut(cur_idx) {
                        cur.url = artifact.final_url.clone();
                        cur.title = title.clone();
                    }
                }
                HistoryMode::RestoreAt {
                    index,
                    scroll_x,
                    scroll_y,
                } => {
                    if index < tab.history.len() {
                        tab.history_index = index;
                        tab.history[index].title = title.clone();
                    }
                    tab.scroll_x = scroll_x;
                    tab.scroll_y = scroll_y;
                }
            }

            tab.page = artifact.page;
            tab.final_url = artifact.final_url.clone();
            tab.status_code = artifact.status_code;
            tab.blocked_requests = artifact.blocked_requests;
            tab.display_list_paint_ms = dl_paint_ms;
            tab.last_raster_ms = 0.0;
            tab.last_error = artifact.error.clone();
            tab.clamp_scroll(vp);
        }

        let mem = self.compute_memory_locked(&st);
        let tab = st
            .tabs
            .iter()
            .find(|t| t.id == target_tab_id)
            .unwrap_or_else(|| st.active_tab());
        let metrics = tab.effective_metrics(mem.reported_bytes);
        let ok = artifact.error.is_none();

        NavigationEnvelope {
            navigation: NavigationResult {
                final_url: tab.final_url.clone(),
                title: tab.title(),
                status_code: tab.status_code,
                metrics,
                error: artifact.error,
            },
            ok,
            action: artifact.action.to_string(),
            can_go_back: tab.can_go_back(),
            can_go_forward: tab.can_go_forward(),
            width: vp.physical_width(),
            height: vp.physical_height(),
        }
    }
}

// -----------------------------------------------------------------------------
// Async Subresource Helpers
// -----------------------------------------------------------------------------

/// Fetches a page + stylesheets + images while bypassing the HTTP cache (used by `reload()`).
async fn fetch_bundle_bypass_cache(net: &KestrelNetClient, url: &str) -> KestrelResult<PageBundle> {
    let started = Instant::now();
    let document = net
        .fetch_with_options(
            url,
            RequestOptions {
                resource_type: ResourceType::Document,
                bypass_cache: true,
                ..RequestOptions::default()
            },
        )
        .await?;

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

    if looks_html && !document.body.is_empty() {
        let html = String::from_utf8_lossy(&document.body);
        let dom = ArenaDom::parse_html(&html);
        let base_str = dom.effective_base_url(&document.final_url);
        let base_parsed = Url::parse(&base_str).ok();

        let max_total = net.config().max_subresources;
        let mut refs: Vec<(String, ResourceType)> = Vec::new();
        for href in dom.extract_stylesheets().external_links {
            if refs.len() >= max_total {
                break;
            }
            let resolved = resolve_url(&base_str, &href);
            if resolved.starts_with("http://") || resolved.starts_with("https://") {
                refs.push((resolved, ResourceType::Stylesheet));
            }
        }
        for img in dom.extract_images() {
            if refs.len() >= max_total {
                break;
            }
            if img.src.is_empty() {
                continue;
            }
            let resolved = resolve_url(&base_str, &img.src);
            if resolved.starts_with("http://") || resolved.starts_with("https://") {
                refs.push((resolved, ResourceType::Image));
            }
        }

        let sem = Arc::new(Semaphore::new(
            net.config().max_concurrent_subresources.max(1),
        ));
        let mut join_set = JoinSet::new();

        for (idx, (sub_url, rt)) in refs.into_iter().enumerate() {
            if !csp_policies.is_empty() {
                if let (Some(ref base_u), Ok(sub_u)) = (&base_parsed, Url::parse(&sub_url)) {
                    if !csp_set_allows_resource(&csp_policies, base_u, &sub_u, rt) {
                        blocked_urls.push((sub_url, "csp".to_string()));
                        continue;
                    }
                }
            }
            let client = net.clone();
            let page_final = document.final_url.clone();
            let permit_sem = Arc::clone(&sem);
            join_set.spawn(async move {
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = client
                    .fetch_with_options(
                        &sub_url,
                        RequestOptions {
                            page_url: Some(page_final),
                            resource_type: rt,
                            bypass_cache: true,
                            ..RequestOptions::default()
                        },
                    )
                    .await;
                (idx, sub_url, rt, res)
            });
        }

        let mut css_ordered = Vec::new();
        let mut img_ordered = Vec::new();

        while let Some(joined) = join_set.join_next().await {
            let Ok((idx, sub_url, rt, outcome)) = joined else {
                continue;
            };
            match outcome {
                Ok(response) => {
                    let asset = kestrel_net::Subresource {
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

    Ok(PageBundle {
        document,
        stylesheets,
        images,
        blocked_urls,
        failed_urls,
        csp_policies,
        total_fetch_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Concurrently fetches external `<script src="...">` URLs in document order, honoring
/// AdBlock Shield and Content-Security-Policy, returning `(ordered_sources, blocked_count)`.
async fn fetch_external_scripts(
    net: &KestrelNetClient,
    page_url: &str,
    script_urls: Vec<String>,
    csp_policies: &[CspPolicy],
    bypass_cache: bool,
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
                        bypass_cache,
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

// -----------------------------------------------------------------------------
// URL, Template & Encoding Helpers
// -----------------------------------------------------------------------------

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
    mem: MemoryBreakdown,
) -> String {
    let (bg, surface, border, text, muted, accent) = if dark_mode {
        ("#0b1120", "#111827", "#1f2937", "#f8fafc", "#94a3b8", "#60a5fa")
    } else {
        ("#f8fafc", "#ffffff", "#e2e8f0", "#0f172a", "#475569", "#2563eb")
    };
    let safe_endpoint = escape_html(search_endpoint);
    let shield_status = if adblock_enabled { "Active" } else { "Paused" };
    let engine_mb = mem.engine_bytes as f64 / (1024.0 * 1024.0);
    let dom_kb = mem.dom_bytes as f64 / 1024.0;
    let render_mb = (mem.renderer_bytes + mem.measurer_bytes) as f64 / (1024.0 * 1024.0);
    let rss_mb = mem.process_rss_bytes as f64 / (1024.0 * 1024.0);
    let saved_kb = bytes_saved as f64 / 1024.0;
    let cache_kb = cache_bytes as f64 / 1024.0;
    let phys_w = viewport.physical_width();
    let phys_h = viewport.physical_height();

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
    <h1>Kestrel Mobile Browser</h1>
    <p>100% Pure-Rust Zero-WebView Engine (v{ver})</p>
    <p>Stack: html5ever · cssparser · taffy · boa_engine · tiny-skia · fontdue · reqwest/rustls · redb</p>
  </section>
  <section class="card">
    <h2>LIVE TELEMETRY</h2>
    <p>Viewport: <span class="val">{w}x{h} CSS @ {dpr:.2}x ({phys_w}x{phys_h} px)</span></p>
    <p>Open Tabs: <span class="val">{tab_count}</span></p>
    <p>Engine RAM: <span class="val">{engine_mb:.2} MiB</span> (DOM {dom_kb:.1} KiB · Render {render_mb:.2} MiB)</p>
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
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}
