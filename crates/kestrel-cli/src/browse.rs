//! Headless mobile browser runner (`kestrel-cli browse`).
//!
//! Orchestrates `KestrelNetClient` (with `AdBlockEngine`), `BrowserEngine` (wired with
//! `FontTextMeasurer`), and `KestrelRenderer` to load either a URL or a live Kestrel Search
//! query, render a HiDPI mobile PNG screenshot, and report full per-stage telemetry.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use kestrel_engine::{ArenaDom, BrowserEngine, EngineConfig, EnginePage, ExtractedScript};
use kestrel_net::{KestrelNetClient, NetClientConfig};
use kestrel_render::{save_frame_png, ImageCache, KestrelRenderer};
use kestrel_types::{
    classify_omnibox_input, ImageStore, KestrelError, NavAction, PageMetrics, RenderedFrame,
    ResourceType, SearchResponse, Viewport,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::telemetry::{
    analyze_frame_visuals, FrameVisualStats, ProcessMemory, SharedRendererMeasurer,
};

/// Options for [`run_browse`].
#[derive(Debug, Clone)]
pub struct BrowseOptions {
    pub input: String,
    pub out_png: PathBuf,
    pub width: u32,
    pub height: u32,
    pub dpr: f32,
    pub search_url: String,
    pub adblock: bool,
    pub dark_mode: bool,
    pub scroll_y: f32,
}

/// Result and telemetry emitted by [`run_browse`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowseReport {
    pub input: String,
    pub classified_as: String,
    pub final_url: String,
    pub title: String,
    pub status_code: u16,
    pub metrics: PageMetrics,
    pub stylesheets_loaded: usize,
    pub images_loaded: usize,
    pub external_scripts_loaded: usize,
    pub blocked_urls: Vec<(String, String)>,
    pub visual: FrameVisualStats,
    pub process_memory: ProcessMemory,
    pub out_png: String,
}

/// Loaded page + decoded images + network fetch metadata ready for rendering or tap testing.
pub struct LoadedPageContext {
    pub page: EnginePage,
    pub images: ImageStore,
    pub status_code: u16,
    pub stylesheets_loaded: usize,
    pub images_loaded: usize,
    pub external_scripts_loaded: usize,
    pub blocked_urls: Vec<(String, String)>,
}

/// Fetches a live HTTP(S) page along with its stylesheets, images, and external scripts
/// (enforcing `AdBlockEngine` across all subresources), builds an [`EnginePage`] with Boa JS,
/// and decodes fetched images into an [`ImageStore`].
pub async fn load_url_into_engine(
    net: &KestrelNetClient,
    engine: &BrowserEngine,
    url: &str,
    viewport: Viewport,
) -> Result<LoadedPageContext> {
    if url.eq_ignore_ascii_case("kestrel://home") || url.eq_ignore_ascii_case("about:blank") {
        let page = engine.load_start_page(viewport);
        return Ok(LoadedPageContext {
            page,
            images: ImageStore::new(),
            status_code: 200,
            stylesheets_loaded: 0,
            images_loaded: 0,
            external_scripts_loaded: 0,
            blocked_urls: Vec::new(),
        });
    }

    if let Some(local_path) = url.strip_prefix("file://") {
        let html = std::fs::read_to_string(local_path)
            .with_context(|| format!("failed to read local HTML file `{local_path}`"))?;
        let page = engine.load_html(url, &html, &[], &[], viewport);
        return Ok(LoadedPageContext {
            page,
            images: ImageStore::new(),
            status_code: 200,
            stylesheets_loaded: 0,
            images_loaded: 0,
            external_scripts_loaded: 0,
            blocked_urls: Vec::new(),
        });
    }

    let bundle = net
        .fetch_page_with_subresources(url)
        .await
        .with_context(|| format!("failed to fetch `{url}`"))?;

    let final_url = bundle.document.final_url.clone();
    let status_code = bundle.document.status;
    let mut blocked_urls = bundle.blocked_urls;
    let raw_html = String::from_utf8_lossy(&bundle.document.body).into_owned();
    let hydrated = kestrel_engine::hydrate_html_if_needed(&final_url, &raw_html);
    let (html, skip_ext_scripts, skip_ext_css) = match hydrated {
        Some(h) => (h.html, h.skip_external_scripts, h.skip_external_stylesheets),
        None => (raw_html, false, false),
    };

    // Parse Arena DOM once so we can also discover & shield-check external `<script src="...">`.
    let parse_start = Instant::now();
    let dom = ArenaDom::parse_html(&html);
    let parse_ms = parse_start.elapsed().as_secs_f64() * 1000.0;

    let base_url = dom.effective_base_url(&final_url);
    let mut external_script_bodies: Vec<String> = Vec::new();
    let mut external_scripts_loaded = 0usize;

    let script_start = Instant::now();
    if !skip_ext_scripts {
        for script in dom.extract_scripts() {
            if let ExtractedScript::External { src, .. } = script {
                let resolved = kestrel_engine::resolve_url(&base_url, &src);
                if resolved.starts_with("http://") || resolved.starts_with("https://") {
                    match net
                        .fetch_resource(&resolved, Some(&final_url), ResourceType::Script)
                        .await
                    {
                        Ok(resp) => {
                            external_scripts_loaded += 1;
                            external_script_bodies
                                .push(String::from_utf8_lossy(&resp.body).into_owned());
                        }
                        Err(KestrelError::BlockedByShield { url: b_url, rule }) => {
                            blocked_urls.push((b_url, rule));
                            external_script_bodies.push(String::new());
                        }
                        Err(_) => {
                            external_script_bodies.push(String::new());
                        }
                    }
                }
            }
        }
    }
    let script_fetch_ms = script_start.elapsed().as_secs_f64() * 1000.0;

    let css_owned: Vec<String> = if skip_ext_css {
        Vec::new()
    } else {
        bundle
            .stylesheets
            .iter()
            .map(|s| String::from_utf8_lossy(&s.response.body).into_owned())
            .collect()
    };
    let css_refs: Vec<&str> = css_owned.iter().map(String::as_str).collect();
    let script_refs: Vec<&str> = external_script_bodies.iter().map(String::as_str).collect();

    let mut page = engine.load_dom(&final_url, dom, &css_refs, &script_refs, viewport);

    // Decode fetched images into an ImageStore keyed by resolved URL.
    let mut images = ImageStore::new();
    let mut images_loaded = 0usize;
    let max_img_width = Some(viewport.physical_width().max(320));
    for sub in &bundle.images {
        if let Ok(decoded) = ImageCache::decode_bytes(&sub.response.body, max_img_width) {
            images.insert(sub.url.clone(), decoded);
            images_loaded += 1;
        }
    }
    let mut inline_decoded = 0usize;
    let mut extra_img_urls: Vec<String> = Vec::new();
    let mut extra_seen = std::collections::HashSet::new();
    for img_entry in page.dom().extract_images() {
        let trimmed = img_entry.src.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("data:image/") || trimmed.starts_with("DATA:image/") {
            if inline_decoded < 8 {
                if let Some(decoded) = ImageCache::decode_data_url(trimmed, max_img_width) {
                    let key = kestrel_engine::resolve_url(&page.base_url, trimmed);
                    images.insert(key, decoded);
                    images_loaded += 1;
                    inline_decoded += 1;
                }
            }
            continue;
        }
        let resolved = kestrel_engine::resolve_url(&page.base_url, trimmed);
        if (resolved.starts_with("https://") || resolved.starts_with("http://"))
            && !images.contains_key(&resolved)
            && extra_seen.insert(resolved.clone())
        {
            extra_img_urls.push(resolved);
            if extra_img_urls.len() >= 16 {
                break;
            }
        }
    }

    let extra_img_start = Instant::now();
    if !extra_img_urls.is_empty() {
        let mut join_set = tokio::task::JoinSet::new();
        for img_url in extra_img_urls {
            let net_c = net.clone();
            let page_u = final_url.clone();
            join_set.spawn(async move {
                let res = net_c
                    .fetch_resource(&img_url, Some(&page_u), ResourceType::Image)
                    .await;
                (img_url, res)
            });
        }
        while let Some(joined) = join_set.join_next().await {
            if let Ok((img_url, res)) = joined {
                match res {
                    Ok(resp) if !resp.body.is_empty() => {
                        if let Ok(decoded) = ImageCache::decode_bytes(&resp.body, max_img_width) {
                            images.insert(img_url, decoded);
                            images_loaded += 1;
                        }
                    }
                    Err(KestrelError::BlockedByShield { url: b_url, rule }) => {
                        blocked_urls.push((b_url, rule));
                    }
                    _ => {}
                }
            }
        }
    }
    let extra_img_ms = extra_img_start.elapsed().as_secs_f64() * 1000.0;

    page.metrics.fetch_ms = bundle.total_fetch_ms + script_fetch_ms + extra_img_ms;
    page.metrics.parse_ms = parse_ms;
    page.metrics.blocked_requests = blocked_urls.len() as u32;

    Ok(LoadedPageContext {
        page,
        images,
        status_code,
        stylesheets_loaded: if skip_ext_css { 0 } else { bundle.stylesheets.len() },
        images_loaded,
        external_scripts_loaded,
        blocked_urls,
    })
}

/// Queries a live Kestrel Search API (`kestrel-searchd`) over HTTP via [`KestrelNetClient`].
pub async fn query_kestrel_search_api(
    net: &KestrelNetClient,
    search_base_url: &str,
    query: &str,
) -> Result<(SearchResponse, f64)> {
    let base = search_base_url.trim_end_matches('/');
    let mut endpoint = Url::parse(&format!("{base}/api/v1/search"))
        .with_context(|| format!("invalid search endpoint `{search_base_url}`"))?;
    endpoint.query_pairs_mut().append_pair("q", query);

    let resp = net
        .fetch_resource(endpoint.as_str(), None, ResourceType::Xhr)
        .await
        .with_context(|| format!("failed to query Kestrel Search at `{endpoint}`"))?;
    if resp.status >= 400 {
        return Err(anyhow!(
            "Kestrel Search returned HTTP {} for query `{query}`",
            resp.status
        ));
    }
    let parsed: SearchResponse = serde_json::from_slice(&resp.body)
        .with_context(|| "failed to decode SearchResponse JSON from kestrel-searchd")?;
    Ok((parsed, resp.fetch_ms))
}

/// Renders an [`EnginePage`] into a [`RenderedFrame`] and writes it to `out_png`.
pub fn render_page_to_png(
    renderer: &mut KestrelRenderer,
    page: &EnginePage,
    images: &ImageStore,
    scroll_y: f32,
    out_png: &Path,
) -> Result<RenderedFrame> {
    if let Some(parent) = out_png.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut frame =
        renderer.rasterize_frame(&page.display_list, images, page.viewport, scroll_y, 1.0)?;
    let raster_ms = frame.metrics.paint_ms;
    frame.title = page.title.clone();
    frame.final_url = page.url.clone();
    frame.metrics = page.metrics;
    frame.metrics.paint_ms += raster_ms;
    frame.metrics.estimated_memory_bytes = frame
        .metrics
        .estimated_memory_bytes
        .saturating_add(renderer.estimated_memory_bytes() as u64);

    save_frame_png(&frame, out_png)
        .with_context(|| format!("failed to save PNG screenshot `{}`", out_png.display()))?;
    Ok(frame)
}

/// Executes the `kestrel-cli browse` command end-to-end.
pub async fn run_browse(opts: &BrowseOptions) -> Result<BrowseReport> {
    let viewport = Viewport::new(opts.width, opts.height, opts.dpr);
    let net = KestrelNetClient::new(
        NetClientConfig::default()
            .with_adblock_enabled(opts.adblock)
            .with_ssrf_protection(false),
    )?;
    let renderer = Arc::new(Mutex::new(KestrelRenderer::new()));
    let engine = BrowserEngine::with_text_measurer(
        EngineConfig {
            enable_js: true,
            dark_mode: opts.dark_mode,
            ..EngineConfig::default()
        },
        Arc::new(SharedRendererMeasurer::new(Arc::clone(&renderer))),
    );

    let action = classify_omnibox_input(&opts.input);
    let (classified_as, mut ctx) = match action {
        NavAction::LoadUrl(url) => (
            "url".to_string(),
            load_url_into_engine(&net, &engine, &url, viewport).await?,
        ),
        NavAction::SearchQuery(query) => {
            if query.is_empty() {
                (
                    "start_page".to_string(),
                    load_url_into_engine(&net, &engine, "kestrel://home", viewport).await?,
                )
            } else {
                let (search_resp, fetch_ms) =
                    query_kestrel_search_api(&net, &opts.search_url, &query).await?;
                let mut page = engine.load_serp(&search_resp, viewport);
                page.metrics.fetch_ms = fetch_ms;
                (
                    "search".to_string(),
                    LoadedPageContext {
                        page,
                        images: ImageStore::new(),
                        status_code: 200,
                        stylesheets_loaded: 0,
                        images_loaded: 0,
                        external_scripts_loaded: 0,
                        blocked_urls: Vec::new(),
                    },
                )
            }
        }
    };

    let frame = {
        let mut guard = renderer.lock();
        render_page_to_png(
            &mut guard,
            &ctx.page,
            &ctx.images,
            opts.scroll_y,
            &opts.out_png,
        )?
    };
    ctx.page.metrics = frame.metrics;
    let visual = analyze_frame_visuals(&frame);
    let process_memory = ProcessMemory::current();

    Ok(BrowseReport {
        input: opts.input.clone(),
        classified_as,
        final_url: frame.final_url,
        title: frame.title,
        status_code: ctx.status_code,
        metrics: frame.metrics,
        stylesheets_loaded: ctx.stylesheets_loaded,
        images_loaded: ctx.images_loaded,
        external_scripts_loaded: ctx.external_scripts_loaded,
        blocked_urls: ctx.blocked_urls,
        visual,
        process_memory,
        out_png: opts.out_png.display().to_string(),
    })
}

/// Prints a crisp human-readable telemetry table for [`BrowseReport`].
pub fn print_browse_report(report: &BrowseReport) {
    println!("┌──────────────────────────────────────────────────────────────────┐");
    println!("│ KESTREL HEADLESS BROWSER — TELEMETRY REPORT                     │");
    println!("├──────────────────────────┬───────────────────────────────────────┤");
    println!("│ Input                    │ {:<37} │", truncate(&report.input, 37));
    println!("│ Action / HTTP Status     │ {:<10} (HTTP {:<3})                  │", report.classified_as, report.status_code);
    println!("│ Final URL                │ {:<37} │", truncate(&report.final_url, 37));
    println!("│ Page Title               │ {:<37} │", truncate(&report.title, 37));
    println!("│ Output Screenshot        │ {:<37} │", truncate(&report.out_png, 37));
    println!("├──────────────────────────┼───────────────────────────────────────┤");
    println!("│ Fetch Time               │ {:>8.2} ms                           │", report.metrics.fetch_ms);
    println!("│ HTML5 Arena Parse        │ {:>8.2} ms                           │", report.metrics.parse_ms);
    println!("│ CSS Cascade              │ {:>8.2} ms                           │", report.metrics.style_ms);
    println!("│ Taffy Layout             │ {:>8.2} ms                           │", report.metrics.layout_ms);
    println!("│ Boa JS Execution         │ {:>8.2} ms                           │", report.metrics.js_ms);
    println!("│ DisplayList + Raster     │ {:>8.2} ms                           │", report.metrics.paint_ms);
    println!("│ Total Pipeline           │ {:>8.2} ms                           │", report.metrics.total_ms());
    println!("├──────────────────────────┼───────────────────────────────────────┤");
    println!("│ AdBlock Trackers Blocked │ {:>8} requests                     │", report.metrics.blocked_requests);
    println!("│ Subresources Loaded      │ {:>2} CSS, {:>2} IMG, {:>2} JS                │", report.stylesheets_loaded, report.images_loaded, report.external_scripts_loaded);
    println!("│ Arena DOM Nodes          │ {:>8} nodes                        │", report.metrics.dom_nodes);
    println!("│ Framebuffer Resolution   │ {:>4}x{:<4} px ({:.1}% ink)          │", report.visual.width, report.visual.height, report.visual.non_background_ratio * 100.0);
    println!("│ Engine + Render Est. RAM │ {:>8.2} MiB                          │", report.metrics.estimated_memory_mb());
    println!("│ Process VmRSS / VmHWM    │ {:>6.2} / {:>6.2} MiB                 │", report.process_memory.vm_rss_mb(), report.process_memory.vm_hwm_mb());
    println!("└──────────────────────────┴───────────────────────────────────────┘");
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
