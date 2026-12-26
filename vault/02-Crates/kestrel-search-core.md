---
tags: [crate, search, performance]
crate: kestrel-search-core
path: crates/kestrel-search-core/
loc: 5733
tests: 23
status: stable
---

# `kestrel-search-core` — Yatay Parçalı (Sharded) Küresel Arama Çekirdeği

> **Rol:** Üçüncü parti arama API'si olmadan `tantivy 0.25` + `redb 2.6` üzerine kurulu 1–1024 shard'lı, 18 dilli + Türkçe + CJK ters indeks, SimHash tekilleştirme, PageRank ve anti-spam motoru.

## Modül Haritası (`crates/kestrel-search-core/src/`)
- `engine.rs` (1.705 satır) — `ShardedSearchEngine` (`SearchBackend`), `xxh3_64(url) % shard_count`, paralel `std::thread::scope` scatter-gather sorgu (**P50 1.79 ms / P99 4.11 ms**, **553 QPS**), BM25F alan ağırlıkları (`title 4.5 / url 3.5 / anchor 3.0 / h1 2.5 / meta 1.8 / body 1.0`), hibrit sıralama.
- `query.rs` (1.014 satır) — `ParsedQuery` (`site:`, `-site:`, `lang:`, `"phrase"`, `-exclude`), SymSpell yazım düzeltici (`SpellChecker`), `AutocompleteIndex`, XSS-güvenli `SnippetGenerator`.
- `analyzer.rs` (723 satır) — `KestrelTokenizer`: NFKC, Türkçe `İ→i`/`I→ı` + diyaktirik katlama (`ş/ğ/ç/ü/ö/ı`), 18 dil Snowball kök bulucu (`rust-stemmers`), CJK bigram.
- `graph.rs` (671 satır) — `WebGraph` (`redb`), seyrek güç iterasyonu `d = 0.85` **PageRank** (`49` iterasyon = **55 ms**) ve alan adı **HostRank**.
- `quality.rs` (459 satır) — `QualityScorer` (`[0.1..1.5]`): keyword stuffing entropi cezası, link çiftliği, ince içerik, 4-gram AI-slop tekrar tespiti.
- `simhash.rs` (394 satır) — 64-bit TF ağırlıklı SimHash + `redb` 4×16-bit LSH bandı (`Hamming <= 3`, **29K+ belge/sn**).
- `lib.rs` (44 satır) + `tests/integration_tests.rs` (733 satır, 23 test).

## Bağlantılar
- Kullanır: [[kestrel-types]].
- Kullananlar: [[kestrel-crawler]], [[kestrel-cli]].
- Mimari: [[Global-Search-Pipeline]], [[ADR-004-Independent-Sharded-Search-With-Global-Fallback]].
