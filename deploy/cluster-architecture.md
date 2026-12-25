# Kestrel Global Search Cluster Architecture (Bare-Metal & Containers)

Kestrel Search (`kestrel-search-core` + `kestrel-crawler` + `kestrel-searchd`) is designed to run **independently of Google, Bing, Brave, or JVM/Elasticsearch clusters**. A single pure-Rust binary serves sub-10 ms sharded full-text search on a 512 MiB container and scales horizontally to global multi-region deployments.

---

## 1. Multi-Tier Global Topology

```text
                      ┌─────────────────────────────────────────┐
                      │  Anycast Edge TLS / HTTP2 Load Balancer │
                      │  (Caddy / Envoy / Cloudflare / HAProxy) │
                      └───────────┬────────────────┬────────────┘
                                  │ X-Forwarded-For│
                   ┌──────────────▼───────┐  ┌─────▼────────────────┐
                   │   EU / TR Edge PoP   │  │   US / APAC Edge PoP │
                   │   kestrel-searchd    │  │   kestrel-searchd    │
                   │  Query Coordinator   │  │  Query Coordinator   │
                   │  (governor 429 RL)   │  │  (governor 429 RL)   │
                   └──────────┬───────────┘  └──────────┬───────────┘
                              │ Parallel Scatter-Gather │
              ┌───────────────┼──────────────┬──────────┴─────────────┐
              ▼               ▼              ▼                        ▼
      ┌──────────────┐ ┌──────────────┐ ┌──────────────┐      ┌──────────────┐
      │ Shard Group 0│ │ Shard Group 1│ │ Shard Group 2│ ...  │Shard Group N │
      │ Tantivy mmap │ │ Tantivy mmap │ │ Tantivy mmap │      │ Tantivy mmap │
      │ + redb meta  │ │ + redb meta  │ │ + redb meta  │      │ + redb meta  │
      └──────▲───────┘ └──────▲───────┘ └──────▲───────┘      └──────▲───────┘
             └────────────────┴───────┬────────┴─────────────────────┘
                                      │ Deterministic xxh3_64(url) % N
                     ┌────────────────┴────────────────┐
                     │    Global Polite Crawler Fleet   │
                     │  (EU / TR / US / APAC workers)   │
                     │  • Persistent redb CrawlFrontier │
                     │  • RFC 9309 robots.txt + Sitemap │
                     │  • Connect-time SSRF DNS guard   │
                     │  • SimHash 4-band LSH dedup      │
                     └─────────────────────────────────┘
```

---

## 2. Deterministic Horizontal Sharding (`1 → 1024 Shards`)

- **Partition Key**: Every document is deterministically routed via `xxh3_64(canonical_url) % shard_count` (`ShardedSearchEngine::shard_for_url`), balancing ingest, disk I/O, and query CPU uniformly across shards.
- **Zero-JVM Mmap Storage**: Each shard stores inverted postings, BM25F term statistics, and LZ4-compressed docstore segments directly on NVMe via `tantivy::directory::MmapDirectory`. The OS page cache holds hot posting lists while cold segments stream directly from NVMe without GC pauses.
- **ACID Metadata & Web Graph**: `meta.redb` stores per-URL metadata (`postcard`-encoded), `xxh3_64` exact dedup index, 4-band 16-bit SimHash LSH buckets (`Hamming <= 3`), anchor texts, and sparse outlink graphs for periodic damped PageRank (`d = 0.85`) and HostRank recomputation.

---

## 3. Capacity Sizing Guide (Bare-Metal NVMe)

| Deployment Tier | Indexed Pages | Shard Count | Recommended RAM | NVMe Disk (LZ4 + redb) | Target Query P99 |
|---|---|---|---|---|---|
| **Personal / Self-Hosted VPS** | 100K – 1M | 4 shards | 512 MiB – 2 GiB | 2 – 15 GiB | < 10 ms |
| **Regional / Community Engine** | 10M – 50M | 16 – 32 shards | 16 – 64 GiB | 150 – 750 GiB | < 20 ms |
| **Multi-Node Global Cluster** | 100M – 1B+ | 64 – 1024 shards | 8–32 nodes × 64 GiB | 1.5 – 15 TiB NVMe | < 35 ms |

*Because `kestrel-search-core` uses pure-Rust LZ4 compression and zero JVM heap overhead, memory requirements are typically **4–6× lower** than comparable Elasticsearch/OpenSearch clusters.*

---

## 4. Production Deployment Checklist

### Single-Node Bare-Metal (`systemd`)
```bash
cargo build --release --bin kestrel-searchd
sudo install -m 0755 target/release/kestrel-searchd /usr/local/bin/kestrel-searchd
sudo mkdir -p /var/lib/kestrel && sudo chown kestrel:kestrel /var/lib/kestrel

# Launch 8-shard production node behind a TLS reverse proxy (Caddy/Nginx)
kestrel-searchd \
  --bind 127.0.0.1:8080 \
  --data-dir /var/lib/kestrel \
  --shards 8 \
  --concurrency 24 \
  --crawl-delay-ms 1000 \
  --max-depth 4 \
  --global-seeds \
  --continuous \
  --rate-limit-rps 10 \
  --rate-limit-burst 30 \
  --trust-xff
```

### Container Cluster (`Docker Compose`)
```bash
docker compose -f deploy/docker-compose.yml up --build -d
# Optional dedicated batch crawler worker:
docker compose -f deploy/docker-compose.yml --profile batch-crawler up -d
```

### Security, Politeness & Operations
1. **SSRF & Cloud Metadata Defense**: `SsrfGuard` pins DNS resolution at connect time and blocks loopback, RFC 1918, link-local (`169.254.169.254`), CGNAT, and IPv4-mapped IPv6 addresses automatically in production.
2. **RFC 9309 Politeness**: Per-host `Crawl-delay`, `robots.txt` LRU cache, `noindex`/`nofollow` enforcement, and 2 MiB streaming HTML cap protect both target websites and crawler memory.
3. **Anti-Bot Rate Limiting**: Built-in `governor` per-IP token bucket returns HTTP `429 Too Many Requests` with `Retry-After`. Set `--trust-xff` **only** when `kestrel-searchd` binds to localhost/private network behind a trusted reverse proxy that overwrites `X-Forwarded-For`.
4. **Live Seed Submission & Health Checks**:
   - Liveness probe: `GET /healthz`
   - Telemetry: `GET /api/v1/stats` (returns both `IndexStats` and live `CrawlStats`)
   - Dynamic seed enqueue: `POST /api/v1/crawl` with `{"urls": ["https://example.org"], "priority": 0}`
   - Mobile zero-JS SERP: `GET /search?q=istanbul` (<10 KiB HTML, instant load on 2G/3G mobile networks).
5. **Backups & Segment Replication**: Tantivy index files are immutable per segment; snapshot `/var/lib/kestrel/index` + `/var/lib/kestrel/frontier.redb` cleanly using filesystem snapshots (ZFS/LVM/EBS) or periodic `rsync` after commit windows to replicate read-only shards to global edge PoPs.
