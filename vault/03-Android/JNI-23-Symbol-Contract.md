---
tags: [android, contract, jni]
updated: 2026-12-26
symbols: 23
verified_with: "javap -s -p & llvm-nm -D --defined-only"
---

# JNI 23-Symbol Contract (`KestrelEngine` ↔ `libkestrel_android.so`)

> [!CAUTION]
> **Kırılma Riski En Yüksek Sınır:** Bu tablodaki tek bir imza veya JSON anahtarı uyumsuz olursa Android'de `UnsatisfiedLinkError` veya sessiz parse hatası oluşur. Hem `KestrelEngine.kt` hem `crates/kestrel-android/src/jni_bridge.rs` her zaman birlikte güncellenmelidir.

## 1. Tam 23 JNI Sembol Tablosu (`dev.kestrel.browser.KestrelEngine`)

| # | JNI Sembol Adı (`Java_dev_kestrel_browser_KestrelEngine_*`) | JVM Descriptor | Kilitleme / Sıcak Yol |
|---:|---|---|---|
| 1 | `nativeCreateSession` | `(IIFLjava/lang/String;Ljava/lang/String;)J` | `writeLock` (69 KiB tembel açılış) |
| 2 | `nativeDestroySession` | `(J)V` | `writeLock` |
| 3 | `nativeTrimMemory` | `(JI)J` | `readLock` (dönen: tahmini boşaltılan byte) |
| 4 | `nativeGetTelemetryJson` | `(J)Ljava/lang/String;` | `readLock` |
| 5 | `nativeShouldBlockRequest` | `(JLjava/lang/String;Ljava/lang/String;I)I` | **HOT PATH** (`readLock`, kilitsiz `Arc<AdBlockEngine>`, <500 ns) |
| 6 | `nativeGetCosmeticCss` | `(JLjava/lang/String;)Ljava/lang/String;` | **HOT PATH** (`readLock`, kilitsiz `Arc<CosmeticFilterEngine>`) |
| 7 | `nativeResolveOmnibox` | `(JLjava/lang/String;Ljava/lang/String;)Ljava/lang/String;` | `readLock` |
| 8 | `nativeRecordVisit` | `(JLjava/lang/String;Ljava/lang/String;)V` | `readLock` |
| 9 | `nativeSearchLocalJson` | `(JLjava/lang/String;I)Ljava/lang/String;` | `readLock` |
| 10 | `nativeSetAdBlockEnabled` | `(JZ)V` | `readLock` (`@Volatile lastAdBlockEnabled`) |
| 11 | `nativeNewTab` | `(JZ)I` | `readLock` |
| 12 | `nativeSwitchTab` | `(JI)Z` | `readLock` |
| 13 | `nativeCloseTab` | `(JI)Z` | `readLock` |
| 14 | `nativeSetTabMeta` | `(JILjava/lang/String;Ljava/lang/String;Z)V` | `readLock` |
| 15 | `nativeListTabsJson` | `(J)Ljava/lang/String;` | `readLock` |
| 16 | `nativeLiteNavigate` | `(JLjava/lang/String;)Ljava/lang/String;` | `readLock` (tembel `LiteRuntime` başlatır) |
| 17 | `nativeLiteResize` | `(JIIF)V` | `readLock` |
| 18 | `nativeLiteScroll` | `(JFF)V` | `readLock` |
| 19 | `nativeLiteTap` | `(JFF)Ljava/lang/String;` | `readLock` |
| 20 | `nativeLiteBack` | `(J)Z` | `readLock` |
| 21 | `nativeLiteForward` | `(J)Z` | `readLock` |
| 22 | `nativeLiteRenderIntoBuffer` | `(JLjava/nio/ByteBuffer;II)Ljava/lang/String;` | **ZERO-COPY** (`GetDirectBufferAddress`) |
| 23 | `nativeLiteRelease` | `(J)V` | `readLock` (`LiteRuntime` -> `None` / 0 B) |

## 2. Paylaşılan Sabitler & Güvenlik Kuralları
- **`resourceType` Kodları:** `0 = Document`, `1 = Script`, `2 = Stylesheet`, `3 = Image`, `4 = Font`, `5 = Xhr/Fetch`, `6 = Media`, `7 = Other`.
- **Dönüş Kodu (`nativeShouldBlockRequest`):** `0` = İzin ver, `> 0` = Engellendi (kategori kodu).
- **FFI Güvenliği:** Her Rust giriş noktası `std::panic::catch_unwind` ile sarılıdır; `handle == 0` kontrolü yapılır; ELF `LOAD` hizalaması Android 15+ uyumu için `0x4000` (16 KB) olmalıdır.
- **Bağlantılar:** [[kestrel-android]], [[Android-Hybrid-Shell]], [[Memory-Budget-And-Idle-RAM-Diet]].
