---
tags: [adr, js-engine, browser, performance]
adr_id: ADR-005
status: proposed-next
date: 2026-12-26
---

# ADR-005: `boa_engine` Yerine Kendi Saf-Rust JS Motorumuz (`kestrel-js`)

## Bağlam
Şu an [[kestrel-engine]] (`src/js.rs`) içinde dış bağımlılık olarak `boa_engine 0.20` kullanıyoruz. `boa_engine` hızlı bir başlangıç sağladı, ancak:
- Derleme boyutu ve ikili ayak izi (`libkestrel_android.so` içinde ciddi yer kaplıyor),
- Kendi mobil bellek bütçemize (`max_heap_bytes`, anında `hibernate_js`, sıfır-maliyetli `ArenaDom` `NodeId(u32)` tutamaçları) tam kontrol sağlayamaması,
- Veri-odaklı (Data-Oriented / NaN-boxing) bellek düzeni ve kendi baseline JIT / inline cache yol haritamızı serbestçe uygulayamamamız nedeniyle kendi özel Rust JS motorumuzu (`crates/kestrel-js/`) inşa etme kararı alındı.

## Karar
1. Yeni bağımsız workspace crate'i: **`crates/kestrel-js/`** (sıfır C++, sıfır dış JS bağımlılığı).
2. [[kestrel-engine]] içinde `src/js.rs` iki aşamada `JsBackend` trait'i arkasına alınır:
   - **Aşama A (Lockstep Doğrulama):** `kestrel-js` ve `boa_engine` yan yana çalışıp aynı JS testlerinde birebir çıktı verir (Ladybird'ün Şubat 2026 yaklaşımı!).
   - **Aşama B (Varsayılan Geçiş):** [[JS-Test262-Milestones]] Faz 1–4 geçildiğinde `kestrel-js` varsayılan olur, `boa_engine` opsiyonel feature'a veya tamamen kaldırılmaya geçer.
3. Tasarım ve kilometre taşları [[MOC-Kestrel-JS]], [[JS-Engine-Architecture-Spec]] ve [[JS-Test262-Milestones]] içinde tutulur.

## Riskler & Önlemler
- ECMAScript spesifikasyonu devasadır (52.000+ Test262 testi). Bu yüzden **aşırı katı modüler fazlama** (Lexer → Parser → AST → Register/Stack Bytecode VM → Mark-Sweep Arena GC → Prototypes/Closures → Async/Promise/Class → Inline Cache → JIT) ve her adımda bu Obsidian kasasındaki durum güncellemesi zorunludur.
