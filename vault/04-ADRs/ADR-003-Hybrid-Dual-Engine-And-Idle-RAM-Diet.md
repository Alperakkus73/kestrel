---
tags: [adr, architecture, android, performance]
adr_id: ADR-003
status: accepted
date: 2026-12-25
---

# ADR-003: Hibrit Çift Motor & Boşta RAM Diyeti

## Bağlam
Gerçek Android cihaz testinde v1 saf-Rust prototipi iki temel sınırla karşılaştı:
1. Başlangıçta çift tamponlu 3× DPR `ARGB_8888` Bitmap + JNI `ByteArray` kopyası + istekli Tokio/Font/Cache yüklemesi yüzünden boşta **~300 MB RAM** tüketiyordu.
2. YouTube (MSE/DASH/4K donanım MediaCodec, Polymer/Lit) ve Reddit (modern SPA, Cloudflare, OAuth) gibi dev küresel siteler saf-Rust MVP ile açılamıyordu.

## Karar
Kullanıcının yönlendirmesiyle [[Hybrid-Dual-Engine-Architecture]] benimsendi:
1. **Boşta / Start Page:** Yerel Android görünümü + yalnızca **69.04 KiB** Rust çekirdeği (`0 WebView`, `0 Bitmap`, `0 DirectByteBuffer`).
2. **Full-Web + Rust Shield (Varsayılan):** Tembel tek Android Sistem `WebView` + `<500 ns` yerel Rust `AdBlockEngine` (`shouldInterceptRequest`) + Rust Kozmetik CSS + URL takip temizleyici + **Tab Hibernation** (`max 1 WebView`) + `onTrimMemory`.
3. **Kestrel-Lite (Saf Rust):** Tembel `LiteRuntime` + sıfır-kopya `DirectByteBuffer` (`max_software_dpr = 1.5`, **2.59 MB**) + `nativeLiteRelease()` ile çıkınca **0 B** iade.

## Sonuçlar
- Ön-Lite süreç `VmRSS` **6.62 MiB** (`45.3×` düşüş), YouTube/Reddit sıfır kırılma (`48/48`), tüm küresel web %100 çalışır, saf-Rust motorumuz ise kendi [[MOC-Kestrel-JS]] ile büyümeye hazır biçimde korunur.
