---
tags: [architecture, browser, android]
updated: 2026-12-26
related: ["[[ADR-003-Hybrid-Dual-Engine-And-Idle-RAM-Diet]]", "[[Memory-Budget-And-Idle-RAM-Diet]]"]
---

# Hybrid Dual-Engine Architecture (v2)

> **Temel Felsefe:** *"Rust'ın mükemmel yaptığı her şeyi (ağ kalkanı, kozmetik filtreleme, gizlilik, sekme/geçmiş/arama motoru, ultra-hafif DOM/layout/render ve yakında kendi JS motorumuz) Rust'ta yap; YouTube 4K MSE/DASH, Widevine, Cloudflare ve karmaşık SPA uyumluluğu için sistem motorunu tembel (lazy) ve Rust denetiminde kullan."*

---

## 1. Üç Çalışma Durumu (State Machine)

1. **Idle / Start Page Durumu (Uygulama Açılışı):**
   - Yalnızca yerel Android görünümü (`view_start_page.xml`) ve **69.04 KiB** Rust çekirdeği (`AdBlockEngine` + `CosmeticFilterEngine` + `TabStore` + `LocalHistoryStore`) bellekte yaşar.
   - **0 `WebView`**, **0 `Bitmap`**, **0 `DirectByteBuffer`**, **0 `Tokio` worker thread**, **0 `FontEngine`**.
2. **Full-Web + Rust Shield Modu (Varsayılan — Tüm Küresel Web):**
   - İlk `http://` veya `https://` gezintisinde tek bir Android Sistem `WebView`'ı (`FullWebEngineController`) tembel olarak oluşturulur.
   - **Her alt kaynak isteği (`shouldInterceptRequest`)** WebView IO iş parçacığından doğrudan `nativeShouldBlockRequest` (Rust `AdBlockEngine::check_url_fast`, **~460 ns**, sıfır tahsis) çağrısına düşer; reklam/tracker ise soket açılmadan boş **HTTP 204** döner.
   - `onPageCommitVisible` ve `onPageFinished` anında `nativeGetCosmeticCss` ile alan adına özel kozmetik gizleme CSS'i enjekte edilir (YouTube reklam kartları, Reddit promosyonları, çerez banner'ları).
   - Sekme değişiminde [[Android-Hybrid-Shell]] içindeki `TabHibernationManager` giden sekmenin durumunu `WebView.saveState(Bundle)` ile saklar ve eski `WebView`'ı **derhal `destroy()` eder** (bellekte daima **en fazla 1 canlı WebView**!).
3. **Ultra-Lite Pure-Rust Modu (`Kestrel-Lite` — İsteğe Bağlı):**
   - Kullanıcı tek dokunuşla bir sekmeyi saf-Rust motora (`kestrel-net` + [[kestrel-engine]] + [[kestrel-render]]) geçirebilir.
   - `LiteRuntime` yalnızca bu anda tek-worker Tokio (`512 KiB` yığın) + `KestrelNetClient::mobile_low_ram()` + `KestrelRenderer::new_mobile_low_ram()` (`max_software_dpr = 1.5`) ile uyanır.
   - Çizim, Android tarafında tek seferlik ayrılmış bir `DirectByteBuffer` içine sıfır kopya (`rasterize_into_slice`) yapılır.
   - Lite modundan çıkıldığında veya arka plana atıldığında `nativeLiteRelease()` tüm Lite belleğini **0 byte**'a indirir.

---

## 2. Veri Akışı Bağlantıları

- Omnibox girişi → `nativeResolveOmnibox` ([[kestrel-android]]) → `strip_tracking_params` ([[kestrel-net]]) → URL / Kestrel Search / Küresel Yedek ([[ADR-004-Independent-Sharded-Search-With-Global-Fallback]]).
- Ağ denetimi → `nativeShouldBlockRequest` → `AdBlockEngine::check_url_fast` ([[kestrel-net]]) → [[YouTube-Reddit-Compatibility-Checklist]].
- Arka plan bellek kesme → `KestrelApplication.onTrimMemory` → `nativeTrimMemory` → `EnginePage::hibernate_js` + `KestrelRenderer::trim_memory_aggressive` ([[Memory-Budget-And-Idle-RAM-Diet]]).
