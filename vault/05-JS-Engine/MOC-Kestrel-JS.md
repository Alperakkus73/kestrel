---
tags: [moc, js-engine, roadmap, browser]
updated: 2026-12-26
status: v0.1-live-default
target_crate: crates/kestrel-js/
---

# `kestrel-js` — Kendi Saf-Rust JavaScript Motorumuz (MOC)

> **Vizyon & Güncel Durum:** [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] kararı hayata geçirildi! [[kestrel-js]] (`15.674` satır, %100 saf-Rust, **0 `unsafe`**, doğal-`Send`) artık [[kestrel-engine]] içinde **varsayılan JS motoru** (`JsEngineKind::KestrelJs`) olarak çalışıyor; boşta yeni VM `< 160 KiB`, uyutulunca **`0 B`** ve arka plan OS iş parçacığı (**0 worker thread**) gerektirmiyor.

---

## Çekirdek Belgeler

- [[kestrel-js]] — Canlı crate kartı, modül satır sayıları, 22 test ve demir kurallar.
- [[JS-Engine-Architecture-Spec]] — 64-bit NaN-boxing `JsValue`, Arena + Mark-Sweep GC, Hidden Class (Shape) tabanlı nesne modeli, Bytecode VM, Inline Cache (IC) ve ARM64/x86_64 Baseline JIT tasarımı.
- [[JS-Test262-Milestones]] — Faz 1–4 tamamlanan kapılar, lockstep (`boa_engine` vs `kestrel-js`) doğrulaması ve Faz 5–6 (tam Test262, Web API'ler, Baseline JIT) yol haritası.
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] — Mimari gerekçe ve sınırlar.

---

## Gerçekleştirilen Crate Dizin Yapısı (`crates/kestrel-js/` — 15.674 Satır)

```text
crates/kestrel-js/
├── Cargo.toml           # Yalnızca ahash + thiserror — 0 C/C++, 0 unsafe
├── src/
│   ├── lib.rs           # Public API: JsEngine, JsValue, JsLimits, StaticNativeFn, assert_send
│   ├── value.rs         # 8-byte NaN-boxed JsValue (f64, i32, bool, null, undef, 32-bit handle)
│   ├── interner.rs      # StringInterner + WellKnownKeys
│   ├── shape.rs         # Hidden Class (ShapeTable) + PropFlags geçiş ağacı
│   ├── heap.rs          # Homojen Arena Heap + Tri-Color Mark-Sweep GC + proto_epoch + sert tavan
│   ├── bytecode.rs      # Op IR, FunctionProto, Own+Proto Monomorfik InlineCache, ExceptionHandler
│   ├── lexer.rs         # ES2024 Lexer (ASI, regex-vs-div, template literals, #private)
│   ├── ast.rs           # ES2024 AST düğümleri
│   ├── parser.rs        # Pratt + Recursive Descent ES2024 Parser
│   ├── compiler.rs      # Lexical scope + 3-aşamalı hoisting + for(let) upvalue + try/catch/finally
│   ├── vm.rs            # Düz-yığın yinelemeli Bytecode VM + Own/Proto IC + Proxy + Promise/async
│   └── builtins/        # object, array, string, math_number, collections (Map/Set/Promise/Date/Error), json, regexp
└── tests/               # core_language.rs (11) · gc_and_memory.rs (7) · web_compat_realworld.rs (4)
```

---

## Durum Kontrol Listesi
- [x] [[MOC-Kestrel-Brain]] ve [[AI-Session-Bootstrap]] kuruldu.
- [x] **Faz 1–3 (v0.1):** `crates/kestrel-js/` (8B NaN-boxing, ShapeTable, Own+Proto Monomorfik IC, Tri-Color GC, ES2024 Lexer/Parser/Compiler/Düz-yığın VM, tam built-in'ler, 22 test).
- [x] **Faz 4 (v0.1 Entegrasyon):** [[kestrel-engine]] varsayılan motoru `JsEngineKind::KestrelJs` yapıldı (`kestrel_js_bridge.rs`, 0 OS worker thread, `boa_engine` ile 12-yönlü lockstep fark testi PASS) + [[kestrel-cli]] Benchmark E eklendi.
- [ ] **Sıradaki Faz (Faz 5–6):** Resmi Test262 koşucusu + ES Modules (`import`/`export`), `WeakMap`/`WeakSet`/TypedArrays/Intl + Web API genişlemesi (`fetch`, `URL`, `MutationObserver`, tam Event Loop) + ARM64/x86_64 Baseline JIT + `boa_engine` bağımlılığının tamamen kaldırılması.
