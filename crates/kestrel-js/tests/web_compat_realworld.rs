use kestrel_js::{JsEngine, JsValue, PropFlags};

#[test]
fn realworld_mini_vdom_and_hooks_reconciler() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
            // Mini React-style hooks + VDOM renderer verifying closures, spread, map, recursion
            function createRuntime() {
                const states = [];
                let cursor = 0;
                function useState(initial) {
                    const idx = cursor++;
                    if (states[idx] === undefined) states[idx] = initial;
                    const setState = (next) => {
                        states[idx] = typeof next === "function" ? next(states[idx]) : next;
                    };
                    return [states[idx], setState];
                }
                function render(Component, props) {
                    cursor = 0;
                    return Component(props);
                }
                function h(tag, attrs, ...children) {
                    return { tag, attrs: attrs || {}, children: children.flat() };
                }
                function toHtml(vnode) {
                    if (typeof vnode === "string" || typeof vnode === "number") return String(vnode);
                    const attrs = Object.entries(vnode.attrs)
                        .map(([k, v]) => ` ${k}="${v}"`)
                        .join("");
                    const inner = vnode.children.map(toHtml).join("");
                    return `<${vnode.tag}${attrs}>${inner}</${vnode.tag}>`;
                }
                return { useState, render, h, toHtml };
            }

            const rt = createRuntime();
            let inc;
            function Counter({ title }) {
                const [count, setCount] = rt.useState(0);
                inc = () => setCount(c => c + 1);
                return rt.h("section", { class: "card" },
                    rt.h("h1", null, title),
                    rt.h("span", { id: "val" }, count)
                );
            }

            const html0 = rt.toHtml(rt.render(Counter, { title: "Kestrel" }));
            inc();
            inc();
            inc();
            const html3 = rt.toHtml(rt.render(Counter, { title: "Kestrel" }));
            JSON.stringify({ html0, html3 });
            "#,
        )
        .unwrap_or_else(|e| panic!("VDOM test failed: {}", engine.format_error(&e)));

    assert_eq!(
        out,
        r#"{"html0":"<section class=\"card\"><h1>Kestrel</h1><span id=\"val\">0</span></section>","html3":"<section class=\"card\"><h1>Kestrel</h1><span id=\"val\">3</span></section>"}"#
    );
}

#[test]
fn realworld_reactive_proxy_store_and_event_emitter() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
            class EventEmitter {
                constructor() { this.map = new Map(); }
                on(ev, fn) {
                    if (!this.map.has(ev)) this.map.set(ev, []);
                    this.map.get(ev).push(fn);
                }
                emit(ev, payload) {
                    const list = this.map.get(ev) || [];
                    for (const fn of list) fn(payload);
                }
            }

            function reactive(initial, emitter) {
                return new Proxy(initial, {
                    set(target, key, value) {
                        const prev = target[key];
                        Reflect.set(target, key, value);
                        if (prev !== value) emitter.emit("change", { key, prev, value });
                        return true;
                    }
                });
            }

            const bus = new EventEmitter();
            const changes = [];
            bus.on("change", (c) => changes.push(`${c.key}:${c.prev}->${c.value}`));

            const store = reactive({ theme: "light", tabCount: 1 }, bus);
            store.theme = "dark";
            store.tabCount = 4;
            store.tabCount = 4; // unchanged -> no event
            JSON.stringify({ state: { theme: store.theme, tabCount: store.tabCount }, changes });
            "#,
        )
        .unwrap();

    assert_eq!(
        out,
        r#"{"state":{"theme":"dark","tabCount":4},"changes":["theme:light->dark","tabCount:1->4"]}"#
    );
}

#[test]
fn realworld_json_feed_pipeline_and_url_regex() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
            const rawJson = JSON.stringify({
                feed: [
                    { id: "v1", title: "Rust Browser Engine", views: 42000, url: "https://example.com/watch?v=abc_123&utm_source=x" },
                    { id: "v2", title: "Ad Promo", views: 999999, sponsored: true, url: "https://ads.example.com/click" },
                    { id: "v3", title: "Kestrel JS VM", views: 88000, url: "https://example.com/watch?v=kestrel99" }
                ]
            });
            const data = JSON.parse(rawJson);
            const cleaned = data.feed
                .filter(item => !item.sponsored)
                .sort((a, b) => b.views - a.views)
                .map(({ id, title, url }) => {
                    const m = url.match(/[?&]v=([a-zA-Z0-9_]+)/);
                    return { id, title: title.toUpperCase(), videoId: m ? m[1] : null };
                });
            JSON.stringify(cleaned);
            "#,
        )
        .unwrap();

    assert_eq!(
        out,
        r#"[{"id":"v3","title":"KESTREL JS VM","videoId":"kestrel99"},{"id":"v1","title":"RUST BROWSER ENGINE","videoId":"abc_123"}]"#
    );
}

#[test]
fn host_dom_reentrant_callback_and_accessors() {
    struct MockDom {
        title: String,
        clicks: usize,
        listener: Option<JsValue>,
    }

    let mut engine = JsEngine::new();
    engine.set_host_data(MockDom {
        title: "Initial".to_owned(),
        clicks: 0,
        listener: None,
    });

    let doc = engine.alloc_host_object(1, 0, None).unwrap();
    engine
        .define_accessor(
            doc,
            "title",
            0,
            Some(|eng, _, _, _| {
                let t = eng.host_data::<MockDom>().unwrap().title.clone();
                eng.alloc_string_val(t)
            }),
            Some(|eng, _, args, _| {
                let s = eng.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
                eng.host_data_mut::<MockDom>().unwrap().title = s;
                Ok(JsValue::UNDEFINED)
            }),
        )
        .unwrap();

    engine
        .define_method(doc, "onClick", 1, |eng, _, args, _| {
            let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
            if let Some(oid) = cb.as_obj_id() {
                eng.add_gc_root(oid);
            }
            eng.host_data_mut::<MockDom>().unwrap().listener = Some(cb);
            Ok(JsValue::UNDEFINED)
        })
        .unwrap();

    engine
        .define_method(doc, "triggerClick", 0, |eng, _, _, _| {
            let cb = eng.host_data::<MockDom>().unwrap().listener;
            if let Some(f) = cb {
                eng.host_data_mut::<MockDom>().unwrap().clicks += 1;
                eng.call_value(f, JsValue::UNDEFINED, &[])?;
            }
            Ok(JsValue::UNDEFINED)
        })
        .unwrap();

    let key = engine.interner.intern("document");
    let global = engine.global;
    engine.define_own_data(global, key, JsValue::from_obj_id(doc), PropFlags::DATA_DEFAULT);

    let out = engine
        .eval_to_string(
            r#"
            document.onClick(() => {
                document.title = "Clicked!";
            });
            document.triggerClick();
            document.title;
            "#,
        )
        .unwrap();

    assert_eq!(out, "Clicked!");
    assert_eq!(engine.host_data::<MockDom>().unwrap().clicks, 1);
}
