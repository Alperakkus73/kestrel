//! Kestrel pure-Rust 2D mobile renderer:
//! - **Viewport-Culled 2D Vector Rasterizer** ([`KestrelRenderer`], implementing [`FrameRasterizer`])
//!   powered by `tiny-skia` SIMD with nested `PushClip`/`PopClip` clipping, cubic-Bezier
//!   `BorderRadius`, DPR + pinch-to-zoom scaling, and PNG export helpers.
//! - **Multilingual & Turkish-Perfect Typography** ([`FontEngine`]) powered by `fontdue` +
//!   `unicode-bidi` with Linux/Android system font discovery, zero-dependency embedded fallback
//!   bitmap font, Arabic/Hebrew/Persian RTL BiDi reordering, and a bounded LRU glyph cache.
//! - **Budgeted Pure-Rust Image Decoder & LRU Cache** ([`ImageCache`]) powered by `image`
//!   (PNG, JPEG, WebP, GIF, ICO, BMP) with automatic viewport-width downscaling and strict
//!   mobile decoded-image RAM budgeting.

pub mod bidi;
pub mod fallback_font;
pub mod font;
pub mod image_cache;
pub mod rasterizer;

pub use bidi::{contains_bidi_or_rtl, reorder_visual_line, VisualLine};
pub use font::{
    CachedGlyph, FontEngine, FontSlot, FontStyle, GlyphCacheKey, GlyphCacheStats, LineMetrics,
    MeasuredText, DEFAULT_GLYPH_CACHE_CAPACITY, MAX_FALLBACK_FONT_BYTES, MAX_PRIMARY_FONT_BYTES,
    MOBILE_GLYPH_CACHE_CAPACITY,
};
pub use image_cache::{
    premultiply_rgba_in_place, unpremultiply_rgba_in_place, ImageCache, ImageCacheStats,
    DEFAULT_IMAGE_CACHE_MAX_BYTES, MOBILE_IMAGE_CACHE_MAX_BYTES,
};
pub use kestrel_types::{
    Color, DisplayCommand, DisplayList, FrameRasterizer, ImageData, ImageStore, KestrelError,
    KestrelResult, Rect, RenderedFrame, Viewport,
};
pub use rasterizer::{
    encode_frame_png, save_frame_png, save_rgba_png, ImageFilterMode, KestrelRenderer,
    RenderStats, RendererConfig, MOBILE_MAX_SOFTWARE_DPR,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::Instant;

    fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    }

    fn count_non_bg_pixels(rgba: &[u8], bg: [u8; 4]) -> usize {
        rgba.chunks_exact(4).filter(|px| *px != bg).count()
    }

    fn encode_test_image(width: u32, height: u32, color: [u8; 4], fmt: image::ImageFormat) -> Vec<u8> {
        let mut img = image::RgbaImage::new(width, height);
        for px in img.pixels_mut() {
            *px = image::Rgba(color);
        }
        let mut buf = Vec::new();
        if fmt == image::ImageFormat::Jpeg {
            let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
            rgb.write_to(&mut Cursor::new(&mut buf), fmt)
                .expect("encode jpeg");
        } else {
            img.write_to(&mut Cursor::new(&mut buf), fmt)
                .expect("encode image");
        }
        buf
    }

    #[test]
    fn types_are_send_for_android_jni_session() {
        fn assert_send<T: Send>() {}
        assert_send::<KestrelRenderer>();
        assert_send::<FontEngine>();
        assert_send::<ImageCache>();
    }

    #[test]
    fn fill_rect_and_border_radius_exact_pixel_verification() {
        let vp = Viewport::new(200, 120, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        // Exact solid FillRect at (10, 10, 60, 40)
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(10.0, 10.0, 60.0, 40.0),
            color: Color::rgb(220, 40, 60),
        });

        // Rounded rectangle at (90, 10, 80, 60) with radius 20 on all corners + stroke
        dl.push(DisplayCommand::BorderRadius {
            rect: Rect::new(90.0, 10.0, 80.0, 60.0),
            radii: [20.0, 20.0, 20.0, 20.0],
            fill: Some(Color::rgb(26, 115, 232)),
            stroke: Some((Color::rgb(10, 40, 90), 2.0)),
        });

        // Crisp StrokeRect at (10, 70, 50, 30)
        dl.push(DisplayCommand::StrokeRect {
            rect: Rect::new(10.0, 70.0, 50.0, 30.0),
            color: Color::rgb(34, 139, 34),
            width: 3.0,
        });

        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("rasterize frame");

        assert_eq!(frame.width, 200);
        assert_eq!(frame.height, 120);
        assert_eq!(frame.rgba.len(), 200 * 120 * 4);

        // Background pixel outside shapes
        assert_eq!(pixel_at(&frame.rgba, 200, 2, 2), [255, 255, 255, 255]);

        // Exact FillRect interior and boundary
        assert_eq!(pixel_at(&frame.rgba, 200, 10, 10), [220, 40, 60, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 40, 30), [220, 40, 60, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 69, 49), [220, 40, 60, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 70, 30), [255, 255, 255, 255]);

        // BorderRadius interior must be exact fill blue
        assert_eq!(pixel_at(&frame.rgba, 200, 130, 40), [26, 115, 232, 255]);
        // Outer corner pixel (90, 10) must be rounded off (still white background!)
        assert_eq!(pixel_at(&frame.rgba, 200, 90, 10), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 169, 10), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 90, 69), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 169, 69), [255, 255, 255, 255]);
        // Top-middle edge of BorderRadius should show stroke color
        assert_eq!(pixel_at(&frame.rgba, 200, 130, 10), [10, 40, 90, 255]);

        // StrokeRect top border & hollow interior
        assert_eq!(pixel_at(&frame.rgba, 200, 25, 70), [34, 139, 34, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 25, 72), [34, 139, 34, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 25, 85), [255, 255, 255, 255]);

        // Trait method FrameRasterizer::rasterize must match identical RGBA bytes
        let trait_rgba = renderer
            .rasterize(&dl, &ImageStore::new(), 0.0, 0.0)
            .expect("trait rasterize");
        assert_eq!(trait_rgba, frame.rgba);
    }

    #[test]
    fn turkish_and_rtl_arabic_text_render_non_zero_pixels_and_cache_hits() {
        let vp = Viewport::new(420, 220, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        // Turkish pangram + city names with all special Turkish characters
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(16.0, 16.0, 380.0, 50.0),
            text: "İstanbul, Şanlıurfa, ğüşıöç ĞÜŞİÖÇ".into(),
            color: Color::TEXT_PRIMARY,
            font_size: 20.0,
            font_weight: 700,
            italic: false,
            underline: true,
            monospace: false,
            line_height: 28.0,
        });

        // RTL Arabic + mixed numbers
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(16.0, 80.0, 380.0, 50.0),
            text: "مرحبا بالعالم في متصفح كيستريل 2026".into(),
            color: Color::rgb(20, 60, 140),
            font_size: 22.0,
            font_weight: 400,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 30.0,
        });

        // Cyrillic + monospace
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(16.0, 145.0, 380.0, 40.0),
            text: "Привет мир — Kestrel Engine".into(),
            color: Color::BLACK,
            font_size: 16.0,
            font_weight: 400,
            italic: false,
            underline: false,
            monospace: true,
            line_height: 22.0,
        });

        let mut renderer = KestrelRenderer::new();
        let frame1 = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("first text frame");

        // Verify Turkish band (y: 10..70) has plenty of ink pixels
        let turkish_ink: usize = (10..70)
            .flat_map(|y| (10..400).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel_at(&frame1.rgba, 420, x, y) != [255, 255, 255, 255])
            .count();
        assert!(
            turkish_ink > 400,
            "Turkish text should render substantial glyph pixels, got {turkish_ink}"
        );

        // Verify Arabic RTL band (y: 75..135) has plenty of ink pixels
        let arabic_ink: usize = (75..135)
            .flat_map(|y| (10..400).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel_at(&frame1.rgba, 420, x, y) != [255, 255, 255, 255])
            .count();
        assert!(
            arabic_ink > 250,
            "RTL Arabic text should render substantial glyph pixels, got {arabic_ink}"
        );

        // Verify Cyrillic monospace band (y: 140..195) has ink pixels
        let cyrillic_ink: usize = (140..195)
            .flat_map(|y| (10..400).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel_at(&frame1.rgba, 420, x, y) != [255, 255, 255, 255])
            .count();
        assert!(
            cyrillic_ink > 150,
            "Cyrillic text should render glyph pixels, got {cyrillic_ink}"
        );

        // Second identical frame must hit the LRU glyph cache with ZERO new misses!
        let _frame2 = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("second text frame");
        let stats2 = renderer.last_frame_stats();
        assert!(
            stats2.glyph_cache_hits > 40,
            "second frame should have glyph cache hits, got {}",
            stats2.glyph_cache_hits
        );
        assert_eq!(
            stats2.glyph_cache_misses, 0,
            "second identical frame must have zero glyph cache misses"
        );

        // Verify BiDi reordering reverses RTL logical order into visual order
        let visual = renderer
            .font_engine_mut()
            .reorder_bidi_line("سلام 123", FontStyle::default());
        assert!(visual.is_rtl);
        assert!(!visual.chars.is_empty());
        // In RTL paragraph, Latin/digits "123" appear visually on the left of the Arabic word.
        let pos_1 = visual.chars.iter().position(|&c| c == '1').expect("digit 1");
        let pos_3 = visual.chars.iter().position(|&c| c == '3').expect("digit 3");
        assert!(pos_1 < pos_3, "digits inside RTL remain LTR internally");
        assert!(pos_3 < visual.chars.len() - 1, "digits appear left of RTL text");
    }

    #[test]
    fn embedded_fallback_font_renders_turkish_with_zero_system_fonts() {
        let vp = Viewport::new(320, 80, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(10.0, 16.0, 300.0, 48.0),
            text: "İstanbul Şanlıurfa ğüşıöç!".into(),
            color: Color::BLACK,
            font_size: 20.0,
            font_weight: 700,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 26.0,
        });

        let mut renderer = KestrelRenderer::with_fallback_font_only(RendererConfig::default());
        assert!(!renderer.font_engine().has_system_fonts());

        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("fallback render");
        let ink = count_non_bg_pixels(&frame.rgba, [255, 255, 255, 255]);
        assert!(
            ink > 300,
            "embedded fallback font must render visible Turkish glyphs, got {ink}"
        );
    }

    #[test]
    fn push_clip_and_pop_clip_strictly_constrain_pixels() {
        let vp = Viewport::new(120, 120, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        // Outer clip: [20, 80) x [20, 80)
        dl.push(DisplayCommand::PushClip {
            rect: Rect::new(20.0, 20.0, 60.0, 60.0),
        });
        // Nested inner clip: [30, 70) x [30, 70)
        dl.push(DisplayCommand::PushClip {
            rect: Rect::new(30.0, 30.0, 40.0, 40.0),
        });

        // Full-screen red FillRect -> must only paint inside [30, 70) x [30, 70)
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(0.0, 0.0, 120.0, 120.0),
            color: Color::rgb(255, 0, 0),
        });
        // Rounded rect extending outside inner clip -> must also stay clipped to [30, 70)
        dl.push(DisplayCommand::BorderRadius {
            rect: Rect::new(10.0, 10.0, 100.0, 100.0),
            radii: [16.0; 4],
            fill: Some(Color::rgb(0, 100, 255)),
            stroke: None,
        });
        // Text extending across the entire width -> must stay strictly clipped to [30, 70)
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(0.0, 35.0, 120.0, 30.0),
            text: "CLIPPED TEXT TEST 123456".into(),
            color: Color::BLACK,
            font_size: 16.0,
            font_weight: 700,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 20.0,
        });

        dl.push(DisplayCommand::PopClip);
        dl.push(DisplayCommand::PopClip);

        // After popping both clips, a green square at (90, 90, 20, 20) MUST draw freely.
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(90.0, 90.0, 20.0, 20.0),
            color: Color::rgb(0, 200, 0),
        });

        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("clip test render");

        // Every pixel outside [30..70, 30..70] AND outside [90..110, 90..110] MUST remain pure white!
        for y in 0..120u32 {
            for x in 0..120u32 {
                let in_inner_clip = (30..70).contains(&x) && (30..70).contains(&y);
                let in_post_pop_box = (90..110).contains(&x) && (90..110).contains(&y);
                if !in_inner_clip && !in_post_pop_box {
                    assert_eq!(
                        pixel_at(&frame.rgba, 120, x, y),
                        [255, 255, 255, 255],
                        "pixel ({x}, {y}) escaped PushClip boundary!"
                    );
                }
            }
        }

        // Inside inner clip should have non-white content (blue fill + black clipped glyphs)
        assert_ne!(pixel_at(&frame.rgba, 120, 50, 50), [255, 255, 255, 255]);
        // Post-PopClip box should be exact green
        assert_eq!(pixel_at(&frame.rgba, 120, 100, 100), [0, 200, 0, 255]);
    }

    #[test]
    fn viewport_culling_skips_10000_offscreen_commands_under_5ms() {
        let vp = Viewport::new(390, 844, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        // 2 visible commands in the viewport
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(10.0, 20.0, 200.0, 40.0),
            color: Color::LINK_BLUE,
        });
        dl.push(DisplayCommand::StrokeRect {
            rect: Rect::new(10.0, 80.0, 200.0, 48.0),
            color: Color::TEXT_SECONDARY,
            width: 2.0,
        });

        // 10,000 offscreen commands (half far below viewport, half far above scroll_y = 0)
        for i in 0..10_000u32 {
            let y = if i % 2 == 0 {
                2_000.0 + (i as f32) * 20.0
            } else {
                -2_000.0 - (i as f32) * 20.0
            };
            dl.push(DisplayCommand::FillRect {
                rect: Rect::new(0.0, y, 390.0, 16.0),
                color: Color::rgb(120, 120, 120),
            });
        }

        let mut renderer = KestrelRenderer::new();
        // Warm up framebuffer allocation once so we measure steady-state scroll/paint speed.
        let _warmup = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("warmup");

        let mut best_ms = f64::INFINITY;
        for _ in 0..5 {
            let t0 = Instant::now();
            let _frame = renderer
                .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
                .expect("culling bench");
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            best_ms = best_ms.min(ms);
        }
        let stats = renderer.last_frame_stats();
        eprintln!(
            "[culling bench] 10,000 offscreen + 2 visible cmds: best={best_ms:.3} ms (drawn={}, culled={})",
            stats.drawn_commands, stats.culled_commands
        );

        assert_eq!(stats.total_commands, 10_002);
        assert_eq!(stats.drawn_commands, 2);
        assert_eq!(stats.culled_commands, 10_000);
        assert!(
            best_ms < 5.0,
            "10,000 offscreen commands must cull and render in <5 ms, best took {best_ms:.3} ms"
        );

        // Scrolling down to y=2000 must dynamically cull top commands and draw newly visible ones!
        let scrolled = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 2_000.0, 1.0)
            .expect("scrolled render");
        let scroll_stats = renderer.last_frame_stats();
        assert!(scroll_stats.drawn_commands > 10);
        assert!(scroll_stats.culled_commands > 9_900);
        assert_eq!(pixel_at(&scrolled.rgba, 390, 50, 5), [120, 120, 120, 255]);
    }

    #[test]
    fn image_cache_decodes_formats_downscales_and_enforces_strict_byte_cap() {
        // 1. Multi-format pure-Rust decoding (PNG, JPEG, WebP, GIF, BMP, ICO)
        let png_bytes = encode_test_image(32, 16, [255, 0, 0, 128], image::ImageFormat::Png);
        let jpg_bytes = encode_test_image(32, 16, [0, 200, 50, 255], image::ImageFormat::Jpeg);
        let bmp_bytes = encode_test_image(16, 16, [10, 20, 240, 255], image::ImageFormat::Bmp);
        let gif_bytes = encode_test_image(16, 16, [200, 100, 50, 255], image::ImageFormat::Gif);
        let webp_bytes = encode_test_image(16, 16, [50, 150, 250, 255], image::ImageFormat::WebP);
        let ico_bytes = encode_test_image(16, 16, [100, 200, 100, 255], image::ImageFormat::Ico);

        // Verify premultiplication on semi-transparent PNG ([255, 0, 0, 128] -> [128, 0, 0, 128])
        let decoded_png = ImageCache::decode_bytes(&png_bytes, None).expect("decode png");
        assert_eq!(decoded_png.width, 32);
        assert_eq!(decoded_png.height, 16);
        assert_eq!(&decoded_png.rgba[0..4], &[128, 0, 0, 128]);

        assert!(ImageCache::decode_bytes(&jpg_bytes, None).is_ok());
        assert!(ImageCache::decode_bytes(&bmp_bytes, None).is_ok());
        assert!(ImageCache::decode_bytes(&gif_bytes, None).is_ok());
        assert!(ImageCache::decode_bytes(&webp_bytes, None).is_ok());
        assert!(ImageCache::decode_bytes(&ico_bytes, None).is_ok());

        // 2. Oversized image automatic downscaling to mobile viewport width
        let huge_png = encode_test_image(800, 400, [40, 80, 160, 255], image::ImageFormat::Png);
        let scaled = ImageCache::decode_bytes(&huge_png, Some(200)).expect("downscale");
        assert_eq!(scaled.width, 200);
        assert_eq!(scaled.height, 100);
        assert_eq!(scaled.rgba.len(), 200 * 100 * 4);

        // 3. Strict byte-budget LRU eviction test
        // Each 16x16 RGBA image = 1,024 bytes. Cap = 2,500 bytes -> holds at most 2 images!
        let mut cache = ImageCache::new(2_500);
        let img1 = ImageData {
            width: 16,
            height: 16,
            rgba: vec![255; 1_024],
        };
        let img2 = ImageData {
            width: 16,
            height: 16,
            rgba: vec![128; 1_024],
        };
        let img3 = ImageData {
            width: 16,
            height: 16,
            rgba: vec![64; 1_024],
        };

        assert!(cache.insert("img1", img1));
        assert!(cache.insert("img2", img2));
        assert_eq!(cache.current_bytes(), 2_048);
        assert!(cache.current_bytes() <= cache.max_bytes());

        // Touch img1 so img2 becomes least-recently-used.
        assert!(cache.get("img1").is_some());

        // Inserting img3 must evict img2 (not img1!) and stay strictly <= 2,500 bytes.
        assert!(cache.insert("img3", img3));
        assert!(cache.current_bytes() <= cache.max_bytes());
        assert_eq!(cache.current_bytes(), 2_048);
        assert!(cache.contains("img1"));
        assert!(!cache.contains("img2"));
        assert!(cache.contains("img3"));
        assert_eq!(cache.stats().evictions, 1);

        // Oversized single entry (> max_bytes) must NOT breach budget.
        let oversized = ImageData {
            width: 64,
            height: 64,
            rgba: vec![1; 64 * 64 * 4],
        };
        assert!(!cache.insert("too-big", oversized));
        assert!(cache.current_bytes() <= cache.max_bytes());
    }

    #[test]
    fn draw_image_aspect_ratio_clipping_and_png_export_roundtrip() {
        let vp = Viewport::new(160, 120, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        // Create a 20x10 solid cyan PNG and decode via ImageCache
        let cyan_png = encode_test_image(20, 10, [0, 180, 220, 255], image::ImageFormat::Png);
        let decoded = ImageCache::decode_bytes(&cyan_png, None).expect("decode cyan png");
        let mut store = ImageStore::new();
        store.insert("hero".into(), decoded);

        // Draw into a 100x100 square box -> aspect ratio 2:1 fits as 100x50 centered vertically (y: 35..85)
        dl.push(DisplayCommand::DrawImage {
            rect: Rect::new(10.0, 10.0, 100.0, 100.0),
            image_key: "hero".into(),
            alt: "Hero".into(),
            natural_width: 20,
            natural_height: 10,
        });

        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &store, vp, 0.0, 1.0)
            .expect("render image frame");

        // Center of box (60, 60) should be exact cyan
        assert_eq!(pixel_at(&frame.rgba, 160, 60, 60), [0, 180, 220, 255]);
        // Letterboxed top margin of box (60, 15) should remain white (aspect ratio preserved!)
        assert_eq!(pixel_at(&frame.rgba, 160, 60, 15), [255, 255, 255, 255]);

        // Save PNG to temp path and read it back via `image` crate
        let tmp_path = std::env::temp_dir().join(format!(
            "kestrel_render_test_{}.png",
            std::process::id()
        ));
        save_frame_png(&frame, &tmp_path).expect("save_frame_png");

        let read_back = image::open(&tmp_path)
            .expect("open exported PNG")
            .to_rgba8();
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(read_back.width(), 160);
        assert_eq!(read_back.height(), 120);
        assert_eq!(read_back.get_pixel(60, 60).0, [0, 180, 220, 255]);
        assert_eq!(read_back.get_pixel(60, 15).0, [255, 255, 255, 255]);

        // Also test in-memory PNG encoding
        let png_mem = encode_frame_png(&frame).expect("encode_frame_png");
        assert!(png_mem.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn dpr_and_pinch_zoom_scaling_and_text_measurement() {
        let vp = Viewport::new(100, 100, 2.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(10.0, 10.0, 20.0, 20.0),
            color: Color::rgb(255, 128, 0),
        });

        let mut renderer = KestrelRenderer::new();
        // With DPR=2.0 and zoom=1.5 -> scale=3.0, physical framebuffer = 200x200
        // Rect (10..30, 10..30) maps to physical (30..90, 30..90)
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.5)
            .expect("zoomed render");
        assert_eq!(frame.width, 200);
        assert_eq!(frame.height, 200);
        assert_eq!(pixel_at(&frame.rgba, 200, 29, 50), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 30, 50), [255, 128, 0, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 89, 89), [255, 128, 0, 255]);
        assert_eq!(pixel_at(&frame.rgba, 200, 90, 50), [255, 255, 255, 255]);

        // Test FontEngine::measure_text wrapping
        let (w, h, lines) = renderer.font_engine_mut().measure_text(
            "Kestrel mobile browser renders Turkish and global pages fast",
            16.0,
            false,
            120.0,
        );
        assert!(lines.len() >= 3, "expected wrapped lines, got {lines:?}");
        assert!(w > 0.0 && w <= 130.0);
        assert!(h >= (lines.len() as f32) * 16.0);
    }

    #[test]
    fn transparent_background_unpremultiplies_to_exact_straight_rgba() {
        let vp = Viewport::new(40, 40, 1.0);
        let mut dl = DisplayList::new(vp, Color::TRANSPARENT);
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(5.0, 5.0, 20.0, 20.0),
            color: Color::rgba(200, 100, 50, 128),
        });

        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("transparent bg");

        assert_eq!(pixel_at(&frame.rgba, 40, 0, 0), [0, 0, 0, 0]);
        let px = pixel_at(&frame.rgba, 40, 10, 10);
        // Straight RGBA roundtrip within +/-1 quantization tolerance
        assert!((px[0] as i32 - 200).abs() <= 1, "r={}", px[0]);
        assert!((px[1] as i32 - 100).abs() <= 1, "g={}", px[1]);
        assert!((px[2] as i32 - 50).abs() <= 1, "b={}", px[2]);
        assert_eq!(px[3], 128);
    }

    #[test]
    fn clipped_draw_image_and_disjoint_nested_clip_culling() {
        let vp = Viewport::new(100, 100, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        let img = ImageData {
            width: 10,
            height: 10,
            // Straight semi-transparent red (r > a triggers automatic straight-RGBA blend!)
            rgba: [255u8, 0, 0, 128].repeat(100),
        };
        let mut store = ImageStore::new();
        store.insert("red".into(), img);

        // Clip image to [10..40, 10..40]
        dl.push(DisplayCommand::PushClip {
            rect: Rect::new(10.0, 10.0, 30.0, 30.0),
        });
        dl.push(DisplayCommand::DrawImage {
            rect: Rect::new(0.0, 0.0, 80.0, 80.0),
            image_key: "red".into(),
            alt: String::new(),
            natural_width: 10,
            natural_height: 10,
        });
        // Disjoint inner clip [60..80, 60..80] -> intersection is EMPTY -> must cull child FillRect!
        dl.push(DisplayCommand::PushClip {
            rect: Rect::new(60.0, 60.0, 20.0, 20.0),
        });
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(0.0, 0.0, 100.0, 100.0),
            color: Color::BLACK,
        });
        dl.push(DisplayCommand::PopClip);
        dl.push(DisplayCommand::PopClip);

        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &store, vp, 0.0, 1.0)
            .expect("clipped image render");
        let stats = renderer.last_frame_stats();

        assert_eq!(stats.drawn_commands, 1);
        assert_eq!(stats.culled_commands, 1);

        // Inside [10..40, 10..40]: 50% red blended over white => ~[255, 127, 127, 255]
        let p_in = pixel_at(&frame.rgba, 100, 25, 25);
        assert_eq!(p_in[0], 255);
        assert!((p_in[1] as i32 - 127).abs() <= 2, "g={}", p_in[1]);
        assert!((p_in[2] as i32 - 127).abs() <= 2, "b={}", p_in[2]);

        // Outside [10..40, 10..40]: strictly untouched pure white
        assert_eq!(pixel_at(&frame.rgba, 100, 5, 5), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&frame.rgba, 100, 65, 65), [255, 255, 255, 255]);
    }

    #[test]
    fn missing_image_draws_placeholder_with_alt_and_internal_image_cache_fallback() {
        let vp = Viewport::new(200, 100, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);

        dl.push(DisplayCommand::DrawImage {
            rect: Rect::new(10.0, 10.0, 80.0, 60.0),
            image_key: "cached-logo".into(),
            alt: "Logo".into(),
            natural_width: 20,
            natural_height: 20,
        });
        dl.push(DisplayCommand::DrawImage {
            rect: Rect::new(110.0, 10.0, 80.0, 60.0),
            image_key: "missing-img".into(),
            alt: "Alt".into(),
            natural_width: 0,
            natural_height: 0,
        });

        let mut renderer = KestrelRenderer::new();
        let logo_png = encode_test_image(20, 20, [40, 160, 80, 255], image::ImageFormat::Png);
        renderer
            .image_cache_mut()
            .decode_and_insert("cached-logo", &logo_png, Some(200))
            .expect("cache logo");

        // Pass an empty external ImageStore: renderer should pull "cached-logo" from internal ImageCache
        // and paint a placeholder + alt text for "missing-img".
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("render cache fallback");

        // Center of cached logo box (50, 40) should be green
        assert_eq!(pixel_at(&frame.rgba, 200, 50, 40), [40, 160, 80, 255]);
        // Missing image placeholder border/fill should be non-white
        assert_ne!(pixel_at(&frame.rgba, 200, 110, 10), [255, 255, 255, 255]);
        assert_ne!(pixel_at(&frame.rgba, 200, 150, 55), [255, 255, 255, 255]);
    }

    #[test]
    fn image_cache_shrink_budget_and_get_or_decode_api() {
        let mut cache = ImageCache::new(16_384);
        let png_a = encode_test_image(16, 16, [255, 0, 0, 255], image::ImageFormat::Png);
        let png_b = encode_test_image(16, 16, [0, 255, 0, 255], image::ImageFormat::Png);
        let png_c = encode_test_image(16, 16, [0, 0, 255, 255], image::ImageFormat::Png);

        assert_eq!(cache.get_or_decode("a", &png_a, None).unwrap().width, 16);
        assert_eq!(cache.get_or_decode("b", &png_b, None).unwrap().width, 16);
        assert_eq!(cache.get_or_decode("c", &png_c, None).unwrap().width, 16);
        assert_eq!(cache.current_bytes(), 3 * 1024);

        // Shrink budget to 1,500 bytes -> must immediately evict "a" and "b", leaving only "c"
        cache.set_max_bytes(1_500);
        assert!(cache.current_bytes() <= 1_500);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains("c"));
        assert!(!cache.contains("a"));
        assert!(!cache.contains("b"));

        // Clear frees everything
        cache.clear();
        assert_eq!(cache.current_bytes(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn multilingual_hebrew_persian_long_url_wrapping_and_italic_style() {
        let mut fonts = FontEngine::new();
        let (_w, _h, wrapped_url) = fonts.measure_text(
            "https://kestrel.browser.dev/search?q=istanbul+hava+durumu&lang=tr",
            14.0,
            false,
            100.0,
        );
        assert!(
            wrapped_url.len() >= 4,
            "long unbroken URL must break cleanly across lines: {wrapped_url:?}"
        );

        let hebrew = fonts.reorder_bidi_line("שלום עולם (2026)", FontStyle::default());
        assert!(hebrew.is_rtl);
        assert!(!hebrew.chars.is_empty());

        let persian = fonts.reorder_bidi_line("سلام دنیا", FontStyle::default());
        assert!(persian.is_rtl);
        assert!(!persian.chars.is_empty());

        // Render italic + bold-italic text without panicking and verify non-zero ink.
        let vp = Viewport::new(260, 80, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(10.0, 10.0, 240.0, 28.0),
            text: "Italic & Bold-Italic — Türkçe".into(),
            color: Color::TEXT_PRIMARY,
            font_size: 16.0,
            font_weight: 700,
            italic: true,
            underline: false,
            monospace: false,
            line_height: 22.0,
        });
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(10.0, 42.0, 240.0, 28.0),
            text: "שלום עולם • سلام دنیا".into(),
            color: Color::LINK_BLUE,
            font_size: 16.0,
            font_weight: 400,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 22.0,
        });
        let mut renderer = KestrelRenderer::new();
        let frame = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("multilingual render");
        assert!(count_non_bg_pixels(&frame.rgba, [255, 255, 255, 255]) > 200);
    }

    #[test]
    fn realistic_mobile_serp_frame_rasterization_latency() {
        let vp = Viewport::new(390, 844, 2.0); // Real mobile HiDPI 780x1688 physical framebuffer!
        let mut dl = DisplayList::new(vp, Color::SURFACE_LIGHT);

        // Top search bar card
        dl.push(DisplayCommand::BorderRadius {
            rect: Rect::new(12.0, 12.0, 366.0, 44.0),
            radii: [22.0; 4],
            fill: Some(Color::WHITE),
            stroke: Some((Color::rgb(218, 220, 224), 1.0)),
        });
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(28.0, 22.0, 330.0, 24.0),
            text: "kestrel rust tarayıcı İstanbul".into(),
            color: Color::TEXT_PRIMARY,
            font_size: 15.0,
            font_weight: 400,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 22.0,
        });

        // 8 visible SERP result cards + 200 offscreen result cards below fold
        for i in 0..208u32 {
            let y = 72.0 + (i as f32) * 110.0;
            dl.push(DisplayCommand::BorderRadius {
                rect: Rect::new(12.0, y, 366.0, 96.0),
                radii: [12.0; 4],
                fill: Some(Color::WHITE),
                stroke: Some((Color::rgb(232, 234, 237), 1.0)),
            });
            dl.push(DisplayCommand::DrawText {
                rect: Rect::new(24.0, y + 10.0, 340.0, 24.0),
                text: format!("Kestrel Result #{i} — Hızlı Pure-Rust Web Motoru"),
                color: Color::LINK_BLUE,
                font_size: 16.0,
                font_weight: 700,
                italic: false,
                underline: true,
                monospace: false,
                line_height: 22.0,
            });
            dl.push(DisplayCommand::DrawText {
                rect: Rect::new(24.0, y + 38.0, 340.0, 46.0),
                text: "4x daha düşük bellek kullanımı, sıfır C++ bağımlılığı ve yerleşik reklam engelleyici.".into(),
                color: Color::TEXT_SECONDARY,
                font_size: 13.0,
                font_weight: 400,
                italic: false,
                underline: false,
                monospace: false,
                line_height: 18.0,
            });
        }

        let mut renderer = KestrelRenderer::new();
        let cold = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("cold SERP render");
        let cold_stats = renderer.last_frame_stats();

        let warm = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 40.0, 1.0)
            .expect("warm scroll SERP render");
        let warm_stats = renderer.last_frame_stats();

        eprintln!(
            "[mobile HiDPI SERP 780x1688] cold={:.2} ms (drawn={}, culled={}, glyph_misses={}) | warm_scroll={:.2} ms (glyph_hits={}, glyph_misses={}, est_ram={:.2} MiB)",
            cold_stats.raster_ms,
            cold_stats.drawn_commands,
            cold_stats.culled_commands,
            cold_stats.glyph_cache_misses,
            warm_stats.raster_ms,
            warm_stats.glyph_cache_hits,
            warm_stats.glyph_cache_misses,
            renderer.estimated_memory_bytes() as f64 / (1024.0 * 1024.0),
        );

        assert_eq!(cold.width, 780);
        assert_eq!(cold.height, 1688);
        assert_eq!(warm.width, 780);
        assert!(warm_stats.culled_commands > 550);
        assert!(warm_stats.glyph_cache_hits > 500);
        // Renderer total RAM (780x1688 RGBA framebuffer + loaded font + glyph cache) stays well under 10 MiB!
        assert!(renderer.estimated_memory_bytes() < 10 * 1024 * 1024);
    }

    #[test]
    fn mobile_low_ram_starts_under_100_kib_and_loads_fonts_lazily() {
        let cfg = RendererConfig::mobile_low_ram();
        assert_eq!(cfg.image_cache_max_bytes, 8 * 1024 * 1024);
        assert_eq!(cfg.glyph_cache_capacity, 1024);
        assert!((cfg.max_software_dpr - 1.5).abs() < f32::EPSILON);
        assert!(cfg.lazy_fonts);

        let mut renderer = KestrelRenderer::new_mobile_low_ram();
        // Truly lazy: 0 bytes of fonts, 0 bytes of Pixmap/Mask, 0 bytes of ImageCache!
        let idle_bytes = renderer.estimated_memory_bytes();
        assert!(
            idle_bytes < 100 * 1024,
            "new_mobile_low_ram() must start under 100 KiB, got {idle_bytes} bytes"
        );
        assert_eq!(idle_bytes, 0);
        assert!(renderer.font_engine().loaded_font_names().is_empty());
        assert_eq!(renderer.font_engine().cache_stats().entries, 0);
        assert_eq!(renderer.font_engine().cache_stats().capacity, 1024);
        assert_eq!(renderer.image_cache().max_bytes(), 8 * 1024 * 1024);

        // Standalone FontEngine::new_lazy also starts at 0 bytes until first measure_text.
        let mut lazy_fonts = FontEngine::new_lazy(MOBILE_GLYPH_CACHE_CAPACITY);
        assert_eq!(lazy_fonts.estimated_memory_bytes(), 0);
        assert!(lazy_fonts.loaded_font_names().is_empty());

        let (w, h, lines) = lazy_fonts.measure_text("İstanbul Kestrel", 16.0, false, 300.0);
        assert!(w > 0.0 && h > 0.0 && !lines.is_empty());
        // If lightweight system fonts exist on host, primary face loaded lazily and stayed <= 2 MiB!
        if lazy_fonts.has_system_fonts() {
            assert!(!lazy_fonts.loaded_font_names().is_empty());
            assert!(
                lazy_fonts.estimated_memory_bytes() <= MAX_PRIMARY_FONT_BYTES,
                "lazy primary font exceeded 2 MiB cap: {} bytes",
                lazy_fonts.estimated_memory_bytes()
            );
        }

        // Rendering shapes only (no text) in mobile_low_ram must STILL not load any fonts!
        let vp = Viewport::new(100, 100, 1.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(5.0, 5.0, 20.0, 20.0),
            color: Color::LINK_BLUE,
        });
        let mut buf = vec![0u8; 100 * 100 * 4];
        let (rw, rh) = renderer
            .rasterize_into_slice(&dl, &ImageStore::new(), vp, 0.0, 0.0, 1.0, &mut buf)
            .expect("shape-only zero-copy render");
        assert_eq!((rw, rh), (100, 100));
        assert!(renderer.font_engine().loaded_font_names().is_empty());
        assert_eq!(renderer.estimated_memory_bytes(), 0);
    }

    #[test]
    fn font_engine_rejects_oversized_font_files_via_metadata_before_read() {
        let dir = std::env::temp_dir();
        let huge_primary = dir.join(format!("kestrel_huge_primary_{}.ttf", std::process::id()));
        let huge_fallback = dir.join(format!("kestrel_huge_fallback_{}.ttf", std::process::id()));

        // Create sparse/oversized dummy files (> 2 MiB primary cap, > 4 MiB fallback cap).
        {
            let f1 = std::fs::File::create(&huge_primary).expect("create huge primary");
            f1.set_len((MAX_PRIMARY_FONT_BYTES as u64) + 64 * 1024)
                .expect("set_len primary");
            let f2 = std::fs::File::create(&huge_fallback).expect("create huge fallback");
            f2.set_len((MAX_FALLBACK_FONT_BYTES as u64) + 64 * 1024)
                .expect("set_len fallback");
        }

        let mut fonts = FontEngine::new_fallback_only(256);
        let loaded_primary = fonts
            .load_font_path_capped(FontSlot::Regular, &huge_primary, MAX_PRIMARY_FONT_BYTES)
            .expect("capped primary check must not error");
        let loaded_fallback = fonts
            .add_fallback_font_path_capped(&huge_fallback, MAX_FALLBACK_FONT_BYTES)
            .expect("capped fallback check must not error");

        let _ = std::fs::remove_file(&huge_primary);
        let _ = std::fs::remove_file(&huge_fallback);

        assert!(
            !loaded_primary,
            "primary font > 2 MiB must be skipped before fs::read"
        );
        assert!(
            !loaded_fallback,
            "fallback font > 4 MiB must be skipped before fs::read"
        );
        assert_eq!(fonts.estimated_memory_bytes(), 0);
    }

    #[test]
    fn trim_memory_and_trim_memory_aggressive_release_all_caches_near_zero_and_recover() {
        let vp = Viewport::new(390, 844, 3.0);
        let mut dl = DisplayList::new(vp, Color::WHITE);
        // Trigger clip mask allocation via clipped BorderRadius, plus regular/bold/mono text + image!
        dl.push(DisplayCommand::PushClip {
            rect: Rect::new(10.0, 10.0, 300.0, 200.0),
        });
        dl.push(DisplayCommand::BorderRadius {
            rect: Rect::new(0.0, 0.0, 350.0, 220.0),
            radii: [18.0; 4],
            fill: Some(Color::rgb(240, 245, 255)),
            stroke: Some((Color::LINK_BLUE, 2.0)),
        });
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(20.0, 20.0, 260.0, 40.0),
            text: "İstanbul Regular".into(),
            color: Color::TEXT_PRIMARY,
            font_size: 18.0,
            font_weight: 400,
            italic: false,
            underline: false,
            monospace: false,
            line_height: 24.0,
        });
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(20.0, 65.0, 260.0, 40.0),
            text: "Bold & Mono Trim Test".into(),
            color: Color::BLACK,
            font_size: 16.0,
            font_weight: 700,
            italic: false,
            underline: false,
            monospace: true,
            line_height: 22.0,
        });
        dl.push(DisplayCommand::PopClip);

        let mut renderer = KestrelRenderer::new_mobile_low_ram();
        let png = encode_test_image(64, 64, [20, 120, 220, 255], image::ImageFormat::Png);
        renderer
            .image_cache_mut()
            .decode_and_insert("banner", &png, None)
            .expect("insert image");

        // Allocate Pixmap + Mask + Fonts + Glyphs + ImageCache via rasterize_frame.
        let frame_before = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("render before trim");
        // 390x844 @ 3.0x capped to 1.5x => 585x1266 (4x smaller than 1170x2532!)
        assert_eq!(frame_before.width, 585);
        assert_eq!(frame_before.height, 1266);
        let peak_bytes = renderer.estimated_memory_bytes();
        assert!(
            peak_bytes > 2 * 1024 * 1024,
            "expected >2 MiB peak with Pixmap+Mask+Fonts, got {peak_bytes}"
        );

        // Standard trim_memory releases Pixmap, Mask, ImageCache, glyph cache, and secondary fonts.
        renderer.trim_memory();
        let after_trim = renderer.estimated_memory_bytes();
        assert_eq!(renderer.image_cache().current_bytes(), 0);
        assert_eq!(renderer.font_engine().cache_stats().entries, 0);
        assert!(
            after_trim < peak_bytes / 2,
            "trim_memory should slash RAM: peak={peak_bytes}, after={after_trim}"
        );

        // Aggressive trim releases ALL disk-backed fonts too, dropping back to 0 bytes!
        renderer.trim_memory_aggressive();
        let after_aggressive = renderer.estimated_memory_bytes();
        assert_eq!(
            after_aggressive, 0,
            "trim_memory_aggressive must drop renderer caches back to 0 bytes, got {after_aggressive}"
        );

        // Rendering again after aggressive trim must transparently reload fonts and produce identical pixels!
        let frame_after = renderer
            .rasterize_frame(&dl, &ImageStore::new(), vp, 0.0, 1.0)
            .expect("render after aggressive trim");
        assert_eq!(frame_after.width, frame_before.width);
        assert_eq!(frame_after.height, frame_before.height);
        assert_eq!(frame_after.rgba, frame_before.rgba);
    }

    #[test]
    fn rasterize_into_slice_matches_rasterize_rgba_pixel_for_pixel_zero_copy() {
        let vp = Viewport::new(240, 160, 2.0);
        let mut store = ImageStore::new();
        let img_png = encode_test_image(24, 16, [10, 180, 90, 255], image::ImageFormat::Png);
        store.insert(
            "thumb".into(),
            ImageCache::decode_bytes(&img_png, None).expect("decode thumb"),
        );

        // Test BOTH opaque background AND transparent background (unpremultiply path)!
        for bg in [Color::WHITE, Color::TRANSPARENT] {
            let mut dl = DisplayList::new(vp, bg);
            dl.push(DisplayCommand::PushClip {
                rect: Rect::new(8.0, 8.0, 224.0, 144.0),
            });
            dl.push(DisplayCommand::FillRect {
                rect: Rect::new(12.0, 12.0, 90.0, 40.0),
                color: Color::rgba(220, 60, 80, 180),
            });
            dl.push(DisplayCommand::BorderRadius {
                rect: Rect::new(110.0, 12.0, 110.0, 50.0),
                radii: [14.0, 14.0, 14.0, 14.0],
                fill: Some(Color::rgb(26, 115, 232)),
                stroke: Some((Color::rgb(12, 42, 96), 2.0)),
            });
            dl.push(DisplayCommand::DrawText {
                rect: Rect::new(16.0, 66.0, 200.0, 32.0),
                text: "İstanbul • مرحبا 2026".into(),
                color: Color::TEXT_PRIMARY,
                font_size: 16.0,
                font_weight: 700,
                italic: false,
                underline: true,
                monospace: false,
                line_height: 22.0,
            });
            dl.push(DisplayCommand::DrawImage {
                rect: Rect::new(16.0, 102.0, 60.0, 40.0),
                image_key: "thumb".into(),
                alt: "Thumb".into(),
                natural_width: 24,
                natural_height: 16,
            });
            dl.push(DisplayCommand::PopClip);

            let mut ref_renderer = KestrelRenderer::new_mobile_low_ram();
            let expected_rgba = ref_renderer
                .rasterize_rgba_with_zoom(&dl, &store, vp, 4.0, 6.0, 1.25)
                .expect("reference rasterize");
            let expected_stats = ref_renderer.last_frame_stats();

            let mut zero_copy_renderer = KestrelRenderer::new_mobile_low_ram();
            let (ew, eh) = zero_copy_renderer.effective_physical_size(vp);
            assert_eq!((ew, eh), (expected_stats.physical_width, expected_stats.physical_height));

            // Undersized buffer must return a clean error instead of panicking.
            let mut too_small = vec![0u8; 64];
            assert!(zero_copy_renderer
                .rasterize_into_slice(&dl, &store, vp, 4.0, 6.0, 1.25, &mut too_small)
                .is_err());

            // Pre-allocated caller buffer (slightly larger than needed, like a reused JNI DirectByteBuffer).
            let needed = (ew as usize) * (eh as usize) * 4;
            let mut direct_buf = vec![0xAAu8; needed + 128];
            let (got_w, got_h) = zero_copy_renderer
                .rasterize_into_slice(&dl, &store, vp, 4.0, 6.0, 1.25, &mut direct_buf)
                .expect("zero-copy rasterize_into_slice");

            assert_eq!((got_w, got_h), (ew, eh));
            assert_eq!(
                &direct_buf[..needed],
                expected_rgba.as_slice(),
                "rasterize_into_slice must be bit-for-bit identical to rasterize_rgba_with_zoom (bg={bg:?})"
            );
            // Trailing guard bytes untouched.
            assert!(direct_buf[needed..].iter().all(|&b| b == 0xAA));

            // Zero-copy path must NOT allocate internal Pixmap (renderer RAM << reference renderer with Pixmap!).
            assert!(
                zero_copy_renderer.estimated_memory_bytes() + needed
                    <= ref_renderer.estimated_memory_bytes() + 4096,
                "zero-copy renderer should not retain an internal Pixmap copy"
            );
        }
    }

    #[test]
    fn mobile_low_ram_caps_software_dpr_to_cut_framebuffer_ram() {
        let mut mobile = KestrelRenderer::new_mobile_low_ram();
        let vp_3x = Viewport::new(360, 800, 3.0); // 1080x2400 raw = 10.37 MB
        let vp_4x = Viewport::new(360, 800, 4.0); // 1440x3200 raw = 18.43 MB

        assert_eq!(mobile.effective_physical_size(vp_3x), (540, 1200)); // 2.59 MB (4x smaller!)
        assert_eq!(mobile.effective_physical_size(vp_4x), (540, 1200)); // 2.59 MB (7.1x smaller!)

        mobile.set_max_software_dpr(2.0);
        assert_eq!(mobile.effective_physical_size(vp_3x), (720, 1600));
    }
}
