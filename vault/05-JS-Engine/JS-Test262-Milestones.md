---
tags: [js-engine, roadmap, contract]
updated: 2026-12-28
related: ["[[MOC-Kestrel-JS]]", "[[JS-Engine-Architecture-Spec]]", "[[kestrel-engine]]"]
---

# `kestrel-js` — Faz Planı & Resmi TC39 Test262 Kilometre Taşları

> **Kural:** Her faz tamamlanmadan bir sonrakine geçilmez; her fazın sonunda `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, resmi Test262 koşumu (`kestrel-test262`) ve `--release` bellek/hız ölçümü [[Benchmark-History-Log]]'a kaydedilir.

---

## Faz 1 — Çekirdek Dil & Düz-Yığın Bytecode VM (TAMAMLANDI ✅)
- [x] `crates/kestrel-js/` workspace'e eklendi (**22.365 satır**, %100 saf-Rust, **0 `unsafe`**, **0 C/C++**).
- [x] `value.rs`: 8-byte NaN-boxed `JsValue` (`f64`, `i32` hızlı yol, `bool`, `null`, `undefined`, 32-bit string/object/key/symbol kolları) + ECMA `ToBoolean`/`ToNumber`/`ToString`/`===`/`==` kuralları.
- [x] `lexer.rs` + `ast.rs` + `parser.rs`: ES2024 ifadeler, operatör önceliği, `var`/`let`/`const`, `if/else`, `while`, `do..while`, `for`/`for..in`/`for..of`, `switch`, `break`/`continue`, `function`, `return`, `try/catch/finally/throw`.
- [x] `compiler.rs` + `vm.rs`: Düz-yığın yinelemeli Bytecode VM (`dispatch_call_in_vm`, derin JS özyinelemesinde 0 Rust yığın taşması) + yakalanamaz `JsLimits` koruması + yeniden girişli `eval()` bütçe koruması.
- [x] **Kapı 1:** `core_language.rs` (11 test) + `gc_and_memory.rs` (7 test) + 0 clippy uyarısı PASS.

## Faz 2 — Nesneler, Hidden Class, Closure & Arena GC (TAMAMLANDI ✅)
- [x] `shape.rs` + `heap.rs`: `ShapeTable` Hidden Class geçişleri, tekil prototipler için `new_dict`, prototip zinciri (`__proto__`, `Object.create`, `instanceof`), yoğun `Array` hızlı yolu.
- [x] `compiler.rs` / `vm.rs`: Sözcüksel kapsam, 3-aşamalı hoisting, döngü-başına `for (let ...)` upvalue kapatma, `this` bağlama (`call`/`apply`/`bind`), `new` kurucu çağrıları, `SetFunctionName`, katı mod (`"use strict"`) denetimleri.
- [x] `heap.rs`: Yinelemeli Tri-Color Mark-Sweep GC + döngüsel nesne toplama + `max_heap_bytes` (512 KiB sert tavan testi PASS).
- [x] **Kapı 2:** Tam ES2024 `Object` descriptor API'leri (`defineProperty`/`defineProperties`/`getOwnPropertyDescriptor(s)`/`getOwnPropertySymbols`/`seal`/`isSealed`/`preventExtensions`/`isExtensible`/`isFrozen`), 7 ayrı standart `Error` prototipi, `is_constructor` denetimi, paylaşımlı `%IteratorPrototype%`, `eval`, `new Function`, `Proxy`, `Reflect` PASS.

## Faz 3 — Modern ES6+, Binary Data, ES2024 Modules & Resmi Test262 (v2.2 TAMAMLANDI ✅)
- [x] `class` / `extends` / `super` (sayılamaz metotlar & hesaplanan accessor'lar), arrow functions, destructuring, spread/rest (`...`), default params, template literals, optional chaining (`?.`), nullish coalescing (`??`), `for..of` / `Symbol.iterator`, `#private` alan lexer desteği.
- [x] `Map`, `Set`, `Date`, `Error` hiyerarşisi, saf-Rust `RegExp`, `Promise` + Microtask Queue + `async`/`await` + `queueMicrotask`.
- [x] **Binary Data (`builtins/typed_array.rs` — 1.678 satır):** `ArrayBuffer`, 9 `TypedArray` görünümü (`Int8`..`Float64`), `%TypedArray%` içsel üst kurucu, prototip getter'ları, `DataView`, `TextEncoder`/`TextDecoder`.
- [x] **ES2024 Modules (`module.rs` — 187 satır):** `import`/`export`, canlı bağlar (`Op::ExportLiveBinding`), yeniden dışa aktarım (`export * from`), döngüsel modül desteği, `import.meta`, dinamik `import()`, `ModuleLoader` & `InMemoryModuleLoader`.
- [x] **Resmi TC39 Test262 Koşucusu (`test262.rs` + `bin/kestrel-test262.rs` + `tests/test262_conformance.rs`):** YAML frontmatter ayrıştırıcı, harness yükleyici (`assert.js`, `sta.js`, `propertyHelper.js`, `isConstructor.js`, `compareArray.js`, `doneprintHandle.js`, `tcoHelper.js`), `$DONE` asenkron testi, negatif faz/tip kontrolü, çok iş parçacıklı koşum & JSON/Markdown raporlama.
- [x] **Kapı 3a & 3b:** `modules_and_binary.rs` (6 test) + `test262_conformance.rs` (7 test) + `web_compat_realworld.rs` (4 test) PASS; **33.921 resmi TC39 Test262 dosyasında 0 panik, 0 takılma!**
- [ ] **Kapı 3c (Sıradaki):** `WeakMap`/`WeakSet`, `BigInt`, generators (`function*`/`yield`), `for await..of`, `Intl`, tam `RegExp` Unicode property escapes, Test262 `%44.58 → %75+` tırmanışı.

### Resmi TC39 Test262 İlerleme Tablosu (33.699 Çalıştırılabilir Test · 222 `_FIXTURE.js` Atlandı · `--release`)

| Suite | Başlangıç (Baseline) | Dalga 1 (Wave 1) | Dalga 2 (v2.2 Final) | Geçen / Toplam |
| :--- | ---: | ---: | ---: | ---: |
| `built-ins/Math` | %42.81 | %69.11 | **%94.19** | 308 / 327 |
| `language/types` | %80.53 | %90.27 | **%87.61** | 99 / 113 |
| `built-ins/Object` | %21.14 | %78.57 | **%80.29** | 2.742 / 3.415 |
| `built-ins/Number` | %50.29 | %65.88 | **%71.18** | 242 / 340 |
| `language/module-code` | %61.56 | %65.06 | **%65.06** | 391 / 601 |
| `built-ins/Map` | %18.84 | %50.24 | **%55.56** | 115 / 207 |
| `built-ins/String` | %33.68 | %44.99 | **%48.63** | 602 / 1.238 |
| `built-ins/DataView` | %13.39 | %45.00 | **%48.39** | 271 / 560 |
| `built-ins/JSON` | %19.88 | %42.77 | **%45.78** | 76 / 166 |
| `built-ins/Array` | %34.23 | %41.44 | **%42.63** | 1.319 / 3.094 |
| `language/expressions` | %34.32 | %41.22 | **%42.23** | 4.747 / 11.241 |
| `built-ins/Set` | %13.28 | %35.42 | **%37.76** | 145 / 384 |
| `built-ins/TypedArray` | %3.79 | %31.87 | **%34.00** | 494 / 1.453 |
| `language/statements` | %25.15 | %32.59 | **%33.52** | 3.170 / 9.457 |
| `language/block-scope` | %33.10 | %33.10 | **%33.10** | 48 / 145 |
| `built-ins/ArrayBuffer` | %13.96 | %25.68 | **%28.38** | 63 / 222 |
| `built-ins/Promise` | %17.66 | %24.46 | **%25.82** | 190 / 736 |
| **TOPLAM (17 Suite)** | **%28.69** (9.668, 1 panik) | **%43.00** (14.492, 0 panik) | **%44.58** (**15.022 / 33.699**, **0 panik**) | **+5.354 test (+15.89 puan)** |

## Faz 4 — `kestrel-engine` DOM Köprüsü, Web API'ler & HTML Event Loop (TAMAMLANDI ✅)
- [x] [[kestrel-engine]] `src/js.rs` içinde `JsEngineKind { KestrelJs (varsayılan), Boa }` soyutlaması ve `kestrel_js_bridge.rs` (0 arka plan OS iş parçacığı!).
- [x] Paylaşımlı `element_proto` & `classlist_proto` ile tam DOM bağları (`console.*`, `document.*`, `querySelector`/`querySelectorAll`, `innerHTML`, `classList`, `style` Proxy, `addEventListener`/`removeEventListener`, kabarcıklanma, `localStorage`, `window`, `navigator`, `location`).
- [x] **Lockstep Testi:** `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` 12-yönlü tam eşleşme doğrulaması PASS; `demo-e2e` 10/10 PASS!
- [x] **Kapı 4b — Web API'ler & Event Loop (`crates/kestrel-engine/src/web_apis.rs` — 3.138 satır, `tests/web_apis_tests.rs` — 5 test PASS):**
  - `URL` & `URLSearchParams` (tam WHATWG ayrıştırma, çözümleme, `searchParams` canlı senkronizasyonu).
  - Gerçek HTML Event Loop: `setTimeout`, `clearTimeout`, `setInterval`, `clearInterval`, `requestAnimationFrame`, `cancelAnimationFrame`, `performance.now`, `tick_event_loop(advance_ms)`.
  - `fetch`, `Headers`, `Request`, `Response` (`text`/`json`/`arrayBuffer`/`bytes`/`clone`), `AbortController` & `AbortSignal` (`AbortError`), enjekte edilebilir `FetchTransport`.
  - `Event` & `CustomEvent` (`detail`, `bubbles`, `cancelable`), `dispatchEvent`, `removeEventListener`, `MutationObserver` (childList / attributes / subtree kayıtları), `atob`/`btoa`, `structuredClone`, `<script type="module">` desteği.
- [ ] **Kapı 4c (Sıradaki):** `ResizeObserver`, `IntersectionObserver`, `ReadableStream`/`WritableStream`, `FormData`, `History`/`PushState`, gerçek ağlı `FetchTransport` + SPA hidratasyon doğrulaması.

## Faz 5 — Inline Cache (IC) & Baseline JIT Optimizasyonu (KISMEN TAMAMLANDI 🔄)
- [x] Monomorfik Öz-Özellik + 1-Hop Prototip Property Inline Cache (`get_prop_ic` / `set_prop_ic` + `proto_epoch` geçersizleştirme) + `Array.length` satır içi hızlı yol (**>99% IC isabet oranı**).
- [x] `kestrel-cli bench` içinde Benchmark E (`kestrel-js` vs `boa_engine`) başa baş karşılaştırması.
- [x] `boa_engine` bağımlılığı `kestrel-android`'den tamamen çıkarıldı (`0` Boa, `libkestrel_android.so` `arm64-v8a` **6.32 MiB < 7.0 MiB**).
- [ ] Polimorfik IC (4 girişli PIC) + sıcak fonksiyon sayacı + ARM64 & x86_64 Baseline JIT.
