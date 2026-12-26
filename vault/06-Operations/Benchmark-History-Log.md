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

## Sıradaki Hedef Satır (v3 — `kestrel-js` Faz 4 Sonrası)
- `kestrel-js` boşta heap: **`0 B`**
- `libkestrel_android.so` (`arm64-v8a`): `boa_engine` kaldırıldığında hedef **`< 7.0 MiB`**
- `kestrel-js` vs `boa_engine` mikro-benchmark: hedef **2×+ daha hızlı sıcak döngü** ve **2×+ daha düşük JS heap**
