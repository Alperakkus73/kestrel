use kestrel_js::{JsEngine, JsError};

fn eval_str(src: &str) -> String {
    let mut engine = JsEngine::new();
    engine
        .eval_to_string(src)
        .unwrap_or_else(|e| panic!("JS eval failed for:\n{src}\nError: {}", engine.format_error(&e)))
}

#[test]
fn nan_boxing_numbers_and_coercions() {
    assert_eq!(eval_str("1 + 2 * 3"), "7");
    assert_eq!(eval_str("2 ** 10"), "1024");
    assert_eq!(eval_str("2147483647 + 1"), "2147483648"); // i32 overflow -> f64
    assert_eq!(eval_str("Object.is(-0, +0)"), "false");
    assert_eq!(eval_str("-0 === +0"), "true");
    assert_eq!(eval_str("NaN === NaN"), "false");
    assert_eq!(eval_str("Object.is(NaN, NaN)"), "true");
    assert_eq!(eval_str("typeof null"), "object");
    assert_eq!(eval_str("typeof undefined"), "undefined");
    assert_eq!(eval_str("typeof nonExistentVar"), "undefined");
    assert_eq!(eval_str("(5 & 3) + (5 | 2) + (5 ^ 3) + (1 << 4) + (-1 >>> 24)"), "285");
    assert_eq!(eval_str("null == undefined && null !== undefined"), "true");
    assert_eq!(eval_str("'42' == 42 && '42' !== 42"), "true");
    assert_eq!(eval_str("1_000_000 + 0xff + 0b1010 + 0o10"), "1000273");
}

#[test]
fn closures_hoisting_and_for_let_capture() {
    let res = eval_str(
        r#"
        const early = add(20, 22);
        function add(a, b) { return a + b; }

        function makeCounter(start) {
            let n = start;
            return () => ++n;
        }
        const c = makeCounter(10);
        const seq = [c(), c(), c()];

        const fns = [];
        for (let i = 0; i < 5; i++) {
            fns.push(() => i * 2);
        }
        const captured = fns.map(fn => fn());

        JSON.stringify({ early, seq, captured });
        "#,
    );
    assert_eq!(
        res,
        r#"{"early":42,"seq":[11,12,13],"captured":[0,2,4,6,8]}"#
    );
}

#[test]
fn destructuring_spread_rest_and_defaults() {
    let res = eval_str(
        r#"
        const [a, , b = 99, ...restArr] = [1, 2, undefined, 4, 5];
        const { x, y: renamed, z = 7, ...restObj } = { x: 10, y: 20, k1: 1, k2: 2 };
        const merged = { ...restObj, a, b, x, renamed, z };
        function sum(first = 1, ...nums) {
            return nums.reduce((acc, v) => acc + v, first);
        }
        const spreadCall = sum(...[5, ...restArr]);
        let p = 1, q = 2;
        [p, q] = [q, p];
        JSON.stringify({ merged, spreadCall, p, q });
        "#,
    );
    assert_eq!(
        res,
        r#"{"merged":{"k1":1,"k2":2,"a":1,"b":99,"x":10,"renamed":20,"z":7},"spreadCall":14,"p":2,"q":1}"#
    );
}

#[test]
fn optional_chaining_nullish_and_logical_assign() {
    let res = eval_str(
        r#"
        const obj = { a: { b: { c: 42 }, fn: (x) => x + 1 } };
        const v1 = obj?.a?.b?.c;
        const v2 = obj?.missing?.b?.c ?? "fallback";
        const v3 = obj?.a?.fn?.(9);
        const v4 = obj?.a?.nope?.(9) ?? "none";
        let x = 0;
        x ??= 10;
        let y = null;
        y ??= 20;
        let z = 0;
        z ||= 30;
        let w = 5;
        w &&= 40;
        JSON.stringify([v1, v2, v3, v4, x, y, z, w]);
        "#,
    );
    assert_eq!(res, r#"[42,"fallback",10,"none",0,20,30,40]"#);
}

#[test]
fn classes_inheritance_super_getters_setters_and_fields() {
    let res = eval_str(
        r#"
        class Animal {
            species = "generic";
            static kingdom = "Animalia";
            constructor(name) {
                this.name = name;
            }
            speak() {
                return `${this.name} makes a noise`;
            }
        }
        class Dog extends Animal {
            #unused_note = 0;
            constructor(name, breed) {
                super(name);
                this.breed = breed;
                this._energy = 5;
            }
            get energy() { return this._energy; }
            set energy(v) { this._energy = Math.max(0, v); }
            speak() {
                return `${super.speak()} -> Woof (${this.breed})`;
            }
            static create(name) { return new Dog(name, "Husky"); }
        }
        const d = Dog.create("Kestrel");
        d.energy = -10;
        const e1 = d.energy;
        d.energy = 12;
        JSON.stringify({
            spoke: d.speak(),
            isDog: d instanceof Dog,
            isAnimal: d instanceof Animal,
            kingdom: Dog.kingdom,
            e1,
            e2: d.energy,
        });
        "#,
    );
    assert_eq!(
        res,
        r#"{"spoke":"Kestrel makes a noise -> Woof (Husky)","isDog":true,"isAnimal":true,"kingdom":"Animalia","e1":0,"e2":12}"#
    );
}

#[test]
fn exceptions_try_catch_finally_and_runtime_errors() {
    let res = eval_str(
        r#"
        const trace = [];
        try {
            trace.push("try1");
            const n = null;
            n.boom();
        } catch (e) {
            trace.push("catch1:" + e.name);
        } finally {
            trace.push("finally1");
        }

        try {
            try {
                throw new RangeError("bad range");
            } catch {
                trace.push("catch2");
                throw "rethrow";
            } finally {
                trace.push("finally2");
            }
        } catch (outer) {
            trace.push("outer:" + outer);
        }
        trace.join("|");
        "#,
    );
    assert_eq!(res, "try1|catch1:TypeError|finally1|catch2|finally2|outer:rethrow");
}

#[test]
fn control_flow_switch_for_in_for_of_labels() {
    let res = eval_str(
        r#"
        let sw = "";
        for (let i = 0; i < 4; i++) {
            switch (i) {
                case 0: sw += "a"; break;
                case 1: sw += "b";
                case 2: sw += "c"; break;
                default: sw += "d";
            }
        }

        const keys = [];
        for (const k in { alpha: 1, beta: 2, gamma: 3 }) keys.push(k);

        const customIter = {
            [Symbol.iterator]() {
                let n = 1;
                return {
                    next() {
                        return n <= 3 ? { value: n++ * 10, done: false } : { done: true };
                    }
                };
            }
        };
        const iterVals = [];
        for (const v of customIter) iterVals.push(v);

        let labeledCount = 0;
        outer: for (let i = 0; i < 5; i++) {
            for (let j = 0; j < 5; j++) {
                if (j === 2) continue outer;
                if (i === 3) break outer;
                labeledCount++;
            }
        }
        JSON.stringify({ sw, keys, iterVals, labeledCount });
        "#,
    );
    assert_eq!(
        res,
        r#"{"sw":"abccd","keys":["alpha","beta","gamma"],"iterVals":[10,20,30],"labeledCount":6}"#
    );
}

#[test]
fn promises_microtasks_and_async_await() {
    let res = eval_str(
        r#"
        const log = [];
        Promise.resolve(10)
            .then(v => v * 2)
            .then(v => { log.push("p:" + v); return v + 1; })
            .finally(() => log.push("fin"));

        async function compute() {
            const a = await Promise.resolve(20);
            const b = await Promise.all([Promise.resolve(1), Promise.resolve(2), 3]);
            return a + b.reduce((s, x) => s + x, 0);
        }

        let asyncResult = 0;
        compute().then(r => { asyncResult = r; });

        queueMicrotask(() => log.push("qm"));
        "#
    );
    assert_eq!(res, "undefined");

    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
            const log = [];
            async function run() {
                const nums = await Promise.all([
                    Promise.resolve(10),
                    new Promise(r => r(25)),
                    7
                ]);
                let caught = "";
                try {
                    await Promise.reject("err_boom");
                } catch (e) {
                    caught = e;
                }
                const settled = await Promise.allSettled([Promise.resolve("ok"), Promise.reject("no")]);
                log.push(nums.reduce((a, b) => a + b, 0));
                log.push(caught);
                log.push(settled.map(s => s.status).join(","));
            }
            run();
            "#,
        )
        .unwrap();
    let _ = out;
    let final_log = engine.eval_to_string("JSON.stringify(log)").unwrap();
    assert_eq!(final_log, r#"[42,"err_boom","fulfilled,rejected"]"#);
}

#[test]
fn builtins_array_string_regexp_json_map_set_proxy() {
    let res = eval_str(
        r#"
        // Array + sort + flatMap
        const arr = [5, 1, 9, 3].sort((a, b) => a - b);
        const flat = [[1, 2], [3, [4]]].flat(2);
        const fm = [1, 2, 3].flatMap(x => [x, x * 10]);

        // String + RegExp + capture replacement
        const re = /(\w+)=(\d+)/g;
        const replaced = "a=1 b=22".replace(re, "$1:$2");
        const matched = "foo123bar456".match(/\d+/g);
        const splitRes = "one,  two;three".split(/[,;\s]+/);

        // Map & Set
        const m = new Map([["a", 1], ["b", 2]]);
        m.set("a", 10);
        const s = new Set([1, 2, 2, 3]);

        // Proxy + Reflect
        const target = { count: 1 };
        const proxy = new Proxy(target, {
            get(t, k) {
                return k === "double" ? t.count * 2 : Reflect.get(t, k);
            },
            set(t, k, v) {
                return Reflect.set(t, k, v + 1);
            }
        });
        proxy.count = 4;

        // JSON cycle detection
        const cyc = {};
        cyc.self = cyc;
        let cycErr = false;
        try { JSON.stringify(cyc); } catch (e) { cycErr = e.name === "TypeError"; }

        // Template literals with nested interpolation + regex after return
        function isDigits(str) { return /^\d+$/.test(str); }
        const tpl = `ok:${`${arr.join("-")}`}:${isDigits("987")}`;

        JSON.stringify({
            arr, flat, fm, replaced, matched, splitRes,
            mapA: m.get("a"), mapSize: m.size,
            setSize: s.size, setHas2: s.has(2),
            proxyCount: proxy.count, proxyDouble: proxy.double,
            cycErr, tpl,
            uri: decodeURIComponent(encodeURIComponent("kestrel browser & js=100%")),
        });
        "#,
    );
    assert_eq!(
        res,
        r#"{"arr":[1,3,5,9],"flat":[1,2,3,4],"fm":[1,10,2,20,3,30],"replaced":"a:1 b:22","matched":["123","456"],"splitRes":["one","two","three"],"mapA":10,"mapSize":2,"setSize":3,"setHas2":true,"proxyCount":5,"proxyDouble":10,"cycErr":true,"tpl":"ok:1-3-5-9:true","uri":"kestrel browser & js=100%"}"#
    );
}

#[test]
fn function_call_apply_bind_and_object_static_methods() {
    let res = eval_str(
        r#"
        function greet(prefix, suffix) {
            return `${prefix} ${this.name}${suffix}`;
        }
        const ctx = { name: "Kestrel" };
        const a = greet.call(ctx, "Hi", "!");
        const b = greet.apply(ctx, ["Hello", "?"]);
        const bound = greet.bind(ctx, "Hey");
        const c = bound("!!");

        const obj = Object.fromEntries([["x", 1], ["y", 2]]);
        const frozen = Object.freeze({ val: 10 });
        frozen.val = 99;
        const getterObj = {};
        Object.defineProperty(getterObj, "computed", {
            get() { return 7 * 6; },
            enumerable: true,
            configurable: true,
        });
        JSON.stringify({
            a, b, c,
            entries: Object.entries(obj),
            frozenVal: frozen.val,
            isFrozen: Object.isFrozen(frozen),
            computed: getterObj.computed,
        });
        "#,
    );
    assert_eq!(
        res,
        r#"{"a":"Hi Kestrel!","b":"Hello Kestrel?","c":"Hey Kestrel!!","entries":[["x",1],["y",2]],"frozenVal":10,"isFrozen":true,"computed":42}"#
    );
}

#[test]
fn syntax_error_is_reported_cleanly() {
    let mut engine = JsEngine::new();
    let err = engine.eval("function (broken {").unwrap_err();
    assert!(matches!(err, JsError::SyntaxError(_)));
}
