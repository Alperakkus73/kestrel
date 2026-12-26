---
tags: [crate, search]
crate: kestrel-crawler
path: crates/kestrel-crawler/
loc: 6987
tests: 18
status: stable
---

# `kestrel-crawler` — Dağıtık Web Tarayıcı & `kestrel-searchd` Sunucusu

> **Rol:** RFC 9309 `robots.txt`, SSRF koruması, kalıcı `redb` frontier kuyruğu ve `axum` + `governor` bot korumalı bağımsız arama sunucusu (`kestrel-searchd`).

## Modül Haritası (`crates/kestrel-crawler/src/`)
- `crawler.rs` (1.248 satır) — `KestrelCrawler`, eşzamanlı `tokio` havuzu, 2 MiB akış boyut sınırı, üstel geri çekilme, `DocumentSink` (`ShardedSearchEngine` & `InMemorySearchBackend`).
- `extractor.rs` (1.304 satır) — `ContentExtractor` (`html5ever` Arena), boilerplate/nav/footer temizliği, `noindex`/`nofollow`, `canonical`, `lang`, `(href, anchor_text)`, `sitemap.xml` / `sitemapindex` ayrıştırıcı.
- `frontier.rs` (710 satır) — `CrawlFrontier` (`redb` `seen_urls` + `pending_queue` + `host_meta`), çökme sonrası devam, host başına hız/eşzamanlılık sınırlama.
- `server.rs` (648 satır) — `SearchApiRouter` (`axum`), `/api/v1/{search,suggest,stats,crawl}`, `/search` (<10 KB sıfır-JS mobil SERP), `governor` IP hız sınırlayıcı (`429 + Retry-After`).
- `robots.rs` (622 satır) — RFC 9309 `RobotsEngine`, `O(N*M)` `*`/`$` joker eşleşme, TTL LRU önbellek.
- `url_norm.rs` (551 satır) — `UrlNormalizer`, takip parametre temizliği, derinlik/döngü spider-trap koruması.
- `ssrf.rs` (443 satır) — `SsrfGuard` + `SsrfDnsResolver` (loopback, RFC 1918, link-local, bulut metadata engeli).
- `seeds.rs` (305 satır) — 33 çok dilli (EN/TR/DE/FR/JA/ES/PT/AR) küresel başlangıç tohumu (`GLOBAL_SEEDS`).
- `main.rs` (267 satır) — `kestrel-searchd` ikilisi + `tests/mock_internet_e2e.rs` (751 satır, 18 test).

## Bağlantılar
- Kullanır: [[kestrel-types]], [[kestrel-search-core]].
- Dağıtım: `deploy/Dockerfile`, `deploy/docker-compose.yml`, `deploy/cluster-architecture.md`, [[Global-Search-Pipeline]].
