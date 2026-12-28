use std::sync::Arc;
use std::time::Instant;

use kestrel_engine::{
    ArenaDom, BrowserEngine, Color, ConsoleLevel, DisplayCommand, DisplayMode, EngineConfig,
    EnginePage, JsConfig, JsEngineKind, JsRuntime, SearchHit, SearchResponse, TapOutcome,
    TextMeasurer, Viewport, render_error_page_html, render_serp_html, render_start_page_html,
};

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn engine_and_page_are_send_sync() {
    assert_send_sync::<BrowserEngine>();
    assert_send_sync::<EnginePage>();
    assert_send_sync::<ArenaDom>();
}

#[test]
fn malformed_real_world_html5_parsing_and_extractors() {
    let html = r#"
        <!doctype html>
        <html>
        <head>
            <title>  Kestrel Real-World Test  </title>
            <meta name="viewport" content="width=device-width, initial-scale=1.0">
            <base href="https://news.kestrel.dev/articles/">
            <link rel="stylesheet" href="theme.css">
            <style>.hero { color: #123456; }</style>
            <script src="/app.js" defer></script>
        </head>
        <body>
            <!-- Unclosed & misnested tags like real messy web pages -->
            <div id="main" class="hero card">
                <p>First unclosed paragraph with <b>bold <i>and italic</b> still italic</i>
                <p>Second paragraph with <a href="post-1.html" title="Read Post">Read More</a>
                <table>
                    <tr><td>Cell A<td>Cell B</tr>
                    Fostered text inside table
                </table>
                <img src="banner.webp" alt="Hero Banner" width="320" height="160">
                <input type="search" placeholder="Search Kestrel...">
                <button id="go">Go</button>
            </div>
            <script>console.log("inline-ok");</script>
        </body>
    "#;

    let dom = ArenaDom::parse_html(html);
    assert_eq!(dom.extract_title(), "Kestrel Real-World Test");
    assert_eq!(
        dom.extract_viewport_meta().as_deref(),
        Some("width=device-width, initial-scale=1.0")
    );
    assert_eq!(
        dom.extract_base_href().as_deref(),
        Some("https://news.kestrel.dev/articles/")
    );
    assert_eq!(
        dom.effective_base_url("https://news.kestrel.dev/index.html"),
        "https://news.kestrel.dev/articles/"
    );

    let sheets = dom.extract_stylesheets();
    assert_eq!(sheets.inline_blocks.len(), 1);
    assert!(sheets.inline_blocks[0].contains(".hero"));
    assert_eq!(sheets.external_links, vec!["theme.css"]);

    let scripts = dom.extract_scripts();
    assert_eq!(scripts.len(), 2);

    let images = dom.extract_images();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].src, "banner.webp");
    assert_eq!(images[0].alt, "Hero Banner");
    assert_eq!(images[0].width, Some(320));
    assert_eq!(images[0].height, Some(160));

    // DOM queries
    let main = dom.get_element_by_id("main").expect("#main exists");
    assert_eq!(dom.query_selector("div.card#main"), Some(main));
    assert!(dom.query_selector("input[type=\"search\"]").is_some());
    assert_eq!(dom.query_selector_all("p").len(), 2);
    assert_eq!(dom.query_selector_all("td").len(), 2);
    assert!(dom.text_content(main).contains("Fostered text inside table"));

    // Verify relative URL resolution with <base href> via BrowserEngine
    let engine = BrowserEngine::new();
    let page = engine.load_html(
        "https://news.kestrel.dev/index.html",
        html,
        &[],
        &[],
        Viewport::new(390, 844, 2.0),
    );
    assert_eq!(
        page.stylesheet_urls(),
        vec!["https://news.kestrel.dev/articles/theme.css"]
    );
    assert_eq!(
        page.image_urls(),
        vec!["https://news.kestrel.dev/articles/banner.webp"]
    );
    assert!(page.display_list.commands.iter().any(|cmd| matches!(
        cmd,
        DisplayCommand::LinkHitbox { href, .. } if href == "https://news.kestrel.dev/articles/post-1.html"
    )));
}

#[test]
fn css_specificity_media_queries_variables_and_flexbox_grid_layout() {
    let html = r#"<!DOCTYPE html>
    <html>
    <head>
        <title>Layout Test</title>
        <style>
            :root {
                --primary: #112233;
                --accent: #cc3344;
                --gap: 10px;
            }
            @media (prefers-color-scheme: dark) {
                :root {
                    --primary: #eeeeee;
                }
            }
            body { margin: 0; padding: 0; color: var(--primary); }
            p { color: #999999; font-size: 14px; }
            .lead { color: #00aa00; }
            #spec { color: var(--accent, #0000ff); font-size: 20px; }
            .override-important { color: #ff00ff !important; }

            .responsive-box { width: 300px; height: 40px; }
            @media (max-width: 480px) {
                .responsive-box { width: 200px; }
            }
            @media (min-width: 600px) {
                .responsive-box { width: 500px; }
            }

            .flex-row {
                display: flex;
                flex-direction: row;
                gap: var(--gap);
                width: 310px;
            }
            .flex-item {
                flex: 1;
                height: 50px;
            }

            .grid-2x2 {
                display: grid;
                grid-template-columns: repeat(2, 1fr);
                gap: 12px;
                width: 312px;
            }
            .grid-cell {
                height: 60px;
            }
        </style>
    </head>
    <body>
        <p id="spec" class="lead">Specificity Winner</p>
        <p id="imp" class="override-important" style="color: #000000;">Important Winner</p>
        <div id="resp" class="responsive-box">Responsive</div>
        <div class="flex-row">
            <div id="f1" class="flex-item">Left</div>
            <div id="f2" class="flex-item">Right</div>
        </div>
        <div class="grid-2x2">
            <div id="g1" class="grid-cell">G1</div>
            <div id="g2" class="grid-cell">G2</div>
            <div id="g3" class="grid-cell">G3</div>
            <div id="g4" class="grid-cell">G4</div>
        </div>
    </body>
    </html>"#;

    let engine = BrowserEngine::new();
    let mobile_vp = Viewport::new(390, 844, 2.0);
    let mut page = engine.load_html("https://layout.test/", html, &[], &[], mobile_vp);

    // 1. Specificity + CSS var(--accent)
    let spec_id = page.dom().get_element_by_id("spec").unwrap();
    let spec_style = page.style_tree().get(spec_id);
    assert_eq!(spec_style.color, Color::rgb(0xcc, 0x33, 0x44));
    assert!((spec_style.font_size - 20.0).abs() < 0.01);

    // 2. !important author overrides non-important inline style
    let imp_id = page.dom().get_element_by_id("imp").unwrap();
    assert_eq!(
        page.style_tree().get(imp_id).color,
        Color::rgb(0xff, 0x00, 0xff)
    );

    // 3. @media (max-width: 480px) active on 390px mobile viewport
    let resp_id = page.dom().get_element_by_id("resp").unwrap();
    let resp_rect = page.layout_result().rect_of(resp_id).unwrap();
    assert!((resp_rect.width - 200.0).abs() < 1.0, "got {:?}", resp_rect);

    // 4. Flexbox coordinates: width 310, gap 10 -> two items of width 150 at x=0 and x=160!
    let f1 = page.dom().get_element_by_id("f1").unwrap();
    let f2 = page.dom().get_element_by_id("f2").unwrap();
    let r1 = page.layout_result().rect_of(f1).unwrap();
    let r2 = page.layout_result().rect_of(f2).unwrap();
    assert!((r1.width - 150.0).abs() < 1.5, "f1={:?}", r1);
    assert!((r2.width - 150.0).abs() < 1.5, "f2={:?}", r2);
    assert!((r2.x - (r1.x + r1.width + 10.0)).abs() < 1.5, "r1={:?} r2={:?}", r1, r2);
    assert!((r1.y - r2.y).abs() < 1.0);

    // 5. CSS Grid 2x2 coordinates: width 312, gap 12 -> 150px cols, 60px rows + 12px row gap!
    let g1 = page.layout_result().rect_of(page.dom().get_element_by_id("g1").unwrap()).unwrap();
    let g2 = page.layout_result().rect_of(page.dom().get_element_by_id("g2").unwrap()).unwrap();
    let g3 = page.layout_result().rect_of(page.dom().get_element_by_id("g3").unwrap()).unwrap();
    let g4 = page.layout_result().rect_of(page.dom().get_element_by_id("g4").unwrap()).unwrap();
    assert!((g1.width - 150.0).abs() < 1.5, "g1={:?}", g1);
    assert!((g2.x - (g1.x + 162.0)).abs() < 1.5, "g1={:?} g2={:?}", g1, g2);
    assert!((g3.y - (g1.y + 72.0)).abs() < 1.5, "g1={:?} g3={:?}", g1, g3);
    assert!((g4.x - g2.x).abs() < 1.5);
    assert!((g4.y - g3.y).abs() < 1.5);

    // 6. Resize to desktop 800px -> @media (min-width: 600px) triggers width: 500px!
    page.resize(Viewport::new(800, 900, 1.0));
    let resp_wide = page.layout_result().rect_of(resp_id).unwrap();
    assert!((resp_wide.width - 500.0).abs() < 1.0, "got {:?}", resp_wide);

    // 7. Toggle dark mode -> @media (prefers-color-scheme: dark) updates --primary!
    let body = page.dom().body_element().unwrap();
    assert_eq!(page.style_tree().get(body).color, Color::rgb(0x11, 0x22, 0x33));
    page.set_dark_mode(true);
    assert_eq!(page.style_tree().get(body).color, Color::rgb(0xee, 0xee, 0xee));
}

#[test]
fn boa_js_dom_manipulation_click_relayout_and_infinite_loop_guard() {
    let html = r##"<!DOCTYPE html>
    <html>
    <head>
        <title>Initial Title</title>
        <style>
            body { margin: 0; padding: 10px; }
            #btn { display: block; width: 200px; height: 48px; background-color: #2563eb; color: #fff; }
            #counter { display: block; font-size: 16px; }
        </style>
    </head>
    <body>
        <h1 id="heading">Before JS</h1>
        <div id="container"></div>
        <div id="html-slot"></div>
        <button id="btn">Tap Me</button>
        <p id="counter">Clicks: 0</p>
        <script>
            console.log("boot", window.innerWidth, window.innerHeight);
            console.warn("ua", navigator.userAgent);
            document.title = "Updated By Boa";

            const heading = document.getElementById("heading");
            heading.textContent = "Hello from Boa JS!";
            heading.setAttribute("data-engine", "kestrel");
            heading.style.backgroundColor = "#10b981";

            const container = document.querySelector("#container");
            const badge = document.createElement("span");
            badge.id = "dynamic-badge";
            badge.textContent = "Created Node";
            container.appendChild(badge);

            const slot = document.getElementById("html-slot");
            slot.innerHTML = "<p class=\"parsed-frag\">Fragment <strong>OK</strong></p>";

            localStorage.setItem("theme", "kestrel-dark");
            const saved = localStorage.getItem("theme");
            console.log("storage:", saved);

            let clicks = 0;
            const btn = document.getElementById("btn");
            btn.addEventListener("click", function() {
                clicks += 1;
                document.getElementById("counter").textContent = "Clicks: " + clicks;
                if (clicks === 2) {
                    const extra = document.createElement("div");
                    extra.style.height = "120px";
                    extra.textContent = "Expanded Content";
                    document.body.appendChild(extra);
                }
            });
        </script>
    </body>
    </html>"##;

    let engine = BrowserEngine::new();
    let mut page = engine.load_html(
        "https://app.kestrel.dev/demo",
        html,
        &[],
        &[],
        Viewport::new(390, 844, 2.0),
    );

    assert!(page.js_errors.is_empty(), "JS errors: {:?}", page.js_errors);
    assert_eq!(page.title, "Updated By Boa");
    assert_eq!(
        page.local_storage.get("theme").map(String::as_str),
        Some("kestrel-dark")
    );
    assert!(page
        .console_logs
        .iter()
        .any(|m| m.level == ConsoleLevel::Log && m.text.contains("boot 390 844")));
    assert!(page
        .console_logs
        .iter()
        .any(|m| m.level == ConsoleLevel::Warn && m.text.contains("Chrome/131.0.0.0")));

    // Verify DOM mutations from script
    let heading_id = page.dom().get_element_by_id("heading").unwrap();
    assert_eq!(page.dom().text_content(heading_id), "Hello from Boa JS!");
    assert_eq!(
        page.dom().get_attribute(heading_id, "data-engine"),
        Some("kestrel")
    );
    assert_eq!(
        page.style_tree().get(heading_id).background_color,
        Color::rgb(0x10, 0xb9, 0x81)
    );

    let badge_id = page.dom().get_element_by_id("dynamic-badge").unwrap();
    assert_eq!(page.dom().text_content(badge_id), "Created Node");

    // Verify `innerHTML` re-parsed real HTML elements into ArenaDom!
    let frag_p = page.dom().query_selector("#html-slot p.parsed-frag strong");
    assert!(frag_p.is_some(), "innerHTML should re-parse <strong> into ArenaDom");
    assert_eq!(page.dom().text_content(frag_p.unwrap()), "OK");

    // Tap the button -> stateful closure increments clicks & triggers incremental re-layout!
    let btn_id = page.dom().get_element_by_id("btn").unwrap();
    let btn_rect = page.layout_result().rect_of(btn_id).unwrap();
    let tap_x = btn_rect.x + btn_rect.width * 0.5;
    let tap_y = btn_rect.y + btn_rect.height * 0.5;

    let height_before = page.content_height;
    let outcome1 = page.handle_tap(tap_x, tap_y, 0.0);
    assert_eq!(
        outcome1,
        TapOutcome::JsHandled {
            node_id: btn_id,
            relayout: true,
        }
    );
    let counter_id = page.dom().get_element_by_id("counter").unwrap();
    assert_eq!(page.dom().text_content(counter_id), "Clicks: 1");

    // Second tap appends a 120px tall element -> content_height must grow by ~120px!
    let outcome2 = page.handle_tap(tap_x, tap_y, 0.0);
    assert!(matches!(outcome2, TapOutcome::JsHandled { relayout: true, .. }));
    assert_eq!(page.dom().text_content(counter_id), "Clicks: 2");
    assert!(
        page.content_height >= height_before + 100.0,
        "expected content_height to grow after JS appendChild: before={height_before}, after={}",
        page.content_height
    );

    // Infinite loop protection test (must abort swiftly instead of hanging!)
    let strict_cfg = EngineConfig {
        js: JsConfig {
            loop_iteration_limit: 2_000,
            recursion_limit: 64,
            ..JsConfig::default()
        },
        ..EngineConfig::default()
    };
    let guarded_engine = BrowserEngine::with_config(strict_cfg);
    let hostile_html = r#"<!DOCTYPE html><html><body><p id="ok">Safe</p><script>while (true) {}</script></body></html>"#;
    let start = Instant::now();
    let hostile_page = guarded_engine.load_html(
        "https://hostile.example/",
        hostile_html,
        &[],
        &[],
        Viewport::default(),
    );
    assert!(
        start.elapsed().as_secs_f64() < 2.0,
        "infinite loop guard took too long: {:?}",
        start.elapsed()
    );
    assert!(
        !hostile_page.js_errors.is_empty(),
        "expected Boa RuntimeLimit error on infinite loop"
    );
    // Page DOM still renders cleanly despite the aborted hostile script!
    assert_eq!(
        hostile_page
            .dom()
            .text_content(hostile_page.dom().get_element_by_id("ok").unwrap()),
        "Safe"
    );

    // Direct JsRuntime recursion guard test
    let mut rt = JsRuntime::new(
        "https://direct.test/",
        Viewport::default(),
        JsConfig {
            loop_iteration_limit: 1_000,
            recursion_limit: 32,
            ..JsConfig::default()
        },
    );
    let mut dom = ArenaDom::parse_html("<html><body></body></html>");
    let rec_res = rt.eval(&mut dom, "function f(){ return f(); } f();");
    assert!(rec_res.is_err(), "expected recursion limit error");
}

#[test]
fn compact_arena_dom_memory_efficiency_10k_nodes() {
    let per_node = ArenaDom::per_node_struct_bytes();
    assert!(
        per_node <= 96,
        "DomNode struct size should stay <= 96 bytes for 4x RAM goal, got {} bytes",
        per_node
    );

    // Construct an HTML page with 5,000 <li> items (~10,000+ DOM nodes: <li> + text node each).
    let mut html = String::with_capacity(256 * 1024);
    html.push_str("<!DOCTYPE html><html><body><ul>");
    for i in 0..5_000 {
        html.push_str(&format!("<li class=\"row\">Item #{i}</li>"));
    }
    html.push_str("</ul></body></html>");

    let start = Instant::now();
    let dom = ArenaDom::parse_html(&html);
    let parse_ms = start.elapsed().as_secs_f64() * 1000.0;

    let count = dom.node_count();
    let mem_bytes = dom.estimated_memory_bytes();
    let mem_mb = mem_bytes as f64 / (1024.0 * 1024.0);
    let avg_bytes_per_node = mem_bytes as f64 / count as f64;

    assert!(count >= 10_000, "expected >= 10,000 DOM nodes, got {count}");
    assert!(
        mem_mb < 4.0,
        "10,000+ DOM nodes should fit well under 4 MiB, got {mem_mb:.2} MiB ({avg_bytes_per_node:.1} B/node)"
    );
    assert!(
        parse_ms < 1000.0,
        "parsing 10,000 DOM nodes took unexpectedly long: {parse_ms:.1} ms"
    );
}

#[test]
fn kestrel_start_page_and_serp_layout_with_hit_testing() {
    // 1. Start Page light & dark templates
    let engine = BrowserEngine::new();
    let vp = Viewport::new(390, 844, 2.0);
    let start_page = engine.load_start_page(vp);
    assert!(start_page.title.contains("Kestrel"));
    assert!(start_page.content_height > 200.0);
    assert!(!start_page.hitboxes().is_empty());
    assert!(render_start_page_html(true).contains("#0b1120"));
    assert!(render_error_page_html("https://bad.test", "DNS failure").contains("DNS failure"));

    // 2. Kestrel SERP with realistic results + XSS safety check
    let response = SearchResponse {
        query: "rust browser <script>alert(1)</script>".into(),
        corrected_query: Some("rust browser engine".into()),
        total_hits: 42,
        elapsed_ms: 6.4,
        shard_count: 4,
        hits: vec![
            SearchHit {
                url: "https://kestrel.dev/engine".into(),
                title: "Kestrel Pure-Rust Browser Engine".into(),
                snippet: "Arena DOM, Taffy Flexbox/Grid, and Boa JS with 4x lower memory.".into(),
                score: 12.8,
                bm25_score: 9.4,
                pagerank: 0.91,
                domain: "kestrel.dev".into(),
                lang: "en".into(),
                fetched_at_unix: 1_760_000_000,
            },
            SearchHit {
                url: "https://www.rust-lang.org/learn".into(),
                title: "Learn Rust Programming".into(),
                snippet: "Safe, fast systems programming without garbage collection.".into(),
                score: 10.2,
                bm25_score: 8.1,
                pagerank: 0.98,
                domain: "rust-lang.org".into(),
                lang: "en".into(),
                fetched_at_unix: 1_760_000_000,
            },
        ],
        suggestions: vec!["rust taffy layout".into(), "html5ever arena dom".into()],
    };

    let serp_html = render_serp_html(&response);
    // XSS payload must be escaped (zero raw <script> tags in SERP HTML!)
    assert!(!serp_html.contains("<script>alert(1)</script>"));
    assert!(serp_html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let mut serp_page = engine.load_serp(&response, vp);
    assert!(serp_page.js_errors.is_empty());
    assert!(serp_page.content_height > 250.0);

    // Find the first result's link hitbox and simulate a user tap!
    let first_link = serp_page
        .hitboxes()
        .iter()
        .find(|hb| hb.href.as_deref() == Some("https://kestrel.dev/engine"))
        .expect("SERP should emit LinkHitbox for first search result")
        .clone();

    let cx = first_link.rect.x + first_link.rect.width * 0.5;
    let cy = first_link.rect.y + first_link.rect.height * 0.5;

    // Verify DisplayList::hit_test_link agrees with EnginePage::handle_tap!
    assert_eq!(
        serp_page.display_list.hit_test_link(cx, cy),
        Some("https://kestrel.dev/engine")
    );

    // Simulate scrolled tap (viewport y = cy - 50.0, scroll_y = 50.0 -> content_y = cy)
    let tap = serp_page.handle_tap(cx, cy - 50.0, 50.0);
    assert_eq!(
        tap,
        TapOutcome::Navigate {
            href: "https://kestrel.dev/engine".into(),
            js_handled: false,
            relayout: false,
        }
    );
}

#[test]
fn injectable_custom_text_measurer_controls_layout_height() {
    struct WideMeasurer;
    impl TextMeasurer for WideMeasurer {
        fn measure_width(&self, text: &str, font_size: f32, _weight: u16, _mono: bool) -> f32 {
            // Deliberately huge advance width to verify custom measurer affects wrapping/height.
            text.chars().count() as f32 * font_size * 1.8
        }
    }

    let html = r#"<!DOCTYPE html><html><body style="margin:0"><p id="p">One two three four five six seven eight</p></body></html>"#;
    let vp = Viewport::new(200, 600, 1.0);

    let default_page = BrowserEngine::new().load_html("https://m.test/", html, &[], &[], vp);
    let wide_page = BrowserEngine::with_text_measurer(EngineConfig::default(), Arc::new(WideMeasurer))
        .load_html("https://m.test/", html, &[], &[], vp);

    let p_def = default_page.dom().get_element_by_id("p").unwrap();
    let p_wide = wide_page.dom().get_element_by_id("p").unwrap();
    let h_def = default_page.layout_result().rect_of(p_def).unwrap().height;
    let h_wide = wide_page.layout_result().rect_of(p_wide).unwrap().height;

    assert!(
        h_wide > h_def,
        "custom wide text measurer should wrap into more lines (h_def={h_def}, h_wide={h_wide})"
    );
    assert_eq!(
        default_page.style_tree().get(p_def).display,
        DisplayMode::Block
    );
}

#[test]
fn css_combinators_clipping_border_radius_positioning_and_text_align() {
    let html = r#"<!DOCTYPE html>
    <html>
    <head>
        <style>
            body { margin: 0; padding: 0; }
            .card {
                position: relative;
                width: 300px;
                height: 120px;
                background-color: #ffffff;
                border: 2px solid #cbd5e1;
                border-radius: 12px;
                overflow: hidden;
            }
            .card > .badge {
                position: absolute;
                top: 10px;
                left: 20px;
                width: 80px;
                height: 24px;
                background-color: #2563eb;
            }
            .card .centered {
                text-align: center;
                width: 300px;
            }
            .hidden-box { display: none; }
            .ghost { visibility: hidden; background-color: #ff0000; }
            .ghost .visible-child { visibility: visible; color: #00aa00; }
            .card:hover { background-color: #ff0000; }
            ul > li:first-child { color: #aa0000; }
            ul > li:last-child { color: #0000aa; }
            h2 + p { font-weight: 700; }
        </style>
    </head>
    <body>
        <div id="card" class="card">
            <div id="badge" class="badge">NEW</div>
            <p id="centered" class="centered">CenterMe</p>
        </div>
        <div id="gone" class="hidden-box">Should not layout</div>
        <div id="ghost" class="ghost">
            <span id="vis" class="visible-child">Still Visible</span>
        </div>
        <ul>
            <li id="li1">One</li>
            <li id="li2">Two</li>
            <li id="li3">Three</li>
        </ul>
        <h2>Header</h2>
        <p id="adj">Adjacent</p>
    </body>
    </html>"#;

    let external_css = "#card { opacity: 0.9; }";
    let page = BrowserEngine::new().load_html(
        "https://css.test/",
        html,
        &[external_css],
        &[],
        Viewport::new(390, 844, 2.0),
    );

    // :hover must NOT apply at rest
    let card_id = page.dom().get_element_by_id("card").unwrap();
    assert_eq!(page.style_tree().get(card_id).background_color, Color::WHITE);
    assert!((page.style_tree().get(card_id).opacity - 0.9).abs() < 0.01);

    // position: absolute inside position: relative card (padding-box = border-box + 2px border)
    let card_rect = page.layout_result().rect_of(card_id).unwrap();
    let badge_id = page.dom().get_element_by_id("badge").unwrap();
    let badge_rect = page.layout_result().rect_of(badge_id).unwrap();
    assert!((badge_rect.x - (card_rect.x + 2.0 + 20.0)).abs() < 1.5, "badge={:?}", badge_rect);
    assert!((badge_rect.y - (card_rect.y + 2.0 + 10.0)).abs() < 1.5, "badge={:?}", badge_rect);

    // display: none excluded from layout
    let gone_id = page.dom().get_element_by_id("gone").unwrap();
    assert!(page.layout_result().rect_of(gone_id).is_none());

    // :first-child / :last-child / adjacent sibling `+`
    assert_eq!(
        page.style_tree().get(page.dom().get_element_by_id("li1").unwrap()).color,
        Color::rgb(0xaa, 0, 0)
    );
    assert_eq!(
        page.style_tree().get(page.dom().get_element_by_id("li3").unwrap()).color,
        Color::rgb(0, 0, 0xaa)
    );
    assert_eq!(
        page.style_tree().get(page.dom().get_element_by_id("adj").unwrap()).font_weight,
        700
    );

    // Balanced PushClip / PopClip and BorderRadius emitted
    let push_clips = page
        .display_list
        .commands
        .iter()
        .filter(|c| matches!(c, DisplayCommand::PushClip { .. }))
        .count();
    let pop_clips = page
        .display_list
        .commands
        .iter()
        .filter(|c| matches!(c, DisplayCommand::PopClip))
        .count();
    assert_eq!(push_clips, 1);
    assert_eq!(pop_clips, 1);
    assert!(page
        .display_list
        .commands
        .iter()
        .any(|c| matches!(c, DisplayCommand::BorderRadius { radii, .. } if radii[0] == 12.0)));

    // Centered text should have x > 50 inside the 300px wide card!
    let center_cmd = page.display_list.commands.iter().find_map(|c| match c {
        DisplayCommand::DrawText { rect, text, .. } if text == "CenterMe" => Some(*rect),
        _ => None,
    });
    let center_rect = center_cmd.expect("DrawText for CenterMe");
    assert!(
        center_rect.x > 80.0 && center_rect.x < 160.0,
        "expected centered text around x~115, got {:?}",
        center_rect
    );

    // visibility: hidden parent does not paint its red bg, while visible child paints green text
    assert!(!page.display_list.commands.iter().any(|c| matches!(
        c,
        DisplayCommand::FillRect { color, .. } if *color == Color::rgb(255, 0, 0)
    )));
    assert!(page.display_list.commands.iter().any(|c| matches!(
        c,
        DisplayCommand::DrawText { text, color, .. }
            if text == "Still Visible" && *color == Color::rgb(0, 0xaa, 0)
    )));
}

#[test]
fn js_prevent_default_inline_onclick_bubbling_classlist_and_external_scripts() {
    let html = r##"<!DOCTYPE html>
    <html>
    <head>
        <style>
            body { margin: 0; }
            .active { color: #16a34a; }
            #link, #inline-btn, #parent-box, #child-btn { display: block; width: 200px; height: 40px; }
        </style>
        <script src="/ext.js"></script>
    </head>
    <body>
        <a id="link" href="https://blocked.example/">Guarded Link</a>
        <button id="inline-btn" onclick="this.textContent='Inline Fired'; this.classList.add('active');">Inline</button>
        <div id="parent-box">
            <button id="child-btn">Child</button>
        </div>
        <p id="log"></p>
        <script>
            document.getElementById("link").addEventListener("click", function(e) {
                e.preventDefault();
                document.getElementById("log").textContent = "prevented:" + window.__extLoaded;
            });
            document.getElementById("parent-box").addEventListener("click", function() {
                document.getElementById("log").textContent += "|parent";
            });
            document.getElementById("child-btn").addEventListener("click", function(e) {
                document.getElementById("log").textContent = "child";
                e.stopPropagation();
            });
            localStorage.setItem("k", "v");
            localStorage.removeItem("k");
        </script>
    </body>
    </html>"##;

    let mut page = BrowserEngine::new().load_html(
        "https://events.test/",
        html,
        &[],
        &["window.__extLoaded = 'yes';"],
        Viewport::new(390, 844, 2.0),
    );
    assert!(page.js_errors.is_empty(), "js errors: {:?}", page.js_errors);
    assert!(page.local_storage.is_empty());

    // 1. Clicking guarded link runs preventDefault() -> TapOutcome::JsHandled (NOT Navigate!)
    let link_id = page.dom().get_element_by_id("link").unwrap();
    let link_rect = page.layout_result().rect_of(link_id).unwrap();
    let link_tap = page.handle_tap(
        link_rect.x + link_rect.width * 0.5,
        link_rect.y + link_rect.height * 0.5,
        0.0,
    );
    assert_eq!(
        link_tap,
        TapOutcome::JsHandled {
            node_id: link_id,
            relayout: true,
        }
    );
    let log_id = page.dom().get_element_by_id("log").unwrap();
    assert_eq!(page.dom().text_content(log_id), "prevented:yes");

    // 2. Clicking inline onclick button mutates text + classList.add('active') -> style turns green!
    let ibtn_id = page.dom().get_element_by_id("inline-btn").unwrap();
    let ibtn_rect = page.layout_result().rect_of(ibtn_id).unwrap();
    let ibtn_tap = page.handle_tap(
        ibtn_rect.x + ibtn_rect.width * 0.5,
        ibtn_rect.y + ibtn_rect.height * 0.5,
        0.0,
    );
    assert_eq!(
        ibtn_tap,
        TapOutcome::JsHandled {
            node_id: ibtn_id,
            relayout: true,
        }
    );
    assert_eq!(page.dom().text_content(ibtn_id), "Inline Fired");
    assert_eq!(
        page.style_tree().get(ibtn_id).color,
        Color::rgb(0x16, 0xa3, 0x4a)
    );

    // 3. Clicking child button calls stopPropagation() -> parent listener does NOT fire!
    let cbtn_id = page.dom().get_element_by_id("child-btn").unwrap();
    let cbtn_rect = page.layout_result().rect_of(cbtn_id).unwrap();
    let _ = page.handle_tap(
        cbtn_rect.x + cbtn_rect.width * 0.5,
        cbtn_rect.y + cbtn_rect.height * 0.5,
        0.0,
    );
    assert_eq!(page.dom().text_content(log_id), "child");

    // 4. Ad-hoc eval_js updates DOM and triggers incremental relayout
    let eval_out = page
        .eval_js("document.getElementById('log').textContent = 'eval-ok'; 21 * 2")
        .expect("eval_js succeeds");
    assert_eq!(eval_out, "42");
    assert_eq!(page.dom().text_content(log_id), "eval-ok");
}

#[test]
fn report_arena_dom_metrics() {
    let per_node = ArenaDom::per_node_struct_bytes();
    let mut html = String::with_capacity(256 * 1024);
    html.push_str("<!DOCTYPE html><html><body><ul>");
    for i in 0..5_000 {
        html.push_str(&format!("<li class=\"row\">Item #{i}</li>"));
    }
    html.push_str("</ul></body></html>");
    let dom = ArenaDom::parse_html(&html);
    let count = dom.node_count();
    let bytes = dom.estimated_memory_bytes();
    println!(
        "ARENA_METRICS: struct_bytes={} nodes={} total_bytes={} total_mib={:.2} avg_bytes_per_node={:.1}",
        per_node,
        count,
        bytes,
        bytes as f64 / (1024.0 * 1024.0),
        bytes as f64 / count as f64
    );
    assert!(per_node <= 96);
    assert!(count >= 10_000);
}

#[test]
fn serp_snippet_strips_bold_highlights_and_blocks_xss() {
    use kestrel_engine::sanitize_serp_snippet;

    // 1. Pre-escaped SnippetGenerator output with <b>...</b> + &lt;script&gt; + &amp;
    let from_search_core =
        "KESTREL • <b>İSTANBUL</b> rehberi: <b>İstanbul</b> &amp; Boğaziçi &lt;script&gt;x&lt;/script&gt;";
    let sanitized = sanitize_serp_snippet(from_search_core);
    assert_eq!(
        sanitized,
        "KESTREL • İSTANBUL rehberi: İstanbul &amp; Boğaziçi &lt;script&gt;x&lt;/script&gt;"
    );
    assert!(!sanitized.contains("<b>"));
    assert!(!sanitized.contains("</b>"));
    assert!(!sanitized.contains("&amp;lt;"));
    assert!(!sanitized.contains("&amp;amp;"));

    // 2. Raw untrusted XSS + attribute injection + split-tag smuggling
    let hostile = "<b>İstanbul</b> <script>alert(1)</script> <b onclick=\"evil()\">x</b> <<b>script>y</script>";
    let safe = sanitize_serp_snippet(hostile);
    assert!(!safe.contains("<script>"));
    assert!(!safe.contains("<b "));
    assert!(safe.starts_with("İstanbul &lt;script&gt;alert(1)&lt;/script&gt;"));

    // 3. End-to-end SERP render + DisplayList text verification: zero literal `<b>` or `</b>` painted!
    let response = SearchResponse {
        query: "istanbul".into(),
        corrected_query: None,
        total_hits: 1,
        elapsed_ms: 1.5,
        shard_count: 4,
        hits: vec![SearchHit {
            url: "https://example.tr/istanbul".into(),
            title: "İstanbul Teknoloji Rehberi".into(),
            snippet: "KESTREL • <b>İSTANBUL</b> ve <b>İstanbul</b> <script>alert(1)</script> &amp; Rust".into(),
            score: 19.0,
            bm25_score: 8.5,
            pagerank: 0.51,
            domain: "example.tr".into(),
            lang: "tr".into(),
            fetched_at_unix: 1_760_000_000,
        }],
        suggestions: vec![],
    };

    let html = render_serp_html(&response);
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(!html.contains("&lt;b&gt;"));
    assert!(!html.contains("&lt;/b&gt;"));
    assert!(!html.contains("&amp;amp;"));

    let page = BrowserEngine::new().load_serp(&response, Viewport::new(390, 844, 2.0));
    let painted_texts: Vec<&str> = page
        .display_list
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            DisplayCommand::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let combined = painted_texts.join(" ");
    assert!(
        combined.contains("İSTANBUL") && combined.contains("İstanbul"),
        "expected highlighted terms rendered as clean text, got: {combined}"
    );
    assert!(
        !combined.contains("<b>") && !combined.contains("</b>"),
        "SERP display list must never render literal <b>/</b> tags, got: {combined}"
    );
    assert!(
        !combined.contains("&amp;") && !combined.contains("&lt;"),
        "SERP display list must not render double-escaped entities, got: {combined}"
    );
    assert!(
        page.js_errors.is_empty() && page.console_logs.is_empty(),
        "escaped <script> must never execute"
    );
}

#[test]
fn arena_dom_shrink_to_fit_eliminates_spare_capacity() {
    // 1. Automatically called after parse_html on a multi-hundred node page.
    let mut html = String::from("<!DOCTYPE html><html><body><div>");
    for i in 0..180 {
        html.push_str(&format!("<p id=\"p{i}\" class=\"item\">Paragraph {i}</p>"));
    }
    html.push_str("</div></body></html>");

    let parsed = ArenaDom::parse_html(&html);
    assert_eq!(
        parsed.spare_node_capacity(),
        0,
        "parse_html must auto-shrink ArenaDom node arena (len={}, cap={})",
        parsed.node_count(),
        parsed.nodes_capacity()
    );

    // 2. Manual DOM construction starts with over-allocated capacity (64 slots + growth).
    let mut manual = ArenaDom::new();
    let root = manual.document();
    for i in 0..10 {
        let el = manual.create_element("div");
        manual.set_attribute(el, "data-idx", &format!("{i}"));
        let txt = manual.create_text(format!("Node {i}"));
        manual.append_child(el, txt);
        manual.append_child(root, el);
    }
    assert!(
        manual.spare_node_capacity() > 0,
        "manual ArenaDom should have spare capacity before shrink_to_fit"
    );
    let mem_before = manual.estimated_memory_bytes();
    manual.shrink_to_fit();
    let mem_after = manual.estimated_memory_bytes();

    assert_eq!(manual.spare_node_capacity(), 0);
    assert_eq!(manual.nodes_capacity(), manual.node_count());
    assert!(
        mem_after < mem_before,
        "shrink_to_fit must reduce estimated bytes (before={mem_before}, after={mem_after})"
    );
}

#[test]
fn engine_page_hibernate_js_and_trim_memory_preserve_display_list_and_reclaim_ram() {
    let html = r##"<!DOCTYPE html>
    <html>
    <head>
        <title>Hibernate Test</title>
        <style>
            body { margin: 0; padding: 12px; }
            .card { display: block; padding: 10px; background: #f8fafc; border-radius: 8px; }
        </style>
    </head>
    <body>
        <div class="card">
            <h1 id="title">Before</h1>
            <a href="https://kestrel.dev/docs">Read Docs</a>
            <p id="status">Loading...</p>
        </div>
        <script>
            document.getElementById("title").textContent = "Hydrated By Boa";
            document.getElementById("status").textContent = "Ready";
            console.log("hydrated");
        </script>
    </body>
    </html>"##;

    let engine = BrowserEngine::new();
    assert!(engine.estimated_memory_bytes() > 0);
    assert!(
        engine.estimated_memory_bytes() < 256 * 1024,
        "BrowserEngine baseline should stay lean, got {} bytes",
        engine.estimated_memory_bytes()
    );

    let vp = Viewport::new(390, 844, 2.0);
    let mut page = engine.load_html("https://hibernate.test/", html, &[], &[], vp);

    assert!(page.has_active_js(), "scripted page should have active Boa handle");
    assert!(page.js_errors.is_empty());

    let display_list_before = page.display_list.clone();
    let hitboxes_before = page.hitboxes().to_vec();
    let mem_active = page.estimated_memory_bytes();
    let dom_style_layout_floor = page.dom().estimated_memory_bytes()
        + page.style_tree().estimated_memory_bytes()
        + page.layout_result().estimated_memory_bytes();
    assert!(
        mem_active > dom_style_layout_floor,
        "EnginePage::estimated_memory_bytes must include DOM + style + layout + display list + JS"
    );

    // Hibernate JS -> drops Boa handle while keeping DisplayList, DOM, and hitboxes 100% intact!
    page.hibernate_js();
    assert!(!page.has_active_js(), "hibernate_js must drop JsPageHandle");
    assert_eq!(page.display_list, display_list_before);
    assert_eq!(page.hitboxes(), hitboxes_before.as_slice());
    assert_eq!(
        page.dom()
            .text_content(page.dom().get_element_by_id("title").unwrap()),
        "Hydrated By Boa"
    );

    let mem_hibernated = page.estimated_memory_bytes();
    assert!(
        mem_hibernated < mem_active,
        "hibernating JS must reduce estimated memory (active={mem_active}, hibernated={mem_hibernated})"
    );
    assert_eq!(page.metrics.estimated_memory_bytes as usize, mem_hibernated);

    // trim_memory shrinks DOM, style, layout, and display-list vectors without losing layout/paint.
    page.trim_memory();
    assert!(!page.has_active_js());
    assert_eq!(page.dom().spare_node_capacity(), 0);
    assert_eq!(
        page.display_list.commands.capacity(),
        page.display_list.commands.len()
    );
    assert_eq!(page.display_list, display_list_before);
    let mem_trimmed = page.estimated_memory_bytes();
    assert!(mem_trimmed <= mem_hibernated);
    assert!(
        mem_trimmed >= page.dom().estimated_memory_bytes()
            + page.style_tree().estimated_memory_bytes()
            + page.layout_result().estimated_memory_bytes(),
        "estimated_memory_bytes must include DOM + style + layout + display list"
    );

    // Re-evaluating JS on a hibernated page transparently respawns JS and works cleanly!
    let val = page.eval_js("10 + 32").expect("eval_js after hibernate");
    assert_eq!(val, "42");
    assert!(page.has_active_js());
    page.hibernate_js();
    assert!(!page.has_active_js());
}

#[test]
fn lockstep_differential_kestrel_js_vs_boa_full_dom_parity() {
    let html = r##"<!DOCTYPE html>
    <html>
    <head>
        <title>Diff Start</title>
        <style>
            body { margin: 0; padding: 8px; }
            .done { color: #059669; }
            #action { display: block; width: 180px; height: 40px; }
            #parent { display: block; padding: 4px; }
            #stop-btn { display: block; width: 180px; height: 40px; }
        </style>
    </head>
    <body>
        <h1 id="hdr">Start</h1>
        <ul id="list"></ul>
        <div id="frag"></div>
        <button id="action">Run</button>
        <div id="parent"><button id="stop-btn">Stop</button></div>
        <p id="out"></p>
        <script>
            document.title = "Lockstep OK";
            const hdr = document.getElementById("hdr");
            hdr.textContent = "Hydrated";
            hdr.style.backgroundColor = "#0ea5e9";
            hdr.classList.add("done");

            const items = ["Rust", "Kestrel", "JS"];
            const list = document.querySelector("#list");
            for (const label of items) {
                const li = document.createElement("li");
                li.textContent = label.toUpperCase();
                list.appendChild(li);
            }

            document.getElementById("frag").innerHTML = "<span class=\"chip\"><em>Parsed</em></span>";
            localStorage.setItem("engine_test", "ok");
            console.log("init", items.length, localStorage.getItem("engine_test"));

            let count = 0;
            document.getElementById("action").addEventListener("click", (e) => {
                count += 1;
                e.preventDefault();
                document.getElementById("out").textContent = `clicks:${count}:${hdr.classList.contains("done")}`;
            });
            document.getElementById("parent").addEventListener("click", () => {
                document.getElementById("out").textContent += "|bubbled";
            });
            document.getElementById("stop-btn").addEventListener("click", (e) => {
                e.stopPropagation();
                document.getElementById("out").textContent = "stopped";
            });
        </script>
    </body>
    </html>"##;

    let run_with = |kind: JsEngineKind| {
        let cfg = EngineConfig {
            js: JsConfig {
                engine: kind,
                ..JsConfig::default()
            },
            ..EngineConfig::default()
        };
        let engine = BrowserEngine::with_config(cfg);
        let mut page = engine.load_html(
            "https://diff.kestrel.dev/app",
            html,
            &[],
            &[],
            Viewport::new(390, 844, 2.0),
        );
        assert!(
            page.js_errors.is_empty(),
            "{kind:?} had JS errors: {:?}",
            page.js_errors
        );

        let mem_active = page.estimated_memory_bytes();

        // Tap #action twice
        let act_id = page.dom().get_element_by_id("action").unwrap();
        let act_rect = page.layout_result().rect_of(act_id).unwrap();
        let tap1 = page.handle_tap(act_rect.x + 10.0, act_rect.y + 10.0, 0.0);
        let tap2 = page.handle_tap(act_rect.x + 10.0, act_rect.y + 10.0, 0.0);
        let out_id = page.dom().get_element_by_id("out").unwrap();
        let after_action = page.dom().text_content(out_id);

        // Tap #stop-btn -> must stopPropagation so #parent does not append "|bubbled"
        let stop_id = page.dom().get_element_by_id("stop-btn").unwrap();
        let stop_rect = page.layout_result().rect_of(stop_id).unwrap();
        let tap3 = page.handle_tap(stop_rect.x + 10.0, stop_rect.y + 10.0, 0.0);
        let after_stop = page.dom().text_content(out_id);

        let eval_res = page
            .eval_js("document.querySelectorAll('#list li').map(el => el.textContent).join(',')")
            .unwrap();
        let hdr_id = page.dom().get_element_by_id("hdr").unwrap();
        let hdr_bg = page.style_tree().get(hdr_id).background_color;
        let hdr_fg = page.style_tree().get(hdr_id).color;
        let frag_em = page
            .dom()
            .query_selector("#frag span.chip em")
            .map(|id| page.dom().text_content(id));

        (
            page.title.clone(),
            page.console_logs.clone(),
            page.local_storage.get("engine_test").cloned(),
            tap1,
            tap2,
            tap3,
            after_action,
            after_stop,
            eval_res,
            hdr_bg,
            hdr_fg,
            frag_em,
            mem_active,
        )
    };

    let kestrel_res = run_with(JsEngineKind::KestrelJs);
    let boa_res = run_with(JsEngineKind::Boa);

    assert_eq!(kestrel_res.0, boa_res.0, "document.title mismatch");
    assert_eq!(kestrel_res.1, boa_res.1, "console.log mismatch");
    assert_eq!(kestrel_res.2, boa_res.2, "localStorage mismatch");
    assert_eq!(kestrel_res.3, boa_res.3, "tap1 mismatch");
    assert_eq!(kestrel_res.4, boa_res.4, "tap2 mismatch");
    assert_eq!(kestrel_res.5, boa_res.5, "tap3 mismatch");
    assert_eq!(kestrel_res.6, boa_res.6, "click handler DOM text mismatch");
    assert_eq!(kestrel_res.7, boa_res.7, "stopPropagation mismatch");
    assert_eq!(kestrel_res.8, boa_res.8, "querySelectorAll eval mismatch");
    assert_eq!(kestrel_res.9, boa_res.9, "style Proxy backgroundColor mismatch");
    assert_eq!(kestrel_res.10, boa_res.10, "classList color mismatch");
    assert_eq!(kestrel_res.11, boa_res.11, "innerHTML fragment mismatch");
    assert_eq!(kestrel_res.8, "RUST,KESTREL,JS");

    // Verify KestrelJs live page RAM is dramatically smaller (>5x lighter) than Boa!
    assert!(
        kestrel_res.12 * 5 < boa_res.12,
        "Expected KestrelJs active page memory ({} B) to be >5x smaller than Boa ({} B)",
        kestrel_res.12,
        boa_res.12
    );
}

#[test]
fn realworld_css_defined_percent_padding_aspect_ratio_and_mask_icon_regression() {
    let html = r#"<!doctype html>
    <html>
      <head>
        <style>
          /* Reddit / WebComponent pattern: must NEVER hide standard HTML elements! */
          :not(:defined):not(faceplate-tracker) { visibility: hidden; }
          :where(.card) { width: 320px; }
          /* BBC responsive 16:9 image wrapper */
          .ratio-box { position: relative; height: 0; padding-bottom: 56.25%; overflow: hidden; }
          .ratio-box img { width: 100%; height: auto; aspect-ratio: 16 / 9; }
          .mask-icon { display: inline-block; width: 20px; height: 20px; background-color: #54595d; -webkit-mask-image: url(icon.svg); }
        </style>
      </head>
      <body>
        <div id="visible-msg">Visible Standard Element</div>
        <custom-widget id="undef-custom">Hidden Custom Element</custom-widget>
        <div class="card">
          <div id="img-wrap" class="ratio-box">
            <img id="hero" src="https://example.com/photo.jpg" alt="photo">
          </div>
          <h3 id="headline">News Headline Below Photo</h3>
          <span id="icon" class="mask-icon"></span>
        </div>
      </body>
    </html>"#;

    let engine = BrowserEngine::new();
    let page = engine.load_html(
        "https://example.com/news",
        html,
        &[],
        &[],
        Viewport::new(400, 800, 2.0),
    );

    let msg_id = page.dom().get_element_by_id("visible-msg").unwrap();
    let custom_id = page.dom().get_element_by_id("undef-custom").unwrap();
    assert_eq!(
        page.style_tree().get(msg_id).visibility,
        kestrel_engine::css::VisibilityMode::Visible,
        ":not(:defined) must NOT hide standard HTML <div>"
    );
    assert_eq!(
        page.style_tree().get(custom_id).visibility,
        kestrel_engine::css::VisibilityMode::Hidden,
        ":not(:defined) should still hide unregistered custom elements containing '-'"
    );

    let wrap_id = page.dom().get_element_by_id("img-wrap").unwrap();
    let headline_id = page.dom().get_element_by_id("headline").unwrap();
    let wrap_rect = page.layout_result().node_rects[wrap_id.index()].expect("ratio-box rect");
    let head_rect = page.layout_result().node_rects[headline_id.index()].expect("headline rect");
    assert!(
        wrap_rect.height >= 170.0,
        "padding-bottom: 56.25% on 320px box must reserve ~180px height, got {}",
        wrap_rect.height
    );
    assert!(
        head_rect.y >= wrap_rect.y + wrap_rect.height - 1.0,
        "Headline (y={}) must sit cleanly BELOW image wrapper (bottom={}), zero overlap!",
        head_rect.y,
        wrap_rect.y + wrap_rect.height
    );

    let icon_id = page.dom().get_element_by_id("icon").unwrap();
    assert!(page.style_tree().get(icon_id).has_mask_image);
    // Ensure the empty masked icon did NOT emit a solid #54595d fill rectangle.
    let painted_gray_brick = page.display_list.commands.iter().any(|cmd| {
        matches!(
            cmd,
            DisplayCommand::FillRect { color, .. }
                if *color == Color::rgb(0x54, 0x59, 0x5d)
        )
    });
    assert!(
        !painted_gray_brick,
        "Empty mask-image icon span must not paint an opaque gray brick"
    );
}


