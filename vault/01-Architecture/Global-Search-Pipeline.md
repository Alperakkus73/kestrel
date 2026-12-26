---
tags: [architecture, search]
updated: 2026-12-26
related: ["[[kestrel-search-core]]", "[[kestrel-crawler]]", "[[ADR-004-Independent-Sharded-Search-With-Global-Fallback]]"]
---

# Global Search Pipeline (Zero Third-Party Search API)

> **Hedef:** Google, Bing veya Brave Search API'ye bağımlı olmadan küresel interneti tarayabilen, yatay olarak 1–1024+ shard'a bölünebilen, Türkçe morfoloji ve çok dilli (18 dil + CJK) aramayı milisaniyeler içinde sunan saf-Rust arama motoru altyapısı.

---

## 1. Uçtan Uca Veri Akışı

1. **Keşif & Kuyruk ([[kestrel-crawler]]):**
   - `UrlNormalizer`: Yalnızca `http`/`https`, küçük harf host, takip parametre temizliği, 2048 karakter & derinlik 12 sınırı, döngüsel spider-trap tespiti, ikili dosya uzantı elemesi.
   - `CrawlFrontier` (`redb`): `seen_urls` (XXH3-64), çökme-dayanıklı `pending_queue`, host başına nezaket gecikmesi (`Crawl-delay`) ve eşzamanlılık sınırı.
   - `RobotsEngine` (RFC 9309): `KestrelBot` / `*`, `O(N*M)` `*`/`$` eşleşme, `Sitemap:` keşfi, host başına TTL'li LRU önbellek.
   - `SsrfGuard`: DNS çözümleme anında loopback, RFC 1918, link-local, CGNAT, bulut metadata (`169.254.169.254`) ve IPv4-mapped IPv6 bloklama.
2. **İçerik Ayıklama:**
   - `ContentExtractor` (`html5ever` Arena): `<nav>`, `<footer>`, `<header>`, `<aside>`, `<script>`, `<style>`, çerez kutuları temizlenir; `<title>`, `h1–h3`, `<meta name="robots">` (`noindex`/`nofollow`), `<link rel="canonical">`, `lang`, gövde ve `(href, anchor_text)` çıkarılır.
3. **İndeksleme & Tekilleştirme ([[kestrel-search-core]]):**
   - **SimHash LSH (`redb`):** 64-bit TF ağırlıklı shingle + 4×16-bit band tablosu (`Hamming <= 3` yakın-kopya eleme, **~29K–31K belge/sn**).
   - **Tantivy Sharding:** `xxh3_64(canonical_url) % shard_count` ile deterministik dağıtım.
   - **`KestrelTokenizer`:** NFKC, Türkçe güvenli küçük harf (`İ→i`, `I→ı`), diyaktirik katlama (`ş/ğ/ç/ü/ö/ı`), 18-dil Snowball kök bulucu (`rust-stemmers`), CJK bigram.
4. **Sıralama & Anti-Spam:**
   - `WebGraph` (`redb`): Seyrek güç iterasyonu ile `d = 0.85` **PageRank** + alan adı **HostRank**.
   - `QualityScorer` (`[0.1 .. 1.5]`): Anahtar kelime doldurma (entropi), link çiftliği, ince içerik, 4-gram tekrar (AI slop) cezası.
   - **Hibrit Skor:** `BM25F * quality * (1 + alpha * ln(1 + PR * 1000)) * freshness * lang_boost`.
5. **Sunum & Bot Savunması (`kestrel-searchd`):**
   - `axum` API (`/api/v1/search`, `/api/v1/suggest`, `/api/v1/stats`, `/api/v1/crawl`) + `<10 KB` sıfır-JS mobil SERP (`/search`).
   - `governor` IP başına token-bucket hız sınırlayıcı (`429 + Retry-After`).
   - Küme dağıtımı: `deploy/Dockerfile`, `deploy/docker-compose.yml`, `deploy/cluster-architecture.md`.
