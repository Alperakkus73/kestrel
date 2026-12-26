---
tags: [home, ops, dashboard]
updated: 2026-12-26
version: v2.1-kestrel-js
---

# Kestrel — Current State Dashboard

> **Son Doğrulanan Durum:** `v2.1-kestrel-js` (`main` @ `Alperakkus73/kestrel` private repo) · **%100 YEŞİL**

---

## 1. Kalite & Derleme Kapıları

| Kapı | Komut | Sonuç |
| :--- | :--- | :--- |
| **Rust Testleri (9 Crate)** | `cargo test --workspace` | **153 / 153 PASS** (`0` fail, `0` ignored) |
| **Strict Clippy** | `cargo clippy --workspace --all-targets -- -D warnings` | **0 uyarı** (EXIT 0) |
| **Native `.so` (`arm64-v8a`)** | `./android/build_android.sh` (`release-android`, Boa'sız!) | **6.32 MiB** (`6.62 MB`), `0x4000` 16 KB, **23/23 JNI**, `0` C++ |
| **Native `.so` (`x86_64`)** | `./android/build_android.sh` (`release-android`, Boa'sız!) | **7.21 MiB** (`7.56 MB`), `0x4000` 16 KB, **23/23 JNI**, `0` C++ |
| **Android Hibrit APK (`v0.3.0-kestrel-js`)** | `:app:assembleDebug` (dual-ABI, `versionCode=3`) | **19.15 MiB** (`20.08 MB`, v2 `26.4 MiB`'dan **-7.25 MiB!**) |
| **Obsidian Brain Integrity** | `python3 scripts/verify_vault.py` | **0 kırık link, 0 yetim not** |
| **Çevrimdışı E2E Demo** | `kestrel-cli demo-e2e` (`--release`, `kestrel-js` varsayılan!) | **743.03 ms**, **10 / 10 assertion PASS** |

---

## 2. Kod Tabanı Envanteri (~68.1K Satır — 9 Rust Crate + Android Kotlin)

| Modül | Kaynak + Test Satırı | Test Sayısı | Durum | Not |
| :--- | ---: | ---: | :--- | :--- |
| [[kestrel-types]] | 1.085 | 10 | Stabil | Paylaşılan kontratlar |
| [[kestrel-net]] | 9.615 | 30 | Stabil (v2) | 68.8 KiB AdBlock, YT/Reddit 48/48 |
| [[kestrel-js]] | **15.674** | **22** | **Aktif (v0.1 Varsayılan!)** | 8B NaN-boxing, `59.7 KiB` boşta, 0 `unsafe`, doğal-`Send` |
| [[kestrel-engine]] | 11.874 | **14** | **Aktif (v2.1)** | 64B ArenaDOM, varsayılan [[kestrel-js]] (0 worker), Boa lockstep |
| [[kestrel-render]] | 4.879 | 20 | Stabil (v2) | 0 B lazy açılış, zero-copy slice |
| [[kestrel-search-core]] | 5.743 | 23 | Stabil | 4-shard Tantivy, SimHash, PageRank |
| [[kestrel-crawler]] | 6.889 | 18 | Stabil | `kestrel-searchd`, RFC 9309, SSRF |
| [[kestrel-android]] | 4.824 | 13 | Stabil (v2) | 69.04 KiB boşta heap, 23 JNI |
| [[kestrel-cli]] | 3.429 | 3 | **Stabil (v2.1)** | `browse`, `demo-e2e`, Benchmark A–E (`kestrel-js` vs `boa`) |
| [[Android-Hybrid-Shell]] (`android/`) | 4.117 (Kotlin) | Gradle OK | Stabil (v2) | 0 WebView boşta, Tab Hibernation |

---

## 3. Anahtar `--release` Metrikleri ([[Benchmark-History-Log]])

- **`kestrel-js` vs `boa_engine` (Benchmark E — YENİ!):**
  - **Boşta VM Heap:** **`59.7 KiB`** (`61.138 B`) · Soğuk açılış **`116.4 µs`** vs Boa `475.7 µs` (**4.09× hızlı**)
  - **5.000 Nesne + 10K Sıcak Okuma:** yalnızca **`3` Hidden Class Shape** · **`99.975%` IC isabet** (`19.996` hit / `5` miss) · **`7.65 ms`** vs Boa `15.67 ms` (**2.05× hızlı**)
  - **Aktif JS DOM Sayfa RAM:** **`93.8 KiB` (0 OS worker thread)** vs Boa `1.031 KiB` (**11.0× daha hafif!**)
- **Rust Boşta Çekirdek:** `68.86 KiB` (`bench.json` çekirdek) · Ön-Lite `VmRSS`: **`6.63 MiB`** (**45.3×** daha az vs 300 MiB)
- **YouTube & Reddit Shield:** `48/48 (%100.0)` · `441.7 ns/lookup` (**2.26 M/sn**)
- **Sıfır-Kopya Lite Render (`540×1200 @ 1.5x`):** `2.59 MB` tampon (`4.0×` küçük) · `3.15 ms` (**318 FPS**) · trim sonrası **`0 B`**
- **Arena DOM (10.008 düğüm):** `64 B/struct` · `108.3 B/node` (`1.03 MiB`, `0` boş kapasite)
- **JS Hibernation (`kestrel-js`):** `-87.3 KiB` geri kazanım **`0.020 ms`** (20 µs — 22× hızlı!)
- **4-Shard Küresel Arama (10K belge):** `4.243 belge/sn` · `21.05 MiB` disk · **P50 `1.92 ms` / P99 `3.07 ms`** (`526 QPS`)

---

## 4. Aktif Yol Haritası & Sıradaki Faz

- [x] **Faz 1 (v1):** 8 Rust crate + saf-Rust motor + bağımsız arama + ilk APK (`fe3dff9`)
- [x] **Faz 2 (v2):** Boşta RAM diyeti + YouTube/Reddit Hibrit Çift Motor + 23 JNI (`242ee15`)
- [x] **Faz 3:** Obsidian Brain (`vault/`) + `AGENTS.md` + otomatik `verify_vault.py` (`79300de`)
- [x] **Faz 4 (v2.1 — TAMAMLANDI!):** **Kendi Rust JS Motorumuz (`crates/kestrel-js/` — 15.674 satır)** + [[kestrel-engine]] varsayılan geçişi (0 worker thread) + `boa_engine` 12-yönlü lockstep fark testi + Benchmark E (**2.05× hızlı, 11.0× hafif**)
- [ ] **Faz 5 (Sıradaki):** Resmi Test262 koşucusu + ES Modules/`WeakMap`/TypedArrays/Intl + Web API genişlemesi (`fetch`/`URL`/`MutationObserver`/EventLoop) + ARM64 Baseline JIT + `boa_engine` tamamen kaldırılıp Android APK yeniden paketleme (`libkestrel_android.so < 7.0 MiB`)
