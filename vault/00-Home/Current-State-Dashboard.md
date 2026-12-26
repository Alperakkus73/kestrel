---
tags: [home, ops, dashboard]
updated: 2026-12-26
commit: 242ee15
version: v2.0-hybrid
---

# Kestrel — Current State Dashboard

> **Son Doğrulanan Durum:** Commit `242ee15` (`main` @ `Alperakkus73/kestrel` private repo) · **%100 YEŞİL**

---

## 1. Kalite & Derleme Kapıları

| Kapı | Komut | Sonuç |
| :--- | :--- | :--- |
| **Rust Testleri** | `cargo test --workspace` | **130 / 130 PASS** (`0` fail, `0` ignored) |
| **Strict Clippy** | `cargo clippy --workspace --all-targets -- -D warnings` | **0 uyarı** (EXIT 0) |
| **Android Kotlin** | `gradle :app:compileDebugKotlin --rerun-tasks --no-daemon` | **0 hata, 0 uyarı** |
| **Android Hibrit APK** | `./android/build_android.sh --skip-rust` | **26.4 MiB** (`app-debug.apk`, dual-ABI) |
| **Native `.so` (`arm64-v8a`)** | `--profile release-android` + `llvm-nm -D` | **9.2 MiB**, `0x4000` 16 KB, **23/23 JNI** |
| **Native `.so` (`x86_64`)** | `--profile release-android` + `llvm-nm -D` | **10.7 MiB**, **23/23 JNI** |
| **Çevrimdışı E2E Demo** | `kestrel-cli demo-e2e` (`--release`) | **727.39 ms**, **10 / 10 assertion PASS** |

---

## 2. Kod Tabanı Envanteri (~57.3K Satır)

| Modül | Kaynak + Test Satırı | Test Sayısı | Durum | Not |
| :--- | ---: | ---: | :--- | :--- |
| [[kestrel-types]] | 1.085 | 10 | Stabil | Paylaşılan kontratlar |
| [[kestrel-net]] | 9.625 | 30 | Stabil (v2) | 68.8 KiB AdBlock, YT/Reddit 48/48 |
| [[kestrel-engine]] | 10.245 | 13 | Aktif | 64B ArenaDOM, Boa -> `kestrel-js` hedefi |
| [[kestrel-render]] | 4.879 | 20 | Stabil (v2) | 0 B lazy açılış, zero-copy slice |
| [[kestrel-search-core]] | 5.733 | 23 | Stabil | 4-shard Tantivy, SimHash, PageRank |
| [[kestrel-crawler]] | 6.987 | 18 | Stabil | `kestrel-searchd`, RFC 9309, SSRF |
| [[kestrel-android]] | 4.824 | 13 | Stabil (v2) | 69.04 KiB boşta heap, 23 JNI |
| [[kestrel-cli]] | 3.253 | 3 | Stabil (v2) | `browse`, `demo-e2e`, v2 `bench` |
| [[Android-Hybrid-Shell]] (`android/`) | 4.117 (Kotlin) | Gradle OK | Stabil (v2) | 0 WebView boşta, Tab Hibernation |

---

## 3. Anahtar `--release` Metrikleri ([[Benchmark-History-Log]])

- **Rust Boşta Çekirdek:** `69.04 KiB` (`HybridBrowserSession::new`) / `68.86 KiB` (`bench.json` çekirdek)
- **Ön-Lite Süreç `VmRSS`:** `6.62 MiB` (**45.3×** daha az vs eski ~300 MiB)
- **YouTube & Reddit Shield:** `48/48 (%100.0)` · `460.2 ns/lookup` (**2.17 M/sn**)
- **Sıfır-Kopya Lite Render (`540×1200 @ 1.5x`):** `2.59 MB` tampon (`4.0×` küçük) · `3.19 ms` (**313 FPS**) · trim sonrası **`0 B`**
- **Arena DOM (10.008 düğüm):** `64 B/struct` · `108.3 B/node` (`1.03 MiB`, `0` boş kapasite)
- **JS Hibernation:** `-1.00 MiB` geri kazanım (`0.45 ms`)
- **4-Shard Küresel Arama (10K belge):** `4.144 belge/sn` · `21.05 MiB` disk · **P50 `1.79 ms` / P99 `4.11 ms`** (`553 QPS`)

---

## 4. Aktif Yol Haritası & Sıradaki Faz

- [x] **Faz 1 (v1):** 8 Rust crate + saf-Rust motor + bağımsız arama + ilk APK (`fe3dff9`)
- [x] **Faz 2 (v2):** Boşta RAM diyeti + YouTube/Reddit Hibrit Çift Motor + 23 JNI (`242ee15`)
- [x] **Faz 3 (Şu an):** Obsidian Brain (`vault/`) + `AGENTS.md` + otomatik `verify_vault.py` doğrulayıcı
- [ ] **Faz 4 (Sıradaki):** **Kendi Rust JS Motorumuz (`crates/kestrel-js/`)** — bkz. [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]], [[JS-Test262-Milestones]]
- [ ] **Faz 5:** `kestrel-engine` içinde `JsBackend` trait'i ile `boa_engine` → `kestrel-js` geçişi + Test262 otomasyonu + `kestrel-searchd` canlı küme dağıtımı
