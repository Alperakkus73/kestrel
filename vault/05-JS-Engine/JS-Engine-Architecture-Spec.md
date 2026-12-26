---
tags: [js-engine, architecture, performance]
updated: 2026-12-26
related: ["[[MOC-Kestrel-JS]]", "[[JS-Test262-Milestones]]", "[[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]]"]
---

# `kestrel-js` Teknik Mimari Spesifikasyonu

> **Tasarım Hedefi:** Mobil ARM64 cihazlarda yüksek önbellek yerelliği (cache locality), düşük GC duraklaması ve `boa_engine`'e kıyasla daha küçük ikili boyut + daha sıkı bellek kontrolü.

---

## 1. Değer Temsili (`value.rs` — 8-Byte NaN-Boxing)

Her `JsValue` yalnızca **64 bit (`u64`)** yer kaplar (kopyalama maliyeti sıfır, `Copy` trait'i!):
- Normal IEEE-754 `f64` sayıları doğrudan saklanır (sıfır kutulama / unboxing maliyeti).
- Quiet-NaN üst bitleri (`0x7FF8_0000_0000_0000` + 3-bit etiket) ile alt 48-bit payload kodlanır:
  - `TAG_INT32`: 32-bit işaretli tamsayı hızlı yolu (`i32` aritmetik, `f64` dönüşümü olmadan!)
  - `TAG_SPECIAL`: `undefined`, `null`, `false`, `true`, `empty` (array hole)
  - `TAG_OBJECT`: 32-bit Arena `ObjId(u32)`
  - `TAG_STRING`: 32-bit Arena `StrId(u32)`
  - `TAG_SYMBOL`: 32-bit `SymId(u32)`
  - `TAG_BIGINT`: 32-bit `BigIntId(u32)`

**Neden Arena Handle (`u32`)?** Rust'ta ham pointer yerine `u32` indeks kullanmak hem **%100 güvenli Rust** (VM + GC içinde sıfır `unsafe`!), hem 64-bit sistemlerde işaretçi boyutunu yarıya indirme (pointer compression), hem de [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]] ile aynı veri-odaklı (Data-Oriented) bellek felsefesini koruma avantajı sağlar.

---

## 2. Bellek Yönetimi & GC (`gc.rs`)

- **Homojen Arena Vektörleri (Nova-ilhamlı DOD):** `objects: Vec<Slot<JsObject>>`, `strings: Vec<Slot<JsString>>`, `arrays: Vec<Slot<JsArray>>`, `closures: Vec<Slot<JsClosure>>`, `free_list` yeniden kullanımı.
- **Tri-Color Mark-Sweep GC:**
  - Kökler (roots): VM register yığını, çağrı çerçeveleri, açık upvalue'lar, global nesne, host DOM tutamaçları.
  - **Sert Mobil Bütçe (`JsLimits`):** `max_heap_bytes` (varsayılan 32 MiB), `max_instructions` / `max_loop_iterations` (sonsuz döngü koruması), `max_call_depth` (256).
  - **Anında Uyutma (`drop_realm`):** Tüm arenalar tek `Drop` ile OS'e iade edilir (`hibernate_js()` → **0 B**).

---

## 3. Nesne Modeli (`object.rs` — Hidden Classes / Shapes)

- Klasik `HashMap<String, JsValue>` yerine **Shape (Hidden Class) Geçiş Ağacı**:
  - Nesneler yalnızca `shape_id: ShapeId(u32)` + yoğun `slots: Vec<JsValue>` + `prototype: Option<ObjId>` tutar.
  - Aynı özellik sırasına sahip nesneler (ör. 10.000 adet `{x, y}` noktası) tek bir `Shape` paylaşır → **4×–8× daha az RAM** ve **O(1) offset okuma** (Inline Cache ile tek dizi indekslemesi!).
  - Çok dinamik/silinen nesneler otomatik olarak sözlük moduna (dictionary mode) geçer.

---

## 4. Derleyici & Register Bytecode VM (`lexer.rs` → `parser.rs` → `compiler.rs` → `vm.rs`)

- **Lexer & Parser:** Otomatik Noktalı Virgül Ekleme (ASI), template literals, destructuring, arrow functions, `let`/`const` TDZ (Temporal Dead Zone), `class`, `try/catch/finally`, `async/await`.
- **Register-Tabanlı Bytecode:** Stack VM'lere göre %30–40 daha az talimat (instruction dispatch); sabit boyutlu 32-bit / kompakt komutlar (`LoadConst`, `Add`, `GetPropIC`, `SetPropIC`, `Call`, `JumpIfFalse`, `MakeClosure`).
- **Inline Cache (IC):** Her `GetProp` / `SetProp` komutunda `(cached_shape_id, slot_offset)` önbelleği; eşleştiğinde doğrudan `obj.slots[offset]` okur!
- **Host / DOM Köprüsü:** [[kestrel-engine]] `ArenaDom` düğümleri `JsObject` içinde yalnızca `native_node_id: Option<NodeId>` (`4 byte`) taşır; ağır DOM kopyalaması yoktur.
