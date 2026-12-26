//! Pure-Rust multilingual typography engine built on `fontdue` + `unicode-bidi`.
//!
//! Features:
//! - Automatic system font discovery on Linux (`/usr/share/fonts/...`), Android
//!   (`/system/fonts/Roboto-Regular.ttf`, `NotoSans-Regular.ttf`, `DroidSansFallback.ttf`, ...),
//!   and macOS, with lazy on-demand loading for bold/italic/mono/script fallbacks so cold
//!   startup stays under a few milliseconds and RAM stays minimal.
//! - Zero-dependency embedded pure-Rust fallback bitmap font when no system TTF/OTF
//!   fonts exist or a codepoint is uncovered (never panics or draws invisible text).
//! - Complete Unicode coverage: Turkish (`ğ, Ğ, ş, Ş, ı, İ, ö, Ö, ü, Ü, ç, Ç`),
//!   European accents, Cyrillic, Greek, Arabic/Hebrew/Persian RTL via `unicode-bidi`, and CJK.
//! - Bounded LRU glyph bitmap cache (`lru` + `ahash`) keyed by
//!   `(char, font_size_tenths, bold, italic, monospace)` for nanosecond glyph blits.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use ahash::RandomState;
use fontdue::{Font, FontSettings};
use kestrel_types::{KestrelError, KestrelResult};
use lru::LruCache;
use tracing::{debug, trace, warn};

use crate::bidi::{reorder_visual_line_with_shaping, VisualLine};
use crate::fallback_font::{
    advance_width as fallback_advance, rasterize_fallback, BITMAP_ASCENT, BITMAP_DESCENT, BITMAP_H,
};

/// Default maximum number of rasterized glyph bitmaps kept in the LRU cache.
/// 4096 glyphs at ~300 bytes average consumes ~1.2 MiB of RAM on mobile.
pub const DEFAULT_GLYPH_CACHE_CAPACITY: usize = 4096;

/// Reduced mobile low-RAM glyph cache capacity (1024 glyphs ≈ ~250–350 KiB).
pub const MOBILE_GLYPH_CACHE_CAPACITY: usize = 1024;

/// Maximum on-disk byte size permitted for primary system font faces (2 MiB).
/// Checked via file metadata BEFORE `std::fs::read` so massive CJK/fallback packs
/// are never loaded into mobile RAM.
pub const MAX_PRIMARY_FONT_BYTES: usize = 2 * 1024 * 1024;

/// Maximum on-disk byte size permitted for secondary script fallback fonts (4 MiB).
/// Checked via file metadata BEFORE `std::fs::read` to reject 15–40 MiB CJK bundles
/// such as `NotoSansCJK-Regular.ttc` or oversized `DroidSansFallback.ttf`.
pub const MAX_FALLBACK_FONT_BYTES: usize = 4 * 1024 * 1024;

/// Font style descriptor for text shaping, measurement, and glyph rasterization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FontStyle {
    pub bold: bool,
    pub italic: bool,
    pub monospace: bool,
}

impl FontStyle {
    #[inline]
    pub const fn new(bold: bool, italic: bool, monospace: bool) -> Self {
        Self {
            bold,
            italic,
            monospace,
        }
    }

    #[inline]
    pub const fn from_display_params(font_weight: u16, italic: bool, monospace: bool) -> Self {
        Self {
            bold: font_weight >= 600,
            italic,
            monospace,
        }
    }
}

/// Logical style slot for registering or loading primary fonts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontSlot {
    Regular,
    Bold,
    Italic,
    BoldItalic,
    Monospace,
    MonospaceBold,
}

impl FontSlot {
    #[inline]
    fn is_bold(self) -> bool {
        matches!(self, Self::Bold | Self::BoldItalic | Self::MonospaceBold)
    }

    #[inline]
    fn index(self) -> usize {
        match self {
            Self::Regular => 0,
            Self::Bold => 1,
            Self::Italic => 2,
            Self::BoldItalic => 3,
            Self::Monospace => 4,
            Self::MonospaceBold => 5,
        }
    }
}

/// Cache key for rasterized glyph alpha bitmaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphCacheKey {
    pub ch: char,
    /// Font size in tenths of a physical pixel (`(px * 10.0).round() as u32`).
    pub font_size_tenths: u32,
    pub bold: bool,
    pub italic: bool,
    pub monospace: bool,
}

impl GlyphCacheKey {
    #[inline]
    pub fn new(ch: char, px: f32, style: FontStyle) -> Self {
        let clamped = px.clamp(1.0, 512.0);
        Self {
            ch,
            font_size_tenths: (clamped * 10.0).round() as u32,
            bold: style.bold,
            italic: style.italic,
            monospace: style.monospace,
        }
    }
}

/// Cached rasterized glyph coverage bitmap and placement metrics.
#[derive(Debug, Clone)]
pub struct CachedGlyph {
    pub width: usize,
    pub height: usize,
    /// Horizontal offset from cursor x to bitmap left edge.
    pub xmin: i32,
    /// Vertical offset from baseline upward to bitmap bottom edge (fontdue convention).
    pub ymin: i32,
    /// Horizontal cursor advance in physical pixels.
    pub advance_width: f32,
    /// 8-bit alpha coverage mask (`width * height` bytes, row-major top-to-bottom).
    pub coverage: Vec<u8>,
}

/// Telemetry counters for the glyph LRU cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GlyphCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub capacity: usize,
    pub cached_bytes: usize,
}

/// Vertical typographic metrics for a given font size and style.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

/// Detailed result from styled text measurement and wrapping.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredText {
    pub width: f32,
    pub height: f32,
    pub line_height: f32,
    pub lines: Vec<String>,
}

struct LoadedFont {
    name: String,
    font: Font,
    is_bold: bool,
    approx_bytes: usize,
    /// Original disk path if loaded from the filesystem (enables drop-and-reload on memory trim).
    disk_path: Option<PathBuf>,
}

struct LazySlot {
    candidate_path: Option<PathBuf>,
    loaded: Option<LoadedFont>,
    attempted: bool,
}

impl LazySlot {
    fn empty() -> Self {
        Self {
            candidate_path: None,
            loaded: None,
            attempted: false,
        }
    }
}

/// Pure-Rust multilingual font engine with lazy system font discovery,
/// embedded fallback font, Unicode BiDi reordering, and LRU glyph caching.
pub struct FontEngine {
    slots: [LazySlot; 6],
    fallback_fonts: Vec<LoadedFont>,
    pending_fallback_paths: Vec<PathBuf>,
    glyph_cache: Option<LruCache<GlyphCacheKey, CachedGlyph, RandomState>>,
    glyph_cache_capacity: NonZeroUsize,
    discover_system_fonts: bool,
    system_fonts_discovered: bool,
    cache_hits: u64,
    cache_misses: u64,
    cached_glyph_bytes: usize,
    loaded_font_bytes: usize,
}

impl FontEngine {
    /// Creates a `FontEngine` with automatic Linux/Android/macOS system font discovery
    /// and the default 4,096-entry LRU glyph bitmap cache.
    pub fn new() -> Self {
        Self::with_cache_capacity(DEFAULT_GLYPH_CACHE_CAPACITY)
    }

    /// Creates a `FontEngine` with automatic size-capped system font discovery and custom
    /// glyph cache capacity. Eagerly loads only the lightweight primary regular font
    /// (`<= 2 MiB`) and defers all bold/italic/mono/script fallback faces until needed.
    pub fn with_cache_capacity(capacity: usize) -> Self {
        let mut engine = Self::new_lazy(capacity);
        engine.ensure_system_fonts_discovered();
        // Eagerly load only the primary regular font (~300-750 KB, <= 2 MiB cap) for callers
        // using the standard constructor.
        engine.ensure_slot_loaded(FontSlot::Regular);
        engine
    }

    /// Creates a strictly lazy `FontEngine` that allocates **0 bytes** of font files and
    /// **0 bytes** of glyph cache at startup.
    ///
    /// System font discovery and loading happen strictly on demand on the first
    /// `measure_text`, `line_metrics`, `char_advance`, or `rasterize_glyph` call, enforcing
    /// strict metadata size caps (`<= 2 MiB` primary, `<= 4 MiB` fallback) BEFORE reading
    /// any file from disk.
    pub fn new_lazy(glyph_cache_capacity: usize) -> Self {
        let cap = NonZeroUsize::new(glyph_cache_capacity.max(1)).expect("capacity >= 1");
        Self {
            slots: [
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
            ],
            fallback_fonts: Vec::new(),
            pending_fallback_paths: Vec::new(),
            glyph_cache: None,
            glyph_cache_capacity: cap,
            discover_system_fonts: true,
            system_fonts_discovered: false,
            cache_hits: 0,
            cache_misses: 0,
            cached_glyph_bytes: 0,
            loaded_font_bytes: 0,
        }
    }

    /// Creates a `FontEngine` using ONLY the embedded pure-Rust fallback bitmap font
    /// (zero disk reads). Useful for deterministic zero-font testing and ultra-minimal mode.
    pub fn new_fallback_only(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("capacity >= 1");
        Self {
            slots: [
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
                LazySlot::empty(),
            ],
            fallback_fonts: Vec::new(),
            pending_fallback_paths: Vec::new(),
            glyph_cache: None,
            glyph_cache_capacity: cap,
            discover_system_fonts: false,
            system_fonts_discovered: true,
            cache_hits: 0,
            cache_misses: 0,
            cached_glyph_bytes: 0,
            loaded_font_bytes: 0,
        }
    }

    /// Manually registers a TrueType/OpenType font into a primary style slot from bytes.
    pub fn load_font_bytes(
        &mut self,
        slot: FontSlot,
        name: impl Into<String>,
        bytes: &[u8],
    ) -> KestrelResult<()> {
        let font = Font::from_bytes(bytes, FontSettings::default())
            .map_err(|e| KestrelError::Render(format!("failed to parse font bytes: {e}")))?;
        let approx_bytes = bytes.len();
        let idx = slot.index();
        if let Some(prev) = self.slots[idx].loaded.take() {
            self.loaded_font_bytes = self.loaded_font_bytes.saturating_sub(prev.approx_bytes);
        }
        self.loaded_font_bytes += approx_bytes;
        self.slots[idx].loaded = Some(LoadedFont {
            name: name.into(),
            font,
            is_bold: slot.is_bold(),
            approx_bytes,
            disk_path: None,
        });
        self.slots[idx].attempted = true;
        self.clear_cache();
        Ok(())
    }

    /// Loads a primary font file into `slot` only if its on-disk metadata size is `<= max_bytes`.
    ///
    /// Returns `Ok(false)` cleanly WITHOUT reading the file if the file is missing, empty,
    /// or exceeds `max_bytes`.
    pub fn load_font_path_capped(
        &mut self,
        slot: FontSlot,
        path: &Path,
        max_bytes: usize,
    ) -> KestrelResult<bool> {
        if !is_file_within_size_cap(path, max_bytes) {
            return Ok(false);
        }
        let Some(loaded) = load_font_file(path, slot.is_bold(), max_bytes) else {
            return Err(KestrelError::Render(format!(
                "failed to load capped font file: {}",
                path.display()
            )));
        };
        let idx = slot.index();
        if let Some(prev) = self.slots[idx].loaded.take() {
            self.loaded_font_bytes = self.loaded_font_bytes.saturating_sub(prev.approx_bytes);
        }
        self.loaded_font_bytes += loaded.approx_bytes;
        self.slots[idx].candidate_path = Some(path.to_path_buf());
        self.slots[idx].loaded = Some(loaded);
        self.slots[idx].attempted = true;
        self.clear_cache();
        Ok(true)
    }

    /// Appends a fallback TrueType/OpenType font from raw bytes.
    pub fn add_fallback_font_bytes(
        &mut self,
        name: impl Into<String>,
        bytes: &[u8],
    ) -> KestrelResult<()> {
        let font = Font::from_bytes(bytes, FontSettings::default())
            .map_err(|e| KestrelError::Render(format!("failed to parse fallback font: {e}")))?;
        let approx_bytes = bytes.len();
        self.loaded_font_bytes += approx_bytes;
        self.fallback_fonts.push(LoadedFont {
            name: name.into(),
            font,
            is_bold: false,
            approx_bytes,
            disk_path: None,
        });
        self.clear_cache();
        Ok(())
    }

    /// Appends a fallback font file only if its on-disk metadata size is `<= max_bytes`.
    ///
    /// Returns `Ok(false)` cleanly WITHOUT reading the file if it exceeds `max_bytes`.
    pub fn add_fallback_font_path_capped(
        &mut self,
        path: &Path,
        max_bytes: usize,
    ) -> KestrelResult<bool> {
        if !is_file_within_size_cap(path, max_bytes) {
            return Ok(false);
        }
        let Some(loaded) = load_font_file(path, false, max_bytes) else {
            return Err(KestrelError::Render(format!(
                "failed to load capped fallback font file: {}",
                path.display()
            )));
        };
        self.loaded_font_bytes += loaded.approx_bytes;
        self.fallback_fonts.push(loaded);
        self.clear_cache();
        Ok(true)
    }

    /// Returns `true` if at least one TrueType/OpenType system or registered font is available.
    pub fn has_system_fonts(&self) -> bool {
        if self
            .slots
            .iter()
            .any(|s| s.loaded.is_some() || s.candidate_path.is_some())
            || !self.fallback_fonts.is_empty()
            || !self.pending_fallback_paths.is_empty()
        {
            return true;
        }
        if self.discover_system_fonts && !self.system_fonts_discovered {
            return first_existing_path_capped(REGULAR_CANDIDATES, MAX_PRIMARY_FONT_BYTES).is_some()
                || FALLBACK_CANDIDATES
                    .iter()
                    .any(|p| is_file_within_size_cap(Path::new(p), MAX_FALLBACK_FONT_BYTES));
        }
        false
    }

    /// Returns names of currently loaded TrueType/OpenType fonts.
    pub fn loaded_font_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for slot in &self.slots {
            if let Some(ref f) = slot.loaded {
                names.push(f.name.clone());
            }
        }
        for f in &self.fallback_fonts {
            names.push(f.name.clone());
        }
        names
    }

    /// Clears and releases the glyph bitmap LRU cache (useful under mobile memory pressure).
    pub fn clear_cache(&mut self) {
        self.glyph_cache = None;
        self.cached_glyph_bytes = 0;
    }

    /// Releases cached glyph bitmaps and, when `drop_loaded_fonts` is `true`, drops
    /// secondary/non-primary disk-backed `fontdue::Font` allocations (bold, italic,
    /// bold-italic, monospace, and script fallbacks) while preserving reloadability on demand.
    pub fn trim_memory(&mut self, drop_loaded_fonts: bool) {
        self.clear_cache();
        if !drop_loaded_fonts {
            return;
        }

        // Drop secondary/non-primary style slots (`slots[1..]`) loaded from disk so they can
        // reload lazily if needed again later.
        for slot in &mut self.slots[1..] {
            let can_reload = slot
                .loaded
                .as_ref()
                .is_some_and(|f| f.disk_path.is_some());
            if can_reload {
                if let Some(dropped) = slot.loaded.take() {
                    self.loaded_font_bytes =
                        self.loaded_font_bytes.saturating_sub(dropped.approx_bytes);
                }
                slot.attempted = false;
            }
        }

        // Drop disk-backed fallback fonts and restore their paths to the front of
        // `pending_fallback_paths` in original priority order.
        let mut restored_paths: Vec<PathBuf> = Vec::new();
        let mut retained_fallbacks: Vec<LoadedFont> = Vec::new();
        for loaded in self.fallback_fonts.drain(..) {
            if let Some(path) = loaded.disk_path {
                self.loaded_font_bytes =
                    self.loaded_font_bytes.saturating_sub(loaded.approx_bytes);
                restored_paths.push(path);
            } else {
                retained_fallbacks.push(loaded);
            }
        }
        self.fallback_fonts = retained_fallbacks;
        self.fallback_fonts.shrink_to_fit();

        if !restored_paths.is_empty() {
            restored_paths.append(&mut self.pending_fallback_paths);
            self.pending_fallback_paths = restored_paths;
            self.pending_fallback_paths.shrink_to_fit();
        }
    }

    /// Aggressively releases the glyph cache AND all disk-backed fonts (including the primary
    /// regular face), bringing resident font RAM back to 0 bytes while preserving transparent
    /// lazy reload on the next render or measurement.
    pub fn release_all_disk_fonts(&mut self) {
        self.trim_memory(true);
        let primary = &mut self.slots[FontSlot::Regular.index()];
        let can_reload = primary
            .loaded
            .as_ref()
            .is_some_and(|f| f.disk_path.is_some());
        if can_reload {
            if let Some(dropped) = primary.loaded.take() {
                self.loaded_font_bytes =
                    self.loaded_font_bytes.saturating_sub(dropped.approx_bytes);
            }
            primary.attempted = false;
        }
        self.fallback_fonts.shrink_to_fit();
        self.pending_fallback_paths.shrink_to_fit();
    }

    /// Returns telemetry counters for the LRU glyph bitmap cache.
    pub fn cache_stats(&self) -> GlyphCacheStats {
        GlyphCacheStats {
            hits: self.cache_hits,
            misses: self.cache_misses,
            entries: self.glyph_cache.as_ref().map_or(0, LruCache::len),
            capacity: self.glyph_cache_capacity.get(),
            cached_bytes: self.cached_glyph_bytes,
        }
    }

    /// Estimates heap memory used by loaded fonts and cached glyph bitmaps.
    pub fn estimated_memory_bytes(&self) -> usize {
        self.loaded_font_bytes + self.cached_glyph_bytes
    }

    /// Returns vertical line metrics (ascent, descent, line gap) for `font_size` and `style`.
    pub fn line_metrics(&mut self, font_size: f32, style: FontStyle) -> LineMetrics {
        self.ensure_system_fonts_discovered();
        let px = font_size.clamp(1.0, 512.0);
        let preferred = self.preferred_slots(style);
        for slot in preferred {
            self.ensure_slot_loaded(slot);
            if let Some(ref loaded) = self.slots[slot.index()].loaded {
                if let Some(lm) = loaded.font.horizontal_line_metrics(px) {
                    return LineMetrics {
                        ascent: lm.ascent,
                        descent: lm.descent,
                        line_gap: lm.line_gap,
                    };
                }
            }
        }
        let scale = px / BITMAP_H as f32;
        LineMetrics {
            ascent: BITMAP_ASCENT * scale,
            descent: BITMAP_DESCENT * scale,
            line_gap: 0.0,
        }
    }

    /// Reorders a single logical line into visual left-to-right order using
    /// `unicode-bidi` and contextual Arabic shaping (verified against loaded font coverage).
    pub fn reorder_bidi_line(&mut self, line: &str, style: FontStyle) -> VisualLine {
        // Fast check before mutating/borrowing self.
        if !crate::bidi::contains_bidi_or_rtl(line) {
            return VisualLine {
                chars: line.chars().collect(),
                is_rtl: false,
            };
        }
        reorder_visual_line_with_shaping(line, |candidate| self.has_ttf_glyph(candidate, style))
    }

    /// Computes accurate wrapped text dimensions and lines.
    ///
    /// Matches `(width, height, lines)` utility signature for `kestrel-engine` / integrators.
    pub fn measure_text(
        &mut self,
        text: &str,
        font_size: f32,
        bold: bool,
        max_width: f32,
    ) -> (f32, f32, Vec<String>) {
        let measured = self.measure_text_styled(
            text,
            font_size,
            FontStyle::new(bold, false, false),
            0.0,
            max_width,
        );
        (measured.width, measured.height, measured.lines)
    }

    /// Computes styled wrapped text dimensions, line height, and lines.
    pub fn measure_text_styled(
        &mut self,
        text: &str,
        font_size: f32,
        style: FontStyle,
        line_height: f32,
        max_width: f32,
    ) -> MeasuredText {
        let px = font_size.clamp(1.0, 512.0);
        let eff_line_height = if line_height > 0.0 && line_height.is_finite() {
            line_height
        } else {
            px * 1.35
        };

        if text.is_empty() {
            return MeasuredText {
                width: 0.0,
                height: 0.0,
                line_height: eff_line_height,
                lines: Vec::new(),
            };
        }

        let wrap_width = if max_width > 0.0 && max_width.is_finite() {
            Some(max_width)
        } else {
            None
        };

        let mut lines: Vec<String> = Vec::new();
        let mut widest: f32 = 0.0;
        let space_w = self.char_advance(' ', px, style);

        for raw_para in text.split('\n') {
            if raw_para.is_empty() {
                lines.push(String::new());
                continue;
            }

            let Some(limit) = wrap_width else {
                let w = self.measure_single_line_width(raw_para, px, style);
                widest = widest.max(w);
                lines.push(raw_para.to_string());
                continue;
            };

            let mut current_line = String::new();
            let mut current_w: f32 = 0.0;

            for word in raw_para.split_whitespace() {
                let word_w = self.measure_single_line_width(word, px, style);

                if current_line.is_empty() {
                    if word_w <= limit {
                        current_line.push_str(word);
                        current_w = word_w;
                    } else {
                        // Break overly long words (e.g. URLs or CJK strings) at char boundaries.
                        self.push_broken_word(
                            word,
                            px,
                            style,
                            limit,
                            &mut lines,
                            &mut current_line,
                            &mut current_w,
                            &mut widest,
                        );
                    }
                } else if current_w + space_w + word_w <= limit {
                    current_line.push(' ');
                    current_line.push_str(word);
                    current_w += space_w + word_w;
                } else {
                    widest = widest.max(current_w);
                    lines.push(std::mem::take(&mut current_line));
                    current_w = 0.0;

                    if word_w <= limit {
                        current_line.push_str(word);
                        current_w = word_w;
                    } else {
                        self.push_broken_word(
                            word,
                            px,
                            style,
                            limit,
                            &mut lines,
                            &mut current_line,
                            &mut current_w,
                            &mut widest,
                        );
                    }
                }
            }

            if !current_line.is_empty() || raw_para.trim().is_empty() {
                widest = widest.max(current_w);
                lines.push(current_line);
            }
        }

        let total_height = (lines.len() as f32) * eff_line_height;
        MeasuredText {
            width: widest,
            height: total_height,
            line_height: eff_line_height,
            lines,
        }
    }

    /// Measures the advance width of a single unwrapped line in physical pixels.
    pub fn measure_single_line_width(&mut self, line: &str, px: f32, style: FontStyle) -> f32 {
        let mut width = 0.0f32;
        for ch in line.chars() {
            width += self.char_advance(ch, px, style);
        }
        width
    }

    /// Measures the advance width of a pre-reordered visual character slice.
    pub fn measure_visual_chars_width(&mut self, chars: &[char], px: f32, style: FontStyle) -> f32 {
        let mut width = 0.0f32;
        for &ch in chars {
            width += self.char_advance(ch, px, style);
        }
        width
    }

    /// Fast horizontal advance lookup for a single character (uses cache or `fontdue::Font::metrics`
    /// without rasterizing a bitmap).
    pub fn char_advance(&mut self, ch: char, font_size: f32, style: FontStyle) -> f32 {
        let px = font_size.clamp(1.0, 512.0);
        let key = GlyphCacheKey::new(ch, px, style);
        if let Some(cached) = self.glyph_cache.as_ref().and_then(|c| c.peek(&key)) {
            return cached.advance_width;
        }
        if let Some((font_ref, font_is_bold)) = self.resolve_ttf_font_for_char(ch, style) {
            let m = font_ref.metrics(ch, px);
            let adv = m.advance_width;
            return if style.bold && !font_is_bold {
                adv * 1.04
            } else {
                adv
            };
        }
        let adv = fallback_advance(ch, px, style.monospace);
        if style.bold {
            adv * 1.06
        } else {
            adv
        }
    }

    /// Returns a reference to the rasterized glyph bitmap in the LRU cache,
    /// rasterizing and caching it on first access.
    pub fn rasterize_glyph(
        &mut self,
        ch: char,
        font_size: f32,
        style: FontStyle,
    ) -> &CachedGlyph {
        let px = font_size.clamp(1.0, 512.0);
        let key = GlyphCacheKey::new(ch, px, style);

        if self.glyph_cache.as_ref().is_some_and(|c| c.contains(&key)) {
            self.cache_hits += 1;
            return self
                .glyph_cache
                .as_mut()
                .expect("checked is_some above")
                .get(&key)
                .expect("checked contains immediately above");
        }

        self.cache_misses += 1;
        let glyph = self.rasterize_glyph_uncached(ch, px, style);
        let new_bytes = glyph.coverage.len();

        let cap = self.glyph_cache_capacity;
        let cache = self
            .glyph_cache
            .get_or_insert_with(|| LruCache::with_hasher(cap, RandomState::default()));

        if let Some((_evicted_k, evicted_v)) = cache.push(key, glyph) {
            self.cached_glyph_bytes = self
                .cached_glyph_bytes
                .saturating_sub(evicted_v.coverage.len());
        }
        self.cached_glyph_bytes += new_bytes;

        cache
            .get(&key)
            .expect("just inserted glyph into LRU cache")
    }

    #[allow(clippy::too_many_arguments)]
    fn push_broken_word(
        &mut self,
        word: &str,
        px: f32,
        style: FontStyle,
        limit: f32,
        lines: &mut Vec<String>,
        current_line: &mut String,
        current_w: &mut f32,
        widest: &mut f32,
    ) {
        for ch in word.chars() {
            let cw = self.char_advance(ch, px, style);
            if !current_line.is_empty() && *current_w + cw > limit {
                *widest = widest.max(*current_w);
                lines.push(std::mem::take(current_line));
                *current_w = 0.0;
            }
            current_line.push(ch);
            *current_w += cw;
        }
    }

    fn rasterize_glyph_uncached(&mut self, ch: char, px: f32, style: FontStyle) -> CachedGlyph {
        if let Some((font, font_is_bold)) = self.resolve_ttf_font_for_char(ch, style) {
            let (metrics, mut coverage) = font.rasterize(ch, px);
            let mut width = metrics.width;
            let height = metrics.height;
            let mut advance = metrics.advance_width;

            // Synthesize subtle bold weight when a bold face wasn't available for this script.
            if style.bold && !font_is_bold && width > 0 && height > 0 {
                coverage = dilate_bold_horizontal(&coverage, width, height);
                width += 1;
                advance += (px * 0.04).clamp(0.5, 2.0);
            }

            return CachedGlyph {
                width,
                height,
                xmin: metrics.xmin,
                ymin: metrics.ymin,
                advance_width: advance,
                coverage,
            };
        }

        let fb = rasterize_fallback(ch, px, style.bold, style.monospace);
        CachedGlyph {
            width: fb.width,
            height: fb.height,
            xmin: fb.xmin,
            ymin: fb.ymin,
            advance_width: fb.advance_width,
            coverage: fb.coverage,
        }
    }

    fn has_ttf_glyph(&mut self, ch: char, style: FontStyle) -> bool {
        self.resolve_ttf_font_for_char(ch, style).is_some()
    }

    fn preferred_slots(&self, style: FontStyle) -> [FontSlot; 4] {
        match (style.monospace, style.bold, style.italic) {
            (true, true, _) => [
                FontSlot::MonospaceBold,
                FontSlot::Monospace,
                FontSlot::Bold,
                FontSlot::Regular,
            ],
            (true, false, _) => [
                FontSlot::Monospace,
                FontSlot::Regular,
                FontSlot::Bold,
                FontSlot::Italic,
            ],
            (false, true, true) => [
                FontSlot::BoldItalic,
                FontSlot::Bold,
                FontSlot::Italic,
                FontSlot::Regular,
            ],
            (false, true, false) => [
                FontSlot::Bold,
                FontSlot::Regular,
                FontSlot::BoldItalic,
                FontSlot::MonospaceBold,
            ],
            (false, false, true) => [
                FontSlot::Italic,
                FontSlot::Regular,
                FontSlot::BoldItalic,
                FontSlot::Bold,
            ],
            (false, false, false) => [
                FontSlot::Regular,
                FontSlot::Bold,
                FontSlot::Italic,
                FontSlot::Monospace,
            ],
        }
    }

    fn ensure_system_fonts_discovered(&mut self) {
        if self.system_fonts_discovered || !self.discover_system_fonts {
            return;
        }
        self.system_fonts_discovered = true;

        let regular_path = first_existing_path_capped(REGULAR_CANDIDATES, MAX_PRIMARY_FONT_BYTES);
        let bold_path = first_existing_path_capped(BOLD_CANDIDATES, MAX_PRIMARY_FONT_BYTES);
        let italic_path = first_existing_path_capped(ITALIC_CANDIDATES, MAX_PRIMARY_FONT_BYTES);
        let bold_italic_path =
            first_existing_path_capped(BOLD_ITALIC_CANDIDATES, MAX_PRIMARY_FONT_BYTES);
        let mono_path = first_existing_path_capped(MONO_CANDIDATES, MAX_PRIMARY_FONT_BYTES);
        let mono_bold_path =
            first_existing_path_capped(MONO_BOLD_CANDIDATES, MAX_PRIMARY_FONT_BYTES);

        let discovered = [
            regular_path,
            bold_path,
            italic_path,
            bold_italic_path,
            mono_path,
            mono_bold_path,
        ];

        let mut seen = HashSet::new();
        for (slot, cand) in self.slots.iter_mut().zip(discovered) {
            if let Some(ref existing) = slot.candidate_path {
                seen.insert(existing.clone());
            } else if slot.loaded.is_none() && !slot.attempted {
                if let Some(ref p) = cand {
                    seen.insert(p.clone());
                }
                slot.candidate_path = cand;
            }
        }

        for p in FALLBACK_CANDIDATES.iter().map(PathBuf::from) {
            if is_file_within_size_cap(&p, MAX_FALLBACK_FONT_BYTES) && seen.insert(p.clone()) {
                self.pending_fallback_paths.push(p);
            }
        }
        self.pending_fallback_paths.shrink_to_fit();
    }

    /// Finds the best loaded TrueType/OpenType font covering `ch`, lazily loading
    /// style slots or script fallback fonts only when needed.
    fn resolve_ttf_font_for_char(&mut self, ch: char, style: FontStyle) -> Option<(&Font, bool)> {
        self.ensure_system_fonts_discovered();
        let preferred = self.preferred_slots(style);

        // 1. Check preferred style slots (loading lazily on first use).
        let mut matched_slot_idx: Option<usize> = None;
        for slot in preferred {
            self.ensure_slot_loaded(slot);
            let idx = slot.index();
            if let Some(ref loaded) = self.slots[idx].loaded {
                if loaded.font.lookup_glyph_index(ch) != 0 {
                    matched_slot_idx = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = matched_slot_idx {
            let loaded = self.slots[idx].loaded.as_ref().expect("checked above");
            return Some((&loaded.font, loaded.is_bold));
        }

        // 2. Check already-loaded fallback fonts.
        let mut matched_fb_idx: Option<usize> = None;
        for (i, loaded) in self.fallback_fonts.iter().enumerate() {
            if loaded.font.lookup_glyph_index(ch) != 0 {
                matched_fb_idx = Some(i);
                break;
            }
        }
        if let Some(i) = matched_fb_idx {
            let loaded = &self.fallback_fonts[i];
            return Some((&loaded.font, loaded.is_bold));
        }

        // 3. Lazily load pending script fallback fonts one at a time until one covers `ch`,
        // strictly enforcing `MAX_FALLBACK_FONT_BYTES` (4 MiB) before reading from disk.
        while !self.pending_fallback_paths.is_empty() {
            let path = self.pending_fallback_paths.remove(0);
            if let Some(loaded) = load_font_file(&path, false, MAX_FALLBACK_FONT_BYTES) {
                let covers = loaded.font.lookup_glyph_index(ch) != 0;
                self.loaded_font_bytes += loaded.approx_bytes;
                self.fallback_fonts.push(loaded);
                if covers {
                    let last = self.fallback_fonts.last().expect("just pushed");
                    return Some((&last.font, last.is_bold));
                }
            }
        }

        None
    }

    fn ensure_slot_loaded(&mut self, slot: FontSlot) {
        let idx = slot.index();
        if self.slots[idx].attempted || self.slots[idx].loaded.is_some() {
            return;
        }
        self.slots[idx].attempted = true;
        let Some(ref path) = self.slots[idx].candidate_path else {
            return;
        };
        if let Some(loaded) = load_font_file(path, slot.is_bold(), MAX_PRIMARY_FONT_BYTES) {
            self.loaded_font_bytes += loaded.approx_bytes;
            self.slots[idx].loaded = Some(loaded);
        }
    }
}

impl Default for FontEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Applies 1-pixel horizontal dilation to synthesize bold weight on fallback glyphs.
fn dilate_bold_horizontal(coverage: &[u8], width: usize, height: usize) -> Vec<u8> {
    let out_w = width + 1;
    let mut out = vec![0u8; out_w * height];
    for y in 0..height {
        let src_row = &coverage[y * width..(y + 1) * width];
        let dst_row = &mut out[y * out_w..(y + 1) * out_w];
        for x in 0..width {
            let c = src_row[x];
            dst_row[x] = dst_row[x].max(c);
            // Slightly attenuated neighbor preserves crisp anti-aliased edges.
            let extra = ((c as u16 * 215) / 255) as u8;
            dst_row[x + 1] = dst_row[x + 1].max(extra);
        }
    }
    out
}

/// Returns `true` iff `path` is a non-empty regular file whose on-disk size is `<= max_bytes`.
/// Checks filesystem metadata WITHOUT reading any file contents.
fn is_file_within_size_cap(path: &Path, max_bytes: usize) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.len() > 0 && meta.len() <= max_bytes as u64,
        Err(_) => false,
    }
}

fn load_font_file(path: &Path, is_bold: bool, max_bytes: usize) -> Option<LoadedFont> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) => {
            trace!(path = %path.display(), error = %err, "skipping unreadable font path");
            return None;
        }
    };
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    if meta.len() > max_bytes as u64 {
        debug!(
            path = %path.display(),
            file_bytes = meta.len(),
            max_bytes,
            "skipping oversized system font before read to protect mobile RAM"
        );
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            trace!(path = %path.display(), error = %err, "skipping unreadable font path");
            return None;
        }
    };
    let approx_bytes = bytes.len();
    if approx_bytes == 0 || approx_bytes > max_bytes {
        debug!(
            path = %path.display(),
            file_bytes = approx_bytes,
            max_bytes,
            "skipping oversized system font after read"
        );
        return None;
    }
    match Font::from_bytes(bytes, FontSettings::default()) {
        Ok(font) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("system-font")
                .to_string();
            debug!(font = %name, bytes = approx_bytes, "loaded system font");
            Some(LoadedFont {
                name,
                font,
                is_bold,
                approx_bytes,
                disk_path: Some(path.to_path_buf()),
            })
        }
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to parse system font");
            None
        }
    }
}

fn first_existing_path_capped(candidates: &[&str], max_bytes: usize) -> Option<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| is_file_within_size_cap(p, max_bytes))
}

// Ordered system font discovery tables: Android first, then Linux, then macOS.
const REGULAR_CANDIDATES: &[&str] = &[
    // Android (Roboto-Regular ~300 KB, NotoSans-Regular ~500 KB)
    "/system/fonts/Roboto-Regular.ttf",
    "/system/fonts/NotoSans-Regular.ttf",
    "/system/fonts/DroidSans.ttf",
    // Linux (DejaVuSans covers Latin + Turkish + Cyrillic + Greek + Arabic + Hebrew in 742 KB!)
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Arial.ttf",
];

const BOLD_CANDIDATES: &[&str] = &[
    // Android
    "/system/fonts/Roboto-Bold.ttf",
    "/system/fonts/NotoSans-Bold.ttf",
    "/system/fonts/DroidSans-Bold.ttf",
    // Linux
    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
];

const ITALIC_CANDIDATES: &[&str] = &[
    // Android
    "/system/fonts/Roboto-Italic.ttf",
    "/system/fonts/NotoSans-Italic.ttf",
    // Linux
    "/usr/share/fonts/truetype/noto/NotoSans-Italic.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Italic.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansOblique.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Arial Italic.ttf",
];

const BOLD_ITALIC_CANDIDATES: &[&str] = &[
    // Android
    "/system/fonts/Roboto-BoldItalic.ttf",
    "/system/fonts/NotoSans-BoldItalic.ttf",
    // Linux
    "/usr/share/fonts/truetype/noto/NotoSans-BoldItalic.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-BoldItalic.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBoldOblique.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-BoldOblique.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Arial Bold Italic.ttf",
];

const MONO_CANDIDATES: &[&str] = &[
    // Android
    "/system/fonts/DroidSansMono.ttf",
    "/system/fonts/RobotoMono-Regular.ttf",
    "/system/fonts/CutiveMono.ttf",
    // Linux
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
    "/usr/share/fonts/truetype/freefont/FreeMono.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Courier New.ttf",
];

const MONO_BOLD_CANDIDATES: &[&str] = &[
    // Android
    "/system/fonts/RobotoMono-Bold.ttf",
    // Linux
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeMonoBold.ttf",
    // macOS
    "/System/Library/Fonts/Supplemental/Courier New Bold.ttf",
];

const FALLBACK_CANDIDATES: &[&str] = &[
    // Android lightweight per-script fallbacks (all <= 500 KB).
    // Massive 15–40 MiB CJK/universal packs (e.g. NotoSansCJK-Regular.ttc, oversized
    // DroidSansFallback.ttf) are intentionally omitted/blocked by MAX_FALLBACK_FONT_BYTES.
    "/system/fonts/NotoNaskhArabic-Regular.ttf",
    "/system/fonts/NotoSansArabic-Regular.ttf",
    "/system/fonts/NotoSansHebrew-Regular.ttf",
    "/system/fonts/NotoSansDevanagari-Regular.ttf",
    // Linux lightweight multilingual fallbacks (all checked <= MAX_FALLBACK_FONT_BYTES)
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
    "/usr/share/fonts/opentype/tlwg/Loma.otf",
    "/usr/share/fonts/opentype/ipafont-gothic/ipagp.ttf",
    "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
    "/usr/share/fonts/opentype/unifont/unifont.otf",
];
