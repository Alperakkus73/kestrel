---
tags: [crate, js-engine, browser]
crate: kestrel-js
path: crates/kestrel-js/
tests: 36
status: active-default
memory_target: "8B NaN-boxed JsValue, < 160 KiB fresh idle VM (107.0 KiB measured), 0 B when hibernated, 0 OS threads"
---

# `kestrel-js` — Saf-Rust, Zero-`unsafe`, Doğal-`Send` ECMAScript Motoru

> **Rol:** Kestrel'in kendi sıfırdan yazdığı, %100 güvenli (`zero unsafe`), sıfır C/C++ bağımlılıklı, doğal olarak `Send` olan ultra-hafif mobil JavaScript (ES2024) motoru. [[kestrel-engine]] içinde **varsayılan JS motoru** (`JsEngineKind::KestrelJs`) olarak çalışır, arka plan OS iş parçacığı gerektirmez ve resmi TC39 Test262 paketiyle (17 suite, 33.699 test: **%44.58 / 15.022 PASS, 0 panik**) sürekli ölçülür.

## Modül Haritası (`crates/kestrel-js/src/`)
- `lib.rs` — Genel API (`JsEngine`, `JsValue`, `JsLimits`, `JsError`, `HeapStats`, `IcStats`, `NativeFn`, `StaticNativeFn`, `ModuleLoader`, `InMemoryModuleLoader`) + derleme zamanı `assert_send::<JsEngine>()`.
- `value.rs` — **8-byte NaN-boxed `JsValue(u64)`** (`Copy`, `Send + Sync`, `const` boyut doğrulamalı): IEEE 754 `f64`, hızlı yol `i32` (`-0.0` korunur), `bool`, `null`, `undefined`, 32-bit arena kolları (`ObjId`, `StrId`, `KeyId`, `SymId`).
- `interner.rs` — `StringInterner` + `WellKnownKeys` (sıfır tahsisli bilinen özellik anahtarları).
- `shape.rs` — **Hidden Classes (`ShapeTable`)**: `ShapeId::ROOT`, `ShapeId::DICTIONARY`, `PropFlags`, `< 8` özellikte doğrusal tarama / `>= 8` özellikte `AHashMap` geçiş ağacı.
- `heap.rs` — Homojen tipli Arena `Heap` (`Vec<Option<JsObject>>`, serbest listeler), `ObjectKind::{ArrayBuffer, TypedArray, DataView, ModuleNamespace, WeakMap, WeakSet, ...}`, tekil yerleşik prototipler için `JsObject::new_dict`, **gerçek ephemeron sabit nokta izlemeli yinelemeli Tri-Color Mark-Sweep GC** (`collect_garbage` — canlı anahtara bağlı `WeakMap` değerlerini korur, ölü anahtar kayıtlarını süpürür), `proto_epoch` prototip IC geçersizleştirme sayacı, `is_constructor` kurucu işareti ve sert `max_heap_bytes` mobil tavanı.
- `bytecode.rs` — `Op` bytecode yönerge kümesi (`DynamicImport`, `ImportMeta`, `ExportLiveBinding`, `ExportStar`, `DefineComputedAccessor`, `DefineMethodProp`, `DefineComputedMethodProp` dahil), `FunctionProto`, **Monomorfik + 1-Hop Prototip `InlineCache`**, `UpvalueDesc`, `ExceptionHandler`.
- `lexer.rs` — ES2024 Lexer: ASI (`had_newline`), regex-vs-bölme bağlamı, iç içe template literals, ES2022 `#private` alanları, sayı ayırıcıları, HTML yorum toleransı.
- `ast.rs` & `parser.rs` — Tam ES2024 Pratt + Recursive Descent ayrıştırıcı (`import`/`export`, dinamik `import()`, `import.meta`, hesaplanan getter/setter).
- `compiler.rs` — Sözcüksel kapsamlı bytecode derleyici: 3 aşamalı hoisting, döngü-başına `for (let ...)` upvalue kapatma, `try/catch/finally`, ES2024 `SetFunctionName`, sayılamaz sınıf metotları, modül canlı bağlama kod üretimi.
- `module.rs` — **ES2024 Modül Yükleyici:** `ModuleLoader` trait, `InMemoryModuleLoader`, belirteç çözümleme (`resolve_specifier`), bağımlılık grafiği (`collect_module_dependencies`), döngüsel import ve yeniden dışa aktarım (`export * from`).
- `vm.rs` — **Düz-yığın yinelemeli Bytecode VM** (`dispatch_call_in_vm`), Monomorfik Öz-Özellik + 1-Hop Prototip IC + `Array.length` hızlı yolu, 7 ayrı standart `Error` prototipi, paylaşımlı `%IteratorPrototype%`, katı mod (`"use strict"`) denetimleri, `Proxy` tuzakları, `Promise` + mikro-görev kuyruğu + `Op::Await`, yeniden girişli `eval()` bütçe koruması, `host_data: Option<Box<dyn Any + Send>>` + `StaticNativeFn`, yakalanamaz `RuntimeLimits` korumaları.
- `test262.rs` & `bin/kestrel-test262.rs` — **Resmi TC39 Test262 Koşucusu:** YAML frontmatter ayrıştırıcı, harness yükleyici, `$DONE` asenkron yürütme, negatif test faz/hata doğrulaması, çok iş parçacıklı koşum & JSON/Markdown rapor üretimi.
- `builtins/`:
  - `object.rs` — Tam ES2024 `Object.*` descriptor API'leri, `Function.prototype.{call,apply,bind}`, gerçek `eval` & `new Function`, `Proxy`, `Reflect`.
  - `typed_array.rs` — `ArrayBuffer`, 9 `TypedArray` görünümü (`Int8`..`Float64`), `%TypedArray%`, `DataView`, `TextEncoder`/`TextDecoder`.
  - `collections.rs` — `Map`, `Set`, **`WeakMap` (`get`/`set`/`has`/`delete`) & `WeakSet` (`add`/`has`/`delete`)**, `Promise.{resolve,reject,all,race,allSettled,then,catch,finally}`, `Date`, 7 ayrı `Error` prototipi, `Symbol.iterator`/`Symbol.toStringTag`, `console`, `queueMicrotask`.
  - `array.rs`, `string.rs`, `math_number.rs` (**%94.19 Test262**), `regexp.rs`, `json.rs`.
- Testler (**36 test**): `tests/core_language.rs` (11), `tests/gc_and_memory.rs` (7), `tests/modules_and_binary.rs` (6), `tests/test262_conformance.rs` (7), `tests/weak_collections.rs` (1 — `WeakMap`/`WeakSet` + ephemeron GC), `tests/web_compat_realworld.rs` (4).

## Bağımlılıklar & Kullananlar
- **Kullanır:** Yalnızca `ahash` + `thiserror` (**0 C/C++ bağımlılığı**).
- **Kullananlar:** [[kestrel-engine]] (varsayılan JS çalışma zamanı), [[kestrel-cli]] (Benchmark E: `kestrel-js` vs `boa_engine`).

## Demir Kurallar (Invariants)
- **Zero-`unsafe` ve Doğal-`Send`:** Asla `Rc`/`RefCell` veya `unsafe` pointer ekleme; motor herhangi bir OS iş parçacığına serbestçe taşınabilmeli ve arka plan worker thread'i gerektirmemelidir.
- **8-byte `JsValue` Sabiti:** `std::mem::size_of::<JsValue>() == 8` derleme zamanında zorunlu kılınır.
- **Sert Mobil Bütçe:** Boşta yeni VM `< 160 KiB`, uyutulunca (`hibernate_js`) `0 B`, `RuntimeLimits` (`max_instructions`, `max_loop_iterations`, `max_call_depth`, `max_heap_bytes`) `try/catch` tarafından asla yakalanamaz.
- **İlgili Notlar:** [[MOC-Kestrel-Brain]], [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]], [[JS-Test262-Milestones]], [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]], [[kestrel-engine]].
