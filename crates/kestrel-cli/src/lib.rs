//! Headless CLI library for Kestrel: browsing, offline end-to-end demo, and 4x optimization benchmarks.

pub mod bench;
pub mod browse;
pub mod demo_e2e;
pub mod telemetry;

pub use bench::{
    print_benchmark_report, run_benchmarks, BenchmarkSuiteReport, IdleHybridShieldBench,
    JsHibernationBench, YoutubeRedditShieldBench, ZeroCopyMobileRenderBench,
};
pub use browse::{
    load_url_into_engine, print_browse_report, query_kestrel_search_api, render_page_to_png,
    run_browse, BrowseOptions, BrowseReport, LoadedPageContext,
};
pub use demo_e2e::{print_demo_e2e_report, run_demo_e2e, DemoE2eReport, E2eAssertions};
pub use telemetry::{
    analyze_frame_visuals, dir_size_bytes, FontTextMeasurer, FrameVisualStats, ProcessMemory,
    SharedRendererMeasurer,
};
