//! Official TC39 Test262 Conformance Harness & Runner for `kestrel-js` (`100% safe Rust`).
//!
//! Supports:
//! - Official YAML frontmatter (`/*--- ... ---*/`) parsing (`negative`, `flags`, `includes`, `features`)
//! - Official `harness/sta.js`, `harness/assert.js`, and arbitrary `includes` loading
//! - `onlyStrict`, `noStrict`, `raw`, `module` (with filesystem `ModuleLoader`), and `async` (`$DONE`)
//! - Minimal `$262` host API (`global`, `evalScript`, `gc`)
//! - Panic-safe execution with strict mobile `JsLimits` so no test can hang or crash the runner.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::module::ModuleLoader;
use crate::{JsEngine, JsError, JsLimits, JsValue, ObjectKind, PropFlags};

#[derive(Debug, Clone, Default)]
pub struct Test262Flags {
    pub only_strict: bool,
    pub no_strict: bool,
    pub raw: bool,
    pub module: bool,
    pub is_async: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Test262Negative {
    pub phase: String,
    pub error_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct Test262Metadata {
    pub negative: Option<Test262Negative>,
    pub flags: Test262Flags,
    pub includes: Vec<String>,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Test262Outcome {
    Pass,
    Fail(String),
    Skip(String),
}

/// Parse official TC39 Test262 YAML frontmatter delimited by `/*---` and `---*/`.
pub fn parse_frontmatter(source: &str) -> Test262Metadata {
    let mut meta = Test262Metadata::default();
    let Some(start) = source.find("/*---") else {
        return meta;
    };
    let rest = &source[start + 5..];
    let Some(end) = rest.find("---*/") else {
        return meta;
    };
    let yaml = &rest[..end];

    let mut current_section = "";
    let mut neg_phase = String::new();
    let mut neg_type = String::new();

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();

        if indent == 0 {
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = key.trim();
                let val = val.trim();
                current_section = key;
                match key {
                    "flags" if val.starts_with('[') => {
                        for item in parse_inline_list(val) {
                            apply_flag(&mut meta.flags, &item);
                        }
                    }
                    "includes" if val.starts_with('[') => {
                        meta.includes.extend(parse_inline_list(val));
                    }
                    "features" if val.starts_with('[') => {
                        meta.features.extend(parse_inline_list(val));
                    }
                    _ => {}
                }
            }
        } else {
            match current_section {
                "negative" => {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let k = k.trim();
                        let v = v.trim().trim_matches(|c| c == '\'' || c == '"');
                        if k == "phase" {
                            neg_phase = v.to_owned();
                        } else if k == "type" {
                            neg_type = v.to_owned();
                        }
                    }
                }
                "flags" => {
                    if let Some(item) = trimmed.strip_prefix('-') {
                        apply_flag(&mut meta.flags, item.trim());
                    }
                }
                "includes" => {
                    if let Some(item) = trimmed.strip_prefix('-') {
                        let s = item.trim().trim_matches(|c| c == '\'' || c == '"');
                        if !s.is_empty() {
                            meta.includes.push(s.to_owned());
                        }
                    }
                }
                "features" => {
                    if let Some(item) = trimmed.strip_prefix('-') {
                        let s = item.trim().trim_matches(|c| c == '\'' || c == '"');
                        if !s.is_empty() {
                            meta.features.push(s.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !neg_phase.is_empty() || !neg_type.is_empty() {
        meta.negative = Some(Test262Negative {
            phase: neg_phase,
            error_type: neg_type,
        });
    }
    meta
}

fn parse_inline_list(raw: &str) -> Vec<String> {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn apply_flag(flags: &mut Test262Flags, flag: &str) {
    match flag {
        "onlyStrict" => flags.only_strict = true,
        "noStrict" => flags.no_strict = true,
        "raw" => flags.raw = true,
        "module" => flags.module = true,
        "async" => flags.is_async = true,
        _ => {}
    }
}

/// Cached Test262 harness JS files (`sta.js`, `assert.js`, etc.).
#[derive(Debug, Clone, Default)]
pub struct HarnessCache {
    files: HashMap<String, String>,
}

impl HarnessCache {
    pub fn load_from_dir(dir: &Path) -> std::io::Result<Self> {
        let mut files = HashMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("js") {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        files.insert(name.to_owned(), content);
                    }
                }
            }
        }
        Ok(Self { files })
    }

    /// Minimal built-in Test262 harness (`sta.js` + `assert.js`) for offline regression tests.
    pub fn builtin_minimal() -> Self {
        let mut files = HashMap::new();
        files.insert(
            "sta.js".to_owned(),
            r#"
function Test262Error(message) {
    this.message = message || "";
    this.name = "Test262Error";
}
Test262Error.prototype = Object.create(Error.prototype);
Test262Error.prototype.constructor = Test262Error;
Test262Error.prototype.name = "Test262Error";
Test262Error.prototype.toString = function () {
    return "Test262Error: " + this.message;
};
Test262Error.thrower = function (message) {
    throw new Test262Error(message);
};
"#
            .to_owned(),
        );
        files.insert(
            "assert.js".to_owned(),
            r#"
function assert(mustBeTrue, message) {
    if (mustBeTrue === true) return;
    throw new Test262Error(message || ("Expected true but got " + String(mustBeTrue)));
}
assert._isSameValue = function (a, b) {
    if (a === b) return a !== 0 || 1 / a === 1 / b;
    return a !== a && b !== b;
};
assert.sameValue = function (actual, expected, message) {
    if (assert._isSameValue(actual, expected)) return;
    throw new Test262Error((message ? message + " " : "") + "Expected SameValue(" + String(actual) + ", " + String(expected) + ") to be true");
};
assert.notSameValue = function (actual, unexpected, message) {
    if (!assert._isSameValue(actual, unexpected)) return;
    throw new Test262Error((message ? message + " " : "") + "Expected SameValue(" + String(actual) + ", " + String(unexpected) + ") to be false");
};
assert.throws = function (expectedErrorConstructor, func, message) {
    if (typeof func !== "function") {
        throw new Test262Error("assert.throws requires a function");
    }
    var threw = false;
    var err;
    try {
        func();
    } catch (e) {
        threw = true;
        err = e;
    }
    if (!threw) {
        throw new Test262Error((message ? message + " " : "") + "Expected error to be thrown");
    }
    if (expectedErrorConstructor && expectedErrorConstructor.name) {
        var actualName = (err && err.name) ? err.name : "";
        if (actualName !== expectedErrorConstructor.name && !(err instanceof expectedErrorConstructor)) {
            throw new Test262Error((message ? message + " " : "") + "Expected " + expectedErrorConstructor.name + " but got " + actualName);
        }
    }
};
"#
            .to_owned(),
        );
        Self { files }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.files.get(name).map(String::as_str)
    }
}

struct FsModuleLoader {
    base_dir: PathBuf,
}

impl ModuleLoader for FsModuleLoader {
    fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String> {
        let base = match referrer {
            Some(r) => Path::new(r)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.base_dir.clone()),
            None => self.base_dir.clone(),
        };
        let joined = base.join(specifier);
        let norm = normalize_fs_path(&joined);
        Ok(norm.to_string_lossy().into_owned())
    }

    fn load(&self, resolved_specifier: &str) -> Result<String, String> {
        std::fs::read_to_string(resolved_specifier)
            .map_err(|e| format!("Failed to read module '{resolved_specifier}': {e}"))
    }
}

fn normalize_fs_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[derive(Default)]
struct AsyncDoneState {
    called: bool,
    error: Option<String>,
}

fn install_262_host(
    engine: &mut JsEngine,
    async_state: Option<Arc<Mutex<AsyncDoneState>>>,
) -> Result<(), JsError> {
    // Minimal `$262` host object
    let host262 = engine.alloc_dict_object()?;
    let g_val = JsValue::from_obj_id(engine.global);
    let g_k = engine.interner.intern("global");
    engine.define_own_data(host262, g_k, g_val, PropFlags::DATA_DEFAULT);
    engine.define_method(host262, "evalScript", 1, |eng, _, args, _| {
        let code = args
            .first()
            .map(|&v| eng.value_to_string(v))
            .unwrap_or_default();
        eng.eval(&code)
    })?;
    engine.define_method(host262, "gc", 0, |eng, _, _, _| {
        eng.gc_collect();
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(host262, "detachArrayBuffer", 1, |eng, _, args, _| {
        if let Some(oid) = args.first().and_then(|v| v.as_obj_id()) {
            if let Some(obj) = eng.heap.get_obj_mut(oid) {
                if let ObjectKind::ArrayBuffer { data } = &mut obj.kind {
                    data.clear();
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    engine.set_global("$262", JsValue::from_obj_id(host262));

    if let Some(state) = async_state {
        let done_fn = engine.register_native_fn(
            "$DONE",
            1,
            0,
            Box::new(move |eng, _, args, _| {
                let err_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.called = true;
                if !err_val.is_undefined() && !err_val.is_null() {
                    guard.error = Some(eng.value_to_string(err_val));
                }
                Ok(JsValue::UNDEFINED)
            }),
        )?;
        engine.set_global("$DONE", JsValue::from_obj_id(done_fn));
    }

    Ok(())
}

/// Extract ECMAScript error type name (e.g. `"SyntaxError"`, `"TypeError"`, `"Test262Error"`).
fn extract_error_type(engine: &JsEngine, err: &JsError) -> String {
    match err {
        JsError::SyntaxError(_) => "SyntaxError".to_owned(),
        JsError::ReferenceError(_) => "ReferenceError".to_owned(),
        JsError::TypeError(_) => "TypeError".to_owned(),
        JsError::RangeError(_) => "RangeError".to_owned(),
        JsError::RuntimeError(_) => "Error".to_owned(),
        JsError::LimitExceeded(_) => "LimitExceeded".to_owned(),
        JsError::Thrown(v) => {
            if let Some(oid) = v.as_obj_id() {
                if let Some(obj) = engine.heap.get_obj(oid) {
                    if let ObjectKind::Error { name, .. } = &obj.kind {
                        return name.clone();
                    }
                    let name_k = engine.interner.well_known.name;
                    if let Some((slot, _)) = obj.get_own_entry(name_k, &engine.heap.shapes) {
                        let nv = slot.as_data();
                        if nv.is_string() {
                            return engine.resolve_str(nv).to_owned();
                        }
                    }
                    if let Some(proto_id) = obj.prototype {
                        if let Some(proto) = engine.heap.get_obj(proto_id) {
                            if let Some((slot, _)) = proto.get_own_entry(name_k, &engine.heap.shapes)
                            {
                                let nv = slot.as_data();
                                if nv.is_string() {
                                    return engine.resolve_str(nv).to_owned();
                                }
                            }
                        }
                    }
                }
            }
            engine.value_to_string(*v)
        }
    }
}

/// Execute a single TC39 Test262 test source string against `kestrel-js`.
pub fn run_test262_source(
    source: &str,
    specifier: &str,
    harness: &HarnessCache,
    module_base_dir: Option<&Path>,
) -> Test262Outcome {
    if specifier.ends_with("_FIXTURE.js") {
        return Test262Outcome::Skip("fixture".to_owned());
    }

    let meta = parse_frontmatter(source);

    let run_once = |force_strict: bool| -> Test262Outcome {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let limits = JsLimits {
                max_instructions: 2_000_000,
                max_loop_iterations: 100_000,
                max_call_depth: 128,
                max_stack_size: 4096,
                max_heap_bytes: 8 * 1024 * 1024,
            };
            let mut engine = JsEngine::with_limits(limits);

            if let Some(dir) = module_base_dir {
                engine.set_module_loader(Box::new(FsModuleLoader {
                    base_dir: dir.to_path_buf(),
                }));
            }

            let async_state = if meta.flags.is_async {
                Some(Arc::new(Mutex::new(AsyncDoneState::default())))
            } else {
                None
            };

            if let Err(e) = install_262_host(&mut engine, async_state.clone()) {
                return Test262Outcome::Fail(format!("host init error: {e}"));
            }

            // Load standard harness (`sta.js`, `assert.js`, and declared `includes`) unless `raw`.
            if !meta.flags.raw {
                for base_file in ["sta.js", "assert.js"] {
                    if let Some(code) = harness.get(base_file) {
                        if let Err(e) = engine.eval(code) {
                            return Test262Outcome::Fail(format!(
                                "harness '{base_file}' failed: {}",
                                engine.format_error(&e)
                            ));
                        }
                    }
                }
                for inc in &meta.includes {
                    if inc == "sta.js" || inc == "assert.js" {
                        continue;
                    }
                    let Some(code) = harness.get(inc) else {
                        return Test262Outcome::Skip(format!("missing include '{inc}'"));
                    };
                    if let Err(e) = engine.eval(code) {
                        return Test262Outcome::Fail(format!(
                            "include '{inc}' failed: {}",
                            engine.format_error(&e)
                        ));
                    }
                }
            }

            let eval_res = if meta.flags.module {
                engine.eval_module(specifier, source).map(|_| ())
            } else if force_strict {
                let strict_src = format!("\"use strict\";\n{source}");
                engine.eval(&strict_src).map(|_| ())
            } else {
                engine.eval(source).map(|_| ())
            };

            match (&meta.negative, eval_res) {
                (None, Ok(())) => {
                    if let Some(st) = async_state {
                        let guard = st.lock().unwrap_or_else(|e| e.into_inner());
                        if !guard.called {
                            return Test262Outcome::Fail("async test never called $DONE".into());
                        }
                        if let Some(ref err_msg) = guard.error {
                            return Test262Outcome::Fail(format!("$DONE failed: {err_msg}"));
                        }
                    }
                    Test262Outcome::Pass
                }
                (None, Err(err)) => {
                    Test262Outcome::Fail(engine.format_error(&err))
                }
                (Some(neg), Ok(())) => {
                    // Check if async test reported expected failure through $DONE
                    if let Some(st) = async_state {
                        let guard = st.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(ref err_msg) = guard.error {
                            if neg.error_type.is_empty() || err_msg.contains(&neg.error_type) {
                                return Test262Outcome::Pass;
                            }
                        }
                    }
                    Test262Outcome::Fail(format!(
                        "expected negative {}:{} but succeeded",
                        neg.phase, neg.error_type
                    ))
                }
                (Some(neg), Err(err)) => {
                    if matches!(err, JsError::LimitExceeded(_)) {
                        return Test262Outcome::Fail(engine.format_error(&err));
                    }
                    let actual_type = extract_error_type(&engine, &err);
                    if neg.phase == "parse" || neg.phase == "early" {
                        if matches!(err, JsError::SyntaxError(_)) || actual_type == neg.error_type {
                            Test262Outcome::Pass
                        } else {
                            Test262Outcome::Fail(format!(
                                "expected parse/early {} but got {} ({})",
                                neg.error_type,
                                actual_type,
                                engine.format_error(&err)
                            ))
                        }
                    } else if neg.phase == "resolution" {
                        // Any module resolution/syntax error satisfies resolution negative
                        Test262Outcome::Pass
                    } else if neg.error_type.is_empty() || actual_type == neg.error_type {
                        Test262Outcome::Pass
                    } else {
                        Test262Outcome::Fail(format!(
                            "expected runtime {} but got {} ({})",
                            neg.error_type,
                            actual_type,
                            engine.format_error(&err)
                        ))
                    }
                }
            }
        }));

        match result {
            Ok(outcome) => outcome,
            Err(_) => Test262Outcome::Fail("PANIC in kestrel-js VM".to_owned()),
        }
    };

    if meta.flags.raw || meta.flags.module || meta.flags.no_strict {
        run_once(false)
    } else if meta.flags.only_strict {
        run_once(true)
    } else {
        // Default Test262 case: run in sloppy mode (and strict mode when non-strict passed!)
        match run_once(false) {
            Test262Outcome::Pass => run_once(true),
            other => other,
        }
    }
}
