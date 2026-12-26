---
tags: [crate, browser, performance]
crate: kestrel-render
path: crates/kestrel-render/
loc: 4879
tests: 20
status: stable-v2
memory_target: "0 B idle, 0 B post-trim, <= 2.59 MB Lite framebuffer"
---

# `kestrel-render` — Sıfır-Kopya 2D Çizici & Çok Dilli Tipografi

> **Rol:** `tiny-skia`, `fontdue`, `unicode-bidi` ve `image` üzerine kurulu saf-Rust 2D çizici. Mobil bellek diyetiyle açılışta **0 byte** tüketir ve Android `DirectByteBuffer`'a sıfır kopya yazar.

## Modül Haritası (`crates/kestrel-render/src/`)
- `rasterizer.rs` (1.599 satır) — `KestrelRenderer` (`FrameRasterizer`), `new_mobile_low_ram()` (**0 B** boşta), `rasterize_into_slice(...)` (`PixmapMut::from_bytes` — sıfır ara `Vec<u8>`, **3.19 ms / 313 FPS**), `max_software_dpr = 1.5` (`10.37 MB -> 2.59 MB` = `4.0×` tasarruf), görünüm alanı ayıklama (viewport culling), `trim_memory()` ve `trim_memory_aggressive()` (**0 B**).
- `font.rs` (1.187 satır) — `FontEngine::new_lazy(1024)` (**0 B** boşta), `fs::metadata().len()` ile Android/Linux font boyutu sınırı (`<= 2 MiB` birincil, `<= 4 MiB` yedek — dev `NotoSansCJK` dosyalarını okumadan reddeder), `measure_text`, LRU glif önbelleği.
- `bidi.rs` (275 satır) — Hızlı LTR geçişi + UAX #9 `unicode-bidi` görsel sıralama + Arapça/Farsça bağlamsal harf birleştirme + RTL parantez aynalama.
- `fallback_font.rs` (289 satır) — Sistem fontu olmayan ortamlarda sıfır bağımlılıklı 8×12 gömülü bitmap font (ASCII + tam Türkçe `ÇçĞğİıÖöŞşÜü`).
- `image_cache.rs` (383 satır) — PNG/JPEG/WebP/GIF/ICO/BMP çözümleyici, dekompresyon bombası koruması, viewport'a otomatik küçültme, mobil varsayılan **8 MiB** LRU.
- `lib.rs` (1.146 satır) — Public API ve 20 birim/piksel testi.

## Bağlantılar
- Kullanır: [[kestrel-types]].
- Kullananlar: [[kestrel-android]] (`DirectByteBuffer` Lite modu), [[kestrel-cli]].
- İlgili notlar: [[Memory-Budget-And-Idle-RAM-Diet]], [[Hybrid-Dual-Engine-Architecture]].
