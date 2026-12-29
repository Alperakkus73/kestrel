use kestrel_js::JsEngine;

#[test]
fn weak_map_and_weak_set_semantics_and_ephemeron_gc() {
    let mut engine = JsEngine::new();
    // Idle memory invariant must stay well under 160 KiB.
    assert!(
        engine.estimated_memory_bytes() < 160 * 1024,
        "kestrel-js idle VM grew above 160 KiB: {} bytes",
        engine.estimated_memory_bytes()
    );

    let res = engine
        .eval(
            r#"
            const wm = new WeakMap();
            const k1 = { id: 1 };
            const k2 = { id: 2 };
            wm.set(k1, "alpha").set(k2, 42);
            const ok1 = wm.has(k1) && wm.get(k1) === "alpha" && wm.get(k2) === 42;
            const del = wm.delete(k1) && !wm.has(k1) && wm.get(k1) === undefined;

            let threwMap = false;
            try { wm.set(123, "bad"); } catch (e) { threwMap = e instanceof TypeError; }

            const ws = new WeakSet([k1, k2]);
            const ok2 = ws.has(k1) && ws.has(k2) && !ws.has({}) && ws.delete(k2) && !ws.has(k2);
            let threwSet = false;
            try { ws.add("primitive"); } catch (e) { threwSet = e instanceof TypeError; }

            const tags = Object.prototype.toString.call(wm) + "|" + Object.prototype.toString.call(ws);
            [ok1, del, threwMap, ok2, threwSet, tags].join(",");
            "#,
        )
        .expect("WeakMap/WeakSet eval");
    assert_eq!(
        engine.value_to_string(res),
        "true,true,true,true,true,[object WeakMap]|[object WeakSet]"
    );

    // Ephemeron GC check: temporary object keys inserted into WeakMap/WeakSet must be collected.
    engine
        .eval(
            r#"
            var globalWm = new WeakMap();
            var globalWs = new WeakSet();
            for (let i = 0; i < 64; i++) {
                let tmp = { n: i };
                globalWm.set(tmp, { payload: "temp-" + i });
                globalWs.add(tmp);
            }
            "#,
        )
        .expect("populate ephemeral keys");
    let before_gc = engine.heap_stats().live_objects;
    engine.gc_collect();
    let after_gc = engine.heap_stats().live_objects;
    assert!(
        after_gc + 64 <= before_gc,
        "ephemeron GC must collect unreachable WeakMap/WeakSet keys & values (before={before_gc}, after={after_gc})"
    );
}
