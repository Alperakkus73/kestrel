use std::sync::Arc;

use kestrel_engine::{
    hydrate_html_if_needed, ArenaDom, BrowserEngine, DisplayCommand, EngineConfig, EnginePage,
    FetchHandler, FetchRequest, FetchResponse, JsConfig, JsEngineKind, TapOutcome, Viewport,
};

struct MockSpaFetchHandler;

impl FetchHandler for MockSpaFetchHandler {
    fn fetch(&self, req: &FetchRequest) -> Result<FetchResponse, String> {
        if req.url.contains("/api/videos") {
            Ok(FetchResponse {
                status: 200,
                status_text: "OK".to_owned(),
                url: req.url.clone(),
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: br#"{"ok":true,"items":["Rust Video 1","Rust Video 2"]}"#.to_vec(),
            })
        } else {
            Ok(FetchResponse {
                status: 404,
                status_text: "Not Found".to_owned(),
                url: req.url.clone(),
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }
}

fn mobile_viewport() -> Viewport {
    Viewport::new(390, 844, 2.0)
}

#[test]
fn dom_node_size_stays_64_bytes() {
    assert_eq!(ArenaDom::per_node_struct_bytes(), 64);
}

#[test]
fn web_components_custom_elements_shadow_dom_slots_and_template() {
    let html = r#"<!DOCTYPE html>
    <html>
      <head>
        <style>
          ytm-card:not(:defined) { visibility: hidden; }
          ytm-card:defined { display: block; padding: 8px; }
        </style>
      </head>
      <body>
        <template id="card-tpl"><style>.inner { background-color: #181818; padding: 12px; color: #ffffff; }</style><div class="inner"><h2 id="shadow-title">Title</h2><slot></slot></div></template>
        <ytm-card id="c1" data-title="Rust in 100 Seconds"><span id="light-badge">LIVE</span></ytm-card>
        <script>
          let log = [];
          class YtmCard extends HTMLElement {
            static get observedAttributes() { return ['data-title']; }
            constructor() {
              super();
              log.push('ctor');
              const sr = this.attachShadow({ mode: 'open' });
              const tpl = document.getElementById('card-tpl');
              sr.appendChild(tpl.content.cloneNode(true));
            }
            attributeChangedCallback(name, oldVal, newVal) {
              log.push('attr:' + name + '=' + newVal);
              if (this.shadowRoot) {
                const h = this.shadowRoot.querySelector('#shadow-title');
                if (h) h.textContent = newVal;
              }
            }
            connectedCallback() {
              log.push('connected:' + this.isConnected);
            }
          }
          customElements.define('ytm-card', YtmCard);
          const el = document.getElementById('c1');
          el.setAttribute('data-title', 'Kestrel Lite Rust');
          window.__ceResult = [
            customElements.get('ytm-card') === YtmCard,
            el instanceof YtmCard,
            el.shadowRoot !== null,
            el.shadowRoot.host === el,
            el.shadowRoot.querySelector('#shadow-title').textContent,
            log.join('|')
          ].join(';;');
          console.log(window.__ceResult);
        </script>
      </body>
    </html>"#;

    let engine = BrowserEngine::with_config(EngineConfig {
        enable_js: true,
        dark_mode: false,
        js: JsConfig {
            engine: JsEngineKind::KestrelJs,
            ..JsConfig::default()
        },
    });
    let page = engine.load_html("https://example.com/", html, &[], &[], mobile_viewport());
    assert!(
        page.js_errors.is_empty(),
        "unexpected JS errors: {:?}",
        page.js_errors
    );
    let logged = page
        .console_logs
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        logged.contains("true;;true;;true;;true;;Kestrel Lite Rust;;"),
        "expected custom element lifecycle & shadowRoot output, got: {logged}"
    );
    assert!(logged.contains("connected:true"), "missing connectedCallback: {logged}");
    assert!(
        logged.contains("attr:data-title=Kestrel Lite Rust"),
        "missing attributeChangedCallback: {logged}"
    );

    // Verify Shadow DOM content AND slotted light-DOM child were BOTH laid out & painted!
    let painted_texts: Vec<&str> = page
        .display_list
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            DisplayCommand::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        painted_texts.iter().any(|t| t.contains("Kestrel Lite Rust")),
        "Shadow DOM heading must be painted: {painted_texts:?}"
    );
    assert!(
        painted_texts.iter().any(|t| t.contains("LIVE")),
        "Slotted light-DOM child must be projected and painted: {painted_texts:?}"
    );
}

#[test]
fn spa_web_apis_xhr_observers_history_match_media_dom_parser_trusted_types() {
    let html = r#"<!DOCTYPE html>
    <html><body>
      <div id="target">Hello</div>
      <script>
        let results = {};
        results.mm = window.matchMedia('(max-width: 500px)').matches;
        history.pushState({ p: 2 }, '', '/watch?v=abc123');
        results.loc = location.pathname + location.search;
        results.tt = trustedTypes.createPolicy('p', { createHTML: s => s }).createHTML('<b>ok</b>');
        const parsed = new DOMParser().parseFromString('<p class="x">Parsed!</p>', 'text/html');
        results.dp = parsed.querySelector('.x').textContent;

        const io = new IntersectionObserver((entries) => {
          results.io = entries.length === 1 && entries[0].isIntersecting === true;
        });
        io.observe(document.getElementById('target'));

        const ro = new ResizeObserver((entries) => {
          results.ro = entries.length === 1;
        });
        ro.observe(document.getElementById('target'));

        requestIdleCallback((deadline) => {
          results.ric = deadline.timeRemaining() > 0;
        });

        const xhr = new XMLHttpRequest();
        xhr.open('GET', 'https://m.youtube.com/api/videos');
        xhr.onload = function() {
          const data = JSON.parse(xhr.responseText);
          results.xhr = xhr.status === 200 && data.items.length === 2;
        };
        xhr.send();
        setTimeout(() => {
          console.log(JSON.stringify(results));
        }, 10);
      </script>
    </body></html>"#;

    let engine = BrowserEngine::with_config(EngineConfig {
        enable_js: true,
        dark_mode: false,
        js: JsConfig {
            engine: JsEngineKind::KestrelJs,
            fetch_handler: Some(Arc::new(MockSpaFetchHandler)),
            ..JsConfig::default()
        },
    });
    let page = engine.load_html("https://m.youtube.com/", html, &[], &[], mobile_viewport());
    assert!(
        page.js_errors.is_empty(),
        "unexpected JS errors: {:?}",
        page.js_errors
    );
    let logged = page
        .console_logs
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(logged.contains("\"mm\":true"), "matchMedia failed: {logged}");
    assert!(
        logged.contains("\"loc\":\"/watch?v=abc123\""),
        "history.pushState failed: {logged}"
    );
    assert!(
        logged.contains("\"tt\":\"<b>ok</b>\""),
        "trustedTypes failed: {logged}"
    );
    assert!(
        logged.contains("\"dp\":\"Parsed!\""),
        "DOMParser failed: {logged}"
    );
    assert!(
        logged.contains("\"io\":true"),
        "IntersectionObserver failed: {logged}"
    );
    assert!(
        logged.contains("\"ro\":true"),
        "ResizeObserver failed: {logged}"
    );
    assert!(
        logged.contains("\"ric\":true"),
        "requestIdleCallback failed: {logged}"
    );
    assert!(
        logged.contains("\"xhr\":true"),
        "XMLHttpRequest failed: {logged}"
    );
}

#[test]
fn html5_video_and_interactive_form_input_tap_outcomes() {
    let html = r#"<!DOCTYPE html>
    <html><body style="margin:0;padding:12px;">
      <form action="https://m.youtube.com/results" method="GET">
        <input id="q" type="search" name="search_query" placeholder="YouTube'da ara..." style="width:100%;height:40px;">
      </form>
      <video id="vid" src="https://rr1.googlevideo.com/videoplayback?id=test123" poster="https://i.ytimg.com/vi/abc12345678/hqdefault.jpg" title="Rust Browser Demo" data-duration="4:20" controls></video>
    </body></html>"#;

    let engine = BrowserEngine::new();
    let mut page = engine.load_html(
        "https://m.youtube.com/watch?v=abc12345678",
        html,
        &[],
        &[],
        mobile_viewport(),
    );

    // 1. Check `<video poster="...">` is extracted by `extract_images()` for thumbnail fetching!
    let extracted_imgs = page.dom().extract_images();
    assert!(
        extracted_imgs
            .iter()
            .any(|i| i.src.contains("hqdefault.jpg")),
        "video poster must be extracted as image: {extracted_imgs:?}"
    );

    // 2. Tap on the `<input>` box -> FocusInput with form action & name.
    let input_hb = page
        .hitboxes()
        .iter()
        .find(|hb| hb.input.is_some())
        .expect("input hitbox emitted")
        .rect;
    let tap_input = page.handle_tap(
        input_hb.x + input_hb.width * 0.5,
        input_hb.y + input_hb.height * 0.5,
        0.0,
    );
    match tap_input {
        TapOutcome::FocusInput {
            name,
            placeholder,
            form_action,
            ..
        } => {
            assert_eq!(name, "search_query");
            assert_eq!(placeholder, "YouTube'da ara...");
            assert_eq!(form_action, "https://m.youtube.com/results");
            let built = EnginePage::build_form_submit_url(&form_action, &name, "rust tutorial");
            assert_eq!(built, "https://m.youtube.com/results?search_query=rust+tutorial");
        }
        other => panic!("expected TapOutcome::FocusInput, got {other:?}"),
    }

    // 3. Tap on the `<video>` element -> PlayMedia with direct MP4 src & poster.
    let video_hb = page
        .hitboxes()
        .iter()
        .find(|hb| hb.media.is_some())
        .expect("video hitbox emitted")
        .rect;
    assert!(
        video_hb.width > 300.0 && video_hb.height > 150.0,
        "video must lay out at 16:9 mobile width, got {video_hb:?}"
    );
    let tap_media = page.handle_tap(
        video_hb.x + video_hb.width * 0.5,
        video_hb.y + video_hb.height * 0.5,
        0.0,
    );
    match tap_media {
        TapOutcome::PlayMedia {
            src, poster, title, ..
        } => {
            assert_eq!(src, "https://rr1.googlevideo.com/videoplayback?id=test123");
            assert!(poster.contains("hqdefault.jpg"));
            assert_eq!(title, "Rust Browser Demo");
        }
        other => panic!("expected TapOutcome::PlayMedia, got {other:?}"),
    }
}

#[test]
fn spa_hydrator_handles_youtube_watch_search_reddit_and_nextjs() {
    // 1. YouTube Watch with leading `= null;` placeholder followed by real JSON player response
    //    AND hex-escaped `ytInitialData` containing related videos.
    let yt_watch_html = r#"<!DOCTYPE html><html><body>
      <script>var ytInitialPlayerResponse = null;</script>
      <script>var ytInitialData = '\x7b\x22contents\x22:\x5b\x7b\x22videoWithContextRenderer\x22:\x7b\x22videoId\x22:\x22REL12345678\x22,\x22headline\x22:\x7b\x22runs\x22:\x5b\x7b\x22text\x22:\x22Next Rust Talk\x22\x7d\x5d\x7d,\x22shortBylineText\x22:\x7b\x22runs\x22:\x5b\x7b\x22text\x22:\x22RustConf\x22\x7d\x5d\x7d,\x22lengthText\x22:\x7b\x22runs\x22:\x5b\x7b\x22text\x22:\x2212:34\x22\x7d\x5d\x7d\x7d\x7d\x5d\x7d';</script>
      <script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"5C_HPTJg5ek","title":"Rust in 100 Seconds","author":"Fireship","lengthSeconds":"155","viewCount":"2796444","shortDescription":"Rust is blazingly fast."},"streamingData":{"formats":[{"itag":18,"url":"https://rr2.googlevideo.com/videoplayback?itag=18","mimeType":"video/mp4; codecs=\"avc1.42001E\"","qualityLabel":"360p","height":360}]}};</script>
    </body></html>"#;

    let hydrated_watch = hydrate_html_if_needed(
        "https://m.youtube.com/watch?v=5C_HPTJg5ek",
        yt_watch_html,
    )
    .expect("YouTube watch must hydrate");
    assert_eq!(hydrated_watch.hydrator, "youtube");
    assert!(hydrated_watch.skip_external_scripts);
    assert!(hydrated_watch.html.contains("Rust in 100 Seconds"));
    assert!(hydrated_watch.html.contains("https://rr2.googlevideo.com/videoplayback?itag=18"));
    assert!(hydrated_watch.html.contains("Next Rust Talk"));
    assert!(hydrated_watch.html.contains("https://m.youtube.com/watch?v=REL12345678"));
    assert!(hydrated_watch
        .html
        .contains("https://i.ytimg.com/vi/5C_HPTJg5ek/mqdefault.jpg"));

    // 2. Reddit `<shreddit-post>` hydration
    let reddit_html = r#"<!DOCTYPE html><html><head><title>r/rust</title></head><body>
      <shreddit-post post-title="Kestrel Pure-Rust Browser" subreddit-prefixed-name="r/rust" author="alper" score="1420" comment-count="89" permalink="/r/rust/comments/abc/kestrel/" content-href="https://i.redd.it/demo.png"></shreddit-post>
    </body></html>"#;
    let hydrated_reddit = hydrate_html_if_needed("https://www.reddit.com/r/rust/", reddit_html)
        .expect("Reddit shreddit-post must hydrate");
    assert_eq!(hydrated_reddit.hydrator, "reddit");
    assert!(hydrated_reddit.html.contains("Kestrel Pure-Rust Browser"));
    assert!(hydrated_reddit.html.contains("https://www.reddit.com/r/rust/comments/abc/kestrel/"));
    assert!(hydrated_reddit.html.contains("https://i.redd.it/demo.png"));

    // 3. Empty Next.js SPA shell with OpenGraph metadata
    let spa_html = r#"<!DOCTYPE html><html><head>
      <meta property="og:title" content="Modern SPA App">
      <meta property="og:description" content="Loaded cleanly without blank screen.">
    </head><body><div id="__next"></div><script src="/bundle.js"></script></body></html>"#;
    let hydrated_spa =
        hydrate_html_if_needed("https://app.example.com/", spa_html).expect("Empty SPA shell must hydrate");
    assert_eq!(hydrated_spa.hydrator, "spa-meta");
    assert!(hydrated_spa.html.contains("Modern SPA App"));
}
