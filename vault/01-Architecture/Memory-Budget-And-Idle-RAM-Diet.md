---
tags: [architecture, performance, android, browser]
updated: 2026-12-26
related: ["[[ADR-003-Hybrid-Dual-Engine-And-Idle-RAM-Diet]]", "[[Benchmark-History-Log]]"]
---

# Memory Budget & Idle RAM Diet

> **Hedef:** Boşta ~300 MB tüketen v1 sorununu kalıcı olarak engellemek ve gelecekte [[MOC-Kestrel-JS]] eklendiğinde dahi boşta RAM'in asla şişmemesini garanti etmek.

---

## 1. Bellek Bütçesi Sözleşmesi (Hard Ceilings)

| Bileşen / Durum | Üst Sınır (Budget) | Güncel Ölçüm (`242ee15`) | Sorumlu Modül |
| :--- | :--- | :--- | :--- |
| **Rust Boşta Çekirdek (`nativeCreateSession`)** | `< 150 KiB` | **69.04 KiB** (`70,694 B`) | [[kestrel-android]] |
| **`AdBlockEngine` Heap** | `< 1.5 MiB` | **68.8 KiB** (`70,450 B`) | [[kestrel-net]] |
| **`CosmeticFilterEngine` Heap** | `< 16 KiB` | **64 B** (statik kurallar) | [[kestrel-net]] |
| **`KestrelRenderer::new_mobile_low_ram()` Boşta** | `< 100 KiB` | **0 B** | [[kestrel-render]] |
| **Açılış `WebView` / `Bitmap` / `DirectByteBuffer`** | **0 adet / 0 B** | **0 adet / 0 B** | [[Android-Hybrid-Shell]] |
| **Ön-Lite Süreç `VmRSS` (Linux `--release`)** | `< 20 MiB` | **6.62 MiB** | [[kestrel-cli]] |
| **Lite Framebuffer (`360×800 @ 3x`, DPR `<= 1.5`)** | `<= 3.0 MB` | **2.59 MB** (`540×1200`) | [[kestrel-render]] + `BrowserCanvasView` |
| **Arena DOM (10.008 düğüm)** | `<= 150 B/düğüm` | **108.3 B/düğüm** (`1.03 MiB`) | [[kestrel-engine]] |
| **Arka Plan Sekme WebView Sayısı** | **0** (max 1 aktif) | **0** (`saveState` + `destroy`) | `TabHibernationManager` |
| **`trim_memory_aggressive()` Sonrası Renderer** | **0 B** | **0 B** | [[kestrel-render]] |

---

## 2. Android `onTrimMemory` Seviye Matrisi

| Android Seviyesi | Değer | Kotlin Eylemi | Rust `nativeTrimMemory` Eylemi |
| :--- | ---: | :--- | :--- |
| `TRIM_MEMORY_RUNNING_MODERATE` | 5 | — | `KestrelNetClient::trim_memory()`, süresi dolmuş cookie/HSTS temizliği |
| `TRIM_MEMORY_RUNNING_LOW` (veya manuel Lite Trim `10`) | 10 | Görünür Lite tuvalini **silmez**! | `EnginePage::hibernate_js()` (**-1 MiB**), `ImageCache` + glif önbelleği kırpma |
| `TRIM_MEMORY_RUNNING_CRITICAL` | 15 | Aktif WebView RAM önbelleği temizle (`clearCache(false)`) | `LiteRuntime` tamamen düşürülür (`None` → **0 B**) |
| `TRIM_MEMORY_UI_HIDDEN` (Home tuşu) | 20 | `BrowserCanvasView.releaseBuffers()`, aktif Lite ise `activeTabHibernatedOnBackground = true` | `nativeLiteRelease()` + tüm önbellekler sıfırlanır |
| `TRIM_MEMORY_BACKGROUND` | 40+ | Aktif WebView `saveState(Bundle)` + `destroy()` (`activeTabHibernatedOnBackground = true`) | Tüm tembel alt sistemler boşaltılır |

---

## 3. Gelecek `kestrel-js` İçin Bellek Kuralları ([[ADR-005-Custom-Rust-JS-Engine-Over-Boa]])

- Yeni [[MOC-Kestrel-JS]] motorumuzda `<script>` içermeyen sayfalarda JS VM **asla** tahsis edilmemeli (`0 B`).
- Her sekmenin JS yığını için sert üst sınır (`max_heap_bytes`, ör. mobilde `32 MiB`) ve arka plana geçildiğinde `hibernate_js()` ile tam bellek iadesi zorunludur.
- Android sistem fontları taranırken `fs::metadata().len()` ile ön filtre (`<= 2 MiB` birincil, `<= 4 MiB` yedek) korunmalıdır; dev `NotoSansCJK` dosyaları asla açılışta okunmamalıdır.
