---
tags: [crate, js-engine, browser]
crate: kestrel-js
path: crates/kestrel-js/
loc: 15674
tests: 22
status: active-default
memory_target: "8B NaN-boxed JsValue, < 160 KiB fresh idle VM, 0 B when hibernated, 0 OS threads"
---

# `kestrel-js` — Saf-Rust, Zero-`unsafe`, Doğal-`Send` ECMAScript Motoru

> **Rol:** Kestrel'in kendi sıfırdan yazdığı, %100 güvenli (`zero unsafe`), sıfır C/C++ bağımlılıklı, doğal olarak `Send` olan ultra-hafif mobil JavaScript (ES2024) motoru. [[kestrel-engine]] içinde **varsayılan JS motoru** (`JsEngineKind::KestrelJs`) olarak çalışır ve `kestrel-js-worker` arka plan OS iş parçacığı ihtiyacını ortadan kaldırır.

## Modül Haritası (`crates/kestrel-js/src/`)
- `lib.rs` (31 satır) — Genel API (`JsEngine`, `JsValue`, `JsLimits`, `JsError`, `HeapStats`, `IcStats`, `NativeFn`, `StaticNativeFn`) + derleme zamanı `assert_send::<JsEngine>()`.
- `value.rs` (411 satır) — **8-byte NaN-boxed `JsValue(u64)`** (`Copy`, `Send + Sync`, `const` boyut doğrulamalı): IEEE 754 `f64`, hızlı yol `i32` (`-0.0` korunur), `bool`, `null`, `undefined`, 32-bit arena kolları (`ObjId`, `StrId`, `KeyId`, `SymId`).
- `interner.rs` (166 satır) — `StringInterner` + `WellKnownKeys` (sıfır tahsisli bilinen özellik anahtarları).
- `shape.rs` (228 satır) — **Hidden Classes (`ShapeTable`)**: `ShapeId::ROOT`, `ShapeId::DICTIONARY`, `PropFlags`, `< 8` özellikte doğrusal tarama / `>= 8` özellikte `AHashMap` geçiş ağacı.
- `heap.rs` (830 satır) — Homojen tipli Arena `Heap` (`Vec<Option<JsObject>>`, serbest listeler), tekil yerleşik prototipler için `JsObject::new_dict`, **yinelemeli Tri-Color Mark-Sweep GC** (`collect_garbage`), `proto_epoch` prototip IC geçersizleştirme sayacı ve sert `max_heap_bytes` mobil tavanı.
- `bytecode.rs` (260 satır) — `Op` bytecode yönerge kümesi, `FunctionProto`, **Monomorfik + 1-Hop Prototip `InlineCache`**, `UpvalueDesc`, `ExceptionHandler`.
- `lexer.rs` (1.079 satır) — ES2024 Lexer: ASI (`had_newline`), regex-vs-bölme bağlamı, iç içe template literals, ES2022 `#private` alanları, sayı ayırıcıları, HTML yorum toleransı.
- `ast.rs` (341 satır) & `parser.rs` (1.499 satır) — Tam ES2024 Pratt + Recursive Descent ayrıştırıcı.
- `compiler.rs` (2.200 satır) — Sözcüksel kapsamlı (lexical scope) bytecode derleyici: 3 aşamalı hoisting (`var` → sibling `let`/`const`/`class` ön-bildirimi → `function`), döngü-başına `for (let ...)` upvalue kapatma, `try/catch/finally` çift handler tablosu.
- `vm.rs` (3.346 satır) — **Düz-yığın yinelemeli Bytecode VM** (`dispatch_call_in_vm` ile derin JS özyinelemesinde sıfır Rust çağrı yığını tüketimi), Monomorfik Öz-Özellik + 1-Hop Prototip IC + `Array.length` satır içi hızlı yol, `Proxy` tuzakları, `Promise` + mikro-görev kuyruğu + `Op::Await`, `host_data: Option<Box<dyn Any + Send>>` + yeniden girişli `StaticNativeFn`, yakalanamaz `RuntimeLimits` korumaları.
- `builtins/` (4.505 satır toplam):
  - `object.rs` (603) — `Object.*`, `Function.prototype.{call,apply,bind}`, `Proxy`, `Reflect`.
  - `array.rs` (737) — `Array.isArray`, `Array.from`, `Array.of`, tam `Array.prototype.*` (`map`, `filter`, `reduce`, `flat`, `flatMap`, `sort`, `splice`, `slice`, `find`, vb.).
  - `string.rs` (685) — `String.fromCharCode`, tam `String.prototype.*` (RegExp destekli `match`/`replace`/`replaceAll`/`split`).
  - `math_number.rs` (543) — `Math.*`, `Number.*`, `Boolean`, `parseInt`/`parseFloat`/`isNaN`/`isFinite`/`encodeURIComponent`/`decodeURIComponent`.
  - `collections.rs` (1.038) — `Map`, `Set`, `Promise.{resolve,reject,all,race,allSettled,then,catch,finally}`, `Date`, `Error` hiyerarşisi, `Symbol.iterator`, `console`, `queueMicrotask`.
  - `json.rs` (393) — `JSON.parse`, `JSON.stringify` (döngü tespiti, replacer/space).
  - `regexp.rs` (486) — Saf-Rust `RegExp` motoru (`i`, `g`, `m`, `s`, yakalama grupları, `exec`/`test`).
- Testler (778 satır, **22 test**): `tests/core_language.rs` (11), `tests/gc_and_memory.rs` (7 — idle RAM, döngüsel GC, 5K Shape & IC, prototip IC geçersizleştirme, yakalanamaz sonsuz döngü/yığın sınırı, 512 KiB heap tavanı, `Send` thread transferi), `tests/web_compat_realworld.rs` (4 — mini React VDOM + `useState`, reaktif `Proxy` store, JSON/RegExp akışı, yeniden girişli DOM köprüsü).

## Bağımlılıklar & Kullananlar
- **Kullanır:** Yalnızca `ahash` + `thiserror` (**0 C/C++ bağımlılığı**).
- **Kullananlar:** [[kestrel-engine]] (varsayılan JS çalışma zamanı), [[kestrel-cli]] (Benchmark E: `kestrel-js` vs `boa_engine`).

## Demir Kurallar (Invariants)
- **Zero-`unsafe` ve Doğal-`Send`:** Asla `Rc`/`RefCell` veya `unsafe` pointer ekleme; motor herhangi bir OS iş parçacığına serbestçe taşınabilmeli ve arka plan worker thread'i gerektirmemelidir.
- **8-byte `JsValue` Sabiti:** `std::mem::size_of::<JsValue>() == 8` derleme zamanında zorunlu kılınır.
- **Sert Mobil Bütçe:** Boşta yeni VM `< 160 KiB`, uyutulunca (`hibernate_js`) `0 B`, `RuntimeLimits` (`max_instructions`, `max_loop_iterations`, `max_call_depth`, `max_heap_bytes`) `try/catch` tarafından asla yakalanamaz.
- **İlgili Notlar:** [[MOC-Kestrel-Brain]], [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]], [[JS-Test262-Milestones]], [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]], [[kestrel-engine]].
