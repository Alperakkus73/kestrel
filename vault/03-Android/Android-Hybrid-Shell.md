---
tags: [android, browser, architecture]
path: android/
loc: 4117
status: stable-v2
sdk: "minSdk 26, compileSdk 35, targetSdk 35, NDK r27d LTS"
---

# Android Hybrid Shell (`android/`)

> **Rol:** Android'de hem **0 boşta WebView / 0 boşta Bitmap** ile düşük RAM sağlayan hem de YouTube, Reddit, X, e-Devlet ve bankalar dâhil tüm küresel web'i eksiksiz açan Kotlin + Material 3 mobil tarayıcı kabuğu.

## Kotlin Sınıf Haritası (`android/app/src/main/java/dev/kestrel/browser/`)
- `KestrelApplication.kt` (69 satır) — `Application.onTrimMemory` kancası → `MainActivity` + Rust bellek boşaltma.
- `MainActivity.kt` (1.477 satır) — Yerel Start Page (`view_start_page.xml`), alt Omnibox + yerel Rust geçmiş otomatik tamamlama, `Web+Shield ↔ Lite` tek dokunuş mod anahtarı, Masaüstü Modu, canlı Performans HUD (`VmRSS` MB, bloklanan reklam, sekme sayısı), Lite mod Geri/İleri Rust senkronizasyonu (`syncTabFromRust`), arka plandan dönüşte otomatik geri yükleme (`activeTabHibernatedOnBackground`), `@Volatile sessionReady`.
- `FullWebEngineController.kt` (729 satır) — Tembel tek `WebView`, `; wv)` temizlenmiş modern Chrome mobil UA, `shouldInterceptRequest` → `nativeShouldBlockRequest` (HTTP 204), kozmetik CSS enjeksiyonu (`onPageCommitVisible`/`onPageFinished`), tam ekran yatay video (`onShowCustomView`/`onHideCustomView`), dosya yükleme (`onShowFileChooser`), `DownloadManager`, algoritmik Karanlık Mod (`androidx.webkit`).
- `TabHibernationManager.kt` (185 satır) — En fazla **1 canlı `WebView`**; sekme değişiminde `saveState(Bundle)` + `destroy()` ile arka plan sekmelerini ~0 MB'da uyutur.
- `BrowserCanvasView.kt` (493 satır) — Saf-Rust `Kestrel-Lite` tuvali: tek yeniden kullanılabilir `ByteBuffer.allocateDirect` + tek `Bitmap` (`DPR <= 1.5f`, `maxWidth = 720`), `OverScroller` + pinch-zoom, çıkarken `releaseBuffers()`.
- `KestrelEngine.kt` (502 satır) — 23 `external fun` JNI köprüsü, `ReentrantReadWriteLock` (`readLock` sıcak yol, `writeLock` yaşam döngüsü), `@Volatile lastAdBlockEnabled`.
- `KestrelModels.kt` (401 satır) — JSON DTO'lar (`TelemetrySnapshot`, `OmniboxResolution`, `TabSummary`, `LocalHistoryItem`, `LiteRenderResult`).
- `TabSwitcherBottomSheet.kt` (152 satır) + `SearchSettingsDialog.kt` (109 satır — 6 arama motoru + özel `kestrel-searchd` URL).

## Derleme & Doğrulama
- `android/build_android.sh` — `arm64-v8a` + `x86_64` Rust `.so` derleme (`--profile release-android`) + `gradle :app:assembleDebug --no-daemon`.
- Çıktı: `android/app/build/outputs/apk/debug/app-debug.apk` (**26.4 MiB**).
- Bağlantılar: [[JNI-23-Symbol-Contract]], [[kestrel-android]], [[Memory-Budget-And-Idle-RAM-Diet]], [[YouTube-Reddit-Compatibility-Checklist]].
