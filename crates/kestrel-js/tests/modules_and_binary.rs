use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kestrel_js::{JsEngine, JsError, JsValue, ModuleLoader};

#[test]
fn array_buffer_and_all_nine_typed_arrays() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
        const buf = new ArrayBuffer(16);
        const u8 = new Uint8Array(buf);
        u8.set([1, 2, 3, 4, 255, 128, 0, 1]);
        const i8 = new Int8Array(buf, 4, 2); // aliases bytes 4..6 -> [-1, -128]
        const u16 = new Uint16Array(buf, 0, 2); // little-endian [0x0201, 0x0403] = [513, 1027]
        const i16 = new Int16Array([-32768, 32767]);
        const i32 = new Int32Array([-1000000, 1000000]);
        const u32 = new Uint32Array([0xffffffff, 42]);
        const f32 = new Float32Array([1.5, -2.25]);
        const f64 = new Float64Array([Math.PI, -0.5]);

        // Uint8ClampedArray ES2024 round-half-to-even + clamping
        const clamped = new Uint8ClampedArray([-10, 0.5, 1.5, 2.5, 3.5, 300]);

        const sub = u8.subarray(1, 4);
        sub[0] = 99; // mutates underlying buf!
        const sliced = u8.slice(0, 4);
        sliced[0] = 77; // independent copy!

        const mapped = new Int32Array([1, 2, 3, 4]).map(x => x * 10);
        const filtered = mapped.filter(x => x >= 20);
        const sum = filtered.reduce((acc, x) => acc + x, 0);
        const sorted = new Float64Array([10, 2, 30, 1]).sort();
        const spread = [...new Uint8Array([7, 8, 9])];

        JSON.stringify({
            byteLength: buf.byteLength,
            isViewU8: ArrayBuffer.isView(u8),
            isViewBuf: ArrayBuffer.isView(buf),
            i8: [...i8],
            u16: [...u16],
            i16: [...i16],
            i32: [...i32],
            u32: [...u32],
            f32: [...f32],
            f64_1: f64[1],
            clamped: [...clamped],
            aliased: u8[1],
            copiedUnchanged: u8[0],
            sum,
            sorted: [...sorted],
            spread,
            bpe: [
                Int8Array.BYTES_PER_ELEMENT,
                Uint16Array.BYTES_PER_ELEMENT,
                Int32Array.BYTES_PER_ELEMENT,
                Float64Array.BYTES_PER_ELEMENT,
            ],
            fromOf: [...Uint8Array.from([10, 20], x => x + 1), ...Uint8Array.of(5, 6)],
            atIncIdx: [u8.at(-1), u8.includes(99), u8.indexOf(99)],
        });
        "#,
        )
        .expect("typed array suite should run");

    assert_eq!(
        out,
        r#"{"byteLength":16,"isViewU8":true,"isViewBuf":false,"i8":[-1,-128],"u16":[25345,1027],"i16":[-32768,32767],"i32":[-1000000,1000000],"u32":[4294967295,42],"f32":[1.5,-2.25],"f64_1":-0.5,"clamped":[0,0,2,2,4,255],"aliased":99,"copiedUnchanged":1,"sum":90,"sorted":[1,2,10,30],"spread":[7,8,9],"bpe":[1,2,4,8],"fromOf":[11,21,5,6],"atIncIdx":[0,true,1]}"#
    );
}

#[test]
fn data_view_endianness_and_bounds() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
        const buf = new ArrayBuffer(16);
        const dv = new DataView(buf, 2, 12);
        dv.setUint16(0, 0x1234, false); // big-endian
        dv.setUint16(2, 0x1234, true);  // little-endian
        dv.setInt32(4, -0x01020304, false);
        dv.setFloat32(8, 3.5, true);
        let oobThrown = false;
        try {
            dv.getUint32(10);
        } catch (e) {
            oobThrown = e.name === "RangeError";
        }
        JSON.stringify({
            be16: dv.getUint16(0, false),
            be16AsLe: dv.getUint16(0, true),
            le16: dv.getUint16(2, true),
            i32: dv.getInt32(4, false),
            f32: dv.getFloat32(8, true),
            byteOffset: dv.byteOffset,
            byteLength: dv.byteLength,
            isView: ArrayBuffer.isView(dv),
            oobThrown,
        });
        "#,
        )
        .expect("DataView suite should run");

    assert_eq!(
        out,
        r#"{"be16":4660,"be16AsLe":13330,"le16":4660,"i32":-16909060,"f32":3.5,"byteOffset":2,"byteLength":12,"isView":true,"oobThrown":true}"#
    );
}

#[test]
fn text_encoder_and_decoder_utf8_roundtrip() {
    let mut engine = JsEngine::new();
    let out = engine
        .eval_to_string(
            r#"
        const enc = new TextEncoder();
        const dec = new TextDecoder();
        const text = "Kestrel 🚀 ışık ğüşıöç";
        const bytes = enc.encode(text);
        const decoded = dec.decode(bytes);
        const fromBuf = dec.decode(bytes.buffer);
        const dest = new Uint8Array(7);
        const stats = enc.encodeInto("Merhaba dünya", dest);
        JSON.stringify({
            encoding: enc.encoding,
            decEncoding: dec.encoding,
            match: decoded === text,
            matchBuf: fromBuf === text,
            byteLen: bytes.length,
            intoRead: stats.read,
            intoWritten: stats.written,
            intoStr: dec.decode(dest),
        });
        "#,
        )
        .expect("TextEncoder/TextDecoder suite should run");

    assert_eq!(
        out,
        r#"{"encoding":"utf-8","decEncoding":"utf-8","match":true,"matchBuf":true,"byteLen":33,"intoRead":7,"intoWritten":7,"intoStr":"Merhaba"}"#
    );
}

#[test]
fn es_modules_live_bindings_reexports_circular_and_import_meta() {
    let mut engine = JsEngine::new();

    engine.register_module(
        "https://app.kestrel/lib/counter.mjs",
        r#"
        export let count = 10;
        export function inc(by = 1) {
            count += by;
            return count;
        }
        export default "COUNTER_DEFAULT";
        globalThis.__counterLoads = (globalThis.__counterLoads || 0) + 1;
        "#,
    );

    engine.register_module(
        "https://app.kestrel/lib/barrel.mjs",
        r#"
        export * from "./counter.mjs";
        export { count as aliasedCount, default as counterLabel } from "./counter.mjs";
        export * as counterNs from "./counter.mjs";
        export const barrelUrl = import.meta.url;
        "#,
    );

    engine.register_module(
        "https://app.kestrel/circ/a.mjs",
        r#"
        import { fromB } from "./b.mjs";
        export function fromA(n) {
            return n <= 0 ? "done" : "A->" + fromB(n - 1);
        }
        "#,
    );

    engine.register_module(
        "https://app.kestrel/circ/b.mjs",
        r#"
        import { fromA } from "./a.mjs";
        export function fromB(n) {
            return n <= 0 ? "done" : "B->" + fromA(n - 1);
        }
        "#,
    );

    let ns = engine
        .eval_module(
            "https://app.kestrel/src/main.mjs",
            r#"
        import defLabel, { count, inc } from "../lib/counter.mjs";
        import * as barrel from "../lib/barrel.mjs";
        import { fromA } from "../circ/a.mjs";

        const before = [count, barrel.count, barrel.aliasedCount, barrel.counterNs.count];
        inc(5);
        const after = [count, barrel.count, barrel.aliasedCount, barrel.counterNs.count];

        let mutateThrew = false;
        try {
            count = 999;
        } catch (e) {
            mutateThrew = e.name === "TypeError";
        }

        const isolated = 42;
        export const summary = JSON.stringify({
            defLabel,
            barrelHasDefault: "default" in barrel,
            counterLabel: barrel.counterLabel,
            before,
            after,
            mutateThrew,
            circ: fromA(3),
            loads: globalThis.__counterLoads,
            leaked: typeof globalThis.isolated,
            topThis: typeof this,
            typeofImport: typeof count,
            myUrl: import.meta.url,
            barrelUrl: barrel.barrelUrl,
        });
        "#,
        )
        .expect("ES module graph should evaluate cleanly");

    let key = engine.interner.intern("summary");
    let val = engine
        .get_property(JsValue::from_obj_id(ns), key)
        .expect("summary export should exist");
    let out = engine.value_to_string(val);

    assert_eq!(
        out,
        r#"{"defLabel":"COUNTER_DEFAULT","barrelHasDefault":false,"counterLabel":"COUNTER_DEFAULT","before":[10,10,10,10],"after":[15,15,15,15],"mutateThrew":true,"circ":"A->B->A->done","loads":1,"leaked":"undefined","topThis":"undefined","typeofImport":"number","myUrl":"https://app.kestrel/src/main.mjs","barrelUrl":"https://app.kestrel/lib/barrel.mjs"}"#
    );
}

#[test]
fn dynamic_import_and_custom_module_loader() {
    struct MapLoader {
        files: HashMap<String, String>,
        loads: Arc<AtomicUsize>,
    }

    impl ModuleLoader for MapLoader {
        fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String> {
            Ok(kestrel_js::module::resolve_specifier(referrer, specifier))
        }
        fn load(&self, resolved_specifier: &str) -> Result<String, String> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            self.files
                .get(resolved_specifier)
                .cloned()
                .ok_or_else(|| format!("404 {resolved_specifier}"))
        }
    }

    let loads = Arc::new(AtomicUsize::new(0));
    let mut files = HashMap::new();
    files.insert(
        "https://cdn.kestrel/pkg/math.mjs".to_owned(),
        "export const mul = (a, b) => a * b; export default 7;".to_owned(),
    );

    let mut engine = JsEngine::new();
    engine.set_module_loader(Box::new(MapLoader {
        files,
        loads: Arc::clone(&loads),
    }));

    engine
        .eval(
            r#"
        globalThis.res = "";
        async function run() {
            const m = await import("https://cdn.kestrel/pkg/math.mjs");
            const m2 = await import("https://cdn.kestrel/pkg/math.mjs");
            let missingErr = "";
            try {
                await import("https://cdn.kestrel/pkg/nope.mjs");
            } catch (e) {
                missingErr = String(e.message);
            }
            globalThis.res = JSON.stringify({
                prod: m.mul(m.default, 6),
                sameNs: m === m2,
                missing: missingErr.includes("404"),
            });
        }
        run();
        "#,
        )
        .expect("dynamic import script should succeed");

    let out = engine
        .eval_to_string("globalThis.res")
        .expect("res should exist");
    assert_eq!(out, r#"{"prod":42,"sameNs":true,"missing":true}"#);
    // math.mjs loaded once (cached on 2nd import) + nope.mjs attempted once = 2
    assert_eq!(loads.load(Ordering::SeqCst), 2);
}

#[test]
fn static_import_and_export_rejected_in_classic_script() {
    let mut engine = JsEngine::new();
    assert!(matches!(
        engine.eval("import x from './a.js';"),
        Err(JsError::SyntaxError(_))
    ));
    assert!(matches!(
        engine.eval("export const x = 1;"),
        Err(JsError::SyntaxError(_))
    ));
}
