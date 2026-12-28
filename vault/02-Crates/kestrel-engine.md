---
tags: [crate, browser, js-engine]
crate: kestrel-engine
path: crates/kestrel-engine/
loc: 15997
tests: 19
status: active-kestrel-js-default
memory_target: "64B DomNode, <= 120 B/node (measured 108.3 B/node); active kestrel-js DOM page < 200 KiB"
---

# `kestrel-engine` — HTML5, CSS3, Taffy Layout, Web API'ler & `kestrel-js` Köprüsü

> **Rol:** %100 güvenli (`zero unsafe`) saf-Rust web tarayıcı motoru. `Kestrel-Lite` moduna ve `kestrel-cli` başsız render hattına güç verir. **Varsayılan JS motoru kendi saf-Rust [[kestrel-js]] motorumuzdur (`JsEngineKind::KestrelJs`)**; `boa_engine` (`JsEngineKind::Boa`, `feature = "boa-legacy"`) yalnızca lockstep fark doğrulaması için seçilebilir olarak korunur ve `kestrel-android`'de derlenmez.

## Modül Haritası (`crates/kestrel-engine/src/`)
- `dom.rs` (1.422 satır) — `ArenaDom`, `Html5TreeSink` (`html5ever 0.29`), **`DomNode` = 64 byte** (tek CPU cache line!), `<script type="module">` ayırma, `parse_html` sonrası otomatik `shrink_to_fit()` (`10.008` düğüm = **1.03 MiB / 108.3 B/düğüm**, `0` boş kapasite).
- `css.rs` (2.967 satır) — `StyleEngine` (`cssparser 0.35`), mobil UA stil sayfası, specificity + `!important` + `:root` `var(--*)` + `@media` (`max-width`, `prefers-color-scheme`), kombinatör/öznitelik/pseudo seçiciler.
- `layout.rs` (1.128 satır) — `LayoutEngine` (`taffy 0.9` Block, Flexbox, CSS Grid), enjekte edilebilir `TextMeasurer` trait'i.
- `kestrel_js_bridge.rs` (1.624 satır) — **Varsayılan `kestrel-js` Web DOM Köprüsü:** Doğal-`Send` `KestrelJsRuntime`, **0 arka plan OS iş parçacığı**, paylaşımlı `element_proto` ve `classlist_proto`, `style` Proxy, olay kabarcıklanması (`addEventListener`/`removeEventListener`/`dispatchEvent`/`preventDefault`/`stopPropagation`), `localStorage`, `window`/`navigator`/`location`, ES modül yükleyici ve `tick_event_loop` entegrasyonu.
- `web_apis.rs` (3.138 satır) — **Modern Web Platformu API'leri & HTML Event Loop:** `URL`/`URLSearchParams`, `setTimeout`/`clearTimeout`/`setInterval`/`clearInterval`, `requestAnimationFrame`/`cancelAnimationFrame`, `performance.now`, `fetch`/`Headers`/`Request`/`Response`/`AbortController`/`AbortSignal` (enjekte edilebilir `FetchTransport`), `Event`/`CustomEvent`, `MutationObserver`, `atob`/`btoa`, `structuredClone`.
- `js.rs` (2.364 satır) — `JsEngineKind { KestrelJs (varsayılan), Boa }`, `JsRuntime`, `JsPageHandle` (`KestrelJs` için satır içi `Mutex<Option<Box<KestrelJsRuntime>>>` → sıfır worker thread), `ScriptUnit::{Classic, Module}`, `register_module`, `tick_event_loop`, canlı bellek raporu (`estimated_memory_bytes`), `EnginePage::hibernate_js()` (`0 B`).
- `paint.rs` (430 satır) — `DisplayList` & `InteractiveHitbox` üretimi.
- `templates.rs` (596 satır) — `render_start_page_html`, `render_serp_html` (`sanitize_serp_snippet` ile XSS-güvenli ve ham `<b>` etiketsiz!), `render_error_page_html`.
- `lib.rs` (720 satır) — `BrowserEngine`, `EnginePage`, `TapOutcome`, `trim_memory()`.
- Testler (1.608 satır, **19 test**): `tests/engine_tests.rs` (1.202 satır, **14 test** — `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` dahil) + `tests/web_apis_tests.rs` (406 satır, **5 test** — `URL`/`URLSearchParams`, zamanlayıcılar & rAF Event Loop, `fetch`/`Headers`/`Response`/`AbortController`, `Event`/`CustomEvent`/`MutationObserver`/`atob`/`btoa`/`structuredClone`, `<script type="module">` DOM etkileşimi).

## JS Motoru Lockstep & Web API Doğrulaması
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] doğrultusunda `JsEngineKind::KestrelJs` varsayılan yapıldı; `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` testi 12 farklı DOM/style/event/localStorage/eval senaryosunda `kestrel-js` ile `boa_engine` sonuçlarının birebir eşleştiğini doğrular.
- İlgili notlar: [[kestrel-js]], [[MOC-Kestrel-JS]], [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]], [[kestrel-render]], [[kestrel-android]].
