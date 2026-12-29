---
tags: [crate, browser, js-engine]
crate: kestrel-engine
path: crates/kestrel-engine/
tests: 25
status: active-kestrel-js-default
memory_target: "64B DomNode, <= 120 B/node (measured 108.3 B/node); active kestrel-js DOM page 161.4 KiB (< 200 KiB)"
---

# `kestrel-engine` — HTML5, CSS3, Taffy Layout, WebComponents, Medya, SPA Hydrator & `kestrel-js` Köprüsü

> **Rol:** %100 güvenli (`zero unsafe`) saf-Rust web tarayıcı motoru. `Kestrel-Lite` moduna ve `kestrel-cli` başsız render hattına güç verir. **Varsayılan JS motoru kendi saf-Rust [[kestrel-js]] motorumuzdur (`JsEngineKind::KestrelJs`)**; `boa_engine` (`JsEngineKind::Boa`, `feature = "boa-legacy"`) yalnızca lockstep fark doğrulaması için seçilebilir olarak korunur ve `kestrel-android`'de derlenmez.

## Modül Haritası (`crates/kestrel-engine/src/`)
- `dom.rs` — `ArenaDom`, `Html5TreeSink` (`html5ever 0.29`), **`DomNode` = 64 byte** (tek CPU cache line!), **Shadow DOM (`attach_shadow`, `shadow_roots`/`shadow_hosts` yan haritaları)**, `<template>` içeriği, `<slot>` light-DOM dağıtımı, `defined_custom_elements`, `<video poster>` görsel çıkarımı, `<script type="module">` ayırma, `parse_html` sonrası otomatik `shrink_to_fit()` (`10.008` düğüm = **1.03 MiB / 108.3 B/düğüm**, `0` boş kapasite).
- `css.rs` — `StyleEngine` (`cssparser 0.35`), mobil UA stil sayfası (`video`/`audio`/`template` dahil), kapsüllenmiş Shadow DOM stil ağacı, `:defined` özel öğe desteği, specificity + `!important` + `:root` `var(--*)` + `@media`.
- `layout.rs` — `LayoutEngine` (`taffy 0.9` Block, Flexbox, CSS Grid), Shadow DOM + `<slot>` birleşik ağaç (`collect_composed_children`), `16:9` `<video>` & `<audio>` yer tutucu yerleşimi, enjekte edilebilir `TextMeasurer`.
- `kestrel_js_bridge.rs` — **Varsayılan `kestrel-js` Web DOM Köprüsü:** Doğal-`Send` `KestrelJsRuntime`, **0 arka plan OS iş parçacığı**, **0 JS eval başlangıcı** (saf native Rust `Proxy` ile `Element.style`!), paylaşımlı `element_proto` ve `classlist_proto`, tam Custom Elements yaşam döngüsü (`customElements.{define,get,whenDefined,upgrade}`, `connectedCallback`, `attributeChangedCallback`), DOM sınıf hiyerarşisi (`EventTarget`→`HTMLElement`→`HTMLVideoElement`), ve **V8/Blink tarzı lazy self-replacing SPA globalleri** (`XMLHttpRequest`, `IntersectionObserver`, `ResizeObserver`, `requestIdleCallback`, `DOMParser`, `trustedTypes`, `history`, `localStorage`, `sessionStorage`, `customElements`).
- `web_apis.rs` — **Modern Web Platformu API'leri & HTML Event Loop (Lazy Prototipler):** `URL`/`URLSearchParams`, `setTimeout`/`setInterval`/`rAF`, `performance.now`, `fetch`/`Headers`/`Request`/`Response`/`AbortController`/`AbortSignal`, `Event`/`CustomEvent`, `MutationObserver`, `atob`/`btoa`, `structuredClone` — tüm ağır prototipler ilk erişimde anında oluşturulur (`0 B` kullanılmayan sayfalarda!).
- `spa_hydrator.rs` — **Saf-Rust Progresif SPA Hydrator:** Canlı `m.youtube.com` Home/Search/Watch (`ytInitialData` hex-escaped string + `ytInitialPlayerResponse` ham JSON + `videoMetadataViewModel` + doğrudan MP4/HLS akışı + `mqdefault.jpg` 16:9 küçük resimler), Reddit `<shreddit-post>` ve boş `__next`/`root` SPA kabuklarını `0 WebView` ile anında temiz semantik HTML5'e dönüştürür.
- `paint.rs` — `DisplayList` & `InteractiveHitbox` üretimi: `<video>`/`<audio>` posteri + karartma + `▶ OYNAT` / `▶ VIDEO` rozeti + süre etiketi + `MediaTarget`, ve interaktif `<form>`/`<input>`/`<textarea>` için `InputTarget`.
- `js.rs`, `templates.rs`, `lib.rs` — `BrowserEngine`, `EnginePage` (`TapOutcome::{PlayMedia, FocusInput}`, `build_form_submit_url`), `JsEngineKind`, `hibernate_js()` (`0 B`), `trim_memory()`.
- Testler (**25 test**): `tests/engine_tests.rs` (15), `tests/web_apis_tests.rs` (5), `tests/spa_and_media_tests.rs` (5 — `DomNode == 64B`, WebComponents/Shadow DOM/`<slot>`/`<template>`, XHR/Observers/History/matchMedia/DOMParser/trustedTypes, `<video>`/`<input>` `TapOutcome`, YouTube/Reddit/SPA hydrator).

## JS Motoru Lockstep & Web API Doğrulaması
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] doğrultusunda `JsEngineKind::KestrelJs` varsayılan; lazy self-replacing globaller + native Rust `Proxy` sayesinde tüm SPA + WebComponents API'leri eklendikten sonra bile aktif sayfa RAM'i **`161.4 KiB`** (`6.39×` vs Boa) olarak ölçüldü.
- İlgili notlar: [[kestrel-js]], [[MOC-Kestrel-JS]], [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]], [[kestrel-render]], [[kestrel-android]].
