use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kestrel_search_core::{
    AnchorInput, CrawledDocument, IngestOutcome, SearchBackend, SearchEngineConfig, SearchQuery,
    ShardedSearchEngine,
};

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_760_000_000)
}

fn make_doc(
    url: &str,
    domain: &str,
    title: &str,
    headings: Vec<&str>,
    body: &str,
    lang: &str,
) -> CrawledDocument {
    CrawledDocument {
        url: url.to_string(),
        canonical_url: None,
        domain: domain.to_string(),
        title: title.to_string(),
        meta_description: format!("{title} — authoritative reference overview."),
        headings: headings.into_iter().map(String::from).collect(),
        body_text: body.to_string(),
        outgoing_links: Vec::new(),
        lang: lang.to_string(),
        content_hash: 0,
        simhash: 0,
        status_code: 200,
        fetched_at_unix: now_unix(),
        content_length: body.len() as u64,
    }
}

#[test]
fn multilingual_turkish_english_german_cjk_search_and_stemming() {
    let engine = ShardedSearchEngine::in_memory(4).expect("create in-memory engine");

    let docs = vec![
        make_doc(
            "https://mgm.gov.tr/tahmin/istanbul",
            "mgm.gov.tr",
            "İstanbul Hava Durumu ve Haftalık Tahmin",
            vec!["İstanbul Sıcaklık Raporu", "Marmara Bölgesi"],
            "İstanbul Hava Durumu bugün parçalı bulutlu olacak. Şanlıurfa ve Iğdır genelinde \
             güneş açıyor ve güneşli hava bekleniyor. Kütüphanedeki kitaplarımızı ve öğrencilerin \
             projelerini inceledik. Çiçek bahçeleri ilkbaharda açıyor.",
            "tr",
        ),
        make_doc(
            "https://docs.rust-lang.org/guide/concurrency",
            "docs.rust-lang.org",
            "Fearless Concurrency and Running Async Engines in Rust",
            vec!["Thread Safety", "Zero Cost Abstractions"],
            "Rust programs running across multi-core processors rely on ownership and type \
             checking to prevent data races. High performance search engines use SIMD inverted \
             indexes for fast parallel queries.",
            "en",
        ),
        make_doc(
            "https://de.wikipedia.org/wiki/Muenchen",
            "de.wikipedia.org",
            "München Architektur und historische Häuser",
            vec!["Straße und Plätze"],
            "Die historischen Häuser in München prägen das Stadtbild entlang jeder großen Straße \
             in Bayern. Besucher entdecken Museen, Bibliotheken und Parks.",
            "de",
        ),
        make_doc(
            "https://jp.example.org/tokyo/search",
            "jp.example.org",
            "東京都渋谷区の次世代検索エンジン",
            vec!["日本語全文検索"],
            "東京都渋谷区で開発された高速な検索エンジンは、日本語と中文搜索引擎のテキストを\
             バイグラム分割によって正確に検索できます。",
            "ja",
        ),
        make_doc(
            "https://fr.example.org/cafe-espana",
            "fr.example.org",
            "Le Café de Paris et Voyages en España",
            vec!["Culture Européenne"],
            "Un café traditionnel à Paris propose des pâtisseries fraîches et des récits de \
             voyage en España.",
            "fr",
        ),
    ];

    let summary = engine.index_batch(&docs).expect("index multilingual batch");
    assert_eq!(summary.inserted, 5);
    engine.commit().expect("commit");

    // 1. ASCII query matches Turkish diacritics seamlessly ("istanbul hava durumu" -> "İstanbul Hava Durumu")
    let tr_resp = engine
        .search(&SearchQuery::new("istanbul hava durumu"))
        .expect("tr search");
    assert_eq!(tr_resp.total_hits, 1);
    assert_eq!(tr_resp.hits[0].url, "https://mgm.gov.tr/tahmin/istanbul");
    assert!(
        tr_resp.hits[0].snippet.contains("<b>İstanbul</b>"),
        "expected highlighted Turkish snippet, got: {}",
        tr_resp.hits[0].snippet
    );

    // 2. Turkish special letters: Iğdır -> igdir, Şanlıurfa -> sanliurfa, Çiçek -> cicek, Güneş -> gunes
    for q in ["igdir", "sanliurfa", "cicek", "gunes", "gunesli"] {
        let r = engine.search(&SearchQuery::new(q)).expect("tr folded search");
        assert_eq!(r.total_hits, 1, "expected match for folded Turkish query `{q}`");
    }

    // 3. Turkish stemming: "kitap" matches "kitaplarımızı", "öğrenciler" matches "öğrencilerin"
    let mut tr_stem_q = SearchQuery::new("kitaplar");
    tr_stem_q.lang_hint = Some("tr".into());
    let r_kitap = engine.search(&tr_stem_q).expect("tr stem kitaplar");
    assert_eq!(r_kitap.total_hits, 1, "kitaplar should match kitaplarımızı");

    let r_ogrenci = engine
        .search(&SearchQuery::new("öğrenciler"))
        .expect("tr stem ogrenciler");
    assert_eq!(
        r_ogrenci.total_hits, 1,
        "öğrenciler should match öğrencilerin"
    );

    // 4. English stemming: "runs" matches "Running"
    let r_en = engine
        .search(&SearchQuery::new("runs concurrency"))
        .expect("en stem");
    assert_eq!(r_en.total_hits, 1);
    assert_eq!(
        r_en.hits[0].url,
        "https://docs.rust-lang.org/guide/concurrency"
    );

    // 5. German diacritic folding & stemming: "munchen haus strasse" matches "München ... Häuser ... Straße"
    let r_de = engine
        .search(&SearchQuery::new("munchen haus strasse"))
        .expect("de folded+stem");
    assert_eq!(r_de.total_hits, 1);
    assert_eq!(r_de.hits[0].url, "https://de.wikipedia.org/wiki/Muenchen");

    // 6. CJK bigram search: Japanese and Chinese multi-character queries
    for cjk_q in ["東京", "渋谷", "検索エンジン", "中文搜索"] {
        let r_cjk = engine.search(&SearchQuery::new(cjk_q)).expect("cjk search");
        assert_eq!(r_cjk.total_hits, 1, "expected CJK match for `{cjk_q}`");
        assert_eq!(r_cjk.hits[0].url, "https://jp.example.org/tokyo/search");
    }

    // 7. French/Spanish diacritic folding
    let r_fr = engine
        .search(&SearchQuery::new("cafe espana"))
        .expect("fr/es search");
    assert_eq!(r_fr.total_hits, 1);
    assert_eq!(r_fr.hits[0].url, "https://fr.example.org/cafe-espana");
}

#[test]
fn simhash_near_duplicate_and_exact_duplicate_rejection() {
    let engine = ShardedSearchEngine::in_memory(4).expect("engine");

    let shared_article = "\
        Distributed search engines partition massive web corpora across dozens or hundreds of \
        independent inverted index shards. Each shard stores postings lists compressed with SIMD \
        bitpacking and serves scatter-gather queries concurrently across CPU cores. Near-duplicate \
        detection using 64-bit SimHash fingerprints prevents scraper mirrors and syndicated copies \
        from polluting search results with redundant pages. Banded locality sensitive hashing splits \
        every fingerprint into four 16-bit prefix buckets stored inside an ACID embedded database, \
        guaranteeing constant-time detection for any mirror within Hamming distance three. \
        Combining SimHash filtering with iterative PageRank authority scoring and anti-spam entropy \
        checks ensures clean, authoritative results for users worldwide. Modern Rust search engines \
        use memory-mapped inverted indexes, pure-Rust LZ4 block compression, and lock-free readers \
        to deliver sub-twenty-millisecond p99 query latency even on modest hardware. Multilingual \
        tokenizers handle Unicode NFKC normalization, Turkish dotted and dotless I folding, Snowball \
        stemming across eighteen languages, and CJK bigram segmentation across East Asian scripts. ";

    let original = make_doc(
        "https://kestrel.dev/articles/sharded-search",
        "kestrel.dev",
        "Distributed Sharded Search Architecture in Rust",
        vec!["Horizontal Sharding", "SimHash Deduplication"],
        &format!("{shared_article}Published December 2026."),
        "en",
    );

    // 96%+ identical syndicated mirror on a different domain
    let near_dup = make_doc(
        "https://mirror-blog.example.com/copy/sharded-search",
        "mirror-blog.example.com",
        "Distributed Sharded Search Architecture in Rust",
        vec!["Horizontal Sharding", "SimHash Deduplication"],
        &format!("{shared_article}Updated January 2027."),
        "en",
    );

    // Exact copy at another URL
    let mut exact_dup = original.clone();
    exact_dup.url = "https://another-mirror.example.net/exact".into();
    exact_dup.domain = "another-mirror.example.net".into();

    let res_orig = engine.index_document(&original).expect("index original");
    assert_eq!(res_orig.outcome, IngestOutcome::Inserted);

    let res_unchanged = engine.index_document(&original).expect("re-index unchanged");
    assert_eq!(res_unchanged.outcome, IngestOutcome::Unchanged);

    let res_exact = engine.index_document(&exact_dup).expect("index exact dup");
    assert!(
        matches!(res_exact.outcome, IngestOutcome::ExactDuplicate { .. }),
        "expected ExactDuplicate, got {:?}",
        res_exact.outcome
    );

    let res_near = engine.index_document(&near_dup).expect("index near dup");
    assert!(
        matches!(
            res_near.outcome,
            IngestOutcome::NearDuplicate {
                hamming_distance,
                ..
            } if hamming_distance <= 3
        ),
        "expected NearDuplicate with hamming <= 3, got {:?}",
        res_near.outcome
    );

    engine.commit().expect("commit");
    let stats = engine.stats().expect("stats");
    assert_eq!(stats.total_docs, 1, "duplicates must not pollute index");

    let resp = engine
        .search(&SearchQuery::new("sharded search simhash"))
        .expect("search");
    assert_eq!(resp.total_hits, 1);
    assert_eq!(resp.hits[0].url, "https://kestrel.dev/articles/sharded-search");
}

#[test]
fn webgraph_pagerank_convergence_boosts_authority_page_above_isolated() {
    let mut cfg = SearchEngineConfig::in_memory(4);
    cfg.dedup_enabled = false; // Allow near-identical text for a controlled A/B PageRank ranking test
    let engine = ShardedSearchEngine::open_with_config(cfg).expect("engine");

    let authority_url = "https://canonical-hub.example.net/kestrel-guide";
    let isolated_url = "https://lonely-site.example.net/kestrel-guide";

    let authority_doc = make_doc(
        authority_url,
        "canonical-hub.example.net",
        "Kestrel Search Engine Architecture Guide",
        vec!["Overview"],
        "Kestrel is an independent pure-Rust search engine using sharded inverted indexes and \
         iterative graph authority scoring for transparent global web search.",
        "en",
    );
    let isolated_doc = make_doc(
        isolated_url,
        "lonely-site.example.net",
        "Kestrel Search Engine Architecture Guide",
        vec!["Overview"],
        "Kestrel is an independent pure-Rust search engine using sharded inverted indexes and \
         iterative graph authority scoring for transparent global web search.",
        "en",
    );

    engine.index_document(&authority_doc).expect("index authority");
    engine.index_document(&isolated_doc).expect("index isolated");

    // 12 independent referring sites link directly to `authority_url`
    for i in 0..12 {
        let mut referrer = make_doc(
            &format!("https://referrer-{i}.example.io/blog/rust-tools"),
            &format!("referrer-{i}.example.io"),
            &format!("Developer Bookmarks Issue {i}"),
            vec!["Recommended Links"],
            "A curated directory of open source networking and compiler documentation links for engineers.",
            "en",
        );
        referrer.outgoing_links.push(authority_url.to_string());
        engine.index_document(&referrer).expect("index referrer");
    }

    engine.commit().expect("commit");
    let pr_stats = engine.recompute_pagerank().expect("recompute pagerank");
    assert!(pr_stats.iterations_run > 0);
    assert!(pr_stats.final_l1_delta < 1e-5);

    let auth_pr = engine.web_graph().url_pagerank(authority_url);
    let iso_pr = engine.web_graph().url_pagerank(isolated_url);
    assert!(
        auth_pr > iso_pr * 3.0,
        "expected authority PR ({auth_pr}) >> isolated PR ({iso_pr})"
    );

    let resp = engine
        .search(&SearchQuery::new("kestrel search engine architecture"))
        .expect("search");
    assert_eq!(resp.hits.len(), 2);
    assert_eq!(
        resp.hits[0].url, authority_url,
        "authority page must outrank isolated page: {:?}",
        resp.hits
    );
    assert!(resp.hits[0].score > resp.hits[1].score);
    assert!(resp.hits[0].pagerank > resp.hits[1].pagerank);
}

#[test]
fn anti_spam_ranks_clean_authoritative_page_above_keyword_stuffed_spam() {
    let engine = ShardedSearchEngine::in_memory(4).expect("engine");

    let clean_doc = make_doc(
        "https://docs.rust-lang.org/learn/systems-guide",
        "docs.rust-lang.org",
        "Rust Systems Programming and Memory Safety Guide",
        vec!["Ownership Model", "Borrow Checker"],
        "Rust empowers developers to build reliable and efficient systems software without a \
         garbage collector. Its ownership model guarantees memory safety and thread safety at \
         compile time, making Rust an ideal foundation for browsers, compilers, databases, and \
         high-throughput web search engines.",
        "en",
    );

    let mut spam_doc = CrawledDocument {
        url: "http://free-rust-cheap-rust-buy-now-999.biz/a/b/c/d/e/f/g/h?ref=1&aff=2&cid=3&sub=4&tok=5&x=6".into(),
        canonical_url: None,
        domain: "free-rust-cheap-rust-buy-now-999.biz".into(),
        title: "Rust Memory Safety Rust Memory Safety Rust Memory Safety Free Download Rust".into(),
        meta_description: String::new(),
        headings: vec![],
        body_text: "rust memory safety programming ".repeat(50),
        outgoing_links: (0..60)
            .map(|i| format!("http://linkfarm-{i}.biz/redirect"))
            .collect(),
        lang: "en".into(),
        content_hash: 0,
        simhash: 0,
        status_code: 200,
        fetched_at_unix: now_unix(),
        content_length: 1600,
    };
    spam_doc.content_length = spam_doc.body_text.len() as u64;

    let clean_res = engine.index_document(&clean_doc).expect("index clean");
    let spam_res = engine.index_document(&spam_doc).expect("index spam");
    assert!(
        clean_res.quality_score > 1.15 && spam_res.quality_score <= 0.25,
        "clean_q={}, spam_q={}",
        clean_res.quality_score,
        spam_res.quality_score
    );

    engine.commit().expect("commit");
    let resp = engine
        .search(&SearchQuery::new("rust memory safety"))
        .expect("search");
    assert_eq!(resp.hits.len(), 2);
    assert_eq!(
        resp.hits[0].url, clean_doc.url,
        "clean authoritative page must outrank keyword-stuffed spam! clean={} vs spam={}",
        resp.hits[0].score, resp.hits[1].score
    );
}

#[test]
fn query_operators_anchor_boost_typo_correction_and_autocomplete() {
    let engine = ShardedSearchEngine::in_memory(4).expect("engine");

    // Pre-record anchor text pointing to target page before indexing it
    engine
        .add_anchors(&[AnchorInput {
            target_url: "https://kestrel.dev/engine".into(),
            anchor_text: "official quantum browser documentation".into(),
        }])
        .expect("add anchors");

    let docs = vec![
        make_doc(
            "https://docs.rust-lang.org/book/ownership",
            "docs.rust-lang.org",
            "Zero Cost Abstractions in Rust",
            vec!["Memory Management"],
            "Rust delivers zero cost abstractions without garbage collection pauses.",
            "en",
        ),
        make_doc(
            "https://blog.other.com/rust-gc",
            "blog.other.com",
            "Comparing Rust and Garbage Collection",
            vec!["Runtime Overhead"],
            "Unlike Rust, garbage collection languages trace heap objects while zero abstractions cost memory.",
            "en",
        ),
        make_doc(
            "https://haber.example.tr/istanbul-hava",
            "haber.example.tr",
            "İstanbul Hava Durumu Son Dakika",
            vec!["Meteoroloji"],
            "İstanbul hava durumu hafta sonu güneşli ve ılık geçecek.",
            "tr",
        ),
        make_doc(
            "https://kestrel.dev/engine",
            "kestrel.dev",
            "Kestrel Core Architecture",
            vec!["Pure Rust Engine"],
            "Fast mobile layout and vector rasterization engine.",
            "en",
        ),
    ];

    engine.index_batch(&docs).expect("index batch");
    engine.commit().expect("commit");

    // 1. `site:` matches exact host AND parent domain suffixes
    let site_exact = engine
        .search(&SearchQuery::new("site:docs.rust-lang.org rust"))
        .expect("site exact");
    assert_eq!(site_exact.total_hits, 1);
    assert_eq!(site_exact.hits[0].domain, "docs.rust-lang.org");

    let site_parent = engine
        .search(&SearchQuery::new("site:rust-lang.org rust"))
        .expect("site parent suffix");
    assert_eq!(site_parent.total_hits, 1);
    assert_eq!(site_parent.hits[0].domain, "docs.rust-lang.org");

    // 2. Exact `"phrase match"` distinguishes word order ("zero cost abstractions" vs "zero abstractions cost")
    let phrase_resp = engine
        .search(&SearchQuery::new(r#""zero cost abstractions""#))
        .expect("phrase query");
    assert_eq!(phrase_resp.total_hits, 1);
    assert_eq!(
        phrase_resp.hits[0].url,
        "https://docs.rust-lang.org/book/ownership"
    );

    // 3. `-exclude` filters out unwanted terms strictly (excludes `blog.other.com/rust-gc` which has "Runtime Overhead")
    let exclude_resp = engine
        .search(&SearchQuery::new("rust -runtime"))
        .expect("exclude query");
    assert_eq!(exclude_resp.total_hits, 2);
    assert!(
        !exclude_resp
            .hits
            .iter()
            .any(|h| h.url == "https://blog.other.com/rust-gc"),
        "excluded doc leaked into hits: {:?}",
        exclude_resp.hits
    );
    assert!(
        exclude_resp
            .hits
            .iter()
            .any(|h| h.url == "https://docs.rust-lang.org/book/ownership"),
        "expected rust-lang doc in hits: {:?}",
        exclude_resp.hits
    );

    // 4. `lang:tr` filters strictly to Turkish pages
    let lang_resp = engine
        .search(&SearchQuery::new("lang:tr hava"))
        .expect("lang filter");
    assert_eq!(lang_resp.total_hits, 1);
    assert_eq!(lang_resp.hits[0].lang, "tr");

    // 5. Anchor text indexing makes target discoverable via incoming link anchor text
    let anchor_resp = engine
        .search(&SearchQuery::new("quantum browser documentation"))
        .expect("anchor search");
    assert_eq!(anchor_resp.total_hits, 1);
    assert_eq!(anchor_resp.hits[0].url, "https://kestrel.dev/engine");

    // 6. Typo correction ("Did you mean?") + fallback serving
    let typo_resp = engine
        .search(&SearchQuery::new("istnabul hva durmu"))
        .expect("typo query");
    assert_eq!(
        typo_resp.corrected_query.as_deref(),
        Some("istanbul hava durumu")
    );
    assert_eq!(typo_resp.total_hits, 1);
    assert_eq!(typo_resp.hits[0].url, "https://haber.example.tr/istanbul-hava");

    // 7. Prefix autocomplete (ASCII prefix matching Turkish diacritic title)
    let suggestions = engine.suggest("istan", 5).expect("suggest");
    assert!(
        suggestions.iter().any(|s| s.contains("İstanbul Hava Durumu")),
        "expected Turkish title suggestion, got {suggestions:?}"
    );
}

#[test]
fn disk_persistence_restart_recovery_and_deletion() {
    let unique = format!(
        "kestrel_search_test_{}_{}",
        std::process::id(),
        now_unix()
    );
    let tmp_dir = std::env::temp_dir().join(unique);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    {
        let engine = ShardedSearchEngine::open(&tmp_dir, 4).expect("open disk engine");
        let mut d1 = make_doc(
            "https://wiki.example.org/kestrel",
            "wiki.example.org",
            "Kestrel Independent Search",
            vec!["Overview"],
            "Persistent disk-backed Tantivy and redb search engine.",
            "en",
        );
        let mut d2 = make_doc(
            "https://news.example.org/launch",
            "news.example.org",
            "Kestrel Launch Announcement",
            vec!["Highlights"],
            "Independent web search without third-party APIs launches today.",
            "en",
        );
        d2.outgoing_links.push(d1.url.clone());
        d1.fetched_at_unix = now_unix();
        engine.index_batch(&[d1, d2]).expect("index batch");
        engine.commit().expect("commit");
        engine.recompute_pagerank().expect("pagerank");
    }

    // Reopen from disk and verify full persistence
    {
        let engine = ShardedSearchEngine::open(&tmp_dir, 4).expect("reopen disk engine");
        let stats = engine.stats().expect("stats");
        assert_eq!(stats.total_docs, 2);
        assert_eq!(stats.shard_count, 4);
        assert_eq!(stats.unique_domains, 2);
        assert!(stats.index_size_bytes > 0);
        assert!(stats.pagerank_iterations > 0);

        let resp = engine.search(&SearchQuery::new("kestrel")).expect("search");
        assert_eq!(resp.total_hits, 2);
        assert_eq!(resp.hits[0].url, "https://wiki.example.org/kestrel");

        let suggestions = engine.suggest("kest", 5).expect("suggest after reopen");
        assert!(!suggestions.is_empty());

        // Delete one URL and confirm removal
        assert!(engine
            .delete_url("https://news.example.org/launch")
            .expect("delete"));
        engine.commit().expect("commit delete");
        let after = engine.search(&SearchQuery::new("kestrel")).expect("search after delete");
        assert_eq!(after.total_hits, 1);
        assert_eq!(engine.stats().expect("stats").total_docs, 1);
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn multi_shard_scatter_gather_10k_global_docs_under_20ms() {
    let mut cfg = SearchEngineConfig::in_memory(4);
    // Keep dedup enabled to prove real production path handles 10,000 distinct docs rapidly
    cfg.dedup_enabled = true;
    let engine = ShardedSearchEngine::open_with_config(cfg).expect("open 4-shard engine");

    let topics = [
        ("rust", "systems programming ownership compiler cargo memory safety", "en"),
        ("istanbul", "İstanbul hava durumu marmara boğazı kültür ulaşım rehberi", "tr"),
        ("berlin", "Berlin Architektur Geschichte Kultur Wissenschaft Forschung", "de"),
        ("tokyo", "東京都渋谷区の検索エンジンと高速データベース技術解説", "ja"),
        ("paris", "Paris gastronomie musée histoire architecture transport", "fr"),
        ("madrid", "España tecnología ciencia educación energía renovable", "es"),
        ("quantum", "quantum error correction superconducting qubits entanglement", "en"),
        ("linux", "kernel scheduler filesystem networking ebpf containers", "en"),
        ("astronomy", "exoplanet telescope nebula supernova astrophysics orbit", "en"),
        ("databases", "btree storage mvcc transactions inverted index sharding", "en"),
    ];

    let adjectives = [
        "adaptive", "asynchronous", "autonomous", "balanced", "compact", "concurrent",
        "cryptographic", "declarative", "deterministic", "distributed", "durable", "elastic",
        "embedded", "ephemeral", "fault", "federated", "geometric", "global", "granular",
        "hierarchical", "immutable", "incremental", "independent", "interactive", "isolated",
        "linear", "localized", "minimal", "modular", "multilingual", "native", "numeric",
        "optimal", "parallel", "persistent", "portable", "probabilistic", "reactive",
        "resilient", "scalable", "secure", "semantic", "sparse", "streaming", "structured",
        "synchronous", "temporal", "unified", "vectorized", "verified",
    ];
    let nouns = [
        "allocator", "analyzer", "archive", "automaton", "backbone", "benchmark", "bloomfilter",
        "broker", "cache", "catalog", "checkpoint", "cluster", "codec", "collector", "compactor",
        "consensus", "corpus", "crawler", "cursor", "daemon", "dictionary", "dispatcher",
        "encoder", "frontier", "gateway", "graph", "histogram", "indexer", "journal", "kernel",
        "lattice", "ledger", "manifest", "matrix", "merkle", "metric", "middleware", "monitor",
        "pipeline", "planner", "protocol", "quantizer", "queue", "rasterizer", "replica",
        "router", "scheduler", "segment", "snapshot", "tokenizer", "verifier",
    ];
    let regions = [
        "anatolia", "bavaria", "kanto", "normandy", "catalonia", "lombardy", "nordics",
        "cascadia", "andes", "aegean", "thrace", "galicia", "bohemia", "flanders", "kyushu",
        "hokkaido", "patagonia", "silesia", "moravia", "tyrol", "provence", "alentejo",
        "tuscany", "umbria", "dalmatia", "attica", "epirus", "cappadocia", "pamphylia",
        "lycia", "ionia", "bithynia", "pontus",
    ];
    let verbs = [
        "accelerates", "aggregates", "annotates", "audits", "balances", "calibrates",
        "classifies", "compiles", "compresses", "coordinates", "decodes", "deduplicates",
        "evaluates", "extracts", "filters", "formats", "harmonizes", "inspects", "measures",
        "merges", "normalizes", "optimizes", "orchestrates", "partitions", "persists",
        "profiles", "ranks", "reconstructs", "replicates", "resolves", "routes", "sanitizes",
        "scores", "segments", "serializes", "synthesizes", "tokenizes", "transforms",
        "validates", "visualizes",
    ];

    let total_docs = 10_000usize;
    let base_ts = now_unix();
    let mut docs = Vec::with_capacity(total_docs);
    let mut shard_distribution = [0usize; 4];

    for i in 0..total_docs {
        let (slug, keywords, lang) = topics[i % topics.len()];
        let domain = format!("site-{:03}.{}.example.org", i % 200, slug);
        let url = format!("https://{domain}/articles/{slug}-doc-{i:05}");
        let shard = engine.shard_for_url(&url) as usize;
        shard_distribution[shard] += 1;

        let a1 = adjectives[(i * 7 + 3) % adjectives.len()];
        let a2 = adjectives[(i * 13 + 11) % adjectives.len()];
        let n1 = nouns[(i * 11 + 5) % nouns.len()];
        let n2 = nouns[(i * 19 + 17) % nouns.len()];
        let n3 = nouns[(i * 29 + 23) % nouns.len()];
        let r1 = regions[(i * 5 + 2) % regions.len()];
        let r2 = regions[(i * 17 + 9) % regions.len()];
        let v1 = verbs[(i * 3 + 1) % verbs.len()];
        let v2 = verbs[(i * 23 + 7) % verbs.len()];

        let title = format!("{a1} {n1} {slug} report {r1} #{i:05}");
        let body = format!(
            "Study {i:05} from {r1} and {r2} examines how a {a1} {n1} {v1} {keywords}. \
             Engineers built a {a2} {n2} that {v2} the {n3} pipeline under workload w{w1:04} \
             with profile p{w2:04} and revision r{w3:04} across node group g{w4:03}.",
            w1 = (i * 37) % 9973,
            w2 = (i * 53) % 9967,
            w3 = (i * 71) % 9949,
            w4 = (i * 89) % 997,
        );

        docs.push(CrawledDocument {
            url,
            canonical_url: None,
            domain,
            title,
            meta_description: format!("{a2} {n2} analysis for {slug} in {r1} ({i:05})."),
            headings: vec![format!("{a1} {n1} {v1} {n3}")],
            body_text: body,
            outgoing_links: Vec::new(),
            lang: lang.to_string(),
            content_hash: 0,
            simhash: 0,
            status_code: 200,
            fetched_at_unix: base_ts.saturating_sub(((i % 180) as u64) * 86_400),
            content_length: 240,
        });
    }

    // Verify balanced deterministic shard partitioning across all 4 shards
    for (sid, &count) in shard_distribution.iter().enumerate() {
        assert!(
            count > 2_000 && count < 3_000,
            "shard {sid} imbalanced: {shard_distribution:?}"
        );
    }

    let ingest_start = Instant::now();
    let summary = engine.index_batch(&docs).expect("index 10k batch");
    engine.commit().expect("commit 10k docs");
    let ingest_secs = ingest_start.elapsed().as_secs_f64();
    let docs_per_sec = (summary.inserted as f64) / ingest_secs.max(1e-6);

    assert!(
        summary.inserted >= 9_900,
        "expected nearly all 10k distinct docs inserted, got {summary:?}"
    );

    // Warm up readers once, then measure scatter-gather query latency across diverse global queries
    let _ = engine
        .search(&SearchQuery::new("rust ownership"))
        .expect("warmup");

    let queries = [
        "rust ownership compiler",
        "istanbul hava durumu",
        "berlin architektur kultur",
        "東京 検索エンジン",
        "quantum error correction",
        "site:site-000.rust.example.org rust",
        "\"memory safety\" -garbage",
        "lang:tr marmara",
        "linux kernel ebpf",
        "databases inverted index sharding",
    ];

    let mut latencies_ms = Vec::with_capacity(queries.len());
    for q_str in queries {
        let t0 = Instant::now();
        let resp = engine.search(&SearchQuery::new(q_str)).expect("query 10k");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        latencies_ms.push(ms);
        assert!(
            resp.total_hits > 0 && !resp.hits.is_empty(),
            "expected hits for `{q_str}`"
        );
        assert_eq!(resp.shard_count, 4);
    }

    latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median_ms = latencies_ms[latencies_ms.len() / 2];
    let max_ms = *latencies_ms.last().unwrap();

    println!(
        "[10k-benchmark] inserted={} in {:.2}s ({:.0} docs/sec) | 4-shard query median={:.2}ms max={:.2}ms | shard_dist={:?}",
        summary.inserted, ingest_secs, docs_per_sec, median_ms, max_ms, shard_distribution
    );

    assert!(
        median_ms < 20.0,
        "expected 4-shard median scatter-gather query latency < 20ms, got median={median_ms:.2}ms (all={latencies_ms:?})"
    );
}
