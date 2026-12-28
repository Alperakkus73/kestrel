use std::collections::HashMap;
use std::sync::Arc;

use kestrel_engine::{
    ArenaDom, BrowserEngine, EngineConfig, FetchHandler, FetchRequest, FetchResponse, JsConfig,
    JsRuntime,
};
use kestrel_types::Viewport;

struct MockFetch {
    routes: HashMap<String, FetchResponse>,
}

impl FetchHandler for MockFetch {
    fn fetch(&self, req: &FetchRequest) -> Result<FetchResponse, String> {
        if let Some(resp) = self.routes.get(&req.url) {
            let mut cloned = resp.clone();
            if req.method == "POST" {
                // Echo back posted body + method header for verification
                if let Some(ref body) = req.body {
                    cloned.body = body.clone();
                }
                cloned
                    .headers
                    .push(("X-Echo-Method".to_owned(), req.method.clone()));
            }
            Ok(cloned)
        } else {
            Ok(FetchResponse {
                status: 404,
                status_text: "Not Found".to_owned(),
                url: req.url.clone(),
                headers: vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                body: b"not found".to_vec(),
            })
        }
    }
}

#[test]
fn url_and_live_url_search_params() {
    let mut dom = ArenaDom::parse_html("<!doctype html><html><body></body></html>");
    let mut rt = JsRuntime::new(
        "https://kestrel.dev/app/index.html",
        Viewport::default(),
        JsConfig::default(),
    );

    let report = rt
        .eval(
            &mut dom,
            r#"
        const u = new URL("../api/search?q=rust&tag=fast&tag=mobile#top", "https://kestrel.dev/app/index.html");
        u.searchParams.append("lang", "tr");
        u.searchParams.set("q", "kestrel");
        u.searchParams.delete("tag", "fast");
        const pairs = [...u.searchParams];
        const invalidOk = !URL.canParse(":::not a url");
        const validOk = URL.canParse("/path", "https://kestrel.dev");
        let threw = false;
        try { new URL("not-a-valid-url"); } catch (e) { threw = e.name === "TypeError"; }

        const sp = new URLSearchParams({ b: "2", a: "1" });
        sp.sort();

        JSON.stringify({
            href: u.href,
            origin: u.origin,
            pathname: u.pathname,
            search: u.search,
            hash: u.hash,
            tags: u.searchParams.getAll("tag"),
            pairs,
            size: u.searchParams.size,
            invalidOk,
            validOk,
            threw,
            sorted: sp.toString(),
        });
        "#,
        )
        .expect("URL & URLSearchParams should succeed");

    assert_eq!(
        report.last_value,
        r##"{"href":"https://kestrel.dev/api/search?q=kestrel&tag=mobile&lang=tr#top","origin":"https://kestrel.dev","pathname":"/api/search","search":"?q=kestrel&tag=mobile&lang=tr","hash":"#top","tags":["mobile"],"pairs":[["q","kestrel"],["tag","mobile"],["lang","tr"]],"size":3,"invalidOk":true,"validOk":true,"threw":true,"sorted":"a=1&b=2"}"##
    );
}

#[test]
fn prioritized_event_loop_timers_raf_microtasks_base64_and_structured_clone() {
    let mut dom = ArenaDom::parse_html(r#"<!doctype html><html><body><div id="log"></div></body></html>"#);
    let mut rt = JsRuntime::new(
        "https://kestrel.dev/",
        Viewport::default(),
        JsConfig {
            max_virtual_clock_ms: 200,
            ..JsConfig::default()
        },
    );

    let report = rt.eval_scripts(
        &mut dom,
        &[r#"
        const trace = [];
        const cancelMe = setTimeout(() => trace.push("cancelled"), 5);
        clearTimeout(cancelMe);

        setTimeout(() => {
            trace.push("t50");
            Promise.resolve().then(() => trace.push("micro-after-t50"));
        }, 50);

        setTimeout((a, b) => trace.push("t10:" + a + b), 10, "hi", 7);

        let ticks = 0;
        const iv = setInterval(() => {
            ticks++;
            trace.push("iv" + ticks);
            if (ticks >= 2) clearInterval(iv);
        }, 30);

        requestAnimationFrame((ts) => trace.push("raf@" + Math.round(ts)));

        // Far future timer (beyond initial 200ms window — should fire on tick_event_loop)
        setTimeout(() => {
            trace.push("late@" + Math.round(performance.now()));
            document.getElementById("log").textContent = trace.join(",");
        }, 500);

        Promise.resolve().then(() => trace.push("micro-sync"));
        trace.push("sync");

        // Base64 & structuredClone
        const b64 = btoa("Kestrel 2026!");
        const dec = atob(b64);
        const orig = { a: 1, bytes: new Uint8Array([10, 20, 30]) };
        orig.self = orig;
        const cloned = structuredClone(orig);
        cloned.bytes[0] = 99;
        trace.push("b64:" + (dec === "Kestrel 2026!"));
        trace.push("clone:" + (orig.bytes[0] === 10 && cloned.bytes[0] === 99 && cloned.self === cloned));

        document.getElementById("log").textContent = trace.join(",");
        "#],
    );

    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let log_el = dom.get_element_by_id("log").unwrap();
    // Initial 200ms drain ran sync, micro-sync, t10, raf@16, iv1@30, t50+micro, iv2@60 (stopped!).
    // Update #log after initial drain via eval to inspect trace BEFORE advancing to 500ms:
    let mid = rt
        .eval(&mut dom, "trace.join(',')")
        .expect("read mid trace")
        .last_value;
    assert_eq!(
        mid,
        "sync,b64:true,clone:true,micro-sync,t10:hi7,raf@16,iv1,t50,micro-after-t50,iv2"
    );

    // Now advance virtual clock by 450ms -> fires late@500 timer and updates DOM!
    let tick_report = rt.tick_event_loop(&mut dom, 450);
    assert!(tick_report.errors.is_empty(), "tick errors: {:?}", tick_report.errors);
    assert!(tick_report.dom_mutated);
    assert_eq!(
        dom.text_content(log_el),
        "sync,b64:true,clone:true,micro-sync,t10:hi7,raf@16,iv1,t50,micro-after-t50,iv2,late@500"
    );
}

#[test]
fn fetch_headers_response_binary_and_abort_controller() {
    let mut routes = HashMap::new();
    routes.insert(
        "https://app.kestrel/api/user".to_owned(),
        FetchResponse {
            status: 200,
            status_text: "OK".to_owned(),
            url: "https://app.kestrel/api/user".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: br#"{"name":"Kestrel","stars":42}"#.to_vec(),
        },
    );
    routes.insert(
        "https://app.kestrel/api/bin".to_owned(),
        FetchResponse {
            status: 200,
            status_text: "OK".to_owned(),
            url: "https://app.kestrel/api/bin".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/octet-stream".to_owned())],
            body: vec![0xDE, 0xAD, 0xBE, 0xEF],
        },
    );
    routes.insert(
        "https://app.kestrel/api/echo".to_owned(),
        FetchResponse {
            status: 201,
            status_text: "Created".to_owned(),
            url: "https://app.kestrel/api/echo".to_owned(),
            headers: vec![],
            body: Vec::new(),
        },
    );

    let cfg = JsConfig {
        fetch_handler: Some(Arc::new(MockFetch { routes })),
        ..JsConfig::default()
    };

    let mut dom = ArenaDom::parse_html(r#"<!doctype html><html><body><div id="out"></div></body></html>"#);
    let mut rt = JsRuntime::new("https://app.kestrel/index.html", Viewport::default(), cfg);

    let report = rt.eval_scripts(
        &mut dom,
        &[r#"
        async function run() {
            const r1 = await fetch("/api/user");
            const r1Clone = r1.clone();
            const json = await r1.json();
            const txt = await r1Clone.text();

            let doubleReadRejected = false;
            try { await r1.text(); } catch (e) { doubleReadRejected = e.name === "TypeError"; }

            const rBin = await fetch("/api/bin");
            const bytes = await rBin.bytes();

            const rEcho = await fetch("/api/echo", {
                method: "post",
                headers: { "X-Test": "1" },
                body: "hello-post",
            });
            const echoText = await rEcho.text();

            // AbortController
            const ac = new AbortController();
            let abortEventFired = false;
            ac.signal.addEventListener("abort", () => { abortEventFired = true; });
            ac.abort();
            let abortedFetch = false;
            try {
                await fetch("/api/user", { signal: ac.signal });
            } catch (e) {
                abortedFetch = e.name === "AbortError";
            }

            // Headers case-insensitivity & iteration
            const h = new Headers({ "Content-Type": "text/html" });
            h.append("X-Custom", "a");
            h.append("x-custom", "b");

            const rJson = Response.json({ ok: true }, { status: 202 });
            const rJsonVal = await rJson.json();

            document.getElementById("out").textContent = JSON.stringify({
                ok: r1.ok,
                status: r1.status,
                ct: r1.headers.get("content-type"),
                name: json.name,
                stars: json.stars,
                cloneLen: txt.length,
                bodyUsed: r1.bodyUsed,
                doubleReadRejected,
                bin: [...bytes],
                echoStatus: rEcho.status,
                echoMethod: rEcho.headers.get("x-echo-method"),
                echoText,
                abortEventFired,
                abortedFetch,
                hCustom: h.get("X-CUSTOM"),
                hEntries: [...h],
                rJsonStatus: rJson.status,
                rJsonOk: rJsonVal.ok,
            });
        }
        run();
        "#],
    );

    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let out_el = dom.get_element_by_id("out").unwrap();
    assert_eq!(
        dom.text_content(out_el),
        r#"{"ok":true,"status":200,"ct":"application/json","name":"Kestrel","stars":42,"cloneLen":29,"bodyUsed":true,"doubleReadRejected":true,"bin":[222,173,190,239],"echoStatus":201,"echoMethod":"POST","echoText":"hello-post","abortEventFired":true,"abortedFetch":true,"hCustom":"a, b","hEntries":[["content-type","text/html"],["x-custom","a, b"]],"rJsonStatus":202,"rJsonOk":true}"#
    );
}

#[test]
fn custom_event_bubbling_remove_listener_and_mutation_observer() {
    let mut dom = ArenaDom::parse_html(
        r#"<!doctype html><html><body><div id="parent"><button id="child">Go</button></div></body></html>"#,
    );
    let mut rt = JsRuntime::new(
        "https://kestrel.dev/",
        Viewport::default(),
        JsConfig::default(),
    );

    let report = rt.eval_scripts(
        &mut dom,
        &[r#"
        const parent = document.getElementById("parent");
        const child = document.getElementById("child");
        const seenEvents = [];

        const removable = () => seenEvents.push("should-not-fire");
        child.addEventListener("ping", removable);
        child.removeEventListener("ping", removable);

        child.addEventListener("ping", (e) => {
            seenEvents.push("child:" + e.detail.n);
            e.preventDefault();
        });
        parent.addEventListener("ping", (e) => {
            seenEvents.push("parent:" + e.detail.n + ":dp=" + e.defaultPrevented);
        });

        const ev = new CustomEvent("ping", { detail: { n: 99 }, bubbles: true, cancelable: true });
        const notCanceled = child.dispatchEvent(ev);

        // MutationObserver watching subtree attributes (with oldValue + filter) and childList
        const moLog = [];
        const mo = new MutationObserver((records) => {
            for (const r of records) {
                moLog.push(r.type + ":" + (r.attributeName || "") + ":" + (r.oldValue || "") + ":" + r.addedNodes.length);
            }
        });
        mo.observe(parent, {
            attributes: true,
            attributeOldValue: true,
            attributeFilter: ["data-state"],
            childList: true,
            subtree: true,
        });

        child.setAttribute("data-state", "active");
        child.setAttribute("data-ignored", "yes"); // filtered out!
        child.setAttribute("data-state", "done");
        const span = document.createElement("span");
        parent.appendChild(span);

        // Queue result write after microtasks (when MutationObserver callback has delivered)
        setTimeout(() => {
            parent.setAttribute("data-result", JSON.stringify({
                notCanceled,
                seenEvents,
                moLog,
            }));
        }, 0);
        "#],
    );

    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
    let parent = dom.get_element_by_id("parent").unwrap();
    let res = dom.get_attribute(parent, "data-result").unwrap();
    assert_eq!(
        res,
        r#"{"notCanceled":false,"seenEvents":["child:99","parent:99:dp=true"],"moLog":["attributes:data-state::0","attributes:data-state:active:0","childList:::1"]}"#
    );
}

#[test]
fn html_script_type_module_loads_imports_via_fetch_handler() {
    let mut routes = HashMap::new();
    routes.insert(
        "https://app.kestrel/js/greet.mjs".to_owned(),
        FetchResponse {
            status: 200,
            status_text: "OK".to_owned(),
            url: "https://app.kestrel/js/greet.mjs".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/javascript".to_owned())],
            body: br#"export const greet = (name) => "Hello, " + name + " from ESM!";"#.to_vec(),
        },
    );

    let engine = BrowserEngine::with_config(EngineConfig {
        js: JsConfig {
            fetch_handler: Some(Arc::new(MockFetch { routes })),
            ..JsConfig::default()
        },
        ..EngineConfig::default()
    });

    let html = r#"<!doctype html>
    <html>
      <body>
        <h1 id="title">Initial</h1>
        <script type="module">
          import { greet } from "./js/greet.mjs";
          document.getElementById("title").textContent = greet("Kestrel");
        </script>
      </body>
    </html>"#;

    let page = engine.load_html(
        "https://app.kestrel/index.html",
        html,
        &[],
        &[],
        Viewport::default(),
    );

    assert!(page.js_errors.is_empty(), "js_errors: {:?}", page.js_errors);
    let h1 = page.dom().get_element_by_id("title").unwrap();
    assert_eq!(page.dom().text_content(h1), "Hello, Kestrel from ESM!");
}
