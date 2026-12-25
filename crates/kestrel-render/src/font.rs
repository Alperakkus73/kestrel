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

    fn with_candidate(path: Option<PathBuf>) -> Self {
        Self {
            candidate_path: path,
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
    glyph_cache: LruCache<GlyphCacheKey, CachedGlyph, RandomState>,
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

    /// Creates a `FontEngine` with automatic system font discovery and custom glyph cache capacity.
    pub fn with_cache_capacity(capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("capacity >= 1");

        let regular_path = first_existing_path(REGULAR_CANDIDATES);
        let bold_path = first_existing_path(BOLD_CANDIDATES);
        let italic_path = first_existing_path(ITALIC_CANDIDATES);
        let bold_italic_path = first_existing_path(BOLD_ITALIC_CANDIDATES);
        let mono_path = first_existing_path(MONO_CANDIDATES);
        let mono_bold_path = first_existing_path(MONO_BOLD_CANDIDATES);

        let mut seen = HashSet::new();
        for p in [
            &regular_path,
            &bold_path,
            &italic_path,
            &bold_italic_path,
            &mono_path,
            &mono_bold_path,
        ]
        .into_iter()
        .flatten()
        {
            seen.insert(p.clone());
        }

        let pending_fallback_paths: Vec<PathBuf> = FALLBACK_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_file() && seen.insert(p.clone()))
            .collect();

        let mut engine = Self {
            slots: [
                LazySlot::with_candidate(regular_path),
                LazySlot::with_candidate(bold_path),
                LazySlot::with_candidate(italic_path),
                LazySlot::with_candidate(bold_italic_path),
                LazySlot::with_candidate(mono_path),
                LazySlot::with_candidate(mono_bold_path),
            ],
            fallback_fonts: Vec::new(),
            pending_fallback_paths,
            glyph_cache: LruCache::with_hasher(cap, RandomState::default()),
            cache_hits: 0,
            cache_misses: 0,
            cached_glyph_bytes: 0,
            loaded_font_bytes: 0,
        };

        // Eagerly load only the primary regular font (~400-750 KB, <3 ms) so startup is instant.
        engine.ensure_slot_loaded(FontSlot::Regular);
        engine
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
            glyph_cache: LruCache::with_hasher(cap, RandomState::default()),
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
        });
        self.slots[idx].attempted = true;
        self.clear_cache();
        Ok(())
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
        });
        self.clear_cache();
        Ok(())
    }

    /// Returns `true` if at least one TrueType/OpenType system or registered font is available.
    pub fn has_system_fonts(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.loaded.is_some() || s.candidate_path.is_some())
            || !self.fallback_fonts.is_empty()
            || !self.pending_fallback_paths.is_empty()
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

    /// Clears the glyph bitmap LRU cache (useful under extreme mobile memory pressure).
    pub fn clear_cache(&mut self) {
        self.glyph_cache.clear();
        self.cached_glyph_bytes = 0;
    }

    /// Returns telemetry counters for the LRU glyph bitmap cache.
    pub fn cache_stats(&self) -> GlyphCacheStats {
        GlyphCacheStats {
            hits: self.cache_hits,
            misses: self.cache_misses,
            entries: self.glyph_cache.len(),
            capacity: self.glyph_cache.cap().get(),
            cached_bytes: self.cached_glyph_bytes,
        }
    }

    /// Estimates heap memory used by loaded fonts and cached glyph bitmaps.
    pub fn estimated_memory_bytes(&self) -> usize {
        self.loaded_font_bytes + self.cached_glyph_bytes
    }

    /// Returns vertical line metrics (ascent, descent, line gap) for `font_size` and `style`.
    pub fn line_metrics(&mut self, font_size: f32, style: FontStyle) -> LineMetrics {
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
        if let Some(cached) = self.glyph_cache.peek(&key) {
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

        if self.glyph_cache.contains(&key) {
            self.cache_hits += 1;
            return self
                .glyph_cache
                .get(&key)
                .expect("checked contains immediately above");
        }

        self.cache_misses += 1;
        let glyph = self.rasterize_glyph_uncached(ch, px, style);
        let new_bytes = glyph.coverage.len();

        if let Some((_evicted_k, evicted_v)) = self.glyph_cache.push(key, glyph) {
            self.cached_glyph_bytes = self
                .cached_glyph_bytes
                .saturating_sub(evicted_v.coverage.len());
        }
        self.cached_glyph_bytes += new_bytes;

        self.glyph_cache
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

    /// Finds the best loaded TrueType/OpenType font covering `ch`, lazily loading
    /// style slots or script fallback fonts only when needed.
    fn resolve_ttf_font_for_char(&mut self, ch: char, style: FontStyle) -> Option<(&Font, bool)> {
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

        // 3. Lazily load pending script fallback fonts one at a time until one covers `ch`.
        while !self.pending_fallback_paths.is_empty() {
            let path = self.pending_fallback_paths.remove(0);
            if let Some(loaded) = load_font_file(&path, false) {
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
        if let Some(loaded) = load_font_file(path, slot.is_bold()) {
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

fn load_font_file(path: &Path, is_bold: bool) -> Option<LoadedFont> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            trace!(path = %path.display(), error = %err, "skipping unreadable font path");
            return None;
        }
    };
    let approx_bytes = bytes.len();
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
            })
        }
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to parse system font");
            None
        }
    }
}

fn first_existing_path(candidates: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

// Ordered system font discovery tables: Android first, then Linux, then macOS.
const REGULAR_CANDIDATES: &[&str] = &[
    // Android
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
    // Android multilingual fallbacks
    "/system/fonts/NotoNaskhArabic-Regular.ttf",
    "/system/fonts/NotoSansArabic-Regular.ttf",
    "/system/fonts/NotoSansHebrew-Regular.ttf",
    "/system/fonts/NotoSansDevanagari-Regular.ttf",
    "/system/fonts/DroidSansFallback.ttf",
    "/system/fonts/NotoSansCJK-Regular.ttc",
    // Linux multilingual fallbacks
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
    "/usr/share/fonts/opentype/ipafont-gothic/ipagp.ttf",
    "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
    "/usr/share/fonts/opentype/tlwg/Loma.otf",
    "/usr/share/fonts/opentype/unifont/unifont.otf",
];
