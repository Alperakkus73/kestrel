//! Shared types, traits, omnibox classification, and telemetry structs for Kestrel.
//!
//! All workspace crates (`kestrel-net`, `kestrel-engine`, `kestrel-render`,
//! `kestrel-search-core`, `kestrel-crawler`, `kestrel-android`, `kestrel-cli`)
//! depend on `kestrel-types` to maintain strict crate boundaries and zero cyclic coupling.

pub mod browser;
pub mod error;
pub mod omnibox;
pub mod search;

pub use browser::{
    BlockDecision, Color, DisplayCommand, DisplayList, FrameRasterizer, HttpResponseData,
    ImageData, ImageStore, InputEvent, NavAction, NavigationResult, PageMetrics, Rect,
    RenderedFrame, RequestFilter, ResourceType, TabSummary, TapResult, Viewport,
};
pub use error::{KestrelError, KestrelResult};
pub use omnibox::classify_omnibox_input;
pub use search::{
    CrawlStats, CrawledDocument, IndexStats, SearchBackend, SearchHit, SearchQuery, SearchResponse,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_physical_dimensions_and_clamping() {
        let vp = Viewport::new(390, 844, 2.5);
        assert_eq!(vp.physical_width(), 975);
        assert_eq!(vp.physical_height(), 2110);

        let degenerate = Viewport::new(0, 0, f32::NAN);
        assert_eq!(degenerate.width, 1);
        assert_eq!(degenerate.height, 1);
        assert_eq!(degenerate.dpr, 1.0);
    }

    #[test]
    fn color_hex_parsing() {
        assert_eq!(Color::from_hex("#fff"), Some(Color::WHITE));
        assert_eq!(Color::from_hex("#1a73e8"), Some(Color::LINK_BLUE));
        assert_eq!(Color::from_hex("#00000080"), Some(Color::rgba(0, 0, 0, 128)));
        assert_eq!(Color::from_hex("invalid"), None);
    }

    #[test]
    fn display_list_culling_and_hit_testing() {
        let mut dl = DisplayList::new(Viewport::new(400, 800, 1.0), Color::WHITE);
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(0.0, 10.0, 100.0, 40.0),
            color: Color::BLACK,
        });
        dl.push(DisplayCommand::FillRect {
            rect: Rect::new(0.0, 2000.0, 100.0, 40.0),
            color: Color::BLACK,
        });
        dl.push(DisplayCommand::LinkHitbox {
            rect: Rect::new(10.0, 20.0, 120.0, 30.0),
            href: "https://example.com".into(),
            title: Some("Example".into()),
        });

        let visible: Vec<_> = dl.visible_commands(0.0, 0.0, 50.0).collect();
        assert_eq!(visible.len(), 1);
        assert_eq!(dl.hit_test_link(50.0, 35.0), Some("https://example.com"));
        assert_eq!(dl.hit_test_link(500.0, 35.0), None);
    }

    #[test]
    fn search_query_pagination_math() {
        let mut q = SearchQuery::new("kestrel browser");
        q.page = 3;
        q.per_page = 20;
        assert_eq!(q.offset(), 40);

        q.per_page = 500;
        assert_eq!(q.clamped_per_page(), 50);
    }

    #[test]
    fn page_metrics_totals() {
        let m = PageMetrics {
            fetch_ms: 10.0,
            parse_ms: 2.0,
            style_ms: 1.5,
            layout_ms: 3.0,
            paint_ms: 4.5,
            js_ms: 1.0,
            blocked_requests: 7,
            dom_nodes: 250,
            estimated_memory_bytes: 2 * 1024 * 1024,
        };
        assert!((m.total_ms() - 22.0).abs() < 1e-6);
        assert!((m.estimated_memory_mb() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn json_roundtrip_for_jni_and_search_contracts() {
        let nav = NavigationResult {
            final_url: "https://example.com".into(),
            title: "Example Domain".into(),
            status_code: 200,
            metrics: PageMetrics {
                fetch_ms: 12.5,
                parse_ms: 1.2,
                style_ms: 0.8,
                layout_ms: 1.5,
                paint_ms: 3.1,
                js_ms: 0.4,
                blocked_requests: 5,
                dom_nodes: 42,
                estimated_memory_bytes: 512 * 1024,
            },
            error: None,
        };
        let encoded = serde_json::to_string(&nav).expect("serialize NavigationResult");
        let decoded: NavigationResult =
            serde_json::from_str(&encoded).expect("deserialize NavigationResult");
        assert_eq!(decoded, nav);

        let resp = SearchResponse {
            query: "rust search engine".into(),
            corrected_query: None,
            total_hits: 1,
            elapsed_ms: 4.2,
            shard_count: 4,
            hits: vec![SearchHit {
                url: "https://kestrel.dev".into(),
                title: "Kestrel".into(),
                snippet: "Ultra-fast Rust browser and search engine".into(),
                score: 9.5,
                bm25_score: 7.2,
                pagerank: 0.85,
                domain: "kestrel.dev".into(),
                lang: "en".into(),
                fetched_at_unix: 1_760_000_000,
            }],
            suggestions: vec!["rust search engine tantivy".into()],
        };
        let resp_json = serde_json::to_string(&resp).expect("serialize SearchResponse");
        let resp_back: SearchResponse =
            serde_json::from_str(&resp_json).expect("deserialize SearchResponse");
        assert_eq!(resp_back, resp);
    }
}
