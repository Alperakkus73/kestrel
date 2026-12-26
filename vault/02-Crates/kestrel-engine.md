---
tags: [crate, browser, js-engine]
crate: kestrel-engine
path: crates/kestrel-engine/
loc: 10245
tests: 13
status: active-js-migration-target
memory_target: "64B DomNode, <= 120 B/node (measured 108.3 B/node)"
---

# `kestrel-engine` — HTML5, CSS3, Taffy Layout & JS Köprüsü

> **Rol:** %100 güvenli (`zero unsafe`) saf-Rust web tarayıcı motoru. `Kestrel-Lite` moduna ve `kestrel-cli` başsız render hattına güç verir. **Faz 4'te `src/js.rs` içindeki `boa_engine` bağımlılığı kendi [[MOC-Kestrel-JS]] (`kestrel-js`) motorumuzla değiştirilecektir.**

## Modül Haritası (`crates/kestrel-engine/src/`)
- `dom.rs` (1.399 satır) — `ArenaDom`, `Html5TreeSink` (`html5ever 0.29`), **`DomNode` = 64 byte** (tek CPU cache line!), `parse_html` sonrası otomatik `shrink_to_fit()` (`10.008` düğüm = **1.03 MiB / 108.3 B/düğüm**, `0` boş kapasite).
- `css.rs` (2.967 satır) — `StyleEngine` (`cssparser 0.35`), mobil UA stil sayfası, specificity + `!important` + `:root` `var(--*)` + `@media` (`max-width`, `prefers-color-scheme`), kombinatör/öznitelik/pseudo seçiciler.
- `layout.rs` (1.128 satır) — `LayoutEngine` (`taffy 0.9` Block, Flexbox, CSS Grid), enjekte edilebilir `TextMeasurer` trait'i.
- `js.rs` (1.977 satır) — **Şu an `boa_engine 0.20` üzerinde:** `JsRuntime`, `JsPageHandle` (tembel `kestrel-js-worker` iş parçacığı), `RuntimeLimits` (sonsuz döngü/yığın koruması), DOM bağları (`document.*`, `querySelector`, `innerHTML`, `style` Proxy, `addEventListener("click")`, `localStorage`), `EnginePage::hibernate_js()` (**-1.00 MiB / 0.45 ms**).
- `paint.rs` (430 satır) — `DisplayList` & `InteractiveHitbox` üretimi.
- `templates.rs` (596 satır) — `render_start_page_html`, `render_serp_html` (`sanitize_serp_snippet` ile XSS-güvenli ve ham `<b>` etiketsiz!), `render_error_page_html`.
- `lib.rs` (696 satır) — `BrowserEngine`, `EnginePage`, `TapOutcome`, `trim_memory()`.
- `tests/engine_tests.rs` (1.052 satır, 13 test).

## Kendi JS Motoruna Geçiş Noktası
- `src/js.rs` modülü [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] doğrultusunda `JsBackend` trait'i arkasına alınarak önce `kestrel-js` ile paralel test (lockstep doğrulama) yapılacak, sonra varsayılan motor `kestrel-js` olacaktır (bkz. [[MOC-Kestrel-JS]]).
- İlgili notlar: [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]], [[kestrel-render]], [[kestrel-android]].
