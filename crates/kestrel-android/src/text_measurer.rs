//! Adapter bridging `kestrel-render`'s `FontEngine` (`fontdue` + fallback bitmap font)
//! to `kestrel-engine`'s `TextMeasurer` trait for accurate mobile line wrapping.

use kestrel_engine::TextMeasurer;
use kestrel_render::{FontEngine, FontStyle};
use parking_lot::Mutex;

/// Thread-safe [`TextMeasurer`] backed by [`kestrel_render::FontEngine`].
///
/// Uses `fontdue` glyph advance metrics (without rasterizing bitmaps) so Taffy layout
/// line wrapping matches the rendered pixels in [`kestrel_render::KestrelRenderer`]
/// across Latin, Turkish (`ÇçĞğİıÖöŞşÜü`), Cyrillic, Arabic/Hebrew, and CJK text.
pub struct FontTextMeasurer {
    fonts: Mutex<FontEngine>,
}

impl FontTextMeasurer {
    /// Creates a strictly lazy measurer backed by [`FontEngine::new_lazy`] (**0 bytes idle RAM**
    /// until the first text measurement occurs).
    pub fn new_lazy() -> Self {
        Self {
            fonts: Mutex::new(FontEngine::new_lazy(64)),
        }
    }

    /// Creates a new measurer backed by system/fallback fonts with a tiny glyph cache
    /// (measurement only inspects advance metrics and does not rasterize bitmaps).
    pub fn new() -> Self {
        Self {
            fonts: Mutex::new(FontEngine::with_cache_capacity(64)),
        }
    }

    /// Creates a measurer backed strictly by the embedded fallback font (deterministic tests).
    pub fn fallback_only() -> Self {
        Self {
            fonts: Mutex::new(FontEngine::new_fallback_only(64)),
        }
    }

    /// Returns the estimated heap footprint of loaded font tables inside this measurer.
    pub fn estimated_memory_bytes(&self) -> usize {
        self.fonts.lock().estimated_memory_bytes()
    }

    /// Trims cached glyph/font tables under memory pressure.
    ///
    /// When `drop_all_fonts` is `true`, releases every disk-backed font table back to `0` bytes.
    pub fn trim_memory(&self, drop_all_fonts: bool) {
        let mut engine = self.fonts.lock();
        if drop_all_fonts {
            engine.release_all_disk_fonts();
        } else {
            engine.trim_memory(true);
        }
    }
}

impl Default for FontTextMeasurer {
    fn default() -> Self {
        Self::new_lazy()
    }
}

impl TextMeasurer for FontTextMeasurer {
    fn measure_width(&self, text: &str, font_size: f32, font_weight: u16, monospace: bool) -> f32 {
        if text.is_empty() || !font_size.is_finite() || font_size <= 0.0 {
            return 0.0;
        }
        let style = FontStyle::from_display_params(font_weight, false, monospace);
        let mut engine = self.fonts.lock();
        engine.measure_single_line_width(text, font_size, style)
    }

    fn estimated_memory_bytes(&self) -> usize {
        self.fonts.lock().estimated_memory_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_measurer_starts_at_zero_bytes_and_measures_turkish_and_monospace() {
        let measurer = FontTextMeasurer::new_lazy();
        assert_eq!(
            measurer.estimated_memory_bytes(),
            0,
            "lazy text measurer must consume 0 font bytes before first measurement"
        );
        assert_eq!(measurer.measure_width("", 16.0, 400, false), 0.0);
        assert_eq!(measurer.measure_width("abc", 0.0, 400, false), 0.0);
        assert_eq!(measurer.measure_width("abc", f32::NAN, 400, false), 0.0);

        let w_tr = measurer.measure_width("İstanbul Şanlıurfa ğüşıöç", 16.0, 400, false);
        let w_tr_large = measurer.measure_width("İstanbul Şanlıurfa ğüşıöç", 32.0, 400, false);
        let w_mono = measurer.measure_width("kestrel_01", 16.0, 400, true);

        assert!(w_tr > 80.0, "expected realistic Turkish advance width, got {w_tr}");
        assert!(w_tr_large > w_tr * 1.5, "32px should be significantly wider than 16px");
        assert!(w_mono > 50.0, "monospace advance width should be positive");

        measurer.trim_memory(true);
        assert_eq!(measurer.estimated_memory_bytes(), 0);
    }
}
