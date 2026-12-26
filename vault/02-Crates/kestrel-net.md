---
tags: [crate, browser, privacy, performance]
crate: kestrel-net
path: crates/kestrel-net/
loc: 9625
tests: 30
status: stable-v2
memory_target: "< 100 KiB idle (measured 69.9 KiB)"
---

# `kestrel-net` — Ağ, Reklam/Tracker Kalkanı & Kozmetik Filtreler

> **Rol:** Android WebView'in `shouldInterceptRequest` sıcak yolunu **<500 ns** içinde koruyan sıfır-tahsis reklam/tracker kalkanı, YouTube/Reddit kozmetik CSS motoru, URL takip temizleyici ve `Kestrel-Lite` için saf-Rust HTTP/2 + `rustls` istemcisi.

## Modül Haritası (`crates/kestrel-net/src/`)
- `adblock.rs` (1.867 satır) — `AdBlockEngine` (`RequestFilter`), `check_url_fast` (**460 ns**, sıfır heap tahsisi), `estimated_memory_bytes` (**68.8 KiB**), düz arena ters-etiketli `DomainSuffixTrie` + Aho-Corasick `PatternAutomaton`, YouTube/Reddit/Global+TR kuralları.
- `cosmetic.rs` (400 satır) — `CosmeticFilterEngine` (`cosmetic_css_for_host`, `cosmetic_css_for_url`, **64 B** boşta, YouTube `1.55 KB` / 55 seçici, Reddit `1.02 KB` / 41 seçici, `:has()` izolasyonu).
- `privacy.rs` (209 satır) — `strip_tracking_params` (`628 ns/URL`), `is_tracking_param` (`utm_*`, `fbclid`, `gclid`, YT/Spotify `si`, Reddit `share_id`).
- `client.rs` (1.168 satır) — `KestrelNetClient`, `NetClientConfig::mobile_low_ram()` (4 MiB önbellek, host başına 2 boşta bağlantı), `trim_memory()`, `fetch_page_with_subresources`.
- `cache.rs` (838 satır) — `redb` + `postcard` kalıcı disk HTTP önbelleği (ETag/304, `Cache-Control`, LRU) + bellek içi yedek.
- `cookies.rs` (759 satır) — RFC 6265, varsayılan 3. parti çerez engeli + CHIPS partitioning.
- `security.rs` (1.034 satır) — HSTS, Mixed Content, CORS, CSP Level 3, SSRF koruması.
- `doh.rs` (415 satır) — Tembel (`OnceLock`) DNS-over-HTTPS (RFC 8427 + 8484).
- `util.rs` (455 satır) + `lib.rs` (51 satır) + `tests/` (2.419 satır, 30 test).

## Bağlantılar & Sözleşmeler
- Kullanır: [[kestrel-types]].
- Kullananlar: [[kestrel-android]], [[kestrel-cli]].
- Kritik kurallar: [[YouTube-Reddit-Compatibility-Checklist]], [[Memory-Budget-And-Idle-RAM-Diet]], [[ADR-001-Pure-Rust-Zero-Cpp-Stack]].
