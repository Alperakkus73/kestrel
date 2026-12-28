//! Offline TC39 Test262-Format Conformance Regression Suite for `kestrel-js`.
//!
//! Uses the exact same YAML frontmatter parser, `sta.js` + `assert.js` harness, dual
//! sloppy/strict execution, `$262` host API, `$DONE` async protocol, and negative-test
//! validation as `kestrel-test262` against the official `tc39/test262` repository.

use kestrel_js::test262::{parse_frontmatter, run_test262_source, HarnessCache, Test262Outcome};

fn assert_t262_pass(name: &str, src: &str) {
    let harness = HarnessCache::builtin_minimal();
    let outcome = run_test262_source(src, name, &harness, None);
    assert_eq!(outcome, Test262Outcome::Pass, "Test262 case '{name}' failed");
}

#[test]
fn test262_frontmatter_parser_handles_inline_and_block_yaml() {
    let meta = parse_frontmatter(
        r#"/*---
description: Sample negative strict async module test
flags: [onlyStrict, async, module]
includes:
  - propertyHelper.js
  - compareArray.js
negative:
  phase: runtime
  type: TypeError
features: [TypedArray]
---*/
"#,
    );
    assert!(meta.flags.only_strict);
    assert!(meta.flags.is_async);
    assert!(meta.flags.module);
    assert!(!meta.flags.raw);
    assert_eq!(meta.includes, vec!["propertyHelper.js", "compareArray.js"]);
    assert_eq!(meta.features, vec!["TypedArray"]);
    let neg = meta.negative.expect("negative block");
    assert_eq!(neg.phase, "runtime");
    assert_eq!(neg.error_type, "TypeError");
}

#[test]
fn test262_language_types_operators_and_coercions() {
    assert_t262_pass(
        "language/types/same-value-zero-and-nan.js",
        r#"/*---
description: SameValue distinguishes +0/-0 and equates NaN with NaN
---*/
assert.sameValue(NaN, NaN);
assert.notSameValue(+0, -0);
assert.sameValue(typeof undefined, "undefined");
assert.sameValue(typeof null, "object");
assert.sameValue(typeof true, "boolean");
assert.sameValue(typeof 42, "number");
assert.sameValue(typeof "hi", "string");
assert.sameValue(typeof (() => {}), "function");
assert.sameValue(null == undefined, true);
assert.sameValue(null === undefined, false);
assert.sameValue("5" - 2, 3);
assert.sameValue("5" + 2, "52");
assert.sameValue(2 ** 10, 1024);
"#,
    );
}

#[test]
fn test262_block_scope_closures_and_loops() {
    assert_t262_pass(
        "language/block-scope/for-let-per-iteration-binding.js",
        r#"/*---
description: Per-iteration lexical environment for `for (let ...)` loops
---*/
const fns = [];
for (let i = 0; i < 5; i++) {
    fns.push(() => i * i);
}
assert.sameValue(fns[0](), 0);
assert.sameValue(fns[3](), 9);
assert.sameValue(fns[4](), 16);

let x = "outer";
{
    let x = "inner";
    assert.sameValue(x, "inner");
}
assert.sameValue(x, "outer");
"#,
    );
}

#[test]
fn test262_negative_parse_and_runtime_errors() {
    assert_t262_pass(
        "language/negative/parse-static-import-in-script.js",
        r#"/*---
description: Static import declaration is a SyntaxError in classic Script goal
negative:
  phase: parse
  type: SyntaxError
---*/
import x from "./other.js";
"#,
    );

    assert_t262_pass(
        "language/negative/runtime-typeerror-call-non-function.js",
        r#"/*---
description: Calling a non-callable number throws TypeError at runtime
negative:
  phase: runtime
  type: TypeError
---*/
const notFn = 123;
notFn();
"#,
    );

    assert_t262_pass(
        "language/negative/runtime-rangeerror-array-length.js",
        r#"/*---
description: Negative ArrayBuffer byteLength throws RangeError
negative:
  phase: runtime
  type: RangeError
---*/
new ArrayBuffer(-1);
"#,
    );
}

#[test]
fn test262_async_promise_and_done_callback() {
    assert_t262_pass(
        "built-ins/Promise/async-chain-order.js",
        r#"/*---
description: Promise chaining and async/await resolve in microtask order and invoke $DONE
flags: [async]
---*/
async function compute() {
    const a = await Promise.resolve(20);
    const b = await Promise.resolve(22);
    return a + b;
}
compute().then((val) => {
    assert.sameValue(val, 42);
    $DONE();
}, $DONE);
"#,
    );
}

#[test]
fn test262_typed_array_and_dataview_conformance() {
    assert_t262_pass(
        "built-ins/TypedArray/clamped-and-dataview.js",
        r#"/*---
description: TypedArray clamping, subarrays, DataView endianness, and $262.gc safety
---*/
const u8c = new Uint8ClampedArray([-5, 0.5, 1.5, 2.5, 3.5, 999]);
assert.sameValue(u8c[0], 0);
assert.sameValue(u8c[1], 0);
assert.sameValue(u8c[2], 2);
assert.sameValue(u8c[3], 2);
assert.sameValue(u8c[4], 4);
assert.sameValue(u8c[5], 255);

const buf = new ArrayBuffer(8);
const dv = new DataView(buf);
dv.setFloat64(0, 123.456, true);
assert.sameValue(dv.getFloat64(0, true), 123.456);
assert.throws(RangeError, () => dv.getUint32(6));

$262.gc();
assert.sameValue(dv.getFloat64(0, true), 123.456);
"#,
    );
}

#[test]
fn test262_es_module_mode_and_eval_script_host() {
    assert_t262_pass(
        "language/module-code/top-level-this-and-export.js",
        r#"/*---
description: ES module top-level this is undefined and exports are isolated from globalThis
flags: [module]
---*/
assert.sameValue(this, undefined);
export let counter = 1;
counter += 2;
assert.sameValue(counter, 3);
assert.sameValue(typeof globalThis.counter, "undefined");
assert.sameValue($262.evalScript("6 * 7"), 42);
"#,
    );
}
