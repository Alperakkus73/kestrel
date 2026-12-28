---
tags: [crate, js-engine, browser]
crate: kestrel-js
path: crates/kestrel-js/
loc: 22365
tests: 35
status: active-default
memory_target: "8B NaN-boxed JsValue, < 160 KiB fresh idle VM, 0 B when hibernated, 0 OS threads"
---

# `kestrel-js` — Saf-Rust, Zero-`unsafe`, Doğal-`Send` ECMAScript Motoru

> **Rol:** Kestrel'in kendi sıfırdan yazdığı, %100 güvenli (`zero unsafe`), sıfır C/C++ bağımlılıklı, doğal olarak `Send` olan ultra-hafif mobil JavaScript (ES2024) motoru. [[kestrel-engine]] içinde **varsayılan JS motoru** (`JsEngineKind::KestrelJs`) olarak çalışır, arka plan OS iş parçacığı gerektirmez ve resmi TC39 Test262 paketiyle (17 suite, 33.699 test: **%44.58 / 15.022 PASS, 0 panik**) sürekli ölçülür.

## Modül Haritası (`crates/kestrel-js/src/`)
- `lib.rs` (34 satır) — Genel API (`JsEngine`, `JsValue`, `JsLimits`, `JsError`, `HeapStats`, `IcStats`, `NativeFn`, `StaticNativeFn`, `ModuleLoader`, `InMemoryModuleLoader`) + derleme zamanı `assert_send::<JsEngine>()`.
- `value.rs` (425 satır) — **8-byte NaN-boxed `JsValue(u64)`** (`Copy`, `Send + Sync`, `const` boyut doğrulamalı): IEEE 754 `f64`, hızlı yol `i32` (`-0.0` korunur), `bool`, `null`, `undefined`, 32-bit arena kolları (`ObjId`, `StrId`, `KeyId`, `SymId`).
- `interner.rs` (176 satır) — `StringInterner` + `WellKnownKeys` (sıfır tahsisli bilinen özellik anahtarları).
- `shape.rs` (228 satır) — **Hidden Classes (`ShapeTable`)**: `ShapeId::ROOT`, `ShapeId::DICTIONARY`, `PropFlags`, `< 8` özellikte doğrusal tarama / `>= 8` özellikte `AHashMap` geçiş ağacı.
- `heap.rs` (1.100 satır) — Homojen tipli Arena `Heap` (`Vec<Option<JsObject>>`, serbest listeler), `ObjectKind::{ArrayBuffer, TypedArray, DataView, ModuleNamespace, ...}`, tekil yerleşik prototipler için `JsObject::new_dict`, **yinelemeli Tri-Color Mark-Sweep GC** (`collect_garbage`), `proto_epoch` prototip IC geçersizleştirme sayacı, `is_constructor` kurucu işareti ve sert `max_heap_bytes` mobil tavanı.
- `bytecode.rs` (283 satır) — `Op` bytecode yönerge kümesi (`DynamicImport`, `ImportMeta`, `ExportLiveBinding`, `ExportStar`, `DefineComputedAccessor`, `DefineMethodProp`, `DefineComputedMethodProp` dahil), `FunctionProto`, **Monomorfik + 1-Hop Prototip `InlineCache`**, `UpvalueDesc`, `ExceptionHandler`.
- `lexer.rs` (1.140 satır) — ES2024 Lexer: ASI (`had_newline`), regex-vs-bölme bağlamı, iç içe template literals, ES2022 `#private` alanları, sayı ayırıcıları, HTML yorum toleransı.
- `ast.rs` (371 satır) & `parser.rs` (1.720 satır) — Tam ES2024 Pratt + Recursive Descent ayrıştırıcı (`import`/`export`, dinamik `import()`, `import.meta`, hesaplanan getter/setter).
- `compiler.rs` (2.683 satır) — Sözcüksel kapsamlı bytecode derleyici: 3 aşamalı hoisting, döngü-başına `for (let ...)` upvalue kapatma, `try/catch/finally`, ES2024 `SetFunctionName`, sayılamaz sınıf metotları, modül canlı bağlama kod üretimi.
- `module.rs` (187 satır) — **ES2024 Modül Yükleyici:** `ModuleLoader` trait, `InMemoryModuleLoader`, belirteç çözümleme (`resolve_specifier`), bağımlılık grafiği (`collect_module_dependencies`), döngüsel import ve yeniden dışa aktarım (`export * from`).
- `vm.rs` (4.254 satır) — **Düz-yığın yinelemeli Bytecode VM** (`dispatch_call_in_vm`), Monomorfik Öz-Özellik + 1-Hop Prototip IC + `Array.length` hızlı yolu, 7 ayrı standart `Error` prototipi, paylaşımlı `%IteratorPrototype%`, katı mod (`"use strict"`) denetimleri, `Proxy` tuzakları, `Promise` + mikro-görev kuyruğu + `Op::Await`, yeniden girişli `eval()` bütçe koruması, `host_data: Option<Box<dyn Any + Send>>` + `StaticNativeFn`, yakalanamaz `RuntimeLimits` korumaları.
- `test262.rs` (551 satır) & `bin/kestrel-test262.rs` (228 satır) — **Resmi TC39 Test262 Koşucusu:** YAML frontmatter ayrıştırıcı, harness yükleyici, `$DONE` asenkron yürütme, negatif test faz/hata doğrulaması, çok iş parçacıklı koşum & JSON/Markdown rapor üretimi.
- `builtins/` (7.691 satır toplam):
  - `object.rs` (1.704) — Tam ES2024 `Object.*` descriptor API'leri (`defineProperty`/`defineProperties`/`getOwnPropertyDescriptor(s)`/`getOwnPropertySymbols`/`seal`/`isSealed`/`preventExtensions`/`isExtensible`/`isFrozen`), `Function.prototype.{call,apply,bind}`, gerçek `eval` & `new Function`, `Proxy`, `Reflect` (`newTarget` doğrulamalı `Reflect.construct`).
  - `typed_array.rs` (1.678) — `ArrayBuffer`, 9 `TypedArray` görünümü (`Int8`..`Float64`), `%TypedArray%` içsel üst kurucu, prototip getter'ları, `DataView`, `TextEncoder`/`TextDecoder`.
  - `collections.rs` (1.216) — `Map`, `Set` (prototip `size` getter + `%IteratorPrototype%`), `Promise.{resolve,reject,all,race,allSettled,then,catch,finally}`, `Date`, 7 ayrı `Error` prototipi, `Symbol.iterator`/`Symbol.toStringTag`, `console`, `queueMicrotask`.
  - `array.rs` (821) — `Array.isArray`, `Array.from`, `Array.of`, tam `Array.prototype.*`.
  - `string.rs` (745) — `String.fromCharCode`, `codePointAt`, `[Symbol.iterator]`, taşma-güvenli `substr`, tam `String.prototype.*`.
  - `math_number.rs` (626) — Tam `Math.*` (`sinh`/`cosh`/`tanh`/`asinh`/`acosh`/`atanh`/`expm1`/`log1p`/`fround`, `-0.0` ve `pow(-1, ±Infinity)` uyumu; **%94.19 Test262**), `Number.*` (`parseInt`/`parseFloat` paylaşımlı), `Boolean`, URI fonksiyonları.
  - `regexp.rs` (486) — Saf-Rust `RegExp` motoru (`i`, `g`, `m`, `s`, yakalama grupları, `exec`/`test`).
  - `json.rs` (393) — `JSON.parse`, `JSON.stringify` (döngü tespiti, replacer/space).
- Testler (1.294 satır, **35 test**): `tests/core_language.rs` (11), `tests/gc_and_memory.rs` (7), `tests/modules_and_binary.rs` (6 — `ArrayBuffer`, 9 `TypedArray`, `DataView`, `TextEncoder`/`TextDecoder`, ES2024 `import`/`export`/canlı bağ/döngüsel/`import.meta`/dinamik `import()`), `tests/test262_conformance.rs` (7 — çevrimdışı Test262 harness/frontmatter/asenkron/negatif doğrulama), `tests/web_compat_realworld.rs` (4).

## Bağımlılıklar & Kullananlar
- **Kullanır:** Yalnızca `ahash` + `thiserror` (**0 C/C++ bağımlılığı**).
- **Kullananlar:** [[kestrel-engine]] (varsayılan JS çalışma zamanı), [[kestrel-cli]] (Benchmark E: `kestrel-js` vs `boa_engine`).

## Demir Kurallar (Invariants)
- **Zero-`unsafe` ve Doğal-`Send`:** Asla `Rc`/`RefCell` veya `unsafe` pointer ekleme; motor herhangi bir OS iş parçacığına serbestçe taşınabilmeli ve arka plan worker thread'i gerektirmemelidir.
- **8-byte `JsValue` Sabiti:** `std::mem::size_of::<JsValue>() == 8` derleme zamanında zorunlu kılınır.
- **Sert Mobil Bütçe:** Boşta yeni VM `< 160 KiB`, uyutulunca (`hibernate_js`) `0 B`, `RuntimeLimits` (`max_instructions`, `max_loop_iterations`, `max_call_depth`, `max_heap_bytes`) `try/catch` tarafından asla yakalanamaz.
- **İlgili Notlar:** [[MOC-Kestrel-Brain]], [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]], [[JS-Test262-Milestones]], [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]], [[kestrel-engine]].
