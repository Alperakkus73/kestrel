---
tags: [moc, js-engine, roadmap, browser]
updated: 2026-12-28
status: v0.2-webapis-test262
target_crate: crates/kestrel-js/
---

# `kestrel-js` — Kendi Saf-Rust JavaScript Motorumuz (MOC)

> **Vizyon & Güncel Durum:** [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] kararı tam gaz ilerliyor! [[kestrel-js]] (`22.365` satır, %100 saf-Rust, **0 `unsafe`**, doğal-`Send`) artık Binary Data (`ArrayBuffer`, 9 `TypedArray`, `DataView`, `TextEncoder`/`TextDecoder`), ES2024 Modülleri (`import`/`export`/dinamik `import()`/`import.meta`), resmi TC39 Test262 koşucusu (**15.022 / 33.699 = %44.58 PASS, 0 panik**) ve [[kestrel-engine]] üzerinde modern Web API'ler (`fetch`, `URL`, `setTimeout`/`rAF` Event Loop, `CustomEvent`, `MutationObserver`) ile donatıldı; boşta yeni VM `< 160 KiB`, uyutulunca **`0 B`** ve **0 arka plan OS iş parçacığı** gerektiriyor.

---

## Çekirdek Belgeler

- [[kestrel-js]] — Canlı crate kartı, modül satır sayıları, 35 test ve demir kurallar.
- [[JS-Engine-Architecture-Spec]] — 64-bit NaN-boxing `JsValue`, Arena + Mark-Sweep GC, Hidden Class (Shape) tabanlı nesne modeli, Bytecode VM, Inline Cache (IC) ve ARM64/x86_64 Baseline JIT tasarımı.
- [[JS-Test262-Milestones]] — Faz 1–4 tamamlanan kapılar, resmi 17-suite TC39 Test262 ilerleme tablosu (`%28.69 → %44.58`) ve sıradaki Faz 5 (PIC + ARM64 Baseline JIT) yol haritası.
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] — Mimari gerekçe ve sınırlar.

---

## Gerçekleştirilen Crate Dizin Yapısı (`crates/kestrel-js/` — 22.365 Satır)

```text
crates/kestrel-js/
├── Cargo.toml           # Yalnızca ahash + thiserror — 0 C/C++, 0 unsafe
├── src/
│   ├── lib.rs           # Public API: JsEngine, JsValue, JsLimits, StaticNativeFn, ModuleLoader, assert_send
│   ├── value.rs         # 8-byte NaN-boxed JsValue (f64, i32, bool, null, undef, 32-bit handle)
│   ├── interner.rs      # StringInterner + WellKnownKeys
│   ├── shape.rs         # Hidden Class (ShapeTable) + PropFlags geçiş ağacı
│   ├── heap.rs          # Homojen Arena Heap + Tri-Color Mark-Sweep GC + proto_epoch + sert tavan
│   ├── bytecode.rs      # Op IR, FunctionProto, Own+Proto Monomorfik InlineCache, ExceptionHandler
│   ├── lexer.rs         # ES2024 Lexer (ASI, regex-vs-div, template literals, #private)
│   ├── ast.rs           # ES2024 AST düğümleri (import/export, dinamik import, hesaplanan accessor)
│   ├── parser.rs        # Pratt + Recursive Descent ES2024 Parser
│   ├── compiler.rs      # Lexical scope + 3-aşamalı hoisting + for(let) upvalue + SetFunctionName + modüller
│   ├── module.rs        # ES2024 ModuleLoader, InMemoryModuleLoader, canlı bağlar, döngüsel import
│   ├── vm.rs            # Düz-yığın yinelemeli Bytecode VM + Own/Proto IC + 7 Error proto + katı mod + Promise
│   ├── test262.rs       # Resmi TC39 Test262 koşucusu (YAML frontmatter, harness, $DONE, negatif faz)
│   ├── bin/
│   │   └── kestrel-test262.rs  # Çok iş parçacıklı CLI koşucusu (--json-out, --md-out, --suite)
│   └── builtins/        # object, typed_array, collections, array, string, math_number, regexp, json
└── tests/               # core_language (11) · gc_and_memory (7) · modules_and_binary (6) · test262_conformance (7) · web_compat_realworld (4)
```

---

## Durum Kontrol Listesi
- [x] [[MOC-Kestrel-Brain]] ve [[AI-Session-Bootstrap]] kuruldu.
- [x] **Faz 1–3a (v0.1):** `crates/kestrel-js/` çekirdek VM, Hidden Classes, Own+Proto Monomorfik IC, Tri-Color GC, temel ES2024 built-in'leri (22 test).
- [x] **Faz 4a (v0.1 Entegrasyon):** [[kestrel-engine]] varsayılan motoru `JsEngineKind::KestrelJs` yapıldı (`0` OS worker, `boa_engine` Android'den çıkarıldı, `arm64-v8a` `.so` `6.32 MiB`).
- [x] **Faz 3b & 4b (v0.2 / v2.2):** Binary Data (`ArrayBuffer`/9 `TypedArray`/`DataView`/`TextEncoder`/`TextDecoder`) + ES2024 Modules (`import`/`export`/`import.meta`/dinamik `import()`) + Web API'ler (`web_apis.rs`: `fetch`/`URL`/`setTimeout`/`rAF` Event Loop/`CustomEvent`/`MutationObserver`/`atob`/`btoa`/`structuredClone`) + resmi TC39 Test262 koşucusu (**%28.69 → %44.58**, **15.022 / 33.699 PASS, 0 panik**).
- [ ] **Sıradaki Faz (Faz 5–6):** `WeakMap`/`WeakSet`/`BigInt`/generators/`Intl` + Test262 `%75+` + Polimorfik IC (4 girişli PIC) + ARM64/x86_64 Baseline JIT + `WebStreams`/`ResizeObserver`/gerçek ağlı SPA hidratasyonu.
