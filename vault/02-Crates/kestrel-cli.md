---
tags: [crate, ops, performance]
crate: kestrel-cli
path: crates/kestrel-cli/
loc: 3253
tests: 3
status: stable-v2
---

# `kestrel-cli` — Başsız Tarayıcı, Çevrimdışı E2E Demo & Benchmark Paketi

> **Rol:** Android cihaz gerektirmeden tüm Kestrel yığınını (Ağ + AdBlock + HTML5/CSS/Taffy/JS + Tiny-Skia + 4-Shard Arama + Crawler) uçtan uca doğrulayan ve `--release` performans gerilemelerini ölçen araç.

## Modül Haritası (`crates/kestrel-cli/src/`)
- `bench.rs` (1.515 satır) — v2 5-aşamalı benchmark paketi (`demo-out/bench.json`):
  - **Bench A:** Boşta Hibrit Kalkan (`68.9 KiB` Rust + `6.62 MiB` ön-Lite `VmRSS`)
  - **Bench B:** YouTube & Reddit Sıfır-Kırılma Kalkanı (`48/48 = %100`, `460.2 ns/lookup`, Kozmetik CSS, Tracking Stripper)
  - **Bench C:** Sıfır-Kopya `rasterize_into_slice` (`max_software_dpr = 1.5`, `2.59 MB`, `3.19 ms / 313 FPS`, trim → `0 B`)
  - **Bench D:** Arena DOM (`108.3 B/düğüm`, `0` boş kapasite), `hibernate_js()` (`-1.00 MiB / 0.45 ms`), 4-shard 10K arama (`4.144 belge/sn`, P50 `1.79 ms` / P99 `4.11 ms`)
- `demo_e2e.rs` (909 satır) — Çevrimdışı çok dilli küresel web (`TR/EN/DE/AR/JA` + spam + `robots.txt` + `sitemap.xml` + tracker'lar) → crawl → 4-shard indeks → PageRank → `serp.png` → mobil dokunuş simülasyonu → tracker engeli + Boa JS → `page.png` + `report.json` (`10/10` assertion, **727.39 ms**).
- `browse.rs` (363 satır) — `kestrel-cli browse <url_or_query> --out frame.png`.
- `telemetry.rs` (175 satır) + `main.rs` (138 satır, tembel Tokio runtime!) + `tests/cli_e2e.rs` (133 satır, 3 test).

## Bağlantılar
- Geçmiş ölçümler: [[Benchmark-History-Log]], [[Current-State-Dashboard]].
- Gelecek görev: [[MOC-Kestrel-JS]] eklendiğinde JS benchmark (SunSpider/Octane alt kümesi + `kestrel-js` vs `boa_engine` bellek/hız kıyası) `bench.rs`'ye eklenecek.
