# Kestrel — Pure-Rust Mobile Browser & Independent Global Search Engine

**Kestrel**, Chromium / WebKit / Gecko / Android WebView ve üçüncü parti arama API'leri (Google, Bing, Brave vb.) kullanmadan, **%100 saf Rust** ile geliştirilmiş **Android öncelikli mobil web tarayıcı** ve **bağımsız, yatay ölçeklenebilir küresel arama motoru** monoreposudur.

> **English Summary:** Kestrel is an ultra-optimized, pure-Rust, Android-first mobile web browser and independent global-architecture search engine monorepo built on mature open-source Rust crates—with **zero** Chromium/WebKit/Gecko/WebView dependencies and **zero** third-party search APIs.

---

## Temel Mimari İlkeler / Core Architecture Pillars

- **Sıfır WebView / Sıfır C++ Motor (Zero WebView / Zero C++ Stack):** Android uygulaması (`android/`) kendi Rust motorunu (`libkestrel_android.so`) doğrudan JNI üzerinden çağırır; sistemde yalnızca `libc.so`, `libm.so` ve `libdl.so` dinamik bağlanır (`openssl-sys`, `aws-lc-sys`, `zstd-sys`, `rocksdb`, `skia`, `fontconfig` yok).
- **64-Byte Flat Arena DOM (`kestrel-engine`):** `html5ever` üzerine kurulu `Vec<DomNode>` + `u32` düğüm indeksleri (tek CPU önbellek satırı, `Rc<RefCell<...>>` yok), `cssparser` CSS3 kaskadı (`@media`, `var(--...)`), `taffy` Flexbox/Grid yerleşimi ve tembel (lazy) `boa_engine` korumalı JavaScript yürütme.
- **Sıfır Tahsisli Reklam & İzleyici Kalkanı (`kestrel-net`):** İstekleri DNS/TCP/TLS el sıkışmasından **önce** ters etiketli domain trie + Aho-Corasick desen motoruyla engeller (`< 400 ns/sorgu`), mobil veri ve bellek tüketimini %40–70 azaltır.
- **Görünüm Alanı Kırpmalı 2D Çizim (`kestrel-render`):** `tiny-skia` SIMD vektör rasterleştirme, `fontdue` + `unicode-bidi` (Türkçe `ğüşıöç ĞÜŞİÖÇ`, Arapça/İbranice RTL ve CJK destekli) LRU glif önbelleği ve bütçeli `image` çözücüsü.
- **Bağımsız Parçalı Küresel Arama Motoru (`kestrel-search-core` + `kestrel-crawler`):** `xxh3_64(url) % N` ile deterministik 1–1024 shard `tantivy` (LZ4 + mmap) BM25F indeksi, `redb` ACID metadata & web grafiği, 64-bit SimHash yakın-kopya ayıklama, sönümlü PageRank/HostRank, anti-spam/AI-slop kalite puanlaması, Türkçe duyarlı (`İ→i`, `I→ı`) 18 dilli tokenizer ve `kestrel-searchd` HTTP/2 API + <10 KB sıfır-JS mobil SERP sunucusu.

```text
  [Android Kotlin Material 3 Shell — 0 WebView]   [kestrel-cli (browse / demo-e2e / bench)]
                      │ JNI (16 symbols)                         │
                      ▼                                          ▼
         ┌─────────────────────────┐             ┌──────────────────────────────┐
         │  libkestrel_android.so  │             │   kestrel-searchd (Axum H2)  │
         │  kestrel-net (AdBlock)  │◄──HTTP/2───►│   kestrel-crawler (robots)   │
         │  kestrel-engine (DOM/JS)│  JSON/SERP  │   kestrel-search-core        │
         │  kestrel-render (Skia)  │             │   (Tantivy N-shard + redb)   │
         └─────────────────────────┘             └──────────────────────────────┘
```

---

## Doğrulanmış `--release` Performans ve Bellek Ölçümleri / Verified Benchmarks

Tüm değerler bu depodaki gerçek `cargo run --release -p kestrel-cli -- bench --json-out demo-out/bench.json` ve Android NDK r27d derleme çıktılarından alınmıştır:

| Ölçüm / Benchmark | Kestrel (Ölçülen / Measured) | Chrome Mobile / Referans | Kazanç / Not |
|---|---|---|---|
| **Arena DOM `DomNode` Boyutu** | **64 B** (1 cache line) | ~400–800 B/düğüm | **2.6× – 5.2× daha az DOM belleği** |
| **10.008 Düğümlü HTML5 Parse & RAM** | **12.55 ms** / **1.47 MiB** (`153.7 B/node`) | ~4.0 – 8.0 MiB DOM | Contiguous Arena (`Vec<DomNode>`) |
| **AdBlock & Tracker Shield (100K URL)** | **397 ns/sorgu** (**2.52M URL/sn**) | Eklenti / ağ yükü | Hedefin (`<5 µs`) **>12×** üzerinde |
| **Mobil HiDPI Çizim (`780×1688 px`, 2.0×)** | **5.79 ms** sıcak kaydırma (**173 FPS**) | 8–16 ms (60–120 FPS) | **931 / 1217** ekran dışı komut kırpıldı |
| **Soğuk Parse+Style+Layout+Raster** | **99.85 ms** (TTF font yükleme dahil) | ~60–150 ms | Paylaşılan tek `FontEngine` |
| **Canlı Tarayıcı `VmRSS` (Linux CLI)** | **66.77 MiB** (motor+çizici ~8.55 MiB) | 180–300+ MiB/sekme | **4.5× daha düşük RAM** (300 MiB baz) |
| **Android Yerel Kütüphane (`.so`)** | **9.6 MiB** (`arm64-v8a`) / **11.2 MiB** (`x86_64`) | >80 MiB Chromium lib | **>8× daha küçük** (`release-android`, 16 KB hizalı) |
| **Android APK (Çift ABI Paketli)** | **26.4 MiB** (`app-debug.apk`) | ~150–250 MiB | 0 WebView, 16/16 JNI sembolü doğrulandı |
| **Arama İndeksleme (10K çok dilli belge, 4 shard)** | **4.880 belge/sn** (`2.05 sn`, 9.830 tekil + 170 dedup) | Pure-Rust Tantivy + redb | **21.05 MiB** disk (`2.245 B/belge`) |
| **SimHash Yakın-Kopya Hızı** | **29.248 belge/sn** (`34.2 µs/belge`) | 4-band 16-bit LSH | `Hamming <= 3` tam yakalama |
| **PageRank Yakınsaması** | **41.39 ms** (49 iterasyon, `d = 0.85`) | `redb` web grafiği | URL PageRank + Domain HostRank |
| **4-Shard Arama Gecikmesi (200 sorgu)** | **P50: 1.65 ms / P95: 2.22 ms / P99: 2.68 ms** | Harici API: 150–400 ms | **611 QPS**, sıfır 3. parti API |

### Uçtan Uca Küresel Web Demosu (`kestrel-cli demo-e2e`)
Çevrimdışı tekrarlanabilir `demo-e2e` akışı (**900.25 ms** toplam süre) şunları canlı doğrular:
- Çok dilli (Türkçe, İngilizce, Almanca, Arapça RTL, Japonca) + SEO spam + `robots.txt` + `sitemap.xml` mock küresel ağı tarar ve 4-shard `ShardedSearchEngine`'e indeksler.
- `robots.txt` korumalı `/private/secret.html` engellenir; yalnızca `sitemap.xml`'deki sayfa keşfedilir.
- ASCII `"istanbul"` sorgusu **1.392 ms** içinde Türkçe `"İstanbul Teknoloji ve Rust Tarayıcı Rehberi"` sayfasını **1. sırada** (`score=21.11`, `PR=0.192`) döndürür ve SEO spam sayfasını tüm gerçek sayfaların altına (6. sıra) iter.
- Canlı `kestrel-searchd` HTTP API'den gelen SERP `demo-out/serp.png` (`780×1688`) olarak çizilir; 1. sonucun dokunma koordinatına (`handle_tap`) tıklanarak hedef sayfaya gidilir, `AdBlockEngine` 3 reklam/izleyici isteğini önceden engeller, Boa JS `#js-status` DOM öğesini günceller ve hedef sayfa `demo-out/page.png` (`780×1688`) olarak kaydedilir.

---

## Çalışma Alanı Yapısı / Workspace Layout

| Dizin / Crate | Görev / Responsibility |
|---|---|
| [`crates/kestrel-types`](crates/kestrel-types) | Paylaşılan tarayıcı, çizim, arama, telemetri tipleri ve akıllı omnibox sınıflandırıcısı |
| [`crates/kestrel-net`](crates/kestrel-net) | HTTP/2 + `rustls` istemci, `AdBlockEngine`, `redb` HTTP önbelleği, RFC 6265 çerez izolasyonu, CSP/CORS/HSTS/SSRF, DoH |
| [`crates/kestrel-engine`](crates/kestrel-engine) | 64-byte Arena DOM (`html5ever`), CSS3 (`cssparser`), Flexbox/Grid (`taffy`), korumalı JS (`boa_engine`), SERP/başlangıç şablonları |
| [`crates/kestrel-render`](crates/kestrel-render) | Görünüm kırpmalı `tiny-skia` SIMD rasterleştirici, `fontdue` + `unicode-bidi` çok dilli tipografi, bütçeli `ImageCache` |
| [`crates/kestrel-search-core`](crates/kestrel-search-core) | 1–1024 shard `tantivy` BM25F, `redb` graf & SimHash LSH, PageRank/HostRank, anti-spam `QualityScorer`, Türkçe/18-dil tokenizer |
| [`crates/kestrel-crawler`](crates/kestrel-crawler) | Kibar asenkron örümcek (`KestrelCrawler`), RFC 9309 `robots.txt`, SSRF DNS kilidi, `redb` sınır kuyruğu ve `kestrel-searchd` HTTP sunucusu |
| [`crates/kestrel-android`](crates/kestrel-android) | Android JNI köprüsü (`cdylib` + `rlib`, 16 `Java_dev_kestrel_browser_KestrelEngine_*` sembolü) |
| [`crates/kestrel-cli`](crates/kestrel-cli) | Başsız tarayıcı (`browse`), çevrimdışı uçtan uca demo (`demo-e2e`) ve 4× optimizasyon kıyaslama paketi (`bench`) |
| [`android/`](android) | Kotlin Material 3 Android mobil tarayıcı uygulaması (`BrowserCanvasView`, 0 WebView, Gradle + `build_android.sh`) |
| [`deploy/`](deploy) | Çoklu düğüm `Dockerfile`, `docker-compose.yml` ve bare-metal küresel küme mimarisi |

Detaylı tasarım belgeleri için [`ARCHITECTURE.md`](ARCHITECTURE.md) ve [`deploy/cluster-architecture.md`](deploy/cluster-architecture.md) dosyalarına bakın.

---

## Hızlı Başlangıç / Quick Start

### 1. Tüm Testler ve Statik Denetim (Workspace Tests & Clippy)
```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

### 2. Başsız Tarayıcı, E2E Demo ve 4× Optimizasyon Kıyaslaması (`kestrel-cli`)
```bash
# Çevrimdışı tam küresel web demosu (serp.png, page.png, report.json üretir)
cargo run --release -p kestrel-cli -- demo-e2e --out-dir ./demo-out

# Tekrarlanabilir 4x Optimizasyon Kıyaslama Paketi (10.000 çok dilli belge dahil)
cargo run --release -p kestrel-cli -- bench --json-out ./demo-out/bench.json

# Herhangi bir URL veya Kestrel Arama sorgusunu mobil HiDPI PNG olarak çiz
cargo run --release -p kestrel-cli -- browse kestrel://home --out ./home.png
cargo run --release -p kestrel-cli -- browse "istanbul teknoloji" \
  --search-url http://127.0.0.1:8080 --out ./serp.png --width 390 --height 844 --dpr 2.0
```

### 3. Bağımsız Arama Sunucusu ve Örümcek (`kestrel-searchd`)
```bash
# Yerel 4-shard arama sunucusu + dahili çok dilli küresel tohum tarama
cargo run --release --bin kestrel-searchd -- \
  --bind 127.0.0.1:8080 \
  --data-dir ./kestrel-data \
  --shards 4 \
  --global-seeds \
  --continuous

# Veya Docker Compose ile çoklu düğüm kümesi:
docker compose -f deploy/docker-compose.yml up --build -d
```

### 4. Android APK Derleme (Native Rust `arm64-v8a` + `x86_64`)
Gereksinimler: `rustup target add aarch64-linux-android x86_64-linux-android`, Android SDK (API 35) ve Android NDK (`ANDROID_HOME=/opt/android-sdk`).
```bash
# Rust cdylib cross-compile + jniLibs kopyalama + Gradle assembleDebug
./android/build_android.sh

# Tek ABI veya release APK seçenekleri:
./android/build_android.sh --abi arm64-v8a
./android/build_android.sh --apk-release
```
Üretilen APK yolu: `android/app/build/outputs/apk/debug/app-debug.apk`.

---

## Lisans / License

Apache-2.0 OR MIT
