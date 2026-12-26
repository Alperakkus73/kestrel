---
tags: [adr, architecture, browser, performance]
adr_id: ADR-002
status: accepted
date: 2026-12-22
---

# ADR-002: `Rc<RefCell<T>>` Yerine 64-Byte Düz `ArenaDom`

## Bağlam
Klasik tarayıcı DOM ağaçları (C++ Blink/Gecko veya Rust `markup5ever_rcdom`) düğüm başına dağınık heap tahsisleri ve `Rc<RefCell<...>>` işaretçileri kullanır (`400–800 B/düğüm`, yüksek cache miss).

## Karar
[[kestrel-engine]] içinde `html5ever::interface::TreeSink` doğrudan bitişik bir `Vec<DomNode>` arenasına (`NodeId(u32)` indeksli, 5×`u32` intrusive ağaç bağlantısı) yazılır ve `parse_html` bitiminde `shrink_to_fit()` çağrılır.

## Sonuçlar
- `size_of::<DomNode>() == 64` byte (tam 1 CPU önbellek satırı).
- `10.008` düğümlü gerçekçi HTML belgesi yalnızca **1.03 MiB** (`108.3 B/düğüm`, `0` boş kapasite) — Chrome'a göre **3.7× – 7.4× daha az DOM RAM'i**.
- Yeni [[MOC-Kestrel-JS]] motorumuzun DOM köprüsü de ağır JS wrapper nesneleri yerine hafif `NodeId(u32)` tutamaçları (handle) üzerinden bu arenaya bağlanacaktır (bkz. [[JS-Engine-Architecture-Spec]]).
