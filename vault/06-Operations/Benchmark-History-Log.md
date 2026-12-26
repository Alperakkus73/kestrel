---
tags: [ops, performance, benchmark]
updated: 2026-12-26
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

## Sıradaki Hedef Satır (v3 — Test262 + Web API'ler + ARM64 Baseline JIT)
- Polimorfik IC (4 girişli PIC) + ARM64 Baseline JIT ile sıcak döngü hedefi: **`< 2.0 ms`** (>7× vs Boa)
- Resmi TC39 Test262 otomatik uyumluluk raporu + ES Modules (`import`/`export`), `TypedArray`, `WeakMap` + `fetch`/`URL`/`MutationObserver`/EventLoop Web API genişlemesi
