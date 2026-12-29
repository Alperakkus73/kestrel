//! Kestrel pure-Rust browser engine core:
//! - Flat arena-allocated DOM (`ArenaDom` + `Html5TreeSink`) on `html5ever 0.29`
//! - CSS3 stylesheet/selector/cascade engine (`StyleEngine`) on `cssparser 0.35`
//! - Block / Flexbox / CSS Grid layout (`LayoutEngine`) on `taffy 0.9`
//! - Sandboxed pure-Rust JavaScript (`JsRuntime` / `JsPageHandle`) on `boa_engine 0.20`
//! - DisplayList emitter & hit-testing (`BrowserEngine` / `EnginePage`)
//! - Built-in responsive mobile-first Kestrel Start Page & Kestrel SERP HTML templates

pub mod css;
pub mod dom;
pub mod js;
pub mod kestrel_js_bridge;
pub mod layout;
pub mod paint;
pub mod spa_hydrator;
pub mod templates;
mod web_apis;

use std::sync::Arc;
use std::time::Instant;

use ahash::AHashMap;
pub use css::{
    parse_inline_declarations, parse_selector_list, parse_stylesheet, user_agent_stylesheet,
    ComputedStyle, CssRule, DisplayMode, MediaContext, StyleEngine, StyleTree, Stylesheet,
};
pub use dom::{
    resolve_url, ArenaDom, DomAttr, DomNode, ElementData, ExtractedImage, ExtractedScript,
    ExtractedScriptEntry, ExtractedStylesheets, Html5TreeSink, NodeId, NodeKind,
};
pub use js::{
    ConsoleLevel, ConsoleMessage, FetchHandler, FetchRequest, FetchResponse, JsConfig,
    JsEngineKind, JsExecReport, JsPageHandle, JsRuntime, ScriptUnit,
};
pub use kestrel_types::{
    Color, DisplayCommand, DisplayList, KestrelError, KestrelResult, PageMetrics, Rect,
    SearchHit, SearchResponse, Viewport,
};
pub use layout::{
    wrap_text_lines, DefaultTextMeasurer, LayoutBox, LayoutEngine, LayoutResult, TextMeasurer,
};
pub use paint::{build_display_list, InputTarget, InteractiveHitbox, MediaTarget, PaintOutput};
pub use spa_hydrator::{hydrate_html_if_needed, HydratedDocument};
pub use templates::{
    escape_html, render_error_page_html, render_serp_html, render_start_page_html,
    sanitize_serp_snippet,
};

/// Configuration for [`BrowserEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Enable JavaScript execution (`<script>` and `click` handlers).
    pub enable_js: bool,
    /// Evaluate `@media (prefers-color-scheme: dark)` as true.
    pub dark_mode: bool,
    /// Sandboxed JS runtime limits & user-agent settings.
    pub js: JsConfig,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            enable_js: true,
            dark_mode: false,
            js: JsConfig::default(),
        }
    }
}

/// Outcome of handling a user tap at viewport `(x, y)` with vertical scroll offset `scroll_y`.
#[derive(Debug, Clone, PartialEq)]
pub enum TapOutcome {
    /// No link or clickable JS element was hit.
    None,
    /// An `<a href="...">` hyperlink was tapped.
    Navigate {
        href: String,
        js_handled: bool,
        relayout: bool,
    },
    /// A JavaScript click listener handled the tap (and may have mutated/re-laid out the DOM).
    JsHandled {
        node_id: NodeId,
        relayout: bool,
    },
    /// An HTML5 `<video>` or `<audio>` element with a playable stream was tapped.
    PlayMedia {
        node_id: NodeId,
        src: String,
        poster: String,
        title: String,
    },
    /// An interactive `<input>` or `<textarea>` form control was tapped.
    FocusInput {
        node_id: NodeId,
        name: String,
        value: String,
        placeholder: String,
        form_action: String,
        form_method: String,
    },
}

/// High-level pure-Rust Kestrel browser engine orchestrating HTML5 parsing, CSS cascade,
/// Taffy layout, Boa JS execution, and DisplayList emission.
#[derive(Clone)]
pub struct BrowserEngine {
    config: EngineConfig,
    measurer: Arc<dyn TextMeasurer>,
}

impl Default for BrowserEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserEngine {
    /// Creates a new engine with default mobile settings and built-in text metrics.
    pub fn new() -> Self {
        Self {
            config: EngineConfig::default(),
            measurer: Arc::new(DefaultTextMeasurer),
        }
    }

    /// Creates a new engine with custom configuration.
    pub fn with_config(config: EngineConfig) -> Self {
        Self {
            config,
            measurer: Arc::new(DefaultTextMeasurer),
        }
    }

    /// Creates a new engine with an injected [`TextMeasurer`] (e.g., `fontdue` metrics from `kestrel-render`).
    pub fn with_text_measurer(config: EngineConfig, measurer: Arc<dyn TextMeasurer>) -> Self {
        Self { config, measurer }
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Estimates resident RAM owned by this `BrowserEngine` instance (config, text measurer,
    /// and cached User-Agent stylesheet if initialized).
    pub fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.config.js.user_agent.capacity()
            + self.measurer.estimated_memory_bytes()
            + css::ua_stylesheet_memory_bytes()
    }

    /// Parses HTML, executes inline/external scripts, cascades CSS (UA + external + `<style>` + inline),
    /// runs Taffy Block/Flex/Grid layout, and builds a flat [`DisplayList`] with hitboxes.
    pub fn load_html(
        &self,
        url: &str,
        html: &str,
        external_css: &[&str],
        external_scripts: &[&str],
        viewport: Viewport,
    ) -> EnginePage {
        let parse_start = Instant::now();
        let dom = ArenaDom::parse_html(html);
        let parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;

        self.build_page(url, dom, parse_ms, external_css, external_scripts, viewport)
    }

    /// Builds an [`EnginePage`] from an already-parsed [`ArenaDom`] (avoids double-parsing
    /// when a caller inspects `<link>`/`<script>` URLs before fetching subresources).
    pub fn load_dom(
        &self,
        url: &str,
        dom: ArenaDom,
        external_css: &[&str],
        external_scripts: &[&str],
        viewport: Viewport,
    ) -> EnginePage {
        self.build_page(url, dom, 0.0, external_css, external_scripts, viewport)
    }

    /// Loads the built-in Kestrel Start Page (`kestrel://home`).
    pub fn load_start_page(&self, viewport: Viewport) -> EnginePage {
        let html = render_start_page_html(self.config.dark_mode);
        self.load_html("kestrel://home", &html, &[], &[], viewport)
    }

    /// Loads a Kestrel independent search results page (`kestrel://search`).
    pub fn load_serp(&self, response: &SearchResponse, viewport: Viewport) -> EnginePage {
        let html = render_serp_html(response);
        let url = format!("kestrel://search?q={}", response.query);
        self.load_html(&url, &html, &[], &[], viewport)
    }

    fn build_page(
        &self,
        url: &str,
        mut dom: ArenaDom,
        parse_ms: f64,
        external_css: &[&str],
        external_scripts: &[&str],
        viewport: Viewport,
    ) -> EnginePage {
        let base_url = dom.effective_base_url(url);

        // Assemble scripts in document order, preserving `<script type="module">` metadata.
        let mut scripts_to_run: Vec<ScriptUnit> = Vec::new();
        if self.config.enable_js {
            let mut ext_iter = external_scripts.iter();
            let mut inline_mod_idx = 0usize;
            for entry in dom.extract_scripts_detailed() {
                match entry.script {
                    ExtractedScript::Inline(code) => {
                        if entry.is_module {
                            inline_mod_idx += 1;
                            let spec = format!("{base_url}#module-{inline_mod_idx}");
                            scripts_to_run.push(ScriptUnit::Module {
                                specifier: spec,
                                source: code,
                            });
                        } else {
                            scripts_to_run.push(ScriptUnit::Classic(code));
                        }
                    }
                    ExtractedScript::External { src, .. } => {
                        if let Some(code) = ext_iter.next() {
                            if !code.trim().is_empty() {
                                if entry.is_module {
                                    let resolved = resolve_url(&base_url, &src);
                                    scripts_to_run.push(ScriptUnit::Module {
                                        specifier: resolved,
                                        source: (*code).to_owned(),
                                    });
                                } else {
                                    scripts_to_run.push(ScriptUnit::Classic((*code).to_owned()));
                                }
                            }
                        }
                    }
                }
            }
            for remaining in ext_iter {
                if !remaining.trim().is_empty() {
                    scripts_to_run.push(ScriptUnit::Classic((*remaining).to_owned()));
                }
            }
        }

        // Only allocate a JS context if this page actually has scripts to execute!
        let mut js_handle: Option<JsPageHandle> = None;
        let mut console_logs = Vec::new();
        let mut js_errors = Vec::new();
        let mut local_storage = AHashMap::new();
        let mut js_ms = 0.0f64;

        if self.config.enable_js && !scripts_to_run.is_empty() {
            let handle = JsPageHandle::create(url, viewport, self.config.js.clone());
            let report = handle.eval_script_units(&mut dom, scripts_to_run);
            js_ms = report.elapsed_ms;
            console_logs = report.console_logs;
            js_errors = report.errors;
            local_storage = report.local_storage;
            js_handle = Some(handle);
        }

        let external_sheets: Vec<Stylesheet> = external_css
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|css| parse_stylesheet(css))
            .collect();

        let mut page = EnginePage {
            url: url.to_owned(),
            base_url,
            title: dom.extract_title(),
            viewport,
            dark_mode: self.config.dark_mode,
            enable_js: self.config.enable_js,
            js_config: self.config.js.clone(),
            measurer: Arc::clone(&self.measurer),
            dom,
            external_sheets,
            style_tree: StyleTree { styles: Vec::new() },
            layout_result: LayoutResult {
                root: None,
                node_rects: Vec::new(),
                content_width: viewport.width as f32,
                content_height: 0.0,
            },
            display_list: DisplayList::new(viewport, Color::WHITE),
            hitboxes: Vec::new(),
            content_height: 0.0,
            metrics: PageMetrics {
                parse_ms,
                js_ms,
                ..PageMetrics::default()
            },
            console_logs,
            js_errors,
            local_storage,
            js_handle,
        };

        page.recompute_style_layout_paint();
        page
    }
}

/// Live loaded web page owning its compact [`ArenaDom`], computed styles, layout tree,
/// flat [`DisplayList`], telemetry metrics, and optional lazy [`JsPageHandle`].
///
/// `EnginePage` is `Send + Sync`, allowing safe storage inside `Mutex<Tab>` across JNI / async threads.
pub struct EnginePage {
    pub url: String,
    pub base_url: String,
    pub title: String,
    pub viewport: Viewport,
    pub display_list: DisplayList,
    pub metrics: PageMetrics,
    pub content_height: f32,
    pub console_logs: Vec<ConsoleMessage>,
    pub js_errors: Vec<String>,
    pub local_storage: AHashMap<String, String>,

    dark_mode: bool,
    enable_js: bool,
    js_config: JsConfig,
    measurer: Arc<dyn TextMeasurer>,
    dom: ArenaDom,
    external_sheets: Vec<Stylesheet>,
    style_tree: StyleTree,
    layout_result: LayoutResult,
    hitboxes: Vec<InteractiveHitbox>,
    js_handle: Option<JsPageHandle>,
}

impl EnginePage {
    /// Immutable access to the flat arena DOM.
    #[inline]
    pub fn dom(&self) -> &ArenaDom {
        &self.dom
    }

    /// Mutable access to the flat arena DOM (call [`Self::relayout`] after mutations).
    #[inline]
    pub fn dom_mut(&mut self) -> &mut ArenaDom {
        &mut self.dom
    }

    /// Computed CSS styles indexed by `NodeId.index()`.
    #[inline]
    pub fn style_tree(&self) -> &StyleTree {
        &self.style_tree
    }

    /// Laid-out box tree and O(1) `NodeId -> Rect` table.
    #[inline]
    pub fn layout_result(&self) -> &LayoutResult {
        &self.layout_result
    }

    /// Interactive tap hitboxes (`<a href>` and JS clickable elements).
    #[inline]
    pub fn hitboxes(&self) -> &[InteractiveHitbox] {
        &self.hitboxes
    }

    /// Total DOM nodes allocated in the flat arena.
    #[inline]
    pub fn dom_node_count(&self) -> usize {
        self.dom.node_count()
    }

    /// Returns `true` if this page currently owns an active Boa JS runtime context.
    #[inline]
    pub fn has_active_js(&self) -> bool {
        self.js_handle.is_some()
    }

    /// Explicitly drops this page's Boa [`JsPageHandle`] (destroying its JS heap and
    /// terminating the worker thread when no other live JS tabs remain) while preserving
    /// the laid-out DOM, styles, layout tree, [`DisplayList`], and interactive hitboxes.
    pub fn hibernate_js(&mut self) {
        if let Some(mut handle) = self.js_handle.take() {
            handle.shutdown();
        }
        self.metrics.estimated_memory_bytes = self.estimated_memory_bytes() as u64;
    }

    /// Reclaims mobile RAM by hibernating the Boa JS runtime and shrinking all DOM, style,
    /// layout, display-list, hitbox, stylesheet, and log buffers to tightly fit their data.
    pub fn trim_memory(&mut self) {
        self.hibernate_js();
        self.dom.shrink_to_fit();
        self.style_tree.shrink_to_fit();
        self.layout_result.shrink_to_fit();
        shrink_display_list(&mut self.display_list);

        self.hitboxes.shrink_to_fit();
        for hb in &mut self.hitboxes {
            if let Some(ref mut href) = hb.href {
                href.shrink_to_fit();
            }
        }
        self.external_sheets.shrink_to_fit();
        for sheet in &mut self.external_sheets {
            sheet.shrink_to_fit();
        }
        self.console_logs.shrink_to_fit();
        for msg in &mut self.console_logs {
            msg.text.shrink_to_fit();
        }
        self.js_errors.shrink_to_fit();
        for err in &mut self.js_errors {
            err.shrink_to_fit();
        }
        self.local_storage.shrink_to_fit();
        self.url.shrink_to_fit();
        self.base_url.shrink_to_fit();
        self.title.shrink_to_fit();

        self.metrics.estimated_memory_bytes = self.estimated_memory_bytes() as u64;
    }

    /// Estimated RAM footprint of this page in bytes, accurately including DOM, styles,
    /// layout tree, display list (plus command string payloads), hitboxes, metadata, and
    /// active Boa JS context (when not hibernated).
    pub fn estimated_memory_bytes(&self) -> usize {
        let dom_bytes = self.dom.estimated_memory_bytes();
        let style_bytes = self.style_tree.estimated_memory_bytes()
            + self.external_sheets.capacity() * std::mem::size_of::<Stylesheet>()
            + self
                .external_sheets
                .iter()
                .map(Stylesheet::estimated_memory_bytes)
                .sum::<usize>();
        let layout_bytes = self.layout_result.estimated_memory_bytes();
        let dl_bytes = estimate_display_list_bytes(&self.display_list);
        let hitbox_bytes = self.hitboxes.capacity() * std::mem::size_of::<InteractiveHitbox>()
            + self
                .hitboxes
                .iter()
                .map(|hb| hb.href.as_ref().map_or(0, String::capacity))
                .sum::<usize>();
        let meta_bytes = std::mem::size_of::<Self>()
            + self.url.capacity()
            + self.base_url.capacity()
            + self.title.capacity()
            + self.console_logs.capacity() * std::mem::size_of::<ConsoleMessage>()
            + self
                .console_logs
                .iter()
                .map(|m| m.text.capacity())
                .sum::<usize>()
            + self.js_errors.capacity() * std::mem::size_of::<String>()
            + self.js_errors.iter().map(String::capacity).sum::<usize>()
            + self.local_storage.capacity()
                * (std::mem::size_of::<String>() * 2 + 8)
            + self
                .local_storage
                .iter()
                .map(|(k, v)| k.capacity() + v.capacity())
                .sum::<usize>();
        let js_bytes = self
            .js_handle
            .as_ref()
            .map_or(0, JsPageHandle::estimated_memory_bytes);

        dom_bytes + style_bytes + layout_bytes + dl_bytes + hitbox_bytes + meta_bytes + js_bytes
    }

    /// Returns resolved URLs for all `<link rel="stylesheet">` tags.
    pub fn stylesheet_urls(&self) -> Vec<String> {
        self.dom
            .extract_stylesheets()
            .external_links
            .into_iter()
            .map(|href| resolve_url(&self.base_url, &href))
            .collect()
    }

    /// Returns resolved URLs for all external `<script src="...">` tags.
    pub fn script_urls(&self) -> Vec<String> {
        self.dom
            .extract_scripts()
            .into_iter()
            .filter_map(|s| match s {
                ExtractedScript::External { src, .. } => Some(resolve_url(&self.base_url, &src)),
                ExtractedScript::Inline(_) => None,
            })
            .collect()
    }

    /// Returns resolved URLs for all `<img src="...">` tags.
    pub fn image_urls(&self) -> Vec<String> {
        self.dom
            .extract_images()
            .into_iter()
            .filter(|img| !img.src.is_empty())
            .map(|img| resolve_url(&self.base_url, &img.src))
            .collect()
    }

    /// Re-runs CSS cascade (re-evaluating `@media`), Taffy layout, and DisplayList paint
    /// for a new mobile viewport size (e.g. screen rotation or resize).
    pub fn resize(&mut self, viewport: Viewport) {
        self.viewport = viewport;
        if let Some(ref js) = self.js_handle {
            js.set_viewport(viewport);
        }
        self.recompute_style_layout_paint();
    }

    /// Updates dark-mode media preference and re-runs style + layout + paint.
    pub fn set_dark_mode(&mut self, dark_mode: bool) {
        if self.dark_mode != dark_mode {
            self.dark_mode = dark_mode;
            self.recompute_style_layout_paint();
        }
    }

    /// Re-runs incremental style cascade, Taffy layout, and DisplayList paint.
    pub fn relayout(&mut self) {
        self.recompute_style_layout_paint();
    }

    /// Evaluates an ad-hoc JavaScript snippet in the page's live sandboxed JS context,
    /// triggering incremental style+layout+paint if the DOM was modified.
    pub fn eval_js(&mut self, script: &str) -> KestrelResult<String> {
        if !self.enable_js {
            return Err(KestrelError::JsExecution("JavaScript is disabled".into()));
        }
        self.ensure_js_handle();
        let report = self
            .js_handle
            .as_ref()
            .unwrap()
            .eval_scripts(&mut self.dom, vec![script.to_owned()]);
        self.metrics.js_ms += report.elapsed_ms;
        self.console_logs.extend(report.console_logs);
        self.local_storage = report.local_storage;
        if !report.errors.is_empty() {
            let err = report.errors[0].clone();
            self.js_errors.extend(report.errors);
            if report.dom_mutated {
                self.recompute_style_layout_paint();
            }
            return Err(KestrelError::JsExecution(err));
        }
        if report.dom_mutated {
            self.recompute_style_layout_paint();
        }
        Ok(report.last_value)
    }

    /// Handles a tap at viewport-space `(x, y)` with vertical scroll offset `scroll_y`.
    ///
    /// - If the hit target has a JS `"click"` listener (or inline `onclick`), dispatches the
    ///   event in Boa and incrementally re-runs style + layout + paint if the DOM changed!
    /// - If the hit target is an `<a href>` (and JS did not call `event.preventDefault()`),
    ///   returns [`TapOutcome::Navigate`] with the resolved destination URL.
    pub fn handle_tap(&mut self, x: f32, y: f32, scroll_y: f32) -> TapOutcome {
        let content_x = x;
        let content_y = y + scroll_y;

        // Scan in reverse so innermost / topmost interactive elements win.
        let hit = self
            .hitboxes
            .iter()
            .rev()
            .find(|hb| hb.rect.contains(content_x, content_y))
            .cloned();

        let Some(hit) = hit else {
            return TapOutcome::None;
        };

        let mut js_handled = false;
        let mut relayout = false;
        let mut default_prevented = false;

        if hit.has_js_click && self.enable_js {
            self.ensure_js_handle();
            let report = self
                .js_handle
                .as_ref()
                .unwrap()
                .dispatch_click(&mut self.dom, hit.node_id);
            self.metrics.js_ms += report.elapsed_ms;
            self.console_logs.extend(report.console_logs);
            self.js_errors.extend(report.errors);
            self.local_storage = report.local_storage;
            js_handled = report.handled;
            default_prevented = report.default_prevented;
            if report.dom_mutated {
                self.recompute_style_layout_paint();
                relayout = true;
            }
        }

        if let Some(media) = hit.media {
            if !default_prevented {
                return TapOutcome::PlayMedia {
                    node_id: hit.node_id,
                    src: media.src,
                    poster: media.poster,
                    title: media.title,
                };
            }
        }

        if let Some(input) = hit.input {
            if !default_prevented {
                return TapOutcome::FocusInput {
                    node_id: hit.node_id,
                    name: input.name,
                    value: input.value,
                    placeholder: input.placeholder,
                    form_action: input.form_action,
                    form_method: input.form_method,
                };
            }
        }

        if let Some(href) = hit.href {
            if !default_prevented {
                return TapOutcome::Navigate {
                    href,
                    js_handled,
                    relayout,
                };
            }
        }

        if js_handled {
            TapOutcome::JsHandled {
                node_id: hit.node_id,
                relayout,
            }
        } else {
            TapOutcome::None
        }
    }

    /// Builds a GET submission URL for an interactive form input (`action?name=encoded_value`).
    pub fn build_form_submit_url(form_action: &str, input_name: &str, value: &str) -> String {
        let name = if input_name.trim().is_empty() {
            "q"
        } else {
            input_name.trim()
        };
        if let Ok(mut parsed) = url::Url::parse(form_action) {
            let existing: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| k.as_ref() != name)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            {
                let mut pairs = parsed.query_pairs_mut();
                pairs.clear();
                for (k, v) in existing {
                    pairs.append_pair(&k, &v);
                }
                pairs.append_pair(name, value);
            }
            return parsed.to_string();
        }
        let encoded: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(name, value)
            .finish();
        if form_action.contains('?') {
            format!("{form_action}&{encoded}")
        } else {
            format!("{form_action}?{encoded}")
        }
    }

    fn ensure_js_handle(&mut self) {
        if self.js_handle.is_none() {
            self.js_handle = Some(JsPageHandle::create(
                &self.url,
                self.viewport,
                self.js_config.clone(),
            ));
        }
    }

    fn recompute_style_layout_paint(&mut self) {
        self.title = self.dom.extract_title();
        self.base_url = self.dom.effective_base_url(&self.url);

        // 1. Style cascade (external stylesheets + inline <style> blocks).
        let style_start = Instant::now();
        let extracted = self.dom.extract_stylesheets();
        let mut all_sheets = Vec::with_capacity(
            self.external_sheets.len() + extracted.inline_blocks.len(),
        );
        all_sheets.extend(self.external_sheets.iter().cloned());
        for block in &extracted.inline_blocks {
            all_sheets.push(parse_stylesheet(block));
        }
        let media = MediaContext::new(self.viewport, self.dark_mode);
        self.style_tree = StyleEngine::compute_styles(&self.dom, &all_sheets, media);
        let style_ms = style_start.elapsed().as_secs_f64() * 1000.0;

        // 2. Taffy Block / Flexbox / CSS Grid layout.
        let layout_start = Instant::now();
        let layout_engine = LayoutEngine::with_text_measurer(Arc::clone(&self.measurer));
        self.layout_result =
            layout_engine.compute_layout(&self.dom, &self.style_tree, self.viewport);
        let layout_ms = layout_start.elapsed().as_secs_f64() * 1000.0;

        // 3. DisplayList & Hitbox emission.
        let paint_start = Instant::now();
        let paint_out = build_display_list(
            &self.dom,
            &self.style_tree,
            &self.layout_result,
            self.viewport,
            &self.base_url,
            self.measurer.as_ref(),
        );
        let paint_ms = paint_start.elapsed().as_secs_f64() * 1000.0;

        self.display_list = paint_out.display_list;
        self.hitboxes = paint_out.hitboxes;
        self.content_height = self.display_list.content_height;

        self.metrics.style_ms = style_ms;
        self.metrics.layout_ms = layout_ms;
        self.metrics.paint_ms = paint_ms;
        self.metrics.dom_nodes = self.dom.node_count() as u32;
        self.metrics.estimated_memory_bytes = self.estimated_memory_bytes() as u64;

        tracing::debug!(
            url = %self.url,
            dom_nodes = self.metrics.dom_nodes,
            style_ms = self.metrics.style_ms,
            layout_ms = self.metrics.layout_ms,
            paint_ms = self.metrics.paint_ms,
            mem_kb = self.metrics.estimated_memory_bytes / 1024,
            "kestrel-engine pipeline complete"
        );
    }
}

fn estimate_display_list_bytes(dl: &DisplayList) -> usize {
    let mut total = dl.commands.capacity() * std::mem::size_of::<DisplayCommand>();
    for cmd in &dl.commands {
        match cmd {
            DisplayCommand::DrawText { text, .. } => {
                total += text.capacity();
            }
            DisplayCommand::DrawImage { image_key, alt, .. } => {
                total += image_key.capacity() + alt.capacity();
            }
            DisplayCommand::LinkHitbox { href, title, .. } => {
                total += href.capacity() + title.as_ref().map_or(0, String::capacity);
            }
            DisplayCommand::FillRect { .. }
            | DisplayCommand::StrokeRect { .. }
            | DisplayCommand::BorderRadius { .. }
            | DisplayCommand::PushClip { .. }
            | DisplayCommand::PopClip => {}
        }
    }
    total
}

fn shrink_display_list(dl: &mut DisplayList) {
    dl.commands.shrink_to_fit();
    for cmd in &mut dl.commands {
        match cmd {
            DisplayCommand::DrawText { text, .. } => {
                text.shrink_to_fit();
            }
            DisplayCommand::DrawImage { image_key, alt, .. } => {
                image_key.shrink_to_fit();
                alt.shrink_to_fit();
            }
            DisplayCommand::LinkHitbox { href, title, .. } => {
                href.shrink_to_fit();
                if let Some(ref mut t) = title {
                    t.shrink_to_fit();
                }
            }
            DisplayCommand::FillRect { .. }
            | DisplayCommand::StrokeRect { .. }
            | DisplayCommand::BorderRadius { .. }
            | DisplayCommand::PushClip { .. }
            | DisplayCommand::PopClip => {}
        }
    }
}
