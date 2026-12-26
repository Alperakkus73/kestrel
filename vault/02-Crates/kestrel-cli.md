---
tags: [crate, ops, performance]
crate: kestrel-cli
path: crates/kestrel-cli/
loc: 3429
tests: 3
status: stable-v2.1
---

# `kestrel-cli` — Başsız Tarayıcı, Çevrimdışı E2E Demo & Benchmark Paketi

> **Rol:** Android cihaz gerektirmeden tüm Kestrel yığınını (Ağ + AdBlock + HTML5/CSS/Taffy/[[kestrel-js]] + Tiny-Skia + 4-Shard Arama + Crawler) uçtan uca doğrulayan ve `--release` performans gerilemelerini ölçen araç.

## Modül Haritası (`crates/kestrel-cli/src/`)
- `bench.rs` (1.685 satır) — Benchmark A–E paketi (`demo-out/bench.json`):
  - **Bench A:** Boşta Hibrit Kalkan (`< 100 KiB` Rust çekirdek + ön-Lite `VmRSS`)
  - **Bench B:** YouTube & Reddit Sıfır-Kırılma Kalkanı (`48/48 = %100`, `< 500 ns/lookup`, Kozmetik CSS, Tracking Stripper)
  - **Bench C:** Sıfır-Kopya `rasterize_into_slice` (`max_software_dpr = 1.5`, `2.59 MB`, trim → `0 B`)
  - **Bench D:** Arena DOM (`108.3 B/düğüm`, `0` boş kapasite), `hibernate_js()` (`kestrel-js` → `0 B`), 4-shard 10K arama
  - **Bench E (Yeni!):** Başa baş **`kestrel-js` vs `boa_engine`** kıyası — boşta heap (KiB), soğuk başlatma (µs), 5K nesne Shape deduplication + Monomorfik Own/Proto IC isabet oranı, sıcak döngü (ms) ve aktif JS DOM sayfa RAM karşılaştırması.
- `demo_e2e.rs` (909 satır) — Çevrimdışı çok dilli küresel web (`TR/EN/DE/AR/JA` + spam + `robots.txt` + `sitemap.xml` + tracker'lar) → crawl → 4-shard indeks → PageRank → `serp.png` → mobil dokunuş simülasyonu → tracker engeli + [[kestrel-js]] DOM mutasyonu → `page.png` + `report.json` (`10/10` assertion).
- `browse.rs` (363 satır) — `kestrel-cli browse <url_or_query> --out frame.png`.
- `telemetry.rs` (175 satır) + `main.rs` (138 satır, tembel Tokio runtime!) + `tests/cli_e2e.rs` (140 satır, 3 test).

## Bağlantılar
- Geçmiş ölçümler: [[Benchmark-History-Log]], [[Current-State-Dashboard]], [[kestrel-js]], [[MOC-Kestrel-JS]].
