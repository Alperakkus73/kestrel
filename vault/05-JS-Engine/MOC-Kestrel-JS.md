---
tags: [moc, js-engine, roadmap, browser]
updated: 2026-12-26
status: ready-to-start
target_crate: crates/kestrel-js/
---

# `kestrel-js` — Kendi Saf-Rust JavaScript Motorumuz (MOC)

> **Vizyon:** [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] kararı doğrultusunda `boa_engine` bağımlılığını kaldırmak, mobil RAM bütçesine tam hükmetmek (`<= 32 MiB` sert sekme yığını, `0 B` boşta, anında `hibernate_js`) ve `ArenaDom` `NodeId(u32)` düğümlerine sıfır-yükle bağlanmak için sıfırdan saf-Rust ECMAScript motoru inşa ediyoruz.

---

## Çekirdek Belgeler

- [[JS-Engine-Architecture-Spec]] — 64-bit NaN-boxing `JsValue`, Arena + Mark-Sweep GC, Hidden Class (Shape) tabanlı nesne modeli, Register Bytecode VM, Inline Cache (IC) ve ARM64/x86_64 Baseline JIT tasarımı.
- [[JS-Test262-Milestones]] — Faz 1'den Faz 5'e adım adım Test262 kapıları, lockstep (`boa_engine` vs `kestrel-js`) doğrulama stratejisi ve [[kestrel-engine]] entegrasyon planı.
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] — Mimari gerekçe ve sınırlar.

---

## Planlanan Crate Dizin Yapısı (`crates/kestrel-js/`)

```text
crates/kestrel-js/
├── Cargo.toml           # Sifir C++, sifir dis JS motoru bagimliligi
└── src/
    ├── lib.rs           # Public API: JsEngine, JsRealm, JsValue, JsLimits, HostFn
    ├── value.rs         # 8-byte NaN-boxed JsValue (f64, i32, bool, null, undef, handle)
    ├── gc.rs            # Compact Arena Heap + Mark-Sweep GC + sert bellek butcesi
    ├── interner.rs      # String interning + kucuk/statik anahtar havuzu
    ├── lexer.rs         # ECMAScript UTF-8/UTF-16 uyumlu sifir-kopya Lexer
    ├── ast.rs           # Duz Arena AST (Vec<Expr>/Vec<Stmt>, sifir Box<Expr> kirliligi)
    ├── parser.rs        # Pratt + Recursive Descent ES2024 Parser + ASI kurallari
    ├── compiler.rs      # AST -> Register/Accumulator Bytecode + Scope/Upvalue analizi
    ├── vm.rs            # Sicak dongu Bytecode VM + Inline Cache + RuntimeLimits guard
    ├── object.rs        # Hidden Class (Shape) + Property Table + Prototype Zinciri
    ├── builtins/        # Object, Array, Function, String, Number, Math, JSON, Map, Set, Promise, RegExp
    └── jit/             # Faz 5: ARM64 & x86_64 Baseline JIT (opsiyonel feature)
```

---

## Başlamadan Önce Kontrol Listesi
- [x] [[MOC-Kestrel-Brain]] ve [[AI-Session-Bootstrap]] kuruldu.
- [x] [[kestrel-engine]] ve [[Memory-Budget-And-Idle-RAM-Diet]] sınırları belirlendi.
- [ ] **İlk Kod Adımı (Faz 1):** `crates/kestrel-js/` crate'ini workspace'e ekle, `value.rs` + `gc.rs` + `lexer.rs` + `ast.rs` + `parser.rs` + temel `compiler.rs`/`vm.rs` çekirdeğini inşa et.
