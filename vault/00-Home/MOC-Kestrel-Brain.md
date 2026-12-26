---
tags: [moc, home, kestrel]
updated: 2026-12-26
commit: 242ee15
status: active
---

# Kestrel Brain — Master Map of Content (MOC)

> **Bu kasa (vault) nedir?** Kestrel (~68.1K satır saf-Rust + Android Kotlin) büyürken hem insan geliştiricinin hem de AI kodlama ajanlarının **kafasının karışmaması**, mimari kuralları unutmaması ve modüller arası sözleşmeleri saniyeler içinde görebilmesi için tasarlanmış canlı hafıza ve mimari haritasıdır.

---

## Hızlı Başlangıç (Önce Bunları Oku)

- [[AI-Session-Bootstrap]] — **Her yeni AI oturumunda veya swarm işçi başlangıcında İLK okunacak protokol.**
- [[Current-State-Dashboard]] — Canlı doğrulanan test, bellek, APK, commit ve aktif kilometre taşı panosu.
- [[Kestrel-System-Map.canvas]] — Tüm crate'leri, JNI köprüsünü, Arama Motorunu ve yeni JS motorunu gösteren görsel Obsidian Canvas haritası.

---

## 1. Çekirdek Mimari & Değişmezler (`01-Architecture/`)

- [[Hybrid-Dual-Engine-Architecture]] — Tam Web (Android WebView + Rust Shield) ↔ Saf-Rust Ultra-Lite çift motorlu mimari.
- [[Memory-Budget-And-Idle-RAM-Diet]] — Boşta 300 MB → 69.04 KiB Rust çekirdeği / 0 WebView / 0 Bitmap diyet kuralları.
- [[Global-Search-Pipeline]] — Sıfır üçüncü parti API ile küresel web tarama, Tantivy N-shard indeksleme, SimHash, PageRank ve anti-spam hattı.

---

## 2. Rust Workspace Crate Haritası (`02-Crates/`)

| Katman | Crate Notu | Sorumluluk |
| :--- | :--- | :--- |
| **Ortak Arayüzler** | [[kestrel-types]] | Paylaşılan DTO, `DisplayList`, `SearchBackend`, `RequestFilter`, Omnibox sınıflandırıcı |
| **Ağ & Kalkan** | [[kestrel-net]] | `rustls` HTTP/2, **<500 ns** YouTube/Reddit/Global `AdBlockEngine`, `CosmeticFilterEngine`, `strip_tracking_params`, `redb` önbellek |
| **JS Motoru (Yeni!)** | [[kestrel-js]] | **8-byte NaN-boxed**, Hidden Class `ShapeTable`, Own+Proto Monomorfik IC, Tri-Color Arena GC, doğal-`Send`, **0 `unsafe`** ES2024 Bytecode VM |
| **Tarayıcı Motoru** | [[kestrel-engine]] | `html5ever` 64B `ArenaDom`, CSS3/Cascade, `taffy` Flex/Grid, varsayılan [[kestrel-js]] DOM köprüsü (0 worker thread) + `boa_engine` lockstep doğrulama |
| **Grafik & Tipografi** | [[kestrel-render]] | `tiny-skia` sıfır-kopya `rasterize_into_slice`, `fontdue` + `unicode-bidi` RTL, lazy 0B açılış, `trim_memory_aggressive` |
| **Arama Çekirdeği** | [[kestrel-search-core]] | `tantivy` N-shard, Türkçe/18-dil + CJK tokenizer, 64-bit SimHash LSH, `redb` WebGraph PageRank/HostRank, AI-slop anti-spam |
| **Crawler & Sunucu** | [[kestrel-crawler]] | `kestrel-searchd`, RFC 9309 `robots.txt`, SSRF koruması, `redb` frontier, `axum` + `governor` bot kalkanı |
| **Android Köprüsü** | [[kestrel-android]] | 69 KiB tembel `HybridBrowserSession`, **23 JNI sembolü**, `arm64-v8a` + `x86_64` |
| **CLI & Benchmark** | [[kestrel-cli]] | `browse`, çevrimdışı `demo-e2e` ve Benchmark A–E (`kestrel-js` vs `boa_engine` dahil) |

---

## 3. Android Mobil Kabuk & Sözleşmeler (`03-Android/`)

- [[Android-Hybrid-Shell]] — Kotlin Material 3 kabuk, yerel Start Page, `FullWebEngineController`, `TabHibernationManager`, `onTrimMemory`.
- [[JNI-23-Symbol-Contract]] — **KRİTİK SÖZLEŞME:** `javap -s -p` ile doğrulanmış 23 JNI metodu, `resourceType` kodları, JSON şemaları ve kilitleme kuralları.
- [[YouTube-Reddit-Compatibility-Checklist]] — YouTube 1080p/4K tam ekran ve Reddit SPA'yı kırmadan reklam/tracker engelleme kuralları.

---

## 4. Mimari Karar Kayıtları (`04-ADRs/`)

- [[ADR-001-Pure-Rust-Zero-Cpp-Stack]] — Neden `openssl`/`skia`/`rocksdb` yerine saf-Rust zero-C++ yığını seçildi.
- [[ADR-002-64B-Arena-DOM-Over-Rc-RefCell]] — Neden `Rc<RefCell<T>>` yerine 64-byte tek cache-line `ArenaDom` kullanılıyor.
- [[ADR-003-Hybrid-Dual-Engine-And-Idle-RAM-Diet]] — Neden boşta 0 WebView + tam webde hibrit WebView + Rust Shield seçildi.
- [[ADR-004-Independent-Sharded-Search-With-Global-Fallback]] — Neden bağımsız Rust arama + anında çalışan küresel yedek seçildi.
- [[ADR-005-Custom-Rust-JS-Engine-Over-Boa]] — **Sıradaki Büyük Hamle:** `boa_engine` yerine kendi `kestrel-js` motorumuzu neden ve hangi soyutlama arkasında yazıyoruz.

---

## 5. Sıradaki Aşama: Kendi Rust JS Motorumuz (`05-JS-Engine/`)

- [[MOC-Kestrel-JS]] — `kestrel-js` ana kontrol merkezi ve faz planı.
- [[JS-Engine-Architecture-Spec]] — NaN-boxing değer modeli, Arena/Mark-Sweep GC, Lexer → Parser → Bytecode VM → Inline Cache → Baseline JIT tasarımı.
- [[JS-Test262-Milestones]] — Test262 uyumluluk kilometre taşları ve `kestrel-engine` entegrasyon kapıları.

---

## 6. Operasyon, Benchmark & Şablonlar (`06-Operations/`)

- [[Benchmark-History-Log]] — v1 → v2 ölçülen `--release` performans geçmişi.
- [[Session-Log-2026-12]] — Kronolojik oturum günlüğü.
- Şablonlar: [[Crate-Note-Template]] · [[ADR-Template]] · [[Session-Handoff-Template]]
