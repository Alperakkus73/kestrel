---
tags: [adr, architecture, search]
adr_id: ADR-004
status: accepted
date: 2026-12-25
---

# ADR-004: Bağımsız Parçalı Rust Arama Motoru + Küresel Yedek

## Bağlam
Tamamen sıfır üçüncü parti altyapılı küresel arama motorumuz ([[kestrel-search-core]] + [[kestrel-crawler]] / `kestrel-searchd`) hazırdır; ancak son kullanıcının telefonunda varsayılan olarak `127.0.0.1:8080` üzerinde milyarlarca sayfalık bir sunucu kümesi çalışmaz.

## Karar
- **Birincil Bağımsız Altyapı:** Kestrel kendi `kestrel-searchd` kümesini (`tantivy` N-shard, SimHash, PageRank, Türkçe/18-dil + CJK, anti-spam) barındırır ve kullanıcı ayarlarda kendi sunucusunu girdiğinde ilk tercih olarak kullanır.
- **Anında Çalışan Mobil Deneyim:** `kestrel-searchd` erişilemediğinde veya kullanıcı seçtiğinde Omnibox (`nativeResolveOmnibox`), DuckDuckGo / Brave Search / Mojeek / Startpage / Google arasında sorunsuz yönlendirme yapar + çevrimdışı yerel Rust geçmiş araması (`LocalHistoryStore`) her an aktiftir.

## Sonuçlar
APK ilk kurulduğu saniyede dünyada her telefonda arama yapabilir; kendi `kestrel-searchd` sunucusu ayağa kaldırıldığında tek ayarla tamamen bağımsız Rust arama indeksine geçer.
