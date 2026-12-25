# Kestrel Architecture

**Kestrel** is an ultra-optimized, pure-Rust, Android-first mobile web browser and independent global-architecture search engine monorepo. It is engineered from the ground up on mature, battle-tested open-source Rust crates—with **zero** Chromium/WebKit/Gecko/Android WebView dependencies and **zero** third-party search APIs (no Google/Bing/Brave Search API).

---

## 1. Crate Boundaries & Acyclic Dependency Graph

Kestrel is structured as a strict directed acyclic graph (DAG) of 8 Cargo workspace crates so browser runtime code, rendering, independent search indexing, distributed crawling, Android JNI FFI, and headless CLI benchmarking remain cleanly decoupled:

```text
                        ┌──────────────────────┐
                        │    kestrel-types     │
                        │ (shared data, traits │
                        │  omnibox, telemetry) │
                        └──────────┬───────────┘
         ┌──────────────┬──────────┴──────────┬──────────────┐
         ▼              ▼                     ▼              ▼
  ┌─────────────┐ ┌──────────────┐    ┌──────────────┐ ┌─────────────────────┐
  │ kestrel-net │ │kestrel-engine│    │kestrel-render│ │ kestrel-search-core │
  │ HTTP/2+TLS  │ │ Arena DOM    │    │ tiny-skia    │ │ Sharded Tantivy     │
  │ Cache+Shield│ │ CSS+Taffy+JS │    │ fontdue+bidi │ │ redb+PageRank+Dedup │
  └──────┬──────┘ └──────┬───────┘    └──────┬───────┘ └──────────┬──────────┘
         │               │                   │                    │
         ├───────────────┴─────────┬─────────┘                    │
         │                         ▼                              │
         │                ┌─────────────────┐                     │
         │                │ kestrel-android │                     │
         │                │ cdylib/rlib JNI │                     │
         │                │ (LEAN: no index)│                     │
         │                └─────────────────┘                     │
         │                                                        │
         └─────────────────────────┬──────────────────────────────┘
                                   ▼
                          ┌─────────────────┐
                          │ kestrel-crawler │
                          │ Polite Crawler  │
                          │ +kestrel-searchd│
                          └────────┬────────┘
                                   ▼
                          ┌─────────────────┐
                          │   kestrel-cli   │
                          │ Headless Runner │
                          │  & Benchmarks   │
                          └─────────────────┘
```

### Crate Responsibilities

| Crate | Kind | Responsibility | Explicit Non-Dependencies |
|---|---|---|---|
| `kestrel-types` | `lib` | Canonical shared types (`Viewport`, `DisplayList`, `DisplayCommand`, `PageMetrics`, `RenderedFrame`, `CrawledDocument`, `SearchQuery`, `SearchResponse`, `TabSummary`, `NavigationResult`, `TapResult`), traits (`RequestFilter`, `FrameRasterizer`, `SearchBackend`), `KestrelError`, and smart omnibox classifier (`classify_omnibox_input`). | No networking, async runtime, rendering, or storage crates. |
| `kestrel-net` | `lib` | Async HTTP/2 + TLS (`reqwest` over `rustls` + `ring` + `webpki-roots`), in-memory LRU + persistent `redb` HTTP cache (`postcard` binary encoding), DNS/connection pooling, and zero-allocation ad/tracker shield. | No HTML parsing, layout, rendering, or search index. |
| `kestrel-engine` | `lib` | Custom compact Arena DOM sink on `html5ever`, CSS Syntax Level 3 parser/cascade (`cssparser`), Flexbox/Grid/Block layout (`taffy`), sandboxed JS execution (`boa_engine`), and flat `DisplayList` emitter. | Pure in-memory document pipeline: no networking, no rasterization. |
| `kestrel-render` | `lib` | Viewport-culled 2D vector rasterizer (`tiny-skia`), pure-Rust glyph shaping & rasterization (`fontdue` + `unicode-bidi`) with LRU glyph cache, and pure-Rust PNG/JPEG/WebP/GIF decoding (`image`). | Pure `DisplayList` → straight RGBA8888 buffer; no DOM or network. |
| `kestrel-search-core` | `lib` | Independent sharded full-text search index (`tantivy` with pure-Rust LZ4 compression), `redb` metadata & link graph store, XXH3-64 + 64-bit SimHash near-duplicate detector, iterative PageRank, Snowball stemming (`rust-stemmers`), NFKC normalization, anti-spam penalties, and autocomplete. | No HTTP server, crawler, or browser engine dependencies. |
| `kestrel-crawler` | `lib` + `bin` (`kestrel-searchd`) | Polite frontier scheduler (`governor` per-host GCRA rate limits), `robots.txt` cache/enforcer, streaming `html5ever` main-content/link/lang extractor, and HTTP/2 `axum` API server (`kestrel-searchd`) exposing search, suggest, crawl, and metrics endpoints. | No browser layout/rasterization or Android JNI. |
| `kestrel-android` | `cdylib` + `rlib` | Thread-safe multi-tab browser session manager bridging Kotlin (`dev.kestrel.browser.KestrelEngine`) via `jni` (`0.21`), orchestrating `kestrel-net` + `kestrel-engine` + `kestrel-render` and talking to `kestrel-searchd` (with built-in offline `kestrel://` home & SERP HTML). | **Excludes** `tantivy`, `axum`, `governor`, `clap` so `libkestrel_android.so` stays lean and memory-frugal. |
| `kestrel-cli` | `bin` (`kestrel-cli`) | Headless CLI for `crawl`, `index`, `search`, `render` (PNG export), and `benchmark` (with `criterion` dev benchmarks). | Thin orchestration CLI over workspace crates. |

---

## 2. The "4x Optimization Budget" Strategy

Mainstream mobile browsers (Chrome/Chromium WebView, Firefox/GeckoView) routinely consume **180–350 MiB RSS** per warm single-tab session and take **400–900 ms** cold start due to multi-process IPC overhead, C++ Blink DOM objects, V8 JIT code heaps, Skia GPU shader caches, and unblocked ad/tracker payloads.

Kestrel targets **≥4x lower memory footprint (<45 MiB active tab RSS, <15 MiB engine+DOM per page)** and **≥4x faster cold-start-to-first-paint (<120 ms local/cached, <20 ms parse+style+layout+paint)** via seven architectural invariants:

### 2.1 Flat Arena DOM (`Vec<DomNode>` + `u32` NodeId)
- Rather than `markup5ever_rcdom`'s `Rc<RefCell<Node>>` heap-allocated pointer web (or C++ Blink's fat `Element`/`NodeRareData` hierarchy), `kestrel-engine` implements `html5ever::interface::TreeSink` directly over a contiguous arena (`Vec<DomNode>`).
- Each node is addressed by a compact `u32` index (`NodeId`), giving contiguous cache-line locality, O(1) bulk deallocation on tab navigation (`arena.clear()` without recursive `Drop` cascades), zero reference-count traffic, and ~64–96 bytes per DOM node (~4–5x smaller than `Rc<RefCell<Node>>` or Blink DOM).

### 2.2 Zero-Allocation Pre-Flight Ad & Tracker Shield
- `kestrel-net` evaluates every request URL against a pre-hashed domain suffix & pattern filter (`ahash` hash sets + static byte-slice substring checks) **before** DNS resolution, TLS handshake, or socket allocation.
- Blocking third-party ad/tracker scripts, pixels, and beacons at the network boundary eliminates 40–70% of mobile web payload bytes, avoids parsing megabytes of tracking JS, and records `PageMetrics::blocked_requests` directly to the mobile HUD.

### 2.3 Viewport-Culled Display Lists & Glyph Caching
- `kestrel-engine` emits a flat, serializable `DisplayList` (`Vec<DisplayCommand>`).
- `kestrel-render` calls `DisplayList::visible_commands(scroll_x, scroll_y, overscan)` to skip off-screen rectangles, borders, images, and text runs in O(N) bounds checks before touching `tiny-skia` or `fontdue`.
- Rasterized glyph alpha masks are cached in a bounded `lru::LruCache` keyed by `(font_id, char, quantized_px_size)`, turning scroll frames into cheap alpha blits + SIMD fills at 60–120 fps.
- Only a single physical-resolution RGBA8888 framebuffer (`width * height * 4`) is retained per active viewport; background tabs drop their pixel buffers and keep only compact navigation state + lightweight `DisplayList`/HTML cache.

### 2.4 Sandboxed, Budget-Capped JavaScript (`boa_engine`)
- `boa_engine` runs with `default-features = false` (stripping heavy Temporal/ICU bundles) and executes inline/script snippets with strict instruction/loop/time budgets, avoiding multi-megabyte JIT memory arenas while still supporting dynamic page scripts and DOM text/attribute mutations.

### 2.5 Pure-Rust, Zero-C++ Stack (Cross-Compilation First)
Every dependency in `[workspace.dependencies]` is vetted to eliminate C/C++ build/runtime bloat and Android NDK fragility:

| Subsystem | Rejected Heavy / C++ Option | Kestrel Pure-Rust Choice |
|---|---|---|
| TLS & HTTP | `openssl-sys` / `aws-lc-sys` / `zstd-sys` | `reqwest 0.12` (`rustls-tls` → `ring` + `webpki-roots`, `gzip`/`brotli`/`deflate`) |
| HTML / CSS / Layout | Chromium Blink / WebKit | `html5ever 0.29` + `cssparser 0.35` + `taffy 0.9` |
| JavaScript | V8 / SpiderMonkey | `boa_engine 0.20` (`default-features = false`) |
| 2D Graphics & Text | C++ Skia + `fontconfig` | `tiny-skia 0.11` (SIMD) + `fontdue 0.9` + `unicode-bidi 0.3` |
| Image Codecs | `libpng` / `libjpeg-turbo` / `libwebp` | `image 0.25` (pure-Rust `png`, `zune-jpeg`, `image-webp`, `gif`, `ico`, `bmp`) |
| Search Index | Elasticsearch / Lucene JVM / `zstd-sys` | `tantivy 0.25` (`mmap`, `stopwords`, `lz4-compression`) |
| Embedded KV Store | C++ RocksDB / SQLite | `redb 2.6` (pure-Rust ACID B-tree, zero-copy mmap reads) |

### 2.6 SIMD Sharded Search Index (`tantivy` + `redb`)
- `kestrel-search-core` partitions documents deterministically across `N` independent Tantivy shards by `xxh3_64(domain) % shard_count`, enabling parallel scatter-gather search across CPU cores and horizontal scaling across nodes.
- Tantivy uses memory-mapped inverted indexes with pure-Rust LZ4 block compression (`lz4_flex`) and SIMD bitpacking, keeping query latency under **<15 ms p99** on local/edge nodes.
- Structured metadata, URL→DocId maps, canonical links, SimHash tables, and PageRank vectors live in `redb` with compact `postcard` binary serialization.

### 2.7 SimHash Near-Duplicate Detection, PageRank & Anti-Spam
- **Exact Dedup**: `xxh3_64` content hash skips unchanged re-crawls before tokenization.
- **Near-Duplicate Dedup**: 64-bit token-shingle SimHash with 4-band 16-bit prefix buckets flags near-duplicates with Hamming distance `<= 3` in O(1) average time.
- **Global Authority Ranking**: Iterative power-method PageRank (`d = 0.85`) over the domain/URL link graph stored in `redb`, blended with field-weighted BM25F (`title` > `headings` > `meta_description` > `body_text` > `url`), freshness decay, and anti-spam penalties (keyword-stuffing entropy check, excessive link density, thin-content demotion).

---

## 3. Target Performance & Memory Budget

| Metric | Mainstream Mobile Browser | Kestrel Target | Architectural Driver |
|---|---|---|---|
| Active Tab Native RAM | ~200–350 MiB | **≤ 45 MiB** | Arena DOM, no V8 JIT heap, single framebuffer, pure-Rust stack |
| Cold Engine Init | ~300–600 ms | **≤ 30 ms** | Static native `.so`, lazy JS context, no multi-process spawn |
| HTML + CSS + Layout + Paint (typical article) | ~60–150 ms | **≤ 20 ms** | Contiguous arena, Taffy single-pass layout, viewport culling |
| Scroll Frame Rasterization | ~8–16 ms | **≤ 4 ms** | Culled `DisplayList` + LRU `fontdue` glyph cache |
| Search Engine Query p95 (local shard) | N/A (external API: 150–400 ms) | **≤ 15 ms** | Sharded mmap `tantivy` + precomputed `redb` PageRank |
| Android `.so` Binary Size (`release-android`) | > 80 MiB (Chromium lib) | **≤ 12 MiB** | `opt-level = "z"`, thin LTO, `panic = "abort"`, stripped symbols, search crates excluded |

---

## 4. Android JNI & Mobile Shell Architecture

The Android app (`/home/antigravity/kestrel/android/`, owned by the Android shell layer) uses **zero Android WebView**. All networking, parsing, layout, JS execution, and pixel rendering run inside `libkestrel_android.so` (built for `arm64-v8a` / `aarch64-linux-android` and `x86_64` / `x86_64-linux-android`).

### JNI Contract (`dev.kestrel.browser.KestrelEngine`)
- **Session Handle**: `nativeCreateSession(width, height, dpr, searchEndpoint, cacheDir) -> Long` allocates a `Box<BrowserSession>` owning a multi-thread `tokio::runtime::Runtime`, `kestrel-net` client + shield, `kestrel-render` rasterizer, and multi-tab state table (`parking_lot::Mutex`), returning an opaque pointer handle. `nativeDestroySession(handle)` reclaims all Rust memory deterministically.
- **Navigation & Interaction**:
  - `nativeNavigate(handle, input) -> String` runs `classify_omnibox_input`: direct URLs load via `kestrel-net` (or built-in `kestrel://` pages), while search queries hit `searchEndpoint` (falling back gracefully to an offline Kestrel start/SERP HTML view if unreachable), returning JSON-serialized `NavigationResult`.
  - `nativeTap(handle, x, y) -> String` transforms screen coordinates by `(scroll_x, scroll_y)` and calls `DisplayList::hit_test_link`, navigating automatically on link hits and returning JSON-serialized `TapResult`.
  - `nativeScroll`, `nativeResize`, `nativeBack`, `nativeForward`, `nativeReload`, `nativeSetAdBlockEnabled`, and tab methods (`nativeNewTab`, `nativeSwitchTab`, `nativeCloseTab`, `nativeListTabsJson`) keep Kotlin UI state thin and stateless.
- **Zero-`libjnigraphics` Framebuffer Handoff**:
  - `nativeRenderRgba(handle) -> ByteArray` rasterizes the scrolled viewport into straight RGBA8888 bytes and returns a JNI `jbyteArray` copied directly into Android `Bitmap.Config.ARGB_8888` via `Bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(bytes))`.
  - Avoiding `libjnigraphics` C headers keeps `kestrel-android` 100% pure Rust via `jni = "0.21.1"` with zero NDK header-version coupling.

---

## 5. Independent Global Search Engine Deployment Architecture

Kestrel Search operates as a self-contained, horizontally scalable search tier with **zero external search API dependencies**:

```text
  [Android Kestrel Browser / kestrel-cli]
                    │  HTTP/2 + JSON (GET /v1/search, /v1/suggest, /v1/stats)
                    ▼
        ┌───────────────────────┐
        │   kestrel-searchd     │  Axum HTTP/2 edge router + CORS + gzip/br
        │  (Query Coordinator)  │  Query parser, spelling/suggest, snippet gen
        └───────────┬───────────┘
                    │  Scatter-Gather (domain-hashed shard routing)
        ┌───────────┼───────────┐
        ▼           ▼           ▼
   [Shard 0]   [Shard 1]  ... [Shard N-1]   (Tantivy mmap indexes + redb link graph)
        ▲           ▲           ▲
        └───────────┼───────────┘
                    │  Batched CrawledDocument commits + SimHash dedup + PageRank
        ┌───────────┴───────────┐
        │   kestrel-crawler     │  Polite Frontier (governor GCRA per host)
        │ (Distributed Workers) │  robots.txt cache + html5ever extractor
        └───────────────────────┘
```

1. **Crawl Layer (`kestrel-crawler`)**: Seed URLs enter a domain-partitioned priority frontier with per-host GCRA rate limiting (`governor`), RFC 9309 `robots.txt` enforcement, conditional `ETag`/`If-Modified-Since` politeness, and streaming `html5ever` extraction into `CrawledDocument`.
2. **Indexing & Authority Layer (`kestrel-search-core`)**: Documents are normalized (NFKC), deduplicated (XXH3-64 + 64-bit SimHash), stemmed (`rust-stemmers`), and routed to Tantivy shard `xxh3_64(domain) % shard_count`. Outgoing links populate the `redb` web graph for background PageRank recalculation.
3. **Serving Layer (`kestrel-searchd`)**: Exposes `/v1/search`, `/v1/suggest`, `/v1/crawl`, `/v1/stats`, and `/healthz` over HTTP/2 with `tower-http` gzip/brotli compression and bounded request timeouts. When the Android browser connects to a Kestrel Search cluster (or local `kestrel-searchd`), omnibox queries render instant, ad-free Kestrel SERP pages directly in `kestrel-engine`.
