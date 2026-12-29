---
tags: [ops, performance, benchmark]
updated: 2026-12-28
---

# Kestrel Benchmark History Log (`--release`)

> Her büyük mimari değişiklikte `cargo run --release -p kestrel-cli -- bench --json-out demo-out/bench.json` çıktıları buraya kaydedilir.

## v1 → v2 Karşılaştırma Tablosu

| Metrik | v1 (`fe3dff9`, 2026-12-25) | v2 (`242ee15`, 2026-12-25) | Değişim / Yorum |
| :--- | :--- | :--- | :--- |
| **Rust Boşta Çekirdek Heap** | Ölçülmedi (eager ~10+ MiB) | **69.04 KiB** (`68.86 KiB` bench) | **>100× düşüş** |
| **Ön-Lite Boşta `VmRSS`** | 66.41 MiB | **6.62 MiB** | **10.0× düşüş** (**45.3×** vs 300 MB) |
| **Android Boşta WebView / Bitmap** | 0 WV / 2× ~10 MB Bitmap | **0 WV / 0 Bitmap / 0 DirectBuf** | **0 B grafik yükü** |
| **Lite Framebuffer (`360×800 @ 3x`)** | `10.37 MB` × kopyalar | **2.59 MB** tek `DirectByteBuffer` | **4.0× daha küçük** |
| **Lite Sıfır-Kopya Render (sıcak)** | 6.99 ms (`780×1688`) | **3.19 ms** (`540×1200`, **313 FPS**) | `0` internal Pixmap |
| **Trim Sonrası Renderer RAM** | — | **0 B** (`trim_memory_aggressive`) | Tam bellek iadesi |
| **Arena DOM (10.008 düğüm)** | 153.7 B/düğüm (`1.47 MiB`) | **108.3 B/düğüm (`1.03 MiB`)** | `0` boş kapasite (`shrink_to_fit`) |
| **JS Hibernation** | Yok | **-1.00 MiB (`0.45 ms`)** | `Boa` worker + heap anında düşer |
| **AdBlock Hızlı Sorgu (`check_url_fast`)** | 394 ns (100K genel) | **319 ns** (genel) / **460 ns** (YT+Reddit 48/48) | **%100 sıfır kırılma** |
| **Android `arm64-v8a` `.so`** | 9.6 MiB (`16` JNI) | **9.2 MiB** (`23` JNI) | 7 yeni JNI'ye rağmen **400 KB küçüldü** |
| **4-Shard Arama (10K belge)** | 4.549/sn, P50 1.71 ms | **4.144/sn, P50 1.79 ms, P99 4.11 ms** | 21.05 MiB disk (`553 QPS`) |
| **`demo-e2e` Toplam Süre** | 847 ms (10/10 PASS) | **727.39 ms (10/10 PASS)** | %14 hızlanma |
| **Toplam Workspace Testi** | 113 / 113 PASS | **130 / 130 PASS** | +17 yeni test, **0 uyarı** |

---

## v2.1 (`kestrel-js` v0.1 Varsayılan — 2026-12-26) — Benchmark E: `kestrel-js` vs `boa_engine`

| Metrik | `kestrel-js` v0.1 (Saf Rust) | `boa_engine 0.20` | Kazanç |
| :--- | ---: | ---: | :--- |
| **Boşta Yeni VM Heap** | **59.7 KiB** (`61.138 B`) | ~1.000+ KiB | Ultra-hafif 8B NaN-boxing + dict singletons |
| **Soğuk VM Başlatma** | **116.4 µs** | 475.7 µs | **4.09× daha hızlı** |
| **5K Nesne + 10K Sıcak Okuma** | **7.65 ms** | 15.67 ms | **2.05× daha hızlı** |
| **5K Nesne Hidden Class Sayısı** | **3 Shape** | — | Tek geçiş ağacı paylaşımı |
| **Monomorfik Own + Proto IC İsabeti** | **%99.975** (`19.996` / `20.001`) | — | Öz-özellik + 1-hop prototip + `Array.length` |
| **Aktif JS DOM Sayfa RAM** | **93.8 KiB** (**0 OS worker**) | 1.030.5 KiB (+1 worker) | **11.0× daha hafif** |
| **`hibernate_js()` Süresi** | **0.020 ms** (`-87.3 KiB`) | 0.45 ms (`-1.00 MiB`) | **22.5× daha hızlı uyutma** |
| **Android `arm64-v8a` `.so`** | **6.32 MiB** (`0` Boa, `0` C++, `23/23` JNI) | 9.2 MiB (v2 Boa ile) | **-2.88 MiB (-31.3% — `<7 MiB` hedefi aşıldı!)** |
| **Android `x86_64` `.so`** | **7.21 MiB** (`0` Boa, `0` C++, `23/23` JNI) | 10.7 MiB (v2 Boa ile) | **-3.49 MiB (-32.6%)** |
| **Android Dual-ABI APK** | **19.15 MiB** (`0.3.0-kestrel-js-dev`) | 26.4 MiB (v2 Boa ile) | **-7.25 MiB (-27.5% küçülme!)** |
| **Toplam Workspace Testi** | **153 / 153 PASS** | 130 / 130 PASS (v2) | +23 test (22 `kestrel-js` + 1 lockstep) |

- Diğer v2.1 `--release` doğrulamaları: Boşta çekirdek `68.86 KiB`, Ön-Lite `VmRSS` `6.63 MiB`, YT+Reddit Shield `48/48 (%100)` @ `441.7 ns`, Lite render `3.15 ms (318 FPS)` / trim `0 B`, 4-shard arama `4.243 belge/sn` (P50 `1.92 ms` / P99 `3.07 ms`), `demo-e2e` `743.03 ms` (`10/10 PASS`).

---

## v2.2 (Web API'ler + ES2024 Modülleri + TypedArray + Resmi TC39 Test262 — 2026-12-28)

| Metrik | `kestrel-js` v0.2 + Web API'ler | `boa_engine 0.20` | Değerlendirme |
| :--- | ---: | ---: | :--- |
| **Boşta Yeni VM Heap** | **104.9 KiB** (`107.401 B`) | ~1.000+ KiB | 9 `TypedArray`, `DataView`, `TextEncoder`/`Decoder`, 7 `Error` proto, tam `Object`/`Math` ile hâlâ **`< 160 KiB`**! |
| **Soğuk VM Başlatma** | **171.7 µs** | 436.4 µs | **2.54× daha hızlı** |
| **5K Nesne + 10K Sıcak Okuma** | **8.09 ms** (`3` Shape, **%99.975 IC**) | 16.10 ms | **1.99× daha hızlı** |
| **Aktif JS DOM + Web API Sayfa RAM** | **164.3 KiB** (**0 OS worker**) | 1.030.6 KiB (+1 worker) | `fetch`/`URL`/`MutationObserver`/Event Loop dahil **6.27× daha hafif** (`< 200 KiB`) |
| **`hibernate_js()` Süresi** | **0.029 ms** (`-157.7 KiB` iade) | 0.45 ms (`-1.00 MiB`) | **15.5× daha hızlı uyutma**, DOM/DisplayList korunur |
| **Resmi TC39 Test262 (33.699 test)** | **15.022 / 33.699 (%44.58)**, **0 panik** | — | Başlangıç `%28.69` (`9.668`, 1 panik) → **+5.354 test (+15.89 puan)** (`Math` `%94.19`, `Object` `%80.29`) |
| **Android `arm64-v8a` `.so`** | **6.53 MiB** (`0` Boa, `0` C++, `23/23` JNI, `0x4000`) | 9.2 MiB (v2 Boa ile) | Yalnızca `+0.21 MiB` artışla tüm Web API'ler + TypedArray + ES Modules (**hâlâ `<7 MiB`!**) |
| **Android `x86_64` `.so`** | **7.48 MiB** (`0` Boa, `0` C++, `23/23` JNI, `0x4000`) | 10.7 MiB (v2 Boa ile) | **-3.22 MiB** vs v2 Boa |
| **Android Dual-ABI APK** | **19.62 MiB** (`0.4.0-webapis-test262-dev`, `versionCode=4`) | 26.4 MiB (v2 Boa ile) | **-6.78 MiB** vs v2 Boa (`zipalign 16KB PASS`, `apksigner v2`) |
| **Toplam Workspace Testi** | **171 / 171 PASS** (`0` clippy uyarısı) | 153 / 153 (v2.1) | +18 yeni test (6 binary/modül + 7 test262 + 5 web_apis) |

- Diğer v2.2 `--release` doğrulamaları: Boşta çekirdek `68.86 KiB`, Ön-Lite `VmRSS` `6.70 MiB` (**44.8×** vs 300 MiB), YT+Reddit Shield `48/48 (%100)` @ `469.3 ns`, Lite render `3.40 ms (294 FPS)` / trim `0 B`, 4-shard arama `4.018 belge/sn` (P50 `1.85 ms` / P99 `2.52 ms`, `557 QPS`), `demo-e2e` `769.23 ms` (`10/10 PASS`).

---

## v0.6.0-lite-youtube-spa (WebComponents + Shadow DOM + WeakMap/WeakSet + Lazy SPA API'ler + YouTube Lite `0 WebView` — 2026-12-29)

| Metrik | `kestrel-js` v0.3 + Lite YouTube/SPA | `boa_engine 0.20` | Değerlendirme |
| :--- | ---: | ---: | :--- |
| **Boşta Yeni VM Heap** | **107.0 KiB** (`109.533 B`) | ~1.000+ KiB | `WeakMap`/`WeakSet` (ephemeron GC) dahil **`< 160 KiB`**! |
| **Soğuk VM Başlatma** | **168.3 µs** | 479.5 µs | **2.85× daha hızlı** |
| **5K Nesne + 10K Sıcak Okuma** | **9.65 ms** (`3` Shape, **%99.975 IC**) | 18.99 ms | **1.97× daha hızlı** |
| **Aktif JS DOM + Web/SPA Sayfa RAM** | **161.4 KiB** (`165.276 B`, **0 OS worker**) | 1.031.2 KiB (+1 worker) | **6.39× daha hafif!** Lazy self-replacing globaller + native Rust `Proxy` ile v0.4.0'dan bile **-2.9 KiB daha hafif!** |
| **`hibernate_js()` Süresi** | **0.05 ms** (`-153.1 KiB` iade) | 0.45 ms (`-1.00 MiB`) | **9× daha hızlı uyutma**, DOM/DisplayList korunur |
| **Canlı YouTube Watch (`0 WebView`)** | **697 ms toplam**, `7.87 MiB` motor+render | — | `Rust in 100 Seconds`, 13 görsel, `16:9` poster + `▶ OYNAT` + doğrudan `360p` MP4 |
| **Android `arm64-v8a` `.so`** | **6.69 MiB** (`7.01 MB`, `0` Boa, `0` C++, `23/23` JNI, `0x4000`) | 9.2 MiB (v2 Boa ile) | Yalnızca `+0.16 MiB` ile tüm WebComponents + YouTube/SPA Hydrator (`< 7 MiB`!) |
| **Android `x86_64` `.so`** | **7.68 MiB** (`8.05 MB`, `0` Boa, `0` C++, `23/23` JNI) | 10.7 MiB (v2 Boa ile) | **-3.02 MiB** vs v2 Boa |
| **Android Dual-ABI APK** | **19.99 MiB** (`20.97 MB`, `v0.6.0-lite-youtube-spa`, `versionCode=7`) | 26.4 MiB (v2 Boa ile) | **-6.41 MiB** vs v2 Boa (`zipalign 16KB PASS`, `apksigner v2`) |
| **Toplam Workspace Testi** | **178 / 178 PASS** (`0` clippy uyarısı) | 171 / 171 (v0.4.0) | +7 yeni test (`weak_collections`, `spa_and_media_tests`, site-fix regresyonu) |

- Diğer v0.6.0 `--release` doğrulamaları: Boşta çekirdek `68.9 KiB`, Ön-Lite `VmRSS` `6.66 MiB` (**45.0×** vs 300 MiB), YT+Reddit Shield `48/48 (%100)` @ `629.4 ns`, Lite render `3.81 ms (263 FPS)` / trim `0 B`, 4-shard arama `4.377 belge/sn` (P50 `1.95 ms` / P99 `3.54 ms`, `508 QPS`).

---

## Sıradaki Hedef Satır (v0.7 — Test262 %75+ + Polimorfik IC + ARM64 Baseline JIT)
- Polimorfik IC (4 girişli PIC) + ARM64 Baseline JIT ile sıcak döngü hedefi: **`< 2.0 ms`** (>7× vs Boa)
- `BigInt`/generators/`Intl` + Test262 `%75+` + DASH/HLS akış adaptörü.
