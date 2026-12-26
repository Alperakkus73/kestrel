//! `kestrel-cli` — Headless mobile browser, end-to-end global-web demo, and 4x optimization benchmark CLI.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use kestrel_cli::{
    print_benchmark_report, print_browse_report, print_demo_e2e_report, run_benchmarks, run_browse,
    run_demo_e2e, BrowseOptions,
};

#[derive(Debug, Parser)]
#[command(
    name = "kestrel-cli",
    version,
    about = "Kestrel pure-Rust mobile browser + independent global search engine CLI"
)]
struct Cli {
    /// Increase diagnostic logging verbosity (`-v`, `-vv`).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Load a URL or execute a Kestrel Search query, render a HiDPI PNG screenshot, and print telemetry.
    Browse {
        /// Target URL (e.g. `https://example.com`, `kestrel://home`) or search query.
        url_or_query: String,

        /// Destination PNG screenshot file path.
        #[arg(long, default_value = "kestrel-frame.png")]
        out: PathBuf,

        /// Logical viewport width in CSS pixels.
        #[arg(long, default_value_t = 390)]
        width: u32,

        /// Logical viewport height in CSS pixels.
        #[arg(long, default_value_t = 844)]
        height: u32,

        /// Device pixel ratio (e.g. 2.0 for mobile HiDPI).
        #[arg(long, default_value_t = 2.0)]
        dpr: f32,

        /// Base URL of a running `kestrel-searchd` server for search queries.
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        search_url: String,

        /// Enable built-in pre-flight AdBlock & Tracker Shield (`true`/`false`).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        adblock: bool,

        /// Evaluate `@media (prefers-color-scheme: dark)` as true.
        #[arg(long, default_value_t = false)]
        dark_mode: bool,

        /// Vertical scroll offset in CSS pixels.
        #[arg(long, default_value_t = 0.0)]
        scroll_y: f32,
    },

    /// Run the self-contained offline multilingual global-web end-to-end demonstration.
    DemoE2e {
        /// Directory where `serp.png`, `page.png`, `report.json`, and the demo index are written.
        #[arg(long, default_value = "./demo-out")]
        out_dir: PathBuf,
    },

    /// Execute the reproducible 4x Optimization Benchmark Suite against Chrome Mobile baselines.
    Bench {
        /// Optional file path to export structured JSON benchmark results.
        #[arg(long)]
        json_out: Option<PathBuf>,

        /// Number of multilingual documents to ingest into the 4-shard Tantivy search benchmark.
        #[arg(long, default_value_t = 10_000)]
        docs: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_level = match cli.verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    match cli.command {
        Commands::Browse {
            url_or_query,
            out,
            width,
            height,
            dpr,
            search_url,
            adblock,
            dark_mode,
            scroll_y,
        } => {
            let rt = tokio::runtime::Runtime::new()?;
            let report = rt.block_on(run_browse(&BrowseOptions {
                input: url_or_query,
                out_png: out,
                width,
                height,
                dpr,
                search_url,
                adblock,
                dark_mode,
                scroll_y,
            }))?;
            print_browse_report(&report);
        }
        Commands::DemoE2e { out_dir } => {
            let rt = tokio::runtime::Runtime::new()?;
            let report = rt.block_on(run_demo_e2e(&out_dir))?;
            print_demo_e2e_report(&report);
        }
        Commands::Bench { json_out, docs } => {
            let report = run_benchmarks(docs, json_out.as_deref())?;
            print_benchmark_report(&report);
        }
    }

    Ok(())
}
