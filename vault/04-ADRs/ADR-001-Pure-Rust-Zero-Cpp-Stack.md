---
tags: [adr, architecture, browser, search]
adr_id: ADR-001
status: accepted
date: 2026-12-22
---

# ADR-001: Saf-Rust Zero-C++ Bağımlılık Yığını

## Bağlam
Android çapraz derleme (`aarch64-linux-android`, `x86_64-linux-android`) ve taşınabilirlikte `openssl-sys`, `aws-lc-sys`, `rocksdb` (C++), `skia` (C++) ve `fontconfig-sys` gibi yerel C/C++ bağımlılıkları derleme kırılmalarına, `libc++_shared.so` bağımlılığına ve bellek güvenliği açıklarına (Chrome'da kritik açıkların ~%64–70'i C++ UAF/OOB) yol açmaktadır.

## Karar
Tüm workspace olgun, saf-Rust kütüphaneler üzerine kurulur:
- TLS/Ağ: `rustls` (`ring` + `webpki-roots`) + `reqwest` + `tokio` + `axum`
- Depolama: `redb` (C++ `rocksdb` yerine!)
- HTML/CSS/Layout: `html5ever` + `cssparser` + `taffy`
- Grafik/Font: `tiny-skia` + `fontdue` + `unicode-bidi` + `image`
- Arama: `tantivy` + `xxhash-rust` + `rust-stemmers`

## Sonuçlar
- `libkestrel_android.so` yalnızca `[libdl.so, libm.so, libc.so]` linkler (**0 C++ çalışma zamanı**, `arm64-v8a` yalnızca **9.2 MiB**).
- Gelecek [[MOC-Kestrel-JS]] motoru da %100 saf-Rust (ve minimum izole JIT `unsafe` ile) inşa edilecektir (bkz. [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]]).
