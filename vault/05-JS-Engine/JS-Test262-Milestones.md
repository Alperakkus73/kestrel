---
tags: [js-engine, roadmap, contract]
updated: 2026-12-26
related: ["[[MOC-Kestrel-JS]]", "[[JS-Engine-Architecture-Spec]]", "[[kestrel-engine]]"]
---

# `kestrel-js` — Faz Planı & Test262 Kilometre Taşları

> **Kural:** Her faz tamamlanmadan bir sonrakine geçilmez; her fazın sonunda `cargo test -p kestrel-js`, `cargo clippy -p kestrel-js --all-targets -- -D warnings` ve bellek/hız ölçümü [[Benchmark-History-Log]]'a kaydedilir.

---

## Faz 1 — Çekirdek Dil & Register VM (Hedef: Temel İfadeler + Kontrol Akışı)
- [ ] `crates/kestrel-js/` workspace'e eklenir (`Cargo.toml` + `src/`).
- [ ] `value.rs`: 64-bit NaN-boxed `JsValue` (f64, i32, bool, null, undefined, string/object handles) + ECMA `ToBoolean`/`ToNumber`/`ToString`/`===`/`==` kuralları.
- [ ] `lexer.rs` + `ast.rs` + `parser.rs`: İfadeler, operatör önceliği, `var`/`let`/`const`, `if/else`, `while`, `for`, `switch`, `break`/`continue`, `function`, `return`, `try/catch/finally/throw`.
- [ ] `compiler.rs` + `vm.rs`: Register Bytecode üretici + yürütücü + `RuntimeLimits` (talimat/döngü/yığın sınırı).
- [ ] **Kapı 1:** Fibonacci, asal sayı, string işleme ve `try/catch` birim testleri + 0 uyarı.

## Faz 2 — Nesneler, Hidden Class, Closure & Arena GC
- [ ] `object.rs`: Shape (Hidden Class) geçişleri, prototip zinciri (`__proto__`, `Object.create`, `instanceof`), `Array` (yoğun hızlı yol + `push`/`pop`/`map`/`filter`/`reduce`/`join`/`slice`).
- [ ] `compiler.rs` / `vm.rs`: Lexical scope, upvalue yakalama (open → closed upvalue) ile gerçek closure'lar, `this` bağlama (`call`/`apply`/`bind`), `new` kurucu çağrıları.
- [ ] `gc.rs`: Tri-Color Mark-Sweep GC + döngüsel nesne toplama testi + `max_heap_bytes` sınırı.
- [ ] **Kapı 2:** Temel `Object`/`Array`/`Function`/`String`/`Number`/`Math`/`JSON` built-in'leri + döngüsel GC bellek sızıntısı sıfır testi.

## Faz 3 — Modern ES6+ & Asenkron Mikro-Görev Kuyruğu
- [ ] `class` / `extends` / `super`, arrow functions, destructuring, spread/rest (`...`), default params, template literals, `for..of` / `Symbol.iterator`.
- [ ] `Map`, `Set`, `WeakMap`, `Date`, `Error` alt sınıfları, `RegExp` (saf-Rust regex motoru veya özel NFA/backtracking motoru).
- [ ] `Promise` + Microtask Queue + `async` / `await` olay döngüsü (event loop).
- [ ] **Kapı 3:** Test262 temel dil alt kümesinde ölçülebilir geçiş oranı raporu + `kestrel-cli bench` karşılaştırması.

## Faz 4 — `kestrel-engine` DOM Köprüsü & Lockstep Doğrulama
- [ ] [[kestrel-engine]] `src/js.rs` içinde `JsBackend` trait soyutlaması.
- [ ] `kestrel-js` Host API ile tüm mevcut DOM bağları (`console.*`, `document.*`, `querySelector`, `innerHTML`, `classList`, `style`, `addEventListener("click")`, `localStorage`, `window`, `navigator`).
- [ ] **Lockstep Testi:** Tüm `kestrel-engine` ve `demo-e2e` JS senaryolarında `boa_engine` ile birebir aynı DOM sonucu doğrulaması.
- [ ] `kestrel-engine` varsayılan JS motoru olarak `kestrel-js`'e geçiş + `libkestrel_android.so` boyut düşüşünün ölçülmesi!

## Faz 5 — Inline Cache (IC) & Baseline JIT Optimizasyonu
- [ ] Monomorfik / Polimorfik Property Inline Cache (`GetPropIC`, `SetPropIC`).
- [ ] Sıcak fonksiyon sayacı + ARM64 & x86_64 Baseline JIT (sıcak döngüleri doğrudan makine koduna derleme).
- [ ] `kestrel-cli bench` içinde `kestrel-js` vs `boa_engine` hız ve bellek karşılaştırma raporu.
