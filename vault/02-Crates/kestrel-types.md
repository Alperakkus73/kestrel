---
tags: [crate, contract, browser, search]
crate: kestrel-types
path: crates/kestrel-types/
loc: 1085
tests: 10
status: stable
---

# `kestrel-types` — Paylaşılan Sözleşmeler & Modeller

> **Rol:** Tüm workspace crate'lerinin sıfır döngüsel bağımlılıkla ortaklaştığı saf-Rust veri modelleri, hata tipleri ve temel trait katmanı.

## Modül Haritası (`crates/kestrel-types/src/`)
- `lib.rs` (146 satır) — Kök re-export ve temel sabitler.
- `error.rs` (53 satır) — `KestrelError`, `KestrelResult<T>`.
- `browser.rs` (512 satır) — `Viewport`, `Color`, `Rect`, `ImageData`, `ImageStore`, `DisplayCommand`, `DisplayList` (`hit_test_link`, `visible_commands`), `InputEvent`, `PageMetrics`, `RenderedFrame`, `TabSummary`, `NavigationResult`, `TapResult`, `ResourceType`, `BlockDecision`, `HttpResponseData`, `RequestFilter`, `FrameRasterizer`.
- `omnibox.rs` (243 satır) — `NavAction` (`LoadUrl` / `SearchQuery`), `classify_omnibox_input(&str)`.
- `search.rs` (131 satır) — `CrawledDocument`, `SearchQuery`, `SearchHit`, `SearchResponse`, `CrawlStats`, `IndexStats`, `SearchBackend`.

## Bağımlılıklar & Kullananlar
- **Bağımlı olduğu crate yok** (yalnızca `serde`, `serde_json`, `thiserror`, `url`).
- **Kullananlar:** [[kestrel-net]], [[kestrel-engine]], [[kestrel-render]], [[kestrel-search-core]], [[kestrel-crawler]], [[kestrel-android]], [[kestrel-cli]].

## Değişmez Kurallar
- `kestrel-types` ağır runtime bağımlılıkları (`tokio`, `reqwest`, `tantivy`, `boa_engine`, `tiny-skia`) **asla** almaz.
- `ResourceType` dönüşümleri [[JNI-23-Symbol-Contract]] içindeki `0..=7` tam sayı kodlarıyla uyumlu tutulmalıdır.
- İleride [[MOC-Kestrel-JS]] eklenirken `JsBackend` / `JsLimits` / `JsValue` özet trait'leri gerekirse buraya veya `kestrel-engine` sınırına konacaktır (bkz. [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]]).
