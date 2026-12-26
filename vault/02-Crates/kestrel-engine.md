---
tags: [crate, browser, js-engine]
crate: kestrel-engine
path: crates/kestrel-engine/
loc: 11874
tests: 14
status: active-kestrel-js-default
memory_target: "64B DomNode, <= 120 B/node (measured 108.3 B/node); active kestrel-js DOM page < 200 KiB"
---

# `kestrel-engine` — HTML5, CSS3, Taffy Layout & `kestrel-js` Köprüsü

> **Rol:** %100 güvenli (`zero unsafe`) saf-Rust web tarayıcı motoru. `Kestrel-Lite` moduna ve `kestrel-cli` başsız render hattına güç verir. **Artık varsayılan JS motoru kendi saf-Rust [[kestrel-js]] motorumuzdur (`JsEngineKind::KestrelJs`)**; `boa_engine` (`JsEngineKind::Boa`) yalnızca lockstep fark (differential) doğrulaması için seçilebilir olarak korunur.

## Modül Haritası (`crates/kestrel-engine/src/`)
- `dom.rs` (1.399 satır) — `ArenaDom`, `Html5TreeSink` (`html5ever 0.29`), **`DomNode` = 64 byte** (tek CPU cache line!), `parse_html` sonrası otomatik `shrink_to_fit()` (`10.008` düğüm = **1.03 MiB / 108.3 B/düğüm**, `0` boş kapasite).
- `css.rs` (2.967 satır) — `StyleEngine` (`cssparser 0.35`), mobil UA stil sayfası, specificity + `!important` + `:root` `var(--*)` + `@media` (`max-width`, `prefers-color-scheme`), kombinatör/öznitelik/pseudo seçiciler.
- `layout.rs` (1.128 satır) — `LayoutEngine` (`taffy 0.9` Block, Flexbox, CSS Grid), enjekte edilebilir `TextMeasurer` trait'i.
- `kestrel_js_bridge.rs` (1.341 satır) — **Varsayılan `kestrel-js` Web DOM Köprüsü:** Doğal-`Send` `KestrelJsRuntime`, **0 arka plan OS iş parçacığı**, paylaşımlı `element_proto` (12 accessor + 11 metot) ve `classlist_proto` (düğüm başına 23 closure yerine tek yuvasız `HostObject`!), `style` Proxy, olay kabarcıklanması (`preventDefault`/`stopPropagation`), `localStorage`, `window`/`navigator`/`location`.
- `js.rs` (2.113 satır) — `JsEngineKind { KestrelJs (varsayılan), Boa }`, `JsRuntime`, `JsPageHandle` (`KestrelJs` için satır içi `Mutex<Option<Box<KestrelJsRuntime>>>` → sıfır worker thread; `Boa` için eski worker fallback), canlı bellek raporu (`estimated_memory_bytes`), `EnginePage::hibernate_js()` (`0 B`).
- `paint.rs` (430 satır) — `DisplayList` & `InteractiveHitbox` üretimi.
- `templates.rs` (596 satır) — `render_start_page_html`, `render_serp_html` (`sanitize_serp_snippet` ile XSS-güvenli ve ham `<b>` etiketsiz!), `render_error_page_html`.
- `lib.rs` (698 satır) — `BrowserEngine`, `EnginePage`, `TapOutcome`, `trim_memory()`.
- `tests/engine_tests.rs` (1.202 satır, **14 test** — `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` dahil!).

## JS Motoru Lockstep Doğrulaması
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] doğrultusunda `JsEngineKind::KestrelJs` varsayılan yapıldı; `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` testi 12 farklı DOM/style/event/localStorage/eval senaryosunda `kestrel-js` ile `boa_engine` sonuçlarının birebir eşleştiğini ve aktif sayfa RAM'inin **>5× daha hafif** olduğunu her CI koşusunda doğrular.
- İlgili notlar: [[kestrel-js]], [[MOC-Kestrel-JS]], [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]], [[kestrel-render]], [[kestrel-android]].
