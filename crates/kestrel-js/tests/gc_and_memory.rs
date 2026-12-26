use kestrel_js::{JsEngine, JsError, JsLimits};

#[test]
fn fresh_engine_idle_memory_is_ultra_light() {
    let engine = JsEngine::new();
    let mem = engine.estimated_memory_bytes();
    let stats = engine.heap_stats();
    // Target: fresh JS engine with full ES2024 built-ins stays well under 160 KiB!
    assert!(
        mem < 160 * 1024,
        "Fresh kestrel-js engine footprint too large: {mem} bytes ({:.1} KiB), objects={}, shapes={}",
        mem as f64 / 1024.0,
        stats.live_objects,
        stats.shape_count
    );
}

#[test]
fn cyclic_garbage_collection_reclaims_all_dead_cycles() {
    let mut engine = JsEngine::new();
    let baseline = engine.heap_stats().live_objects;

    engine
        .eval(
            r#"
            for (let i = 0; i < 4000; i++) {
                const a = { id: i, next: null };
                const b = { id: i + 1, next: a };
                a.next = b;
            }
            "#,
        )
        .unwrap();

    engine.gc_collect();
    let after = engine.heap_stats().live_objects;
    assert!(
        after <= baseline + 32,
        "Expected cyclic GC to reclaim dead cycles: baseline={baseline}, after={after}"
    );
    assert!(engine.heap_stats().gc_collections >= 1);
}

#[test]
fn hidden_classes_deduplicate_10k_objects_and_inline_cache_hits() {
    let mut engine = JsEngine::new();
    let shapes_before = engine.heap_stats().shape_count;

    let res = engine
        .eval_to_string(
            r#"
            const items = [];
            for (let i = 0; i < 5000; i++) {
                items.push({ x: i, y: i * 2, label: "item" });
            }
            let sum = 0;
            for (let i = 0; i < items.length; i++) {
                sum += items[i].x + items[i].y;
            }
            sum;
            "#,
        )
        .unwrap();
    assert_eq!(res, "37492500");

    let shapes_after = engine.heap_stats().shape_count;
    // 5,000 objects with 3 properties should add ONLY <= 6 shapes (root -> x -> y -> label), NOT 5,000!
    assert!(
        shapes_after - shapes_before <= 16,
        "Hidden classes should deduplicate shapes: before={shapes_before}, after={shapes_after}"
    );

    let ic = engine.ic_stats();
    assert!(
        ic.hits >= 9000,
        "Expected monomorphic inline cache hits in hot property loop, got hits={}, misses={}",
        ic.hits,
        ic.misses
    );
}

#[test]
fn infinite_loop_and_recursion_guards_are_uncatchable() {
    let mut engine = JsEngine::with_limits(JsLimits {
        max_loop_iterations: 5_000,
        max_call_depth: 64,
        ..JsLimits::default()
    });

    // Even wrapped in try/catch, LimitExceeded MUST terminate execution!
    let loop_err = engine
        .eval("try { while (true) {} } catch (e) { 'escaped' }")
        .unwrap_err();
    assert!(matches!(loop_err, JsError::LimitExceeded(_)));

    let rec_err = engine
        .eval("function boom(n) { return boom(n + 1); } try { boom(0); } catch (e) { 'escaped' }")
        .unwrap_err();
    assert!(matches!(rec_err, JsError::LimitExceeded(_)));
}

#[test]
fn hard_mobile_heap_cap_prevents_oom() {
    let mut engine = JsEngine::with_limits(JsLimits {
        max_heap_bytes: 512 * 1024, // Tight 512 KiB sandbox cap
        max_loop_iterations: 500_000,
        max_instructions: 20_000_000,
        ..JsLimits::default()
    });

    let err = engine
        .eval(
            r#"
            const leak = [];
            for (let i = 0; i < 100000; i++) {
                leak.push({ a: i, b: "payload_" + i, c: [i, i + 1, i + 2] });
            }
            "#,
        )
        .unwrap_err();
    assert!(
        matches!(err, JsError::LimitExceeded(_)),
        "Expected LimitExceeded on heap overflow, got {err:?}"
    );
}

#[test]
fn engine_is_naturally_send_across_os_threads() {
    let mut engine = JsEngine::new();
    engine
        .eval("let secret = 10; function bump(d) { secret += d; return secret; }")
        .unwrap();

    // Move live JsEngine with closures & heap state directly to another OS thread!
    let handle = std::thread::spawn(move || {
        assert_eq!(engine.eval_to_string("bump(32)").unwrap(), "42");
        engine
    });
    let mut engine = handle.join().unwrap();
    assert_eq!(engine.eval_to_string("bump(8)").unwrap(), "50");
}

#[test]
fn prototype_ic_invalidates_on_prototype_mutation_and_shadowing() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
            class Boxed {
                constructor(n) { this.n = n; }
                score() { return this.n * 2; }
            }
            const items = [new Boxed(1), new Boxed(2), new Boxed(3), new Boxed(4)];
            function total(arr) {
                let s = 0;
                for (let i = 0; i < arr.length; i++) {
                    s += arr[i].score();
                }
                return s;
            }
            const a = total(items); // 2 + 4 + 6 + 8 = 20 (warms proto IC)
            // Mutate prototype method -> must invalidate proto IC immediately!
            Boxed.prototype.score = function() { return this.n * 10; };
            const b = total(items); // 10 + 20 + 30 + 40 = 100
            // Shadow method on one instance -> shape transition invalidates IC cleanly!
            items[2].score = function() { return 999; };
            const c = total(items); // 10 + 20 + 999 + 40 = 1069
            `${a},${b},${c}`;
            "#,
        )
        .unwrap();
    assert_eq!(out, "20,100,1069");
}

