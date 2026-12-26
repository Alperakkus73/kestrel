---
tags: [crate, android, contract, performance]
crate: kestrel-android
path: crates/kestrel-android/
loc: 4824
tests: 13
status: stable-v2
memory_target: "< 150 KiB idle Rust heap (measured 69.04 KiB)"
---

# `kestrel-android` — 69 KiB Tembel Hibrit JNI Köprüsü (`cdylib`)

> **Rol:** Android Kotlin kabuğu ([[Android-Hybrid-Shell]]) ile Rust çekirdek motorları arasındaki 23 fonksiyonlu, `catch_unwind` korumalı, ARM64 16 KB hizalı yerel köprü (`libkestrel_android.so`: `arm64-v8a` **9.2 MiB**, `x86_64` **10.7 MiB**).

## Modül Haritası (`crates/kestrel-android/src/`)
- `session.rs` (2.431 satır) — `HybridBrowserSession`:
  - **Boşta (`nativeCreateSession`) = `69.04 KiB`:** Yalnızca `Arc<AdBlockEngine>` (`70,450 B`), `Arc<CosmeticFilterEngine>` (`64 B`), `TabStore` (`124 B`), `LocalHistoryStore` (`56 B`). **0 Tokio thread, 0 `reqwest`, 0 `KestrelRenderer`, 0 `FontEngine`, 0 `Boa` JS.**
  - **Tembel `Option<LiteRuntime>`:** Yalnızca `nativeLite*` çağrıldığında `worker_threads(1)` (`512 KiB` yığın) + `KestrelNetClient::mobile_low_ram()` + `KestrelRenderer::new_mobile_low_ram()` başlatılır; `nativeLiteRelease` / `nativeTrimMemory(>= 15)` anında **`0 B`**'a düşürülür.
  - **Omnibox Yönlendirici:** `strip_tracking_params` + 6 küresel arama sağlayıcısı (`kestrel`, `duckduckgo`, `brave`, `mojeek`, `startpage`, `google`).
- `jni_bridge.rs` (646 satır) — **23/23** `Java_dev_kestrel_browser_KestrelEngine_*` sembolü, sıfır-tahsis `JavaStr` ödünç alma, `GetDirectBufferAddress` ile sıfır-kopya `rasterize_into_slice`.
- `history.rs` (443 satır) — 2.000 kayıtlık sınırlı, Türkçe/ASCII katlamalı anında yerel geçmiş araması + tembel JSON disk kalıcılığı.
- `telemetry.rs` (256 satır) — `/proc/self/status` (`VmRSS`) + `rust_bytes` + Kotlin `KestrelModels.kt` JSON zarfları.
- `text_measurer.rs` (107 satır) — `FontTextMeasurer::new_lazy()`.
- `tests/session_e2e.rs` (915 satır, 13 test).

## Kritik Sözleşmeler
- [[JNI-23-Symbol-Contract]] — 23 sembolün tam imzası ve JSON şema paritesi.
- [[Memory-Budget-And-Idle-RAM-Diet]] — `nativeTrimMemory` eşikleri.
- [[Android-Hybrid-Shell]] — Kotlin tarafı eşleşmesi.
