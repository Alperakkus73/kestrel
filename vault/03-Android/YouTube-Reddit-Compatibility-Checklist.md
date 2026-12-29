---
tags: [android, browser, contract, privacy]
updated: 2026-12-29
verified: "48/48 (100% accuracy, 0 false blocks) + Live YouTube Lite Rust (0 WebView) verified"
---

# YouTube, Reddit & Global Web Uyumluluk Kontrol Listesi

> **Amaç:** Reklam ve takipçileri agresif biçimde keserken hem **⚡ Lite Rust (`0 WebView`)** modunda hem de isteğe bağlı **Web+Shield** modunda YouTube oynatma, Reddit akış/yorum, Google/OAuth ve modern SPA sitelerinin **asla kırılmamasını** garanti etmek.

## 1. Lite Rust (`0 WebView`) YouTube & Reddit Hattı (v0.6.0)
- **Zorunlu WebView Yönlendirmesi Kaldırıldı:** `MainActivity.kt` içindeki `openResolvedUrlInActiveTab` artık kullanıcı `⚡ Lite Rust` modundayken YouTube veya Reddit'i zorla WebView'a sıçratmaz.
- **Saf-Rust Progresif Hydrator (`spa_hydrator.rs`):** `m.youtube.com` Home/Search/Watch (`ytInitialData` hex-escaped string + `ytInitialPlayerResponse` JSON + `videoMetadataViewModel`) ve Reddit `<shreddit-post>` öğelerini gerçek zamanlı semantik HTML5'e çevirir; paralel görsel çekici (16 eşzamanlı `JoinSet` isteği) `mqdefault.jpg` küçük resimleri ve `<video poster>` kapaklarını yükler.
- **Yerli Donanım Video Oynatıcı (`0 WebView`):** `<video>` dokunuşu `TapOutcome::PlayMedia` döner; Android yerli donanım `VideoView` + `MediaController` doğrudan MP4/HLS akışını Chromium WebView başlatmadan oynatır (DRM/oturum kısıtlı videolarda tek dokunuşla `Web+Shield` seçeneği sunulur).
- **İnteraktif Arama & Form Girişi:** `<input>` / `<form>` dokunuşu `TapOutcome::FocusInput` ile yerli Material arama diyaloğunu açıp doğrudan Lite Rust içinde aramayı çalıştırır.

## 2. WebView Konfigürasyon Şartları (`FullWebEngineController.kt`)
- **User-Agent Temizliği:** `WebSettings.getDefaultUserAgent()` çıktısından `; wv)` ve `Version/4.0 ` ifadeleri temizlenir (Google OAuth, Reddit ve Cloudflare uygulamayı gömülü WebView değil gerçek Chrome Mobile olarak kabul eder).
- **Tam Ekran Yatay Video:** `WebChromeClient.onShowCustomView` + `onHideCustomView` + `AndroidManifest.xml` içinde `android:configChanges="orientation|screenSize|screenLayout|keyboardHidden|smallestScreenSize"` (ekran dönerken video yeniden yüklenmez!).
- **Medya & Depolama:** `javaScriptEnabled = true`, `domStorageEnabled = true`, `databaseEnabled = true`, `mediaPlaybackRequiresUserGesture = false`, `mixedContentMode = MIXED_CONTENT_COMPATIBILITY_MODE`, 1. parti çerez açık + 3. parti çerez varsayılan kapalı.

## 3. YouTube Kural Dengesi ([[kestrel-net]])
- **ASLA ENGELLEME:** `youtube.com`, `m.youtube.com`, `*.googlevideo.com` (`/videoplayback`), `i.ytimg.com`, `yt3.ggpht.com`, `/youtubei/v1/player`, `/youtubei/v1/next`, `/youtubei/v1/browse`, `accounts.google.com`, `gstatic.com`.
- **ENGELLE (Ağ Öncesi):** `googleads.g.doubleclick.net`, `pagead2.googlesyndication.com`, `tpc.googlesyndication.com`, `s0.2mdn.net`, `/pagead/`, `/api/stats/ads`, `/ptracking`, `/get_midroll_info`, `/youtubei/v1/log_event`.
- **KOZMETİK CSS (`1.55 KB`, 55 seçici):** `ytd-ad-slot-renderer`, `ytm-promoted-sparkles-web-renderer`, `ytm-companion-ad-renderer`, `.ad-showing .ytp-ad-overlay-container` gizlenir; oynatıcı kontrollerine dokunulmaz.

## 4. Reddit Kural Dengesi ([[kestrel-net]])
- **ASLA ENGELLEME:** `reddit.com`, `www.reddit.com`, `old.reddit.com`, `v.redd.it`, `i.redd.it`, `preview.redd.it`, `styles.redditmedia.com`, `www.redditstatic.com`, `oauth.reddit.com`, `gateway.reddit.com`.
- **ENGELLE (Ağ Öncesi):** `events.reddit.com`, `events.redditmedia.com`, `alb.reddit.com`, `e.reddit.com`, `out.reddit.com`, `pixel.redditmedia.com`, `w3-reporting.reddit.com`, `/svc/shreddit/events`.
- **KOZMETİK CSS (`1.02 KB`, 41 seçici):** `shreddit-ad-post`, `shreddit-comments-page-ad`, `[data-testid="promoted-post"]`, `.promotedlink` gizlenir.
- **Takip Parametre Temizliği:** YouTube/Spotify `si` ve Reddit `share_id` temizlenirken `v=`, `t=`, `list=`, `q=`, `page=` korunur.

## 5. Otomatik Regresyon Testi
Her kural değişikliğinde `cargo test -p kestrel-net`, `cargo test -p kestrel-engine --test spa_and_media_tests` ve `cargo run --release -p kestrel-cli -- bench` içindeki **48/48 YouTube & Reddit Zero-Breakage Suite** çalıştırılmalıdır (`false_blocks == 0`, `missed_blocks == 0`).
