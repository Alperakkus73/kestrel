---
tags: [js-engine, roadmap, contract]
updated: 2026-12-26
related: ["[[MOC-Kestrel-JS]]", "[[JS-Engine-Architecture-Spec]]", "[[kestrel-engine]]"]
---

# `kestrel-js` — Faz Planı & Test262 Kilometre Taşları

> **Kural:** Her faz tamamlanmadan bir sonrakine geçilmez; her fazın sonunda `cargo test -p kestrel-js`, `cargo clippy -p kestrel-js --all-targets -- -D warnings` ve bellek/hız ölçümü [[Benchmark-History-Log]]'a kaydedilir.

---

## Faz 1 — Çekirdek Dil & Düz-Yığın Bytecode VM (TAMAMLANDI ✅)
- [x] `crates/kestrel-js/` workspace'e eklendi (`Cargo.toml` + `src/` — 15.674 satır, 0 `unsafe`, 0 C/C++).
- [x] `value.rs`: 8-byte NaN-boxed `JsValue` (`f64`, `i32` hızlı yol, `bool`, `null`, `undefined`, 32-bit string/object/key/symbol kolları) + ECMA `ToBoolean`/`ToNumber`/`ToString`/`===`/`==` kuralları.
- [x] `lexer.rs` + `ast.rs` + `parser.rs`: ES2024 ifadeler, operatör önceliği, `var`/`let`/`const`, `if/else`, `while`, `do..while`, `for`/`for..in`/`for..of`, `switch`, `break`/`continue`, `function`, `return`, `try/catch/finally/throw`.
- [x] `compiler.rs` + `vm.rs`: Düz-yığın yinelemeli Bytecode VM (`dispatch_call_in_vm`, derin JS özyinelemesinde 0 Rust yığın taşması) + yakalanamaz `JsLimits` koruması.
- [x] **Kapı 1:** `core_language.rs` (11 test) + `gc_and_memory.rs` (7 test) + 0 clippy uyarısı PASS.

## Faz 2 — Nesneler, Hidden Class, Closure & Arena GC (TAMAMLANDI ✅)
- [x] `shape.rs` + `heap.rs`: `ShapeTable` Hidden Class geçişleri, tekil prototipler için `new_dict`, prototip zinciri (`__proto__`, `Object.create`, `instanceof`), yoğun `Array` hızlı yolu.
- [x] `compiler.rs` / `vm.rs`: Sözcüksel kapsam, 3-aşamalı hoisting, döngü-başına `for (let ...)` upvalue kapatma, `this` bağlama (`call`/`apply`/`bind`), `new` kurucu çağrıları.
- [x] `heap.rs`: Yinelemeli Tri-Color Mark-Sweep GC + döngüsel nesne toplama + `max_heap_bytes` (512 KiB sert tavan testi PASS).
- [x] **Kapı 2:** `Object`, `Array`, `Function`, `String`, `Number`, `Math`, `JSON`, `Proxy`, `Reflect` built-in'leri + döngüsel GC sızıntısız doğrulama PASS.

## Faz 3 — Modern ES6+ & Asenkron Mikro-Görev Kuyruğu (v0.1 TAMAMLANDI ✅)
- [x] `class` / `extends` / `super`, arrow functions, destructuring, spread/rest (`...`), default params, template literals, optional chaining (`?.`), nullish coalescing (`??`), `for..of` / `Symbol.iterator`, `#private` alan lexer desteği.
- [x] `Map`, `Set`, `Date`, `Error` hiyerarşisi, saf-Rust `RegExp` motoru.
- [x] `Promise` (`resolve`/`reject`/`all`/`race`/`allSettled`/`then`/`catch`/`finally`) + Microtask Queue + `async` / `await` + `queueMicrotask`.
- [x] **Kapı 3a:** Gerçek dünya web kalıpları (`web_compat_realworld.rs` — mini React VDOM + `useState`, reaktif `Proxy` store, JSON/RegExp akışı, yeniden girişli DOM köprüsü) PASS.
- [ ] **Kapı 3b (Sıradaki):** Resmi TC39 Test262 koşucusu entegrasyonu + `WeakMap`/`WeakSet`, `TypedArray`/`ArrayBuffer`, `BigInt`, generators (`function*`/`yield`), ES Modules (`import`/`export`), `Intl`.

## Faz 4 — `kestrel-engine` DOM Köprüsü & Lockstep Doğrulama (TAMAMLANDI ✅)
- [x] [[kestrel-engine]] `src/js.rs` içinde `JsEngineKind { KestrelJs (varsayılan), Boa }` soyutlaması ve `kestrel_js_bridge.rs` (0 arka plan OS iş parçacığı!).
- [x] Paylaşımlı `element_proto` & `classlist_proto` ile tam DOM bağları (`console.*`, `document.*`, `querySelector`/`querySelectorAll`, `innerHTML`, `classList`, `style` Proxy, `addEventListener`, kabarcıklanma, `localStorage`, `window`, `navigator`, `location`).
- [x] **Lockstep Testi:** `lockstep_differential_kestrel_js_vs_boa_full_dom_parity` 12-yönlü tam eşleşme + >5× aktif sayfa RAM düşüşü doğrulaması PASS; `demo-e2e` 10/10 PASS!
- [ ] **Kapı 4b (Sıradaki):** Web API genişlemesi (`fetch`, `URL`/`URLSearchParams`, `setTimeout`/`requestAnimationFrame` gerçek zamanlayıcı, `MutationObserver`, `ResizeObserver`, `CustomEvent`, `WebStreams`) — bağımsız (WebView'sız) YouTube/Reddit SPA çalıştırma ön koşulu.

## Faz 5 — Inline Cache (IC) & Baseline JIT Optimizasyonu (KISMEN TAMAMLANDI 🔄)
- [x] Monomorfik Öz-Özellik + 1-Hop Prototip Property Inline Cache (`get_prop_ic` / `set_prop_ic` + `proto_epoch` geçersizleştirme) + `Array.length` satır içi hızlı yol (**>99% IC isabet oranı**).
- [x] `kestrel-cli bench` içinde Benchmark E (`kestrel-js` vs `boa_engine`) başa baş karşılaştırması.
- [ ] Polimorfik IC (4 girişli PIC) + sıcak fonksiyon sayacı + ARM64 & x86_64 Baseline JIT + `boa_engine` bağımlılığının Workspace'ten tamamen çıkarılması (`libkestrel_android.so < 7.0 MiB` hedefi).
