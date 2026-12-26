//! Viewport-culled high-speed 2D rasterizer (`KestrelRenderer`) powered by `tiny-skia`.
//!
//! Implements [`kestrel_types::FrameRasterizer`] plus high-level frame rendering
//! with DPR scaling, pinch-to-zoom, strict viewport culling, nested `PushClip`/`PopClip`
//! clipping, anti-aliased cubic-Bezier rounded rectangles, cached multilingual glyph
//! blitting, aspect-preserving image scaling, and PNG export.

use std::io::Cursor;
use std::path::Path;
use std::time::Instant;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageFormat, RgbaImage};
use kestrel_types::{
    Color, DisplayCommand, DisplayList, FrameRasterizer, ImageData, ImageStore, KestrelError,
    KestrelResult, PageMetrics, Rect, RenderedFrame, Viewport,
};
use tiny_skia::{
    Color as SkiaColor, FillRule, Mask, Paint, Path as SkiaPath, PathBuilder, Pixmap, PixmapMut,
    Rect as SkiaRect, Stroke, Transform,
};

use crate::font::{
    CachedGlyph, FontEngine, FontStyle, DEFAULT_GLYPH_CACHE_CAPACITY, MOBILE_GLYPH_CACHE_CAPACITY,
};
use crate::image_cache::{
    unpremultiply_rgba_in_place, ImageCache, DEFAULT_IMAGE_CACHE_MAX_BYTES,
    MOBILE_IMAGE_CACHE_MAX_BYTES,
};

/// Cubic Bezier constant for a quarter-circle arc: `4 * (sqrt(2) - 1) / 3`.
const KAPPA: f32 = 0.552_284_8;

/// Safety cap on physical framebuffer dimensions (prevents OOM on bogus viewports).
const MAX_FRAMEBUFFER_DIM: u32 = 8_192;
const MAX_FRAMEBUFFER_PIXELS: u64 = 33_554_432; // 128 MiB RGBA max

/// Low-RAM mobile software rasterizer DPR cap (`1.5x`).
/// Cuts software framebuffer RAM by 4x on 3x phones and >7x on 4x phones.
pub const MOBILE_MAX_SOFTWARE_DPR: f32 = 1.5;

/// Scaling filter used when blitting `DisplayCommand::DrawImage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageFilterMode {
    Nearest,
    #[default]
    Bilinear,
}

/// Configuration for [`KestrelRenderer`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RendererConfig {
    /// Viewport culling overscan margin in CSS pixels (commands outside
    /// `[scroll_y - overscan, scroll_y + viewport.height / zoom + overscan]` are skipped).
    pub overscan: f32,
    /// Maximum number of rasterized glyphs kept in the LRU glyph bitmap cache.
    pub glyph_cache_capacity: usize,
    /// Maximum decoded RGBA bytes retained inside the renderer's internal [`ImageCache`].
    pub image_cache_max_bytes: usize,
    /// Resampling filter used for scaled `DrawImage` blits.
    pub image_filter: ImageFilterMode,
    /// Maximum effective DPR used by the software rasterizer (`4.0` = uncapped default;
    /// `1.5` in [`Self::mobile_low_ram`] to slash framebuffer RAM on 3x/4x phones).
    pub max_software_dpr: f32,
    /// When `true`, initializes [`FontEngine`] strictly lazily (`FontEngine::new_lazy`) so
    /// 0 bytes of font files are loaded until the first text measurement or draw call.
    pub lazy_fonts: bool,
}

impl RendererConfig {
    /// Mobile low-RAM preset: 8 MiB image cache, 1024-entry glyph cache, `1.5x` max
    /// software rasterizer DPR, and strictly lazy font loading (0 bytes at idle!).
    pub fn mobile_low_ram() -> Self {
        Self {
            overscan: 32.0,
            glyph_cache_capacity: MOBILE_GLYPH_CACHE_CAPACITY,
            image_cache_max_bytes: MOBILE_IMAGE_CACHE_MAX_BYTES,
            image_filter: ImageFilterMode::Bilinear,
            max_software_dpr: MOBILE_MAX_SOFTWARE_DPR,
            lazy_fonts: true,
        }
    }
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self {
            overscan: 32.0,
            glyph_cache_capacity: DEFAULT_GLYPH_CACHE_CAPACITY,
            image_cache_max_bytes: DEFAULT_IMAGE_CACHE_MAX_BYTES,
            image_filter: ImageFilterMode::Bilinear,
            max_software_dpr: 4.0,
            lazy_fonts: false,
        }
    }
}

/// Per-frame culling, timing, and glyph cache telemetry produced by [`KestrelRenderer`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RenderStats {
    pub total_commands: usize,
    pub drawn_commands: usize,
    pub culled_commands: usize,
    pub clip_ops: usize,
    pub raster_ms: f64,
    pub glyph_cache_hits: u64,
    pub glyph_cache_misses: u64,
    pub physical_width: u32,
    pub physical_height: u32,
}

/// Axis-aligned physical-pixel clip rectangle (`[x0, x1) x [y0, y1)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IntClipRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl IntClipRect {
    const EMPTY: Self = Self {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };

    #[inline]
    fn full(w: u32, h: u32) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: w as i32,
            y1: h as i32,
        }
    }

    #[inline]
    fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    #[inline]
    fn intersect(self, other: Self) -> Self {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        if x0 >= x1 || y0 >= y1 {
            Self::EMPTY
        } else {
            Self { x0, y0, x1, y1 }
        }
    }

    #[inline]
    fn contains_float_bounds(self, left: f32, top: f32, right: f32, bottom: f32) -> bool {
        left >= self.x0 as f32
            && top >= self.y0 as f32
            && right <= self.x1 as f32
            && bottom <= self.y1 as f32
    }

    #[inline]
    fn intersects_float_bounds(self, left: f32, top: f32, right: f32, bottom: f32) -> bool {
        !self.is_empty()
            && left < self.x1 as f32
            && right > self.x0 as f32
            && top < self.y1 as f32
            && bottom > self.y0 as f32
    }
}

/// Pure-Rust mobile-optimized viewport-culled 2D renderer for Kestrel.
pub struct KestrelRenderer {
    config: RendererConfig,
    font_engine: FontEngine,
    image_cache: ImageCache,
    pixmap: Option<Pixmap>,
    clip_mask: Option<Mask>,
    clip_mask_rect: Option<IntClipRect>,
    last_stats: RenderStats,
}

impl KestrelRenderer {
    /// Creates a new `KestrelRenderer` with default configuration.
    pub fn new() -> Self {
        Self::with_config(RendererConfig::default())
    }

    /// Creates a new `KestrelRenderer` using the ultra-lean [`RendererConfig::mobile_low_ram`]
    /// preset (strictly lazy 0-byte fonts, 8 MiB image cache, 1024-entry glyph cache, `1.5x`
    /// max software DPR, no eager Pixmap or Mask).
    pub fn new_mobile_low_ram() -> Self {
        Self::with_config(RendererConfig::mobile_low_ram())
    }

    /// Creates a new `KestrelRenderer` with explicit [`RendererConfig`].
    pub fn with_config(config: RendererConfig) -> Self {
        let font_engine = if config.lazy_fonts {
            FontEngine::new_lazy(config.glyph_cache_capacity)
        } else {
            FontEngine::with_cache_capacity(config.glyph_cache_capacity)
        };
        Self {
            font_engine,
            image_cache: ImageCache::new(config.image_cache_max_bytes),
            config,
            pixmap: None,
            clip_mask: None,
            clip_mask_rect: None,
            last_stats: RenderStats::default(),
        }
    }

    /// Creates a `KestrelRenderer` backed strictly by the embedded pure-Rust fallback font
    /// (zero system fonts loaded). Useful for deterministic headless tests.
    pub fn with_fallback_font_only(config: RendererConfig) -> Self {
        Self {
            font_engine: FontEngine::new_fallback_only(config.glyph_cache_capacity),
            image_cache: ImageCache::new(config.image_cache_max_bytes),
            config,
            pixmap: None,
            clip_mask: None,
            clip_mask_rect: None,
            last_stats: RenderStats::default(),
        }
    }

    /// Returns telemetry from the most recently rasterized frame.
    #[inline]
    pub fn last_frame_stats(&self) -> RenderStats {
        self.last_stats
    }

    #[inline]
    pub fn config(&self) -> RendererConfig {
        self.config
    }

    #[inline]
    pub fn set_overscan(&mut self, overscan: f32) {
        self.config.overscan = overscan.max(0.0);
    }

    #[inline]
    pub fn set_image_filter(&mut self, filter: ImageFilterMode) {
        self.config.image_filter = filter;
    }

    #[inline]
    pub fn set_max_software_dpr(&mut self, max_dpr: f32) {
        self.config.max_software_dpr = if max_dpr.is_finite() && max_dpr > 0.0 {
            max_dpr.clamp(0.5, 4.0)
        } else {
            4.0
        };
    }

    /// Computes the effective software DPR after applying `config.max_software_dpr`.
    #[inline]
    pub fn effective_dpr(&self, viewport_dpr: f32) -> f32 {
        let dpr_cap =
            if self.config.max_software_dpr.is_finite() && self.config.max_software_dpr > 0.0 {
                self.config.max_software_dpr.clamp(0.5, 4.0)
            } else {
                4.0
            };
        let raw_dpr = if viewport_dpr.is_finite() && viewport_dpr > 0.0 {
            viewport_dpr.clamp(0.5, 4.0)
        } else {
            1.0
        };
        raw_dpr.min(dpr_cap)
    }

    /// Computes the physical framebuffer `(width, height)` produced for `viewport`
    /// after applying `config.max_software_dpr`.
    #[inline]
    pub fn effective_physical_size(&self, viewport: Viewport) -> (u32, u32) {
        let eff_dpr = self.effective_dpr(viewport.dpr);
        let phys_w = ((viewport.width as f32) * eff_dpr).round().max(1.0) as u32;
        let phys_h = ((viewport.height as f32) * eff_dpr).round().max(1.0) as u32;
        (phys_w, phys_h)
    }

    #[inline]
    pub fn font_engine(&self) -> &FontEngine {
        &self.font_engine
    }

    #[inline]
    pub fn font_engine_mut(&mut self) -> &mut FontEngine {
        &mut self.font_engine
    }

    #[inline]
    pub fn image_cache(&self) -> &ImageCache {
        &self.image_cache
    }

    #[inline]
    pub fn image_cache_mut(&mut self) -> &mut ImageCache {
        &mut self.image_cache
    }

    /// Reports estimated resident RAM (framebuffer + clip mask + font/glyph cache + image cache).
    pub fn estimated_memory_bytes(&self) -> usize {
        let fb = self.pixmap.as_ref().map_or(0, |p| p.data().len());
        let mask = self.clip_mask.as_ref().map_or(0, |m| m.data().len());
        fb + mask + self.font_engine.estimated_memory_bytes() + self.image_cache.current_bytes()
    }

    /// Releases reusable framebuffer (`Pixmap`), clip `Mask`, `ImageCache`, glyph cache, and
    /// secondary/fallback fonts while keeping the primary regular font warm for fast resume.
    pub fn trim_memory(&mut self) {
        self.pixmap = None;
        self.clip_mask = None;
        self.clip_mask_rect = None;
        self.image_cache.clear();
        self.font_engine.trim_memory(true);
    }

    /// Aggressively releases ALL renderer caches (`Pixmap`, `Mask`, `ImageCache`, glyph cache,
    /// AND all disk-backed fonts including the primary face), dropping resident renderer RAM
    /// back to ~0 bytes. Subsequent renders transparently reload needed fonts on demand.
    pub fn trim_memory_aggressive(&mut self) {
        self.pixmap = None;
        self.clip_mask = None;
        self.clip_mask_rect = None;
        self.image_cache.clear();
        self.font_engine.release_all_disk_fonts();
    }

    /// Rasterizes a [`DisplayList`] into a full [`RenderedFrame`] with explicit `viewport`,
    /// vertical `scroll_y`, and pinch-to-zoom `zoom` factor.
    pub fn rasterize_frame(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        viewport: Viewport,
        scroll_y: f32,
        zoom: f32,
    ) -> KestrelResult<RenderedFrame> {
        self.rasterize_frame_scrolled(display_list, images, viewport, 0.0, scroll_y, zoom)
    }

    /// Rasterizes a [`DisplayList`] into a full [`RenderedFrame`] with 2D scroll offsets and zoom.
    pub fn rasterize_frame_scrolled(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        viewport: Viewport,
        scroll_x: f32,
        scroll_y: f32,
        zoom: f32,
    ) -> KestrelResult<RenderedFrame> {
        let rgba =
            self.rasterize_rgba_with_zoom(display_list, images, viewport, scroll_x, scroll_y, zoom)?;
        let stats = self.last_stats;
        let metrics = PageMetrics {
            paint_ms: stats.raster_ms,
            estimated_memory_bytes: self.estimated_memory_bytes() as u64,
            ..PageMetrics::default()
        };

        Ok(RenderedFrame {
            width: stats.physical_width,
            height: stats.physical_height,
            rgba,
            metrics,
            title: String::new(),
            final_url: String::new(),
        })
    }

    /// Zero-copy direct-buffer rasterization: renders directly into the caller-provided
    /// `out_rgba` slice (e.g. an Android JNI `ByteBuffer.allocateDirect` slice) as straight
    /// RGBA8888 pixels with **ZERO intermediate output `Vec<u8>` allocation** and **ZERO
    /// internal `Pixmap` allocation**.
    ///
    /// Respects `config.max_software_dpr` and returns the rendered `(physical_width, physical_height)`.
    /// The first `physical_width * physical_height * 4` bytes of `out_rgba` contain the frame.
    #[allow(clippy::too_many_arguments)]
    pub fn rasterize_into_slice(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        viewport: Viewport,
        scroll_x: f32,
        scroll_y: f32,
        zoom: f32,
        out_rgba: &mut [u8],
    ) -> KestrelResult<(u32, u32)> {
        let start = Instant::now();
        let eff_dpr = self.effective_dpr(viewport.dpr);
        let (phys_w, phys_h) = self.effective_physical_size(viewport);
        validate_framebuffer_dims(phys_w, phys_h)?;

        let needed = (phys_w as usize)
            .checked_mul(phys_h as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| KestrelError::Render("framebuffer byte length overflow".into()))?;
        if out_rgba.len() < needed {
            return Err(KestrelError::Render(format!(
                "output RGBA slice too small: got {} bytes, need {} bytes for {phys_w}x{phys_h}",
                out_rgba.len(),
                needed
            )));
        }

        let target_slice = &mut out_rgba[..needed];
        let mut pm = PixmapMut::from_bytes(target_slice, phys_w, phys_h).ok_or_else(|| {
            KestrelError::Render(format!(
                "failed to bind {phys_w}x{phys_h} PixmapMut to caller slice"
            ))
        })?;

        self.rasterize_into_pixmap_mut(
            &mut pm,
            display_list,
            images,
            viewport,
            eff_dpr,
            scroll_x,
            scroll_y,
            zoom,
            start,
        );

        // Convert premultiplied pixels to straight RGBA8888 in-place when background has alpha < 255.
        if display_list.background.a < 255 {
            unpremultiply_rgba_in_place(target_slice);
        }

        Ok((phys_w, phys_h))
    }

    /// Rasterizes a [`DisplayList`] into a straight RGBA8888 pixel buffer with explicit
    /// viewport, scroll offsets, and pinch-to-zoom scale factor.
    pub fn rasterize_rgba_with_zoom(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        viewport: Viewport,
        scroll_x: f32,
        scroll_y: f32,
        zoom: f32,
    ) -> KestrelResult<Vec<u8>> {
        let start = Instant::now();
        let eff_dpr = self.effective_dpr(viewport.dpr);
        let (phys_w, phys_h) = self.effective_physical_size(viewport);
        validate_framebuffer_dims(phys_w, phys_h)?;

        // Reuse existing Pixmap when framebuffer size is unchanged across scroll frames.
        let needs_alloc = match self.pixmap.as_ref() {
            Some(pm) => pm.width() != phys_w || pm.height() != phys_h,
            None => true,
        };
        if needs_alloc {
            let pm = Pixmap::new(phys_w, phys_h).ok_or_else(|| {
                KestrelError::Render(format!("failed to allocate {phys_w}x{phys_h} pixmap"))
            })?;
            self.pixmap = Some(pm);
            self.clip_mask = None;
            self.clip_mask_rect = None;
        }

        let mut pixmap = self.pixmap.take().expect("pixmap allocated above");
        {
            let mut pm = pixmap.as_mut();
            self.rasterize_into_pixmap_mut(
                &mut pm,
                display_list,
                images,
                viewport,
                eff_dpr,
                scroll_x,
                scroll_y,
                zoom,
                start,
            );
        }

        // Convert premultiplied Pixmap buffer to straight RGBA8888.
        // Fast path: when page background is opaque (a == 255), Porter-Duff SrcOver guarantees
        // every pixel remains a == 255, so premultiplied and straight RGBA8888 are identical!
        let mut rgba = pixmap.data().to_vec();
        self.pixmap = Some(pixmap);
        if display_list.background.a < 255 {
            unpremultiply_rgba_in_place(&mut rgba);
        }

        Ok(rgba)
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_into_pixmap_mut(
        &mut self,
        pm: &mut PixmapMut<'_>,
        display_list: &DisplayList,
        images: &ImageStore,
        viewport: Viewport,
        eff_dpr: f32,
        scroll_x: f32,
        scroll_y: f32,
        zoom: f32,
        start: Instant,
    ) {
        let phys_w = pm.width();
        let phys_h = pm.height();

        let eff_zoom = if zoom.is_finite() && zoom > 0.0 {
            zoom.clamp(0.25, 8.0)
        } else {
            1.0
        };
        let scale = eff_dpr * eff_zoom;
        let scroll_x = if scroll_x.is_finite() { scroll_x } else { 0.0 };
        let scroll_y = if scroll_y.is_finite() { scroll_y } else { 0.0 };

        // Clear framebuffer with page background color using fast memset / row-memcpy.
        let bg = display_list.background;
        fill_pixmap_fast(pm, bg);

        // Compute strict viewport culling bounds in CSS document coordinates.
        let overscan = self.config.overscan.max(0.0);
        let vis_x0 = scroll_x - overscan;
        let vis_y0 = scroll_y - overscan;
        let vis_x1 = scroll_x + (viewport.width as f32 / eff_zoom) + overscan;
        let vis_y1 = scroll_y + (viewport.height as f32 / eff_zoom) + overscan;

        let full_clip = IntClipRect::full(phys_w, phys_h);
        let mut clip_stack: Vec<IntClipRect> = Vec::with_capacity(8);
        clip_stack.push(full_clip);

        let glyph_hits_before = self.font_engine.cache_stats().hits;
        let glyph_misses_before = self.font_engine.cache_stats().misses;

        let mut drawn_commands: usize = 0;
        let mut culled_commands: usize = 0;
        let mut clip_ops: usize = 0;

        for cmd in &display_list.commands {
            match cmd {
                DisplayCommand::LinkHitbox { .. } => {
                    // Non-painting hit-test region.
                }

                DisplayCommand::PushClip { rect } => {
                    clip_ops += 1;
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    let pushed = IntClipRect {
                        x0: phys.x.floor() as i32,
                        y0: phys.y.floor() as i32,
                        x1: phys.right().ceil() as i32,
                        y1: phys.bottom().ceil() as i32,
                    };
                    let cur = *clip_stack.last().unwrap_or(&full_clip);
                    clip_stack.push(cur.intersect(pushed));
                }

                DisplayCommand::PopClip => {
                    clip_ops += 1;
                    if clip_stack.len() > 1 {
                        clip_stack.pop();
                    }
                }

                DisplayCommand::FillRect { rect, color } => {
                    if rect.width <= 0.0
                        || rect.height <= 0.0
                        || rect.y >= vis_y1
                        || rect.y + rect.height <= vis_y0
                        || rect.x >= vis_x1
                        || rect.x + rect.width <= vis_x0
                        || color.a == 0
                    {
                        culled_commands += 1;
                        continue;
                    }
                    let active_clip = *clip_stack.last().unwrap_or(&full_clip);
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    if !active_clip.intersects_float_bounds(
                        phys.x,
                        phys.y,
                        phys.right(),
                        phys.bottom(),
                    ) {
                        culled_commands += 1;
                        continue;
                    }
                    draw_fill_rect(pm, phys, *color, active_clip);
                    drawn_commands += 1;
                }

                DisplayCommand::StrokeRect { rect, color, width } => {
                    let expand = (*width * 0.5).max(0.0);
                    if *width <= 0.0
                        || color.a == 0
                        || rect.width + expand * 2.0 <= 0.0
                        || rect.height + expand * 2.0 <= 0.0
                        || rect.y - expand >= vis_y1
                        || rect.y + rect.height + expand <= vis_y0
                        || rect.x - expand >= vis_x1
                        || rect.x + rect.width + expand <= vis_x0
                    {
                        culled_commands += 1;
                        continue;
                    }
                    let active_clip = *clip_stack.last().unwrap_or(&full_clip);
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    let sw = (*width * scale).max(1.0);
                    if !active_clip.intersects_float_bounds(
                        phys.x - sw,
                        phys.y - sw,
                        phys.right() + sw,
                        phys.bottom() + sw,
                    ) {
                        culled_commands += 1;
                        continue;
                    }
                    draw_stroke_rect(pm, phys, *color, sw, active_clip);
                    drawn_commands += 1;
                }

                DisplayCommand::BorderRadius {
                    rect,
                    radii,
                    fill,
                    stroke,
                } => {
                    let stroke_w = stroke.map_or(0.0, |(_, w)| w.max(0.0));
                    let expand = stroke_w * 0.5;
                    let has_fill = fill.is_some_and(|c| c.a != 0);
                    let has_stroke = stroke.is_some_and(|(c, w)| c.a != 0 && w > 0.0);

                    if (!has_fill && !has_stroke)
                        || rect.width + expand * 2.0 <= 0.0
                        || rect.height + expand * 2.0 <= 0.0
                        || rect.y - expand >= vis_y1
                        || rect.y + rect.height + expand <= vis_y0
                        || rect.x - expand >= vis_x1
                        || rect.x + rect.width + expand <= vis_x0
                    {
                        culled_commands += 1;
                        continue;
                    }
                    let active_clip = *clip_stack.last().unwrap_or(&full_clip);
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    let phys_sw = stroke_w * scale;
                    if !active_clip.intersects_float_bounds(
                        phys.x - phys_sw,
                        phys.y - phys_sw,
                        phys.right() + phys_sw,
                        phys.bottom() + phys_sw,
                    ) {
                        culled_commands += 1;
                        continue;
                    }

                    let scaled_radii = [
                        radii[0] * scale,
                        radii[1] * scale,
                        radii[2] * scale,
                        radii[3] * scale,
                    ];
                    let needs_mask = !active_clip.contains_float_bounds(
                        phys.x - phys_sw,
                        phys.y - phys_sw,
                        phys.right() + phys_sw,
                        phys.bottom() + phys_sw,
                    );

                    if needs_mask {
                        self.ensure_clip_mask(phys_w, phys_h, active_clip);
                    }
                    let mask_ref = if needs_mask {
                        self.clip_mask.as_ref()
                    } else {
                        None
                    };
                    draw_border_radius(
                        pm,
                        phys,
                        scaled_radii,
                        *fill,
                        stroke.map(|(c, w)| (c, (w * scale).max(1.0))),
                        mask_ref,
                    );
                    drawn_commands += 1;
                }

                DisplayCommand::DrawText {
                    rect,
                    text,
                    color,
                    font_size,
                    font_weight,
                    italic,
                    underline,
                    monospace,
                    line_height,
                } => {
                    if text.is_empty()
                        || color.a == 0
                        || rect.width <= 0.0
                        || rect.height <= 0.0
                        || rect.y >= vis_y1
                        || rect.y + rect.height <= vis_y0
                        || rect.x >= vis_x1
                        || rect.x + rect.width <= vis_x0
                    {
                        culled_commands += 1;
                        continue;
                    }
                    let active_clip = *clip_stack.last().unwrap_or(&full_clip);
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    // Allow slight vertical bleed for ascenders/descenders near box edges.
                    let bleed = (*font_size * scale * 0.5).max(4.0);
                    if !active_clip.intersects_float_bounds(
                        phys.x - bleed,
                        phys.y - bleed,
                        phys.right() + bleed,
                        phys.bottom() + bleed,
                    ) {
                        culled_commands += 1;
                        continue;
                    }

                    let style = FontStyle::from_display_params(*font_weight, *italic, *monospace);
                    let phys_font_size = (*font_size * scale).clamp(1.0, 512.0);
                    let phys_line_height = if *line_height > 0.0 && line_height.is_finite() {
                        *line_height * scale
                    } else {
                        phys_font_size * 1.35
                    };

                    self.draw_text_command(
                        pm,
                        phys,
                        text,
                        *color,
                        phys_font_size,
                        phys_line_height,
                        style,
                        *underline,
                        active_clip,
                    );
                    drawn_commands += 1;
                }

                DisplayCommand::DrawImage {
                    rect,
                    image_key,
                    alt,
                    natural_width: _,
                    natural_height: _,
                } => {
                    if rect.width <= 0.0
                        || rect.height <= 0.0
                        || rect.y >= vis_y1
                        || rect.y + rect.height <= vis_y0
                        || rect.x >= vis_x1
                        || rect.x + rect.width <= vis_x0
                    {
                        culled_commands += 1;
                        continue;
                    }
                    let active_clip = *clip_stack.last().unwrap_or(&full_clip);
                    let phys = doc_to_phys_rect(*rect, scroll_x, scroll_y, scale);
                    if !active_clip.intersects_float_bounds(
                        phys.x,
                        phys.y,
                        phys.right(),
                        phys.bottom(),
                    ) {
                        culled_commands += 1;
                        continue;
                    }

                    self.draw_image_command(pm, phys, image_key, alt, images, active_clip, scale);
                    drawn_commands += 1;
                }
            }
        }

        let glyph_stats_after = self.font_engine.cache_stats();
        let raster_ms = start.elapsed().as_secs_f64() * 1000.0;

        self.last_stats = RenderStats {
            total_commands: display_list.commands.len(),
            drawn_commands,
            culled_commands,
            clip_ops,
            raster_ms,
            glyph_cache_hits: glyph_stats_after.hits.saturating_sub(glyph_hits_before),
            glyph_cache_misses: glyph_stats_after.misses.saturating_sub(glyph_misses_before),
            physical_width: phys_w,
            physical_height: phys_h,
        };
    }

    fn ensure_clip_mask(&mut self, phys_w: u32, phys_h: u32, clip: IntClipRect) {
        let needs_alloc = match self.clip_mask.as_ref() {
            Some(m) => m.width() != phys_w || m.height() != phys_h,
            None => true,
        };
        if needs_alloc {
            self.clip_mask = Mask::new(phys_w, phys_h);
            self.clip_mask_rect = None;
        }
        if self.clip_mask_rect == Some(clip) {
            return;
        }
        if let Some(mask) = self.clip_mask.as_mut() {
            let data = mask.data_mut();
            data.fill(0);
            if !clip.is_empty() {
                let w = phys_w as usize;
                let x0 = clip.x0.clamp(0, phys_w as i32) as usize;
                let x1 = clip.x1.clamp(0, phys_w as i32) as usize;
                let y0 = clip.y0.clamp(0, phys_h as i32) as usize;
                let y1 = clip.y1.clamp(0, phys_h as i32) as usize;
                if x0 < x1 {
                    for y in y0..y1 {
                        let row_start = y * w;
                        data[row_start + x0..row_start + x1].fill(255);
                    }
                }
            }
            self.clip_mask_rect = Some(clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_command(
        &mut self,
        pm: &mut PixmapMut<'_>,
        phys_rect: Rect,
        text: &str,
        color: Color,
        phys_font_size: f32,
        phys_line_height: f32,
        style: FontStyle,
        underline: bool,
        clip: IntClipRect,
    ) {
        // Add a 1px tolerance when wrapping so single-line runs laid out tightly by
        // kestrel-engine don't spuriously wrap their last glyph due to fractional rounding.
        let wrap_width = if phys_rect.width > 0.0 {
            phys_rect.width + 1.0
        } else {
            0.0
        };
        let measured = self.font_engine.measure_text_styled(
            text,
            phys_font_size,
            style,
            phys_line_height,
            wrap_width,
        );
        if measured.lines.is_empty() {
            return;
        }

        let lm = self.font_engine.line_metrics(phys_font_size, style);
        let ascent = lm.ascent.max(phys_font_size * 0.72);
        let half_leading = ((phys_line_height - (ascent - lm.descent)) * 0.5).max(0.0);

        for (line_idx, line) in measured.lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let line_top = phys_rect.y + (line_idx as f32) * phys_line_height;
            let line_bottom = line_top + phys_line_height + phys_font_size * 0.35;

            // Per-line vertical culling against clip rect (fast on long paragraphs).
            if line_bottom < clip.y0 as f32 || line_top > clip.y1 as f32 {
                continue;
            }

            let visual = self.font_engine.reorder_bidi_line(line, style);
            if visual.chars.is_empty() {
                continue;
            }

            let line_width = if visual.is_rtl || underline {
                self.font_engine
                    .measure_visual_chars_width(&visual.chars, phys_font_size, style)
            } else {
                0.0
            };

            let start_x = if visual.is_rtl && phys_rect.width > 0.0 {
                (phys_rect.right() - line_width).max(phys_rect.x)
            } else {
                phys_rect.x
            };
            let baseline_y = line_top + half_leading + ascent;
            let baseline_i = baseline_y.round() as i32;

            let mut cursor_x = start_x;
            for ch in visual.chars {
                let glyph = self.font_engine.rasterize_glyph(ch, phys_font_size, style);
                if glyph.width > 0 && glyph.height > 0 {
                    let gx = cursor_x.round() as i32 + glyph.xmin;
                    let gy = baseline_i - glyph.ymin - glyph.height as i32;
                    blit_glyph_clipped(pm, glyph, gx, gy, color, clip);
                }
                cursor_x += glyph.advance_width;
            }

            if underline && line_width > 0.0 {
                let ul_y = baseline_y + (phys_font_size * 0.12).max(1.0);
                let ul_h = (phys_font_size * 0.07).clamp(1.0, 3.0);
                let ul_rect = Rect::new(start_x, ul_y, line_width, ul_h);
                draw_fill_rect(pm, ul_rect, color, clip);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_command(
        &mut self,
        pm: &mut PixmapMut<'_>,
        phys_rect: Rect,
        image_key: &str,
        alt: &str,
        images: &ImageStore,
        clip: IntClipRect,
        scale: f32,
    ) {
        if phys_rect.is_empty() {
            return;
        }

        let filter = self.config.image_filter;
        if let Some(img) = images.get(image_key) {
            if img.width > 0
                && img.height > 0
                && img.rgba.len() >= (img.width as usize) * (img.height as usize) * 4
            {
                let is_straight = detect_straight_rgba(&img.rgba);
                let dest = fit_aspect_ratio(phys_rect, img.width, img.height);
                blit_image_scaled(pm, img, dest, clip, filter, !is_straight);
                return;
            }
        }

        // Fall back to renderer's internal ImageCache (always premultiplied).
        if let Some(cached) = self.image_cache.get(image_key) {
            if cached.width > 0
                && cached.height > 0
                && cached.rgba.len() >= (cached.width as usize) * (cached.height as usize) * 4
            {
                let dest = fit_aspect_ratio(phys_rect, cached.width, cached.height);
                blit_image_scaled(pm, cached, dest, clip, filter, true);
                return;
            }
        }

        // Graceful placeholder box + alt text when image isn't decoded or was blocked.
        draw_fill_rect(pm, phys_rect, Color::rgb(241, 243, 244), clip);
        draw_stroke_rect(pm, phys_rect, Color::rgb(218, 220, 224), scale.max(1.0), clip);
        if !alt.is_empty() && phys_rect.width >= 16.0 && phys_rect.height >= 12.0 {
            let pad = 4.0 * scale;
            let text_rect = Rect::new(
                phys_rect.x + pad,
                phys_rect.y + pad,
                (phys_rect.width - pad * 2.0).max(1.0),
                (phys_rect.height - pad * 2.0).max(1.0),
            );
            let alt_clip = clip.intersect(IntClipRect {
                x0: phys_rect.x.floor() as i32,
                y0: phys_rect.y.floor() as i32,
                x1: phys_rect.right().ceil() as i32,
                y1: phys_rect.bottom().ceil() as i32,
            });
            let fs = (12.0 * scale).clamp(8.0, 24.0);
            self.draw_text_command(
                pm,
                text_rect,
                alt,
                Color::TEXT_SECONDARY,
                fs,
                fs * 1.3,
                FontStyle::default(),
                false,
                alt_clip,
            );
        }
    }
}

fn validate_framebuffer_dims(phys_w: u32, phys_h: u32) -> KestrelResult<()> {
    if phys_w == 0
        || phys_h == 0
        || phys_w > MAX_FRAMEBUFFER_DIM
        || phys_h > MAX_FRAMEBUFFER_DIM
        || (phys_w as u64) * (phys_h as u64) > MAX_FRAMEBUFFER_PIXELS
    {
        return Err(KestrelError::Render(format!(
            "invalid framebuffer dimensions: {phys_w}x{phys_h}"
        )));
    }
    Ok(())
}

impl Default for KestrelRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameRasterizer for KestrelRenderer {
    fn rasterize(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        scroll_x: f32,
        scroll_y: f32,
    ) -> KestrelResult<Vec<u8>> {
        self.rasterize_rgba_with_zoom(
            display_list,
            images,
            display_list.viewport,
            scroll_x,
            scroll_y,
            1.0,
        )
    }
}

/// Saves a [`RenderedFrame`] as a standard straight RGBA8888 PNG file at `path`.
pub fn save_frame_png(frame: &RenderedFrame, path: &Path) -> KestrelResult<()> {
    save_rgba_png(&frame.rgba, frame.width, frame.height, path)
}

/// Saves a raw straight RGBA8888 pixel buffer as a PNG file at `path`.
pub fn save_rgba_png(rgba: &[u8], width: u32, height: u32, path: &Path) -> KestrelResult<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| KestrelError::Render("PNG dimensions overflow".into()))?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(KestrelError::Render(format!(
            "invalid RGBA buffer for {width}x{height} PNG: got {} bytes, expected {expected}",
            rgba.len()
        )));
    }
    let img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| KestrelError::Render("failed to build RgbaImage from frame buffer".into()))?;
    img.save_with_format(path, ImageFormat::Png)
        .map_err(|e| KestrelError::Render(format!("failed to save PNG {}: {e}", path.display())))
}

/// Encodes a [`RenderedFrame`] into PNG bytes in memory.
pub fn encode_frame_png(frame: &RenderedFrame) -> KestrelResult<Vec<u8>> {
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| KestrelError::Render("PNG dimensions overflow".into()))?;
    if frame.width == 0 || frame.height == 0 || frame.rgba.len() != expected {
        return Err(KestrelError::Render(format!(
            "invalid RGBA buffer for {}x{} PNG",
            frame.width, frame.height
        )));
    }
    let mut out = Vec::new();
    let encoder = PngEncoder::new(Cursor::new(&mut out));
    encoder
        .write_image(&frame.rgba, frame.width, frame.height, ExtendedColorType::Rgba8)
        .map_err(|e| KestrelError::Render(format!("PNG encoding failed: {e}")))?;
    Ok(out)
}

#[inline]
fn to_skia_color(c: Color) -> SkiaColor {
    SkiaColor::from_rgba8(c.r, c.g, c.b, c.a)
}

/// Clears a `tiny_skia::Pixmap` with a premultiplied color using `memset` when all
/// 4 bytes match (e.g. `WHITE`, `TRANSPARENT`) or exponential `memcpy` doubling otherwise.
#[inline]
fn fill_pixmap_fast(pixmap: &mut PixmapMut<'_>, bg: Color) {
    let data = pixmap.data_mut();
    if data.is_empty() {
        return;
    }
    let premul: [u8; 4] = if bg.a == 255 {
        [bg.r, bg.g, bg.b, 255]
    } else if bg.a == 0 {
        [0, 0, 0, 0]
    } else {
        let a = bg.a as u32;
        [
            ((bg.r as u32 * a + 127) / 255) as u8,
            ((bg.g as u32 * a + 127) / 255) as u8,
            ((bg.b as u32 * a + 127) / 255) as u8,
            bg.a,
        ]
    };

    if premul[0] == premul[1] && premul[1] == premul[2] && premul[2] == premul[3] {
        data.fill(premul[0]);
        return;
    }

    data[0..4].copy_from_slice(&premul);
    let mut filled = 4usize;
    let total = data.len();
    while filled < total {
        let copy_len = filled.min(total - filled);
        data.copy_within(0..copy_len, filled);
        filled += copy_len;
    }
}

#[inline]
fn doc_to_phys_rect(r: Rect, scroll_x: f32, scroll_y: f32, scale: f32) -> Rect {
    Rect::new(
        (r.x - scroll_x) * scale,
        (r.y - scroll_y) * scale,
        r.width * scale,
        r.height * scale,
    )
}

fn draw_fill_rect(pixmap: &mut PixmapMut<'_>, rect: Rect, color: Color, clip: IntClipRect) {
    if rect.is_empty() || color.is_transparent() || clip.is_empty() {
        return;
    }
    let left = rect.x.max(clip.x0 as f32);
    let top = rect.y.max(clip.y0 as f32);
    let right = rect.right().min(clip.x1 as f32);
    let bottom = rect.bottom().min(clip.y1 as f32);
    if left >= right || top >= bottom {
        return;
    }

    let is_integer_aligned = left.fract() == 0.0
        && top.fract() == 0.0
        && right.fract() == 0.0
        && bottom.fract() == 0.0;

    // Fast path: opaque integer-aligned rectangles write directly via memcpy/memset.
    if color.a == 255 && is_integer_aligned {
        let fb_w = pixmap.width() as usize;
        let fb_h = pixmap.height() as usize;
        let x0 = (left as i32).clamp(0, fb_w as i32) as usize;
        let x1 = (right as i32).clamp(0, fb_w as i32) as usize;
        let y0 = (top as i32).clamp(0, fb_h as i32) as usize;
        let y1 = (bottom as i32).clamp(0, fb_h as i32) as usize;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let span_bytes = (x1 - x0) * 4;
        let pixel = [color.r, color.g, color.b, 255u8];
        let data = pixmap.data_mut();

        // Fill first row using exponential doubling, then memcpy to subsequent rows.
        let first_start = (y0 * fb_w + x0) * 4;
        let first_end = first_start + span_bytes;
        if pixel[0] == pixel[1] && pixel[1] == pixel[2] && pixel[2] == pixel[3] {
            for y in y0..y1 {
                let s = (y * fb_w + x0) * 4;
                data[s..s + span_bytes].fill(pixel[0]);
            }
        } else {
            data[first_start..first_start + 4].copy_from_slice(&pixel);
            let mut filled = 4usize;
            while filled < span_bytes {
                let copy_len = filled.min(span_bytes - filled);
                data.copy_within(first_start..first_start + copy_len, first_start + filled);
                filled += copy_len;
            }
            for y in (y0 + 1)..y1 {
                let dst = (y * fb_w + x0) * 4;
                data.copy_within(first_start..first_end, dst);
            }
        }
        return;
    }

    let Some(skia_rect) = SkiaRect::from_ltrb(left, top, right, bottom) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(to_skia_color(color));
    paint.anti_alias = !is_integer_aligned;

    pixmap.fill_rect(skia_rect, &paint, Transform::identity(), None);
}

fn draw_stroke_rect(
    pixmap: &mut PixmapMut<'_>,
    rect: Rect,
    color: Color,
    stroke_width: f32,
    clip: IntClipRect,
) {
    if rect.is_empty() || color.is_transparent() || stroke_width <= 0.0 || clip.is_empty() {
        return;
    }

    // Draw 4 non-overlapping CSS border-box bars so semi-transparent borders never double-blend at corners.
    if stroke_width * 2.0 >= rect.width || stroke_width * 2.0 >= rect.height {
        draw_fill_rect(pixmap, rect, color, clip);
        return;
    }

    let sw = stroke_width;
    // Top bar
    draw_fill_rect(pixmap, Rect::new(rect.x, rect.y, rect.width, sw), color, clip);
    // Bottom bar
    draw_fill_rect(
        pixmap,
        Rect::new(rect.x, rect.bottom() - sw, rect.width, sw),
        color,
        clip,
    );
    // Left bar (between top & bottom)
    let inner_h = (rect.height - sw * 2.0).max(0.0);
    if inner_h > 0.0 {
        draw_fill_rect(pixmap, Rect::new(rect.x, rect.y + sw, sw, inner_h), color, clip);
        // Right bar (between top & bottom)
        draw_fill_rect(
            pixmap,
            Rect::new(rect.right() - sw, rect.y + sw, sw, inner_h),
            color,
            clip,
        );
    }
}

fn build_rounded_rect_path(rect: Rect, radii: [f32; 4]) -> Option<SkiaPath> {
    if rect.is_empty() {
        return None;
    }
    let x = rect.x;
    let y = rect.y;
    let w = rect.width;
    let h = rect.height;

    let mut tl = radii[0].max(0.0);
    let mut tr = radii[1].max(0.0);
    let mut br = radii[2].max(0.0);
    let mut bl = radii[3].max(0.0);

    // CSS Backgrounds & Borders Level 3 proportional radius clamping.
    let mut f = 1.0f32;
    if tl + tr > w && tl + tr > 0.0 {
        f = f.min(w / (tl + tr));
    }
    if bl + br > w && bl + br > 0.0 {
        f = f.min(w / (bl + br));
    }
    if tl + bl > h && tl + bl > 0.0 {
        f = f.min(h / (tl + bl));
    }
    if tr + br > h && tr + br > 0.0 {
        f = f.min(h / (tr + br));
    }
    tl *= f;
    tr *= f;
    br *= f;
    bl *= f;

    let mut pb = PathBuilder::new();
    pb.move_to(x + tl, y);
    pb.line_to(x + w - tr, y);
    if tr > 0.0 {
        let c = tr * KAPPA;
        pb.cubic_to(x + w - tr + c, y, x + w, y + tr - c, x + w, y + tr);
    }
    pb.line_to(x + w, y + h - br);
    if br > 0.0 {
        let c = br * KAPPA;
        pb.cubic_to(
            x + w,
            y + h - br + c,
            x + w - br + c,
            y + h,
            x + w - br,
            y + h,
        );
    }
    pb.line_to(x + bl, y + h);
    if bl > 0.0 {
        let c = bl * KAPPA;
        pb.cubic_to(x + bl - c, y + h, x, y + h - bl + c, x, y + h - bl);
    }
    pb.line_to(x, y + tl);
    if tl > 0.0 {
        let c = tl * KAPPA;
        pb.cubic_to(x, y + tl - c, x + tl - c, y, x + tl, y);
    }
    pb.close();
    pb.finish()
}

fn draw_border_radius(
    pixmap: &mut PixmapMut<'_>,
    rect: Rect,
    radii: [f32; 4],
    fill: Option<Color>,
    stroke: Option<(Color, f32)>,
    mask: Option<&Mask>,
) {
    if let Some(fill_color) = fill.filter(|c| !c.is_transparent()) {
        if let Some(path) = build_rounded_rect_path(rect, radii) {
            let mut paint = Paint::default();
            paint.set_color(to_skia_color(fill_color));
            paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                mask,
            );
        }
    }

    if let Some((stroke_color, sw)) = stroke.filter(|(c, w)| !c.is_transparent() && *w > 0.0) {
        // Inset stroke path by half stroke width so the border sits cleanly inside the layout box.
        let half = sw * 0.5;
        let stroke_rect = if rect.width > sw && rect.height > sw {
            Rect::new(rect.x + half, rect.y + half, rect.width - sw, rect.height - sw)
        } else {
            rect
        };
        let stroke_radii = [
            (radii[0] - half).max(0.0),
            (radii[1] - half).max(0.0),
            (radii[2] - half).max(0.0),
            (radii[3] - half).max(0.0),
        ];
        if let Some(path) = build_rounded_rect_path(stroke_rect, stroke_radii) {
            let mut paint = Paint::default();
            paint.set_color(to_skia_color(stroke_color));
            paint.anti_alias = true;
            let stroke_style = Stroke {
                width: sw,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke_style, Transform::identity(), mask);
        }
    }
}

/// Blits an 8-bit glyph coverage mask into a premultiplied `tiny_skia::Pixmap`
/// using pre-clipped bounds (zero per-pixel bounds checks in the inner loop).
#[inline]
fn blit_glyph_clipped(
    pixmap: &mut PixmapMut<'_>,
    glyph: &CachedGlyph,
    gx: i32,
    gy: i32,
    color: Color,
    clip: IntClipRect,
) {
    if clip.is_empty() || color.a == 0 {
        return;
    }

    let gw = glyph.width as i32;
    let gh = glyph.height as i32;

    let x_start = gx.max(clip.x0);
    let y_start = gy.max(clip.y0);
    let x_end = (gx + gw).min(clip.x1);
    let y_end = (gy + gh).min(clip.y1);

    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let fb_w = pixmap.width() as usize;
    let fb_data = pixmap.data_mut();
    let cov = &glyph.coverage;
    let glyph_w = glyph.width;

    let cr = color.r as u32;
    let cg = color.g as u32;
    let cb = color.b as u32;
    let ca = color.a as u32;

    let sx_offset = (x_start - gx) as usize;
    let span = (x_end - x_start) as usize;

    for py in y_start..y_end {
        let sy = (py - gy) as usize;
        let src_row = &cov[sy * glyph_w + sx_offset..sy * glyph_w + sx_offset + span];
        let dst_row_start = (py as usize * fb_w + x_start as usize) * 4;
        let dst_row = &mut fb_data[dst_row_start..dst_row_start + span * 4];

        for (i, &c) in src_row.iter().enumerate() {
            if c == 0 {
                continue;
            }
            let sa = if ca == 255 {
                c as u32
            } else {
                (c as u32 * ca + 127) / 255
            };
            if sa == 0 {
                continue;
            }

            let px = &mut dst_row[i * 4..i * 4 + 4];
            if sa == 255 {
                px[0] = color.r;
                px[1] = color.g;
                px[2] = color.b;
                px[3] = 255;
            } else {
                let inv_sa = 255 - sa;
                let sr = (cr * sa + 127) / 255;
                let sg = (cg * sa + 127) / 255;
                let sb = (cb * sa + 127) / 255;
                px[0] = (sr + (px[0] as u32 * inv_sa + 127) / 255).min(255) as u8;
                px[1] = (sg + (px[1] as u32 * inv_sa + 127) / 255).min(255) as u8;
                px[2] = (sb + (px[2] as u32 * inv_sa + 127) / 255).min(255) as u8;
                px[3] = (sa + (px[3] as u32 * inv_sa + 127) / 255).min(255) as u8;
            }
        }
    }
}

/// Computes an aspect-ratio-preserving destination rectangle centered inside `target`.
fn fit_aspect_ratio(target: Rect, src_w: u32, src_h: u32) -> Rect {
    if target.is_empty() || src_w == 0 || src_h == 0 {
        return target;
    }
    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = target.width / target.height;
    if (src_aspect - dst_aspect).abs() < 0.01 {
        return target;
    }
    if src_aspect > dst_aspect {
        let fitted_h = (target.width / src_aspect).max(1.0);
        let y_off = (target.height - fitted_h) * 0.5;
        Rect::new(target.x, target.y + y_off, target.width, fitted_h)
    } else {
        let fitted_w = (target.height * src_aspect).max(1.0);
        let x_off = (target.width - fitted_w) * 0.5;
        Rect::new(target.x + x_off, target.y, fitted_w, target.height)
    }
}

/// Samples a small stride across an external `ImageStore` buffer to detect straight
/// (non-premultiplied) RGBA where any RGB channel exceeds alpha.
fn detect_straight_rgba(rgba: &[u8]) -> bool {
    let pixel_count = rgba.len() / 4;
    let step = (pixel_count / 256).max(1);
    let mut i = 0;
    while i < pixel_count {
        let base = i * 4;
        let a = rgba[base + 3];
        if a < 255 && (rgba[base] > a || rgba[base + 1] > a || rgba[base + 2] > a) {
            return true;
        }
        i += step;
    }
    false
}

/// Scales and composites an [`ImageData`] buffer into `pixmap` using Nearest or Bilinear
/// filtering, strictly clipped to `clip`.
fn blit_image_scaled(
    pixmap: &mut PixmapMut<'_>,
    img: &ImageData,
    dest: Rect,
    clip: IntClipRect,
    filter: ImageFilterMode,
    is_premultiplied: bool,
) {
    if dest.is_empty() || clip.is_empty() {
        return;
    }

    let dx0 = (dest.x.floor() as i32).max(clip.x0);
    let dy0 = (dest.y.floor() as i32).max(clip.y0);
    let dx1 = (dest.right().ceil() as i32).min(clip.x1);
    let dy1 = (dest.bottom().ceil() as i32).min(clip.y1);
    if dx0 >= dx1 || dy0 >= dy1 {
        return;
    }

    let fb_w = pixmap.width() as usize;
    let fb_data = pixmap.data_mut();
    let sw = img.width as usize;
    let sh = img.height as usize;
    let src = &img.rgba;

    let inv_dw = 1.0 / dest.width.max(1e-5);
    let inv_dh = 1.0 / dest.height.max(1e-5);

    for py in dy0..dy1 {
        let v = ((py as f32 + 0.5 - dest.y) * inv_dh).clamp(0.0, 1.0);
        let row_base = py as usize * fb_w;

        for px_i in dx0..dx1 {
            let u = ((px_i as f32 + 0.5 - dest.x) * inv_dw).clamp(0.0, 1.0);

            let (mut sr, mut sg, mut sb, sa) = match filter {
                ImageFilterMode::Nearest => {
                    let sx = ((u * sw as f32) as usize).min(sw - 1);
                    let sy = ((v * sh as f32) as usize).min(sh - 1);
                    let idx = (sy * sw + sx) * 4;
                    (
                        src[idx] as u32,
                        src[idx + 1] as u32,
                        src[idx + 2] as u32,
                        src[idx + 3] as u32,
                    )
                }
                ImageFilterMode::Bilinear => {
                    let fx = (u * sw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
                    let fy = (v * sh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
                    let x0 = fx.floor() as usize;
                    let y0 = fy.floor() as usize;
                    let x1 = (x0 + 1).min(sw - 1);
                    let y1 = (y0 + 1).min(sh - 1);
                    let wx = ((fx - x0 as f32) * 256.0).round() as u32;
                    let wy = ((fy - y0 as f32) * 256.0).round() as u32;
                    let iwx = 256 - wx;
                    let iwy = 256 - wy;

                    let w00 = iwx * iwy;
                    let w10 = wx * iwy;
                    let w01 = iwx * wy;
                    let w11 = wx * wy;

                    let i00 = (y0 * sw + x0) * 4;
                    let i10 = (y0 * sw + x1) * 4;
                    let i01 = (y1 * sw + x0) * 4;
                    let i11 = (y1 * sw + x1) * 4;

                    let r = (src[i00] as u32 * w00
                        + src[i10] as u32 * w10
                        + src[i01] as u32 * w01
                        + src[i11] as u32 * w11
                        + 32768)
                        >> 16;
                    let g = (src[i00 + 1] as u32 * w00
                        + src[i10 + 1] as u32 * w10
                        + src[i01 + 1] as u32 * w01
                        + src[i11 + 1] as u32 * w11
                        + 32768)
                        >> 16;
                    let b = (src[i00 + 2] as u32 * w00
                        + src[i10 + 2] as u32 * w10
                        + src[i01 + 2] as u32 * w01
                        + src[i11 + 2] as u32 * w11
                        + 32768)
                        >> 16;
                    let a = (src[i00 + 3] as u32 * w00
                        + src[i10 + 3] as u32 * w10
                        + src[i01 + 3] as u32 * w01
                        + src[i11 + 3] as u32 * w11
                        + 32768)
                        >> 16;
                    (r, g, b, a)
                }
            };

            if sa == 0 {
                continue;
            }

            let dst_idx = (row_base + px_i as usize) * 4;
            if sa == 255 {
                fb_data[dst_idx] = sr as u8;
                fb_data[dst_idx + 1] = sg as u8;
                fb_data[dst_idx + 2] = sb as u8;
                fb_data[dst_idx + 3] = 255;
            } else {
                if !is_premultiplied {
                    sr = (sr * sa + 127) / 255;
                    sg = (sg * sa + 127) / 255;
                    sb = (sb * sa + 127) / 255;
                }
                let inv_sa = 255 - sa;
                fb_data[dst_idx] =
                    (sr + (fb_data[dst_idx] as u32 * inv_sa + 127) / 255).min(255) as u8;
                fb_data[dst_idx + 1] =
                    (sg + (fb_data[dst_idx + 1] as u32 * inv_sa + 127) / 255).min(255) as u8;
                fb_data[dst_idx + 2] =
                    (sb + (fb_data[dst_idx + 2] as u32 * inv_sa + 127) / 255).min(255) as u8;
                fb_data[dst_idx + 3] =
                    (sa + (fb_data[dst_idx + 3] as u32 * inv_sa + 127) / 255).min(255) as u8;
            }
        }
    }
}
