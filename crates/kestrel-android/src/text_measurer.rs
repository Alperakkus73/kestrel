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
}

impl Default for FontTextMeasurer {
    fn default() -> Self {
        Self::new()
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_turkish_bold_monospace_and_edge_cases() {
        let measurer = FontTextMeasurer::new();
        assert_eq!(measurer.measure_width("", 16.0, 400, false), 0.0);
        assert_eq!(measurer.measure_width("abc", 0.0, 400, false), 0.0);
        assert_eq!(measurer.measure_width("abc", f32::NAN, 400, false), 0.0);

        let w_tr = measurer.measure_width("İstanbul Şanlıurfa ğüşıöç", 16.0, 400, false);
        let w_tr_large = measurer.measure_width("İstanbul Şanlıurfa ğüşıöç", 32.0, 400, false);
        let w_mono = measurer.measure_width("kestrel_01", 16.0, 400, true);

        assert!(w_tr > 80.0, "expected realistic Turkish advance width, got {w_tr}");
        assert!(w_tr_large > w_tr * 1.5, "32px should be significantly wider than 16px");
        assert!(w_mono > 50.0, "monospace advance width should be positive");
    }
}
