//! `kestrel-searchd` — Independent Kestrel Search API, Mobile HTML SERP Server,
//! and Distributed Polite Web Crawler Daemon.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use kestrel_crawler::{
    global_seed_urls, CrawlFrontier, CrawlerConfig, DocumentSink, FrontierConfig, KestrelCrawler,
    RateLimitConfig, SearchApiRouter, SearchServerConfig,
};
use kestrel_search_core::ShardedSearchEngine;
use kestrel_types::SearchBackend;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

/// Kestrel standalone independent search API, mobile SERP server, and polite web crawler.
#[derive(Debug, Parser)]
#[command(
    name = "kestrel-searchd",
    version,
    about = "Independent zero-third-party Rust search engine server & polite global web crawler"
)]
struct Cli {
    /// Socket address to bind the HTTP search & SERP server.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: SocketAddr,

    /// Directory for persistent frontier (`frontier.redb`) and search index shards (`index/`).
    #[arg(long, default_value = "./kestrel-data")]
    data_dir: PathBuf,

    /// Number of horizontal Tantivy search index shards.
    #[arg(long, default_value_t = 4)]
    shards: u32,

    /// Number of concurrent async crawler worker tasks.
    #[arg(long, default_value_t = 16)]
    concurrency: usize,

    /// Default minimum politeness delay (milliseconds) between requests to the same host.
    #[arg(long, default_value_t = 1000)]
    crawl_delay_ms: u64,

    /// Maximum crawl depth from seeds.
    #[arg(long, default_value_t = 3)]
    max_depth: u16,

    /// Optional maximum number of pages to crawl before stopping the crawler.
    #[arg(long)]
    max_pages: Option<u64>,

    /// Custom seed URLs to enqueue on startup (repeatable).
    #[arg(long = "seed")]
    seeds: Vec<String>,

    /// Enqueue Kestrel's built-in curated multilingual global seed list on startup.
    #[arg(long, default_value_t = false)]
    global_seeds: bool,

    /// Keep background crawler running continuously, waiting for dynamic `/api/v1/crawl` seeds.
    #[arg(long, default_value_t = false)]
    continuous: bool,

    /// Run only the crawler (without starting the HTTP server) and exit when done.
    #[arg(long, default_value_t = false)]
    crawl_only: bool,

    /// Sustained per-IP requests per second allowed by the anti-bot rate limiter.
    #[arg(long, default_value_t = 5)]
    rate_limit_rps: u32,

    /// Per-IP burst allowance before returning `429 Too Many Requests`.
    #[arg(long, default_value_t = 15)]
    rate_limit_burst: u32,

    /// Trust `X-Forwarded-For` / `X-Real-IP` headers (enable only behind a trusted reverse proxy).
    #[arg(long, default_value_t = false)]
    trust_xff: bool,

    /// Permit crawling loopback addresses (FOR LOCAL INTEGRATION TESTING ONLY).
    #[arg(long, default_value_t = false, hide = true)]
    allow_loopback_for_tests: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("kestrel_searchd=info,kestrel_crawler=info")),
        )
        .init();

    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.data_dir)
        .with_context(|| format!("failed to create data dir `{}`", cli.data_dir.display()))?;

    let frontier_path = cli.data_dir.join("frontier.redb");
    let frontier = Arc::new(
        CrawlFrontier::open(
            &frontier_path,
            FrontierConfig {
                default_crawl_delay: Duration::from_millis(cli.crawl_delay_ms),
                max_depth: cli.max_depth,
                ..Default::default()
            },
        )
        .context("failed to initialize persistent redb CrawlFrontier")?,
    );

    let index_dir = cli.data_dir.join("index");
    let shard_count = cli.shards.max(1);
    let engine = Arc::new(
        ShardedSearchEngine::open(&index_dir, shard_count)
            .context("failed to initialize persistent ShardedSearchEngine")?,
    );
    let search_backend: Arc<dyn SearchBackend> = engine.clone();
    let doc_sink: Arc<dyn DocumentSink> = engine;

    let crawler = Arc::new(
        KestrelCrawler::new(
            CrawlerConfig {
                concurrency: cli.concurrency,
                max_pages: cli.max_pages,
                max_depth: cli.max_depth,
                allow_loopback_for_tests: cli.allow_loopback_for_tests,
                ..Default::default()
            },
            Arc::clone(&frontier),
            doc_sink,
        )
        .context("failed to initialize KestrelCrawler")?,
    );

    // Enqueue requested seeds.
    let mut initial_seeds = cli.seeds.clone();
    if cli.global_seeds {
        initial_seeds.extend(global_seed_urls());
    }
    if !initial_seeds.is_empty() {
        let report = crawler
            .enqueue_seeds(&initial_seeds, 0)
            .context("failed to enqueue initial seeds")?;
        info!(
            accepted = report.accepted,
            deduplicated = report.deduplicated,
            rejected = report.rejected.len(),
            "enqueued startup crawl seeds"
        );
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Spawn OS signal watcher for graceful shutdown.
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        if let Err(err) = wait_for_shutdown_signal().await {
            warn!("shutdown signal handler error: {err}");
        }
        info!("shutdown signal received; stopping crawler and HTTP server gracefully");
        let _ = signal_tx.send(true);
    });

    if cli.crawl_only {
        info!(
            pending = frontier.pending_count(),
            concurrency = cli.concurrency,
            "starting kestrel-searchd in --crawl-only mode"
        );
        let stats = if cli.continuous {
            crawler.run_continuous(shutdown_rx).await?
        } else {
            crawler.run(shutdown_rx).await?
        };
        info!(
            pages_crawled = stats.pages_crawled,
            pages_failed = stats.pages_failed,
            robots_blocked = stats.robots_blocked,
            elapsed_secs = format!("{:.2}", stats.elapsed_secs),
            "crawl finished"
        );
        return Ok(());
    }

    // Launch background crawler task if seeds exist or continuous crawling was requested.
    let should_spawn_crawler = cli.continuous || frontier.pending_count() > 0;
    let crawler_handle = if should_spawn_crawler {
        let bg_crawler = Arc::clone(&crawler);
        let bg_rx = shutdown_rx.clone();
        let continuous = cli.continuous;
        Some(tokio::spawn(async move {
            let res = if continuous {
                bg_crawler.run_continuous(bg_rx).await
            } else {
                bg_crawler.run(bg_rx).await
            };
            if let Err(err) = res {
                error!("background crawler stopped with error: {err}");
            }
        }))
    } else {
        None
    };

    let server_config = SearchServerConfig {
        rate_limit: RateLimitConfig {
            requests_per_second: cli.rate_limit_rps,
            burst_size: cli.rate_limit_burst,
            enabled: true,
            trust_x_forwarded_for: cli.trust_xff,
        },
        ..Default::default()
    };

    let router = SearchApiRouter::build(search_backend, Some(Arc::clone(&crawler)), server_config);
    let listener = tokio::net::TcpListener::bind(cli.bind)
        .await
        .with_context(|| format!("failed to bind HTTP server on {}", cli.bind))?;

    info!(
        bind = %cli.bind,
        shards = cli.shards,
        frontier_pending = frontier.pending_count(),
        "kestrel-searchd listening (API: /api/v1/search, Mobile SERP: /search)"
    );

    let mut server_shutdown_rx = shutdown_rx.clone();
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = server_shutdown_rx.changed().await;
    })
    .await
    .context("HTTP server exited with error")?;

    let _ = shutdown_tx.send(true);
    if let Some(handle) = crawler_handle {
        let _ = handle.await;
    }

    info!("kestrel-searchd shut down cleanly");
    Ok(())
}

async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => { res?; }
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}
