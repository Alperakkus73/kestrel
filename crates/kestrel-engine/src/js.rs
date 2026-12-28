//! Sandboxed pure-Rust JavaScript execution (`JsRuntime` & `JsPageHandle`) powered by `kestrel-js`
//! (default, zero OS threads, ~60-90 KiB/page) with optional `boa_engine 0.20` lockstep fallback
//! (`feature = "boa-legacy"`).
//!
//! Features:
//! - Strict `RuntimeLimits` budget guard (`loop_iteration_limit`, `recursion_limit`, `stack_size_limit`)
//!   so hostile infinite loops abort cleanly without freezing the mobile UI.
//! - Zero-`unsafe` Web DOM bindings (`console`, `document`, `Element`, `style` Proxy, `classList`,
//!   `addEventListener("click", ...)`, `window`, `navigator`, `location`, `localStorage`).
//! - `JsRuntime` for direct single-threaded execution AND `JsPageHandle` (`Send + Sync`, inline
//!   `Mutex` under `kestrel-js` with zero background worker threads).

#[cfg(feature = "boa-legacy")]
use std::cell::RefCell;
#[cfg(feature = "boa-legacy")]
use std::collections::HashMap;
#[cfg(feature = "boa-legacy")]
use std::rc::Rc;
#[cfg(feature = "boa-legacy")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "boa-legacy")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
#[cfg(feature = "boa-legacy")]
use std::time::Instant;

use ahash::AHashMap;
#[cfg(feature = "boa-legacy")]
use boa_engine::gc::GcRefCell;
#[cfg(feature = "boa-legacy")]
use boa_engine::object::builtins::JsArray;
#[cfg(feature = "boa-legacy")]
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
#[cfg(feature = "boa-legacy")]
use boa_engine::property::Attribute;
#[cfg(feature = "boa-legacy")]
use boa_engine::{
    js_string, Context, JsArgs, JsNativeError, JsObject, JsResult, JsString, JsValue,
    NativeFunction, Source,
};
use kestrel_js::ModuleLoader;
use kestrel_types::{KestrelError, KestrelResult, Viewport};
#[cfg(feature = "boa-legacy")]
use url::Url;

#[cfg(feature = "boa-legacy")]
use crate::css::parse_inline_declarations;
use crate::dom::{ArenaDom, NodeId};
use crate::kestrel_js_bridge::KestrelJsRuntime;

/// Default mobile-first User-Agent string exposed via `navigator.userAgent`.
pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

/// Sentinel key representing `window` in the event-listener registry.
#[cfg(feature = "boa-legacy")]
const WINDOW_EVENT_KEY: u32 = u32::MAX;

/// Selects which pure-Rust ECMAScript engine powers `JsRuntime` and `JsPageHandle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsEngineKind {
    /// Kestrel's own ultra-lightweight, naturally-`Send`, NaN-boxed + Hidden-Class + Inline-Cache
    /// bytecode VM (`crates/kestrel-js`, ~60-90 KiB/page, zero extra OS worker thread).
    #[default]
    KestrelJs,
    /// Legacy `boa_engine 0.20` backend (kept for lockstep differential verification & fallback).
    Boa,
}

/// Outbound HTTP request passed from JavaScript `fetch()` to [`FetchHandler`].
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// HTTP response returned from [`FetchHandler`] to JavaScript `fetch()`.
#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub status: u16,
    pub status_text: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Pluggable host network/resource handler backing Web `fetch()` (and fallback ES module fetching).
pub trait FetchHandler: Send + Sync {
    fn fetch(&self, req: &FetchRequest) -> Result<FetchResponse, String>;
}

/// Executable script unit distinguishing classic `<script>` from ES2024 `<script type="module">`.
#[derive(Debug, Clone)]
pub enum ScriptUnit {
    Classic(String),
    Module { specifier: String, source: String },
}

/// Runtime sandbox limits and environment configuration for JavaScript execution.
#[derive(Clone)]
pub struct JsConfig {
    /// Selected JavaScript engine backend (defaults to [`JsEngineKind::KestrelJs`]).
    pub engine: JsEngineKind,
    /// Maximum iterations permitted in any loop before the VM aborts execution.
    pub loop_iteration_limit: u64,
    /// Maximum call-frame recursion depth.
    pub recursion_limit: usize,
    /// Maximum VM value stack size.
    pub stack_size_limit: usize,
    /// Value exposed on `navigator.userAgent`.
    pub user_agent: String,
    /// Optional pluggable HTTP handler backing `fetch()` (and fallback module loading).
    pub fetch_handler: Option<Arc<dyn FetchHandler>>,
    /// Optional pluggable ES2024 module loader backing `import` / dynamic `import()`.
    pub module_loader: Option<Arc<dyn ModuleLoader>>,
    /// Maximum timer/rAF macrotask ticks drained per `eval_scripts` / event dispatch.
    pub max_event_loop_ticks: usize,
    /// Maximum virtual clock window (ms) drained automatically on page load / click.
    pub max_virtual_clock_ms: u64,
}

impl std::fmt::Debug for JsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsConfig")
            .field("engine", &self.engine)
            .field("loop_iteration_limit", &self.loop_iteration_limit)
            .field("recursion_limit", &self.recursion_limit)
            .field("stack_size_limit", &self.stack_size_limit)
            .field("user_agent", &self.user_agent)
            .field("has_fetch_handler", &self.fetch_handler.is_some())
            .field("has_module_loader", &self.module_loader.is_some())
            .field("max_event_loop_ticks", &self.max_event_loop_ticks)
            .field("max_virtual_clock_ms", &self.max_virtual_clock_ms)
            .finish()
    }
}

impl Default for JsConfig {
    fn default() -> Self {
        Self {
            engine: JsEngineKind::KestrelJs,
            loop_iteration_limit: 50_000,
            recursion_limit: 128,
            stack_size_limit: 4096,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            fetch_handler: None,
            module_loader: None,
            max_event_loop_ticks: 256,
            max_virtual_clock_ms: 5_000,
        }
    }
}

/// Severity level of captured `console.*` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleLevel {
    Log,
    Info,
    Warn,
    Error,
}

/// Captured JavaScript console output entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleMessage {
    pub level: ConsoleLevel,
    pub text: String,
}

/// Summary returned after evaluating one or more scripts or dispatching a DOM event.
#[derive(Debug, Clone, Default)]
pub struct JsExecReport {
    pub console_logs: Vec<ConsoleMessage>,
    pub errors: Vec<String>,
    pub dom_mutated: bool,
    pub handled: bool,
    pub default_prevented: bool,
    pub last_value: String,
    pub elapsed_ms: f64,
    pub local_storage: AHashMap<String, String>,
}

/// Shared Rust-side bridge accessed by Boa native functions via a unique context ID.
#[cfg(feature = "boa-legacy")]
struct DomBridge {
    dom: Option<ArenaDom>,
    dom_mutated: bool,
    console_logs: Vec<ConsoleMessage>,
    local_storage: AHashMap<String, String>,
    viewport: Viewport,
    default_prevented: bool,
    propagation_stopped: bool,
}

#[cfg(feature = "boa-legacy")]
type ListenerMap = GcRefCell<HashMap<(u32, String), Vec<JsObject>>>;

#[cfg(feature = "boa-legacy")]
static NEXT_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "boa-legacy")]
thread_local! {
    static ACTIVE_BRIDGES: RefCell<HashMap<u64, Rc<RefCell<DomBridge>>>> =
        RefCell::new(HashMap::new());
}

#[cfg(feature = "boa-legacy")]
fn with_bridge<R>(
    context: &Context,
    f: impl FnOnce(&mut DomBridge) -> JsResult<R>,
) -> JsResult<R> {
    let ctx_id = *context
        .get_data::<u64>()
        .ok_or_else(|| JsNativeError::error().with_message("Kestrel DOM context missing"))?;
    let bridge_rc = ACTIVE_BRIDGES.with(|map| map.borrow().get(&ctx_id).cloned());
    let Some(bridge_rc) = bridge_rc else {
        return Err(JsNativeError::error()
            .with_message("Kestrel DOM bridge detached")
            .into());
    };
    let mut bridge = bridge_rc.borrow_mut();
    f(&mut bridge)
}

#[cfg(feature = "boa-legacy")]
fn with_dom<R>(context: &Context, f: impl FnOnce(&ArenaDom) -> R) -> JsResult<R> {
    with_bridge(context, |bridge| {
        let dom = bridge
            .dom
            .as_ref()
            .ok_or_else(|| JsNativeError::error().with_message("DOM not currently attached"))?;
        Ok(f(dom))
    })
}

#[cfg(feature = "boa-legacy")]
fn with_dom_mut<R>(
    context: &Context,
    mark_mutated: bool,
    f: impl FnOnce(&mut ArenaDom) -> R,
) -> JsResult<R> {
    with_bridge(context, |bridge| {
        let dom = bridge
            .dom
            .as_mut()
            .ok_or_else(|| JsNativeError::error().with_message("DOM not currently attached"))?;
        let res = f(dom);
        if mark_mutated {
            bridge.dom_mutated = true;
        }
        Ok(res)
    })
}

enum JsRuntimeBackend {
    Kestrel(Box<KestrelJsRuntime>),
    #[cfg(feature = "boa-legacy")]
    Boa {
        context_id: u64,
        context: Box<Context>,
        bridge: Rc<RefCell<DomBridge>>,
    },
}

/// Direct synchronous per-page JavaScript runtime supporting `kestrel-js` (default)
/// and optional `boa_engine 0.20` (`feature = "boa-legacy"`, lockstep fallback).
///
/// For `Send + Sync` storage inside [`crate::EnginePage`], see [`JsPageHandle`].
pub struct JsRuntime {
    backend: JsRuntimeBackend,
}

impl Drop for JsRuntime {
    fn drop(&mut self) {
        #[cfg(feature = "boa-legacy")]
        if let JsRuntimeBackend::Boa { context_id, .. } = self.backend {
            ACTIVE_BRIDGES.with(|map| {
                map.borrow_mut().remove(&context_id);
            });
        }
    }
}

impl JsRuntime {
    /// Creates a new sandboxed JS runtime configured with `config`, `viewport`, and `url`.
    pub fn new(url: &str, viewport: Viewport, config: JsConfig) -> Self {
        match config.engine {
            JsEngineKind::KestrelJs => Self {
                backend: JsRuntimeBackend::Kestrel(Box::new(KestrelJsRuntime::new(
                    url, viewport, config,
                ))),
            },
            #[cfg(feature = "boa-legacy")]
            JsEngineKind::Boa => Self::new_boa(url, viewport, config),
            #[cfg(not(feature = "boa-legacy"))]
            JsEngineKind::Boa => {
                tracing::warn!("boa-legacy feature disabled in this build; using kestrel-js");
                Self {
                    backend: JsRuntimeBackend::Kestrel(Box::new(KestrelJsRuntime::new(
                        url, viewport, config,
                    ))),
                }
            }
        }
    }

    #[cfg(feature = "boa-legacy")]
    fn new_boa(url: &str, viewport: Viewport, config: JsConfig) -> Self {
        let mut context = Context::default();
        {
            let limits = context.runtime_limits_mut();
            limits.set_loop_iteration_limit(config.loop_iteration_limit);
            limits.set_recursion_limit(config.recursion_limit);
            limits.set_stack_size_limit(config.stack_size_limit);
        }

        let context_id = NEXT_CONTEXT_ID.fetch_add(1, Ordering::Relaxed);
        let bridge = Rc::new(RefCell::new(DomBridge {
            dom: None,
            dom_mutated: false,
            console_logs: Vec::new(),
            local_storage: AHashMap::new(),
            viewport,
            default_prevented: false,
            propagation_stopped: false,
        }));

        ACTIVE_BRIDGES.with(|map| {
            map.borrow_mut().insert(context_id, Rc::clone(&bridge));
        });

        context.insert_data(context_id);
        let listeners: ListenerMap = GcRefCell::new(HashMap::new());
        context.insert_data(listeners);

        boa_impl::install_web_globals(&mut context, url, viewport, &config.user_agent);

        Self {
            backend: JsRuntimeBackend::Boa {
                context_id,
                context: Box::new(context),
                bridge,
            },
        }
    }

    /// Updates exposed `window.innerWidth` / `window.innerHeight` / `devicePixelRatio`.
    pub fn set_viewport(&mut self, viewport: Viewport) {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.set_viewport(viewport),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa {
                context, bridge, ..
            } => {
                bridge.borrow_mut().viewport = viewport;
                let _ = context.global_object().set(
                    js_string!("innerWidth"),
                    JsValue::from(viewport.width),
                    false,
                    context,
                );
                let _ = context.global_object().set(
                    js_string!("innerHeight"),
                    JsValue::from(viewport.height),
                    false,
                    context,
                );
                let _ = context.global_object().set(
                    js_string!("devicePixelRatio"),
                    JsValue::from(viewport.dpr as f64),
                    false,
                    context,
                );
            }
        }
    }

    /// Executes a sequence of JS scripts against `dom`, mutating `dom` in place.
    pub fn eval_scripts(&mut self, dom: &mut ArenaDom, scripts: &[&str]) -> JsExecReport {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.eval_scripts(dom, scripts),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa {
                context, bridge, ..
            } => {
                let start = Instant::now();
                let taken = std::mem::take(dom);
                {
                    let mut b = bridge.borrow_mut();
                    b.dom = Some(taken);
                    b.dom_mutated = false;
                    b.console_logs.clear();
                }

                let mut errors = Vec::new();
                let mut last_value = String::new();

                for code in scripts {
                    if code.trim().is_empty() {
                        continue;
                    }
                    match context.eval(Source::from_bytes(*code)) {
                        Ok(val) => {
                            last_value = boa_impl::js_value_to_string(&val, context);
                        }
                        Err(err) => {
                            errors.push(err.to_string());
                        }
                    }
                }

                // Fire any registered `DOMContentLoaded` listeners on `document` or `window`.
                let _ = boa_impl::dispatch_lifecycle_event(context, "DOMContentLoaded");
                let _ = boa_impl::dispatch_lifecycle_event(context, "load");

                let mut b = bridge.borrow_mut();
                if let Some(updated_dom) = b.dom.take() {
                    *dom = updated_dom;
                }
                JsExecReport {
                    console_logs: std::mem::take(&mut b.console_logs),
                    errors,
                    dom_mutated: b.dom_mutated,
                    handled: false,
                    default_prevented: false,
                    last_value,
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    local_storage: b.local_storage.clone(),
                }
            }
        }
    }

    /// Executes a mix of classic `<script>` and ES2024 `<script type="module">` units against `dom`.
    pub fn eval_script_units(&mut self, dom: &mut ArenaDom, units: &[ScriptUnit]) -> JsExecReport {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.eval_script_units(dom, units),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa { .. } => {
                let classic: Vec<&str> = units
                    .iter()
                    .map(|u| match u {
                        ScriptUnit::Classic(s) | ScriptUnit::Module { source: s, .. } => s.as_str(),
                    })
                    .collect();
                self.eval_scripts(dom, &classic)
            }
        }
    }

    /// Registers an in-memory ES2024 module source accessible to `import` / dynamic `import()`.
    pub fn register_module(&mut self, specifier: impl Into<String>, source: impl Into<String>) {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.register_module(specifier, source),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa { .. } => {
                let _ = (specifier, source);
            }
        }
    }

    /// Evaluates a single ES2024 module against `dom`.
    pub fn eval_module(
        &mut self,
        dom: &mut ArenaDom,
        specifier: &str,
        source: &str,
    ) -> KestrelResult<JsExecReport> {
        let report = self.eval_script_units(
            dom,
            &[ScriptUnit::Module {
                specifier: specifier.to_owned(),
                source: source.to_owned(),
            }],
        );
        if let Some(first_err) = report.errors.first() {
            Err(KestrelError::JsExecution(first_err.clone()))
        } else {
            Ok(report)
        }
    }

    /// Advances the virtual event-loop clock by `advance_ms` and fires due timers/rAF/microtasks.
    pub fn tick_event_loop(&mut self, dom: &mut ArenaDom, advance_ms: u64) -> JsExecReport {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.tick_event_loop(dom, advance_ms),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa { .. } => JsExecReport::default(),
        }
    }

    /// Evaluates a single script snippet against `dom`.
    pub fn eval(&mut self, dom: &mut ArenaDom, script: &str) -> KestrelResult<JsExecReport> {
        let report = self.eval_scripts(dom, &[script]);
        if let Some(first_err) = report.errors.first() {
            Err(KestrelError::JsExecution(first_err.clone()))
        } else {
            Ok(report)
        }
    }

    /// Dispatches a `"click"` event on `target` (bubbling up ancestors, running both
    /// `addEventListener("click", ...)` and inline `onclick="..."` handlers).
    pub fn dispatch_click(&mut self, dom: &mut ArenaDom, target: NodeId) -> JsExecReport {
        match &mut self.backend {
            JsRuntimeBackend::Kestrel(rt) => rt.dispatch_click(dom, target),
            #[cfg(feature = "boa-legacy")]
            JsRuntimeBackend::Boa {
                context, bridge, ..
            } => {
                let start = Instant::now();
                let taken = std::mem::take(dom);
                {
                    let mut b = bridge.borrow_mut();
                    b.dom = Some(taken);
                    b.dom_mutated = false;
                    b.console_logs.clear();
                    b.default_prevented = false;
                    b.propagation_stopped = false;
                }

                let (handled, errors) = boa_impl::dispatch_click_inner(context, target);

                let mut b = bridge.borrow_mut();
                if let Some(updated_dom) = b.dom.take() {
                    *dom = updated_dom;
                }
                JsExecReport {
                    console_logs: std::mem::take(&mut b.console_logs),
                    errors,
                    dom_mutated: b.dom_mutated,
                    handled,
                    default_prevented: b.default_prevented,
                    last_value: String::new(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    local_storage: b.local_storage.clone(),
                }
            }
        }
    }
}

#[cfg(feature = "boa-legacy")]
mod boa_impl {
    use super::*;

pub(super) fn dispatch_lifecycle_event(context: &mut Context, event_name: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let listeners = get_listeners(context, 0, event_name)
        .into_iter()
        .chain(get_listeners(context, WINDOW_EVENT_KEY, event_name))
        .collect::<Vec<_>>();
    if listeners.is_empty() {
        return errors;
    }
    let event_obj = make_event_object(event_name, None, None, context);
    let this_val = JsValue::from(context.global_object());
    for cb in listeners {
        if let Err(err) = cb.call(&this_val, &[JsValue::from(event_obj.clone())], context) {
            errors.push(err.to_string());
        }
    }
    errors
}

pub(super) fn dispatch_click_inner(context: &mut Context, target: NodeId) -> (bool, Vec<String>) {
    let mut chain = Vec::new();
    let _ = with_dom(context, |dom| {
        let mut cur = Some(target);
        while let Some(id) = cur {
            chain.push(id);
            cur = dom.parent(id);
        }
    });

    let target_obj = make_element_object(target, context);
    let mut handled = false;
    let mut errors = Vec::new();

    for node_id in chain {
        let stopped = with_bridge(context, |b| Ok(b.propagation_stopped)).unwrap_or(false);
        if stopped {
            break;
        }

        let current_obj = make_element_object(node_id, context);
        let event_obj = make_event_object(
            "click",
            Some(target_obj.clone()),
            Some(current_obj.clone()),
            context,
        );

        // 1. Registered `addEventListener("click", fn)` handlers.
        let callbacks = get_listeners(context, node_id.0, "click");
        for cb in callbacks {
            handled = true;
            if let Err(err) = cb.call(
                &JsValue::from(current_obj.clone()),
                &[JsValue::from(event_obj.clone())],
                context,
            ) {
                errors.push(err.to_string());
            }
        }

        // 2. Inline `onclick="..."` HTML attribute handler.
        let inline_code = with_dom(context, |dom| {
            dom.get_attribute(node_id, "onclick").map(ToOwned::to_owned)
        })
        .ok()
        .flatten();
        if let Some(code) = inline_code {
            if !code.trim().is_empty() {
                handled = true;
                let wrapped = format!("(function(event){{ {} }})", code);
                match context.eval(Source::from_bytes(&wrapped)) {
                    Ok(val) => {
                        if let Some(func) = val.as_object() {
                            if let Err(err) = func.call(
                                &JsValue::from(current_obj.clone()),
                                &[JsValue::from(event_obj.clone())],
                                context,
                            ) {
                                errors.push(err.to_string());
                            }
                        }
                    }
                    Err(err) => errors.push(err.to_string()),
                }
            }
        }
    }

    (handled, errors)
}

fn get_listeners(context: &Context, key: u32, event_type: &str) -> Vec<JsObject> {
    let Some(map) = context.get_data::<ListenerMap>() else {
        return Vec::new();
    };
    map.borrow()
        .get(&(key, event_type.to_ascii_lowercase()))
        .cloned()
        .unwrap_or_default()
}

fn add_listener(context: &Context, key: u32, event_type: &str, callback: JsObject) {
    if let Some(map) = context.get_data::<ListenerMap>() {
        map.borrow_mut()
            .entry((key, event_type.to_ascii_lowercase()))
            .or_default()
            .push(callback);
    }
}

// ============================================================================
// Web Global & DOM Bindings Installation
// ============================================================================

pub(super) fn install_web_globals(context: &mut Context, url: &str, viewport: Viewport, user_agent: &str) {
    // 1. Native helpers for the JS `el.style` Proxy wrapper.
    let style_get_fn = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_style_get),
    )
    .name(js_string!("__kestrelStyleGet"))
    .length(2)
    .build();
    let style_set_fn = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_style_set),
    )
    .name(js_string!("__kestrelStyleSet"))
    .length(3)
    .build();
    let _ = context.register_global_property(
        js_string!("__kestrelStyleGet"),
        style_get_fn,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    );
    let _ = context.register_global_property(
        js_string!("__kestrelStyleSet"),
        style_set_fn,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    );

    // Bootstrap tiny Proxy factory for live CSSStyleDeclaration (`el.style.backgroundColor = ...`).
    let _ = context.eval(Source::from_bytes(
        r#"
        function __kestrelMakeStyleProxy(nid) {
            function toKebab(prop) {
                if (typeof prop !== 'string') return '';
                if (prop.startsWith('--')) return prop;
                return prop.replace(/[A-Z]/g, function(m) { return '-' + m.toLowerCase(); });
            }
            return new Proxy({}, {
                get: function(_t, prop) {
                    if (prop === 'setProperty') {
                        return function(k, v) { __kestrelStyleSet(nid, String(k), String(v)); };
                    }
                    if (prop === 'getPropertyValue') {
                        return function(k) { return __kestrelStyleGet(nid, String(k)); };
                    }
                    if (prop === 'removeProperty') {
                        return function(k) { __kestrelStyleSet(nid, String(k), ''); };
                    }
                    if (prop === 'cssText') {
                        return __kestrelStyleGet(nid, '__cssText');
                    }
                    if (typeof prop === 'string') {
                        return __kestrelStyleGet(nid, toKebab(prop));
                    }
                    return undefined;
                },
                set: function(_t, prop, value) {
                    if (prop === 'cssText') {
                        __kestrelStyleSet(nid, '__cssText', String(value));
                        return true;
                    }
                    if (typeof prop === 'string') {
                        __kestrelStyleSet(nid, toKebab(prop), String(value));
                    }
                    return true;
                }
            });
        }
        "#,
    ));

    // 2. `console`
    let console = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_fn_ptr(native_console_log),
            js_string!("log"),
            0,
        )
        .function(
            NativeFunction::from_fn_ptr(native_console_info),
            js_string!("info"),
            0,
        )
        .function(
            NativeFunction::from_fn_ptr(native_console_warn),
            js_string!("warn"),
            0,
        )
        .function(
            NativeFunction::from_fn_ptr(native_console_error),
            js_string!("error"),
            0,
        )
        .build();
    let _ = context.register_global_property(js_string!("console"), console, Attribute::all());

    // 3. `document`
    let title_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_doc_get_title),
    )
    .name(js_string!("get title"))
    .build();
    let title_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_doc_set_title),
    )
    .name(js_string!("set title"))
    .length(1)
    .build();
    let body_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_doc_get_body),
    )
    .name(js_string!("get body"))
    .build();
    let doc_elem_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_doc_get_document_element),
    )
    .name(js_string!("get documentElement"))
    .build();

    let document = ObjectInitializer::new(context)
        .accessor(
            js_string!("title"),
            Some(title_get),
            Some(title_set),
            Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
        )
        .accessor(
            js_string!("body"),
            Some(body_get),
            None,
            Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
        )
        .accessor(
            js_string!("documentElement"),
            Some(doc_elem_get),
            None,
            Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_get_element_by_id),
            js_string!("getElementById"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_query_selector),
            js_string!("querySelector"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_query_selector_all),
            js_string!("querySelectorAll"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_create_element),
            js_string!("createElement"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_create_text_node),
            js_string!("createTextNode"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_doc_add_event_listener),
            js_string!("addEventListener"),
            2,
        )
        .build();
    let _ = context.register_global_property(js_string!("document"), document, Attribute::all());

    // 4. `navigator`
    let navigator = ObjectInitializer::new(context)
        .property(
            js_string!("userAgent"),
            js_string!(user_agent),
            Attribute::READONLY | Attribute::ENUMERABLE,
        )
        .property(
            js_string!("language"),
            js_string!("en-US"),
            Attribute::READONLY | Attribute::ENUMERABLE,
        )
        .property(
            js_string!("platform"),
            js_string!("Linux armv8l"),
            Attribute::READONLY | Attribute::ENUMERABLE,
        )
        .build();
    let _ = context.register_global_property(js_string!("navigator"), navigator, Attribute::all());

    // 5. `location`
    let parsed_url = Url::parse(url).ok();
    let protocol = parsed_url
        .as_ref()
        .map(|u| format!("{}:", u.scheme()))
        .unwrap_or_else(|| "https:".to_owned());
    let hostname = parsed_url
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("")
        .to_owned();
    let pathname = parsed_url
        .as_ref()
        .map(|u| u.path().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    let search = parsed_url
        .as_ref()
        .and_then(|u| u.query())
        .map(|q| format!("?{}", q))
        .unwrap_or_default();
    let hash = parsed_url
        .as_ref()
        .and_then(|u| u.fragment())
        .map(|f| format!("#{}", f))
        .unwrap_or_default();

    let location = ObjectInitializer::new(context)
        .property(js_string!("href"), js_string!(url), Attribute::all())
        .property(js_string!("protocol"), js_string!(protocol), Attribute::all())
        .property(js_string!("hostname"), js_string!(hostname.clone()), Attribute::all())
        .property(js_string!("host"), js_string!(hostname), Attribute::all())
        .property(js_string!("pathname"), js_string!(pathname), Attribute::all())
        .property(js_string!("search"), js_string!(search), Attribute::all())
        .property(js_string!("hash"), js_string!(hash), Attribute::all())
        .build();
    let _ = context.register_global_property(js_string!("location"), location, Attribute::all());

    // 6. `localStorage`
    let storage_len_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_storage_length),
    )
    .name(js_string!("get length"))
    .build();
    let local_storage = ObjectInitializer::new(context)
        .accessor(
            js_string!("length"),
            Some(storage_len_get),
            None,
            Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
        )
        .function(
            NativeFunction::from_fn_ptr(native_storage_get_item),
            js_string!("getItem"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_storage_set_item),
            js_string!("setItem"),
            2,
        )
        .function(
            NativeFunction::from_fn_ptr(native_storage_remove_item),
            js_string!("removeItem"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_storage_clear),
            js_string!("clear"),
            0,
        )
        .build();
    let _ = context.register_global_property(
        js_string!("localStorage"),
        local_storage,
        Attribute::all(),
    );

    // 7. `window` globals (`innerWidth`, `innerHeight`, `devicePixelRatio`, `window`, timers)
    let _ = context.register_global_property(
        js_string!("innerWidth"),
        JsValue::from(viewport.width),
        Attribute::all(),
    );
    let _ = context.register_global_property(
        js_string!("innerHeight"),
        JsValue::from(viewport.height),
        Attribute::all(),
    );
    let _ = context.register_global_property(
        js_string!("devicePixelRatio"),
        JsValue::from(viewport.dpr as f64),
        Attribute::all(),
    );
    let win_add_listener = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_window_add_event_listener),
    )
    .name(js_string!("addEventListener"))
    .length(2)
    .build();
    let _ = context.register_global_property(
        js_string!("addEventListener"),
        win_add_listener,
        Attribute::all(),
    );
    let set_timeout = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::from(1))),
    )
    .name(js_string!("setTimeout"))
    .length(2)
    .build();
    let clear_timeout = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined())),
    )
    .name(js_string!("clearTimeout"))
    .length(1)
    .build();
    let _ = context.register_global_property(js_string!("setTimeout"), set_timeout, Attribute::all());
    let _ = context.register_global_property(
        js_string!("clearTimeout"),
        clear_timeout,
        Attribute::all(),
    );

    let global_obj = context.global_object();
    let _ = context.register_global_property(js_string!("window"), global_obj.clone(), Attribute::all());
    let _ = context.register_global_property(js_string!("self"), global_obj, Attribute::all());
}

fn make_event_object(
    event_type: &str,
    target: Option<JsObject>,
    current_target: Option<JsObject>,
    context: &mut Context,
) -> JsObject {
    let default_prev_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(|_, _, ctx| {
            let v = with_bridge(ctx, |b| Ok(b.default_prevented))?;
            Ok(JsValue::from(v))
        }),
    )
    .name(js_string!("get defaultPrevented"))
    .build();

    let mut init = ObjectInitializer::new(context);
    init.property(
        js_string!("type"),
        js_string!(event_type),
        Attribute::READONLY | Attribute::ENUMERABLE,
    )
    .property(
        js_string!("target"),
        target.map_or(JsValue::null(), JsValue::from),
        Attribute::READONLY | Attribute::ENUMERABLE,
    )
    .property(
        js_string!("currentTarget"),
        current_target.map_or(JsValue::null(), JsValue::from),
        Attribute::READONLY | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("defaultPrevented"),
        Some(default_prev_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .function(
        NativeFunction::from_fn_ptr(|_, _, ctx| {
            with_bridge(ctx, |b| {
                b.default_prevented = true;
                Ok(())
            })?;
            Ok(JsValue::undefined())
        }),
        js_string!("preventDefault"),
        0,
    )
    .function(
        NativeFunction::from_fn_ptr(|_, _, ctx| {
            with_bridge(ctx, |b| {
                b.propagation_stopped = true;
                Ok(())
            })?;
            Ok(JsValue::undefined())
        }),
        js_string!("stopPropagation"),
        0,
    );
    init.build()
}

fn make_element_object(node_id: NodeId, context: &mut Context) -> JsObject {
    let tag_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_tag_name),
    )
    .name(js_string!("get tagName"))
    .build();
    let id_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_id),
    )
    .name(js_string!("get id"))
    .build();
    let id_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_set_id),
    )
    .name(js_string!("set id"))
    .length(1)
    .build();
    let class_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_class_name),
    )
    .name(js_string!("get className"))
    .build();
    let class_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_set_class_name),
    )
    .name(js_string!("set className"))
    .length(1)
    .build();
    let text_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_text_content),
    )
    .name(js_string!("get textContent"))
    .build();
    let text_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_set_text_content),
    )
    .name(js_string!("set textContent"))
    .length(1)
    .build();
    let html_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_inner_html),
    )
    .name(js_string!("get innerHTML"))
    .build();
    let html_set = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_set_inner_html),
    )
    .name(js_string!("set innerHTML"))
    .length(1)
    .build();
    let parent_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_parent),
    )
    .name(js_string!("get parentNode"))
    .build();
    let children_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_children),
    )
    .name(js_string!("get children"))
    .build();
    let style_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_style),
    )
    .name(js_string!("get style"))
    .build();
    let class_list_get = FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(native_el_get_class_list),
    )
    .name(js_string!("get classList"))
    .build();

    let mut init = ObjectInitializer::with_native_data(node_id.0, context);
    init.accessor(
        js_string!("tagName"),
        Some(tag_get.clone()),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("nodeName"),
        Some(tag_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("id"),
        Some(id_get),
        Some(id_set),
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("className"),
        Some(class_get),
        Some(class_set),
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("textContent"),
        Some(text_get.clone()),
        Some(text_set.clone()),
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("innerText"),
        Some(text_get),
        Some(text_set),
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("innerHTML"),
        Some(html_get),
        Some(html_set),
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("parentNode"),
        Some(parent_get.clone()),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("parentElement"),
        Some(parent_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("children"),
        Some(children_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("style"),
        Some(style_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .accessor(
        js_string!("classList"),
        Some(class_list_get),
        None,
        Attribute::CONFIGURABLE | Attribute::ENUMERABLE,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_get_attribute),
        js_string!("getAttribute"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_set_attribute),
        js_string!("setAttribute"),
        2,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_remove_attribute),
        js_string!("removeAttribute"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_has_attribute),
        js_string!("hasAttribute"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_append_child),
        js_string!("appendChild"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_remove_child),
        js_string!("removeChild"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_remove),
        js_string!("remove"),
        0,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_query_selector),
        js_string!("querySelector"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_query_selector_all),
        js_string!("querySelectorAll"),
        1,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_add_event_listener),
        js_string!("addEventListener"),
        2,
    )
    .function(
        NativeFunction::from_fn_ptr(native_el_click),
        js_string!("click"),
        0,
    );
    init.build()
}

fn extract_node_id(val: &JsValue) -> JsResult<NodeId> {
    let obj = val.as_object().ok_or_else(|| {
        JsNativeError::typ().with_message("Expected a Kestrel DOM Element object")
    })?;
    let id = obj.downcast_ref::<u32>().ok_or_else(|| {
        JsNativeError::typ().with_message("Object is not a Kestrel DOM Element")
    })?;
    Ok(NodeId(*id))
}

pub(super) fn js_value_to_string(val: &JsValue, context: &mut Context) -> String {
    if val.is_undefined() {
        return "undefined".to_owned();
    }
    if val.is_null() {
        return "null".to_owned();
    }
    val.to_string(context)
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default()
}

fn log_console(level: ConsoleLevel, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = args
        .iter()
        .map(|a| js_value_to_string(a, context))
        .collect::<Vec<_>>()
        .join(" ");
    with_bridge(context, |b| {
        b.console_logs.push(ConsoleMessage { level, text });
        Ok(())
    })?;
    Ok(JsValue::undefined())
}

fn native_console_log(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    log_console(ConsoleLevel::Log, args, ctx)
}
fn native_console_info(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    log_console(ConsoleLevel::Info, args, ctx)
}
fn native_console_warn(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    log_console(ConsoleLevel::Warn, args, ctx)
}
fn native_console_error(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    log_console(ConsoleLevel::Error, args, ctx)
}

// --- `document` native functions ---

fn native_doc_get_title(_: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let t = with_dom(ctx, ArenaDom::extract_title)?;
    Ok(JsValue::from(JsString::from(t)))
}

fn native_doc_set_title(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let s = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_title(&s))?;
    Ok(JsValue::undefined())
}

fn native_doc_get_body(_: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let body = with_dom(ctx, ArenaDom::body_element)?;
    Ok(body.map_or(JsValue::null(), |id| JsValue::from(make_element_object(id, ctx))))
}

fn native_doc_get_document_element(
    _: &JsValue,
    _: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let html = with_dom(ctx, ArenaDom::html_element)?;
    Ok(html.map_or(JsValue::null(), |id| JsValue::from(make_element_object(id, ctx))))
}

fn native_doc_get_element_by_id(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = js_value_to_string(args.get_or_undefined(0), ctx);
    let found = with_dom(ctx, |dom| dom.get_element_by_id(&id))?;
    Ok(found.map_or(JsValue::null(), |nid| {
        JsValue::from(make_element_object(nid, ctx))
    }))
}

fn native_doc_query_selector(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let sel = js_value_to_string(args.get_or_undefined(0), ctx);
    let found = with_dom(ctx, |dom| dom.query_selector(&sel))?;
    Ok(found.map_or(JsValue::null(), |nid| {
        JsValue::from(make_element_object(nid, ctx))
    }))
}

fn native_doc_query_selector_all(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let sel = js_value_to_string(args.get_or_undefined(0), ctx);
    let nodes = with_dom(ctx, |dom| dom.query_selector_all(&sel))?;
    let objs: Vec<JsValue> = nodes
        .into_iter()
        .map(|nid| JsValue::from(make_element_object(nid, ctx)))
        .collect();
    Ok(JsArray::from_iter(objs, ctx).into())
}

fn native_doc_create_element(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let tag = js_value_to_string(args.get_or_undefined(0), ctx);
    let nid = with_dom_mut(ctx, false, |dom| dom.create_element(&tag))?;
    Ok(JsValue::from(make_element_object(nid, ctx)))
}

fn native_doc_create_text_node(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let text = js_value_to_string(args.get_or_undefined(0), ctx);
    let nid = with_dom_mut(ctx, false, |dom| dom.create_text(text))?;
    Ok(JsValue::from(make_element_object(nid, ctx)))
}

fn native_doc_add_event_listener(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let ev = js_value_to_string(args.get_or_undefined(0), ctx);
    if let Some(cb) = args.get_or_undefined(1).as_object() {
        add_listener(ctx, 0, &ev, cb.clone());
    }
    Ok(JsValue::undefined())
}

fn native_window_add_event_listener(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let ev = js_value_to_string(args.get_or_undefined(0), ctx);
    if let Some(cb) = args.get_or_undefined(1).as_object() {
        add_listener(ctx, WINDOW_EVENT_KEY, &ev, cb.clone());
    }
    Ok(JsValue::undefined())
}

// --- `Element` native functions ---

fn native_el_get_tag_name(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let name = with_dom(ctx, |dom| match dom.get(nid) {
        Some(n) => match n.as_element() {
            Some(el) => el.tag_name().to_ascii_uppercase(),
            None => "#text".to_owned(),
        },
        None => String::new(),
    })?;
    Ok(JsValue::from(JsString::from(name)))
}

fn native_el_get_id(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let val = with_dom(ctx, |dom| {
        dom.get_attribute(nid, "id").unwrap_or("").to_owned()
    })?;
    Ok(JsValue::from(JsString::from(val)))
}

fn native_el_set_id(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let val = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_attribute(nid, "id", &val))?;
    Ok(JsValue::undefined())
}

fn native_el_get_class_name(
    this: &JsValue,
    _: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let val = with_dom(ctx, |dom| {
        dom.get_attribute(nid, "class").unwrap_or("").to_owned()
    })?;
    Ok(JsValue::from(JsString::from(val)))
}

fn native_el_set_class_name(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let val = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_attribute(nid, "class", &val))?;
    Ok(JsValue::undefined())
}

fn native_el_get_text_content(
    this: &JsValue,
    _: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let text = with_dom(ctx, |dom| dom.text_content(nid))?;
    Ok(JsValue::from(JsString::from(text)))
}

fn native_el_set_text_content(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let text = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_text_content(nid, &text))?;
    Ok(JsValue::undefined())
}

fn native_el_get_inner_html(
    this: &JsValue,
    _: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let html = with_dom(ctx, |dom| dom.inner_html(nid))?;
    Ok(JsValue::from(JsString::from(html)))
}

fn native_el_set_inner_html(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let html = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_inner_html(nid, &html))?;
    Ok(JsValue::undefined())
}

fn native_el_get_parent(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let parent = with_dom(ctx, |dom| {
        dom.parent(nid)
            .filter(|&p| dom.node(p).as_element().is_some())
    })?;
    Ok(parent.map_or(JsValue::null(), |p| {
        JsValue::from(make_element_object(p, ctx))
    }))
}

fn native_el_get_children(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let kids = with_dom(ctx, |dom| {
        dom.children(nid)
            .filter(|&c| dom.node(c).as_element().is_some())
            .collect::<Vec<_>>()
    })?;
    let vals: Vec<JsValue> = kids
        .into_iter()
        .map(|c| JsValue::from(make_element_object(c, ctx)))
        .collect();
    Ok(JsArray::from_iter(vals, ctx).into())
}

fn native_el_get_style(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let factory = ctx
        .global_object()
        .get(js_string!("__kestrelMakeStyleProxy"), ctx)?;
    if let Some(fn_obj) = factory.as_object() {
        return fn_obj.call(&JsValue::undefined(), &[JsValue::from(nid.0)], ctx);
    }
    Ok(JsValue::undefined())
}

fn native_el_get_class_list(
    this: &JsValue,
    _: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let cl = ObjectInitializer::with_native_data(nid.0, ctx)
        .function(
            NativeFunction::from_fn_ptr(native_classlist_add),
            js_string!("add"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_classlist_remove),
            js_string!("remove"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_classlist_toggle),
            js_string!("toggle"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(native_classlist_contains),
            js_string!("contains"),
            1,
        )
        .build();
    Ok(JsValue::from(cl))
}

fn native_classlist_add(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let to_add: Vec<String> = args
        .iter()
        .map(|a| js_value_to_string(a, ctx))
        .filter(|s| !s.is_empty())
        .collect();
    with_dom_mut(ctx, true, |dom| {
        let mut classes: Vec<String> = dom
            .get_attribute(nid, "class")
            .unwrap_or("")
            .split_ascii_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        for c in to_add {
            if !classes.iter().any(|existing| existing == &c) {
                classes.push(c);
            }
        }
        dom.set_attribute(nid, "class", &classes.join(" "));
    })?;
    Ok(JsValue::undefined())
}

fn native_classlist_remove(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let to_remove: Vec<String> = args
        .iter()
        .map(|a| js_value_to_string(a, ctx))
        .collect();
    with_dom_mut(ctx, true, |dom| {
        let classes: Vec<&str> = dom
            .get_attribute(nid, "class")
            .unwrap_or("")
            .split_ascii_whitespace()
            .filter(|c| !to_remove.iter().any(|r| r == c))
            .collect();
        let joined = classes.join(" ");
        dom.set_attribute(nid, "class", &joined);
    })?;
    Ok(JsValue::undefined())
}

fn native_classlist_toggle(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let cls = js_value_to_string(args.get_or_undefined(0), ctx);
    let now_present = with_dom_mut(ctx, true, |dom| {
        let mut classes: Vec<String> = dom
            .get_attribute(nid, "class")
            .unwrap_or("")
            .split_ascii_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let present = if let Some(idx) = classes.iter().position(|c| c == &cls) {
            classes.remove(idx);
            false
        } else {
            classes.push(cls);
            true
        };
        dom.set_attribute(nid, "class", &classes.join(" "));
        present
    })?;
    Ok(JsValue::from(now_present))
}

fn native_classlist_contains(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let cls = js_value_to_string(args.get_or_undefined(0), ctx);
    let has = with_dom(ctx, |dom| {
        dom.get(nid)
            .and_then(|n| n.as_element())
            .is_some_and(|e| e.has_class(&cls))
    })?;
    Ok(JsValue::from(has))
}

fn native_el_get_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let name = js_value_to_string(args.get_or_undefined(0), ctx);
    let val = with_dom(ctx, |dom| dom.get_attribute(nid, &name).map(ToOwned::to_owned))?;
    Ok(val.map_or(JsValue::null(), |v| JsValue::from(JsString::from(v))))
}

fn native_el_set_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let name = js_value_to_string(args.get_or_undefined(0), ctx);
    let val = js_value_to_string(args.get_or_undefined(1), ctx);
    with_dom_mut(ctx, true, |dom| dom.set_attribute(nid, &name, &val))?;
    Ok(JsValue::undefined())
}

fn native_el_remove_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let name = js_value_to_string(args.get_or_undefined(0), ctx);
    with_dom_mut(ctx, true, |dom| dom.remove_attribute(nid, &name))?;
    Ok(JsValue::undefined())
}

fn native_el_has_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let name = js_value_to_string(args.get_or_undefined(0), ctx);
    let has = with_dom(ctx, |dom| dom.get_attribute(nid, &name).is_some())?;
    Ok(JsValue::from(has))
}

fn native_el_append_child(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let parent_id = extract_node_id(this)?;
    let child_val = args.get_or_undefined(0);
    let child_id = extract_node_id(child_val)?;
    with_dom_mut(ctx, true, |dom| dom.append_child(parent_id, child_id))?;
    Ok(child_val.clone())
}

fn native_el_remove_child(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let _parent_id = extract_node_id(this)?;
    let child_val = args.get_or_undefined(0);
    let child_id = extract_node_id(child_val)?;
    with_dom_mut(ctx, true, |dom| dom.remove_from_parent(child_id))?;
    Ok(child_val.clone())
}

fn native_el_remove(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    with_dom_mut(ctx, true, |dom| dom.remove_from_parent(nid))?;
    Ok(JsValue::undefined())
}

fn native_el_query_selector(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let sel = js_value_to_string(args.get_or_undefined(0), ctx);
    let found = with_dom(ctx, |dom| dom.query_selector_within(nid, &sel))?;
    Ok(found.map_or(JsValue::null(), |id| {
        JsValue::from(make_element_object(id, ctx))
    }))
}

fn native_el_query_selector_all(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let sel = js_value_to_string(args.get_or_undefined(0), ctx);
    let nodes = with_dom(ctx, |dom| dom.query_selector_all_within(nid, &sel))?;
    let vals: Vec<JsValue> = nodes
        .into_iter()
        .map(|id| JsValue::from(make_element_object(id, ctx)))
        .collect();
    Ok(JsArray::from_iter(vals, ctx).into())
}

fn native_el_add_event_listener(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let event_type = js_value_to_string(args.get_or_undefined(0), ctx).to_ascii_lowercase();
    if let Some(cb) = args.get_or_undefined(1).as_object() {
        add_listener(ctx, nid.0, &event_type, cb.clone());
        if event_type == "click" {
            with_dom_mut(ctx, false, |dom| dom.set_has_click_listener(nid, true))?;
        }
    }
    Ok(JsValue::undefined())
}

fn native_el_click(this: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = extract_node_id(this)?;
    let _ = dispatch_click_inner(ctx, nid);
    Ok(JsValue::undefined())
}

// --- Inline style proxy native callbacks ---

fn native_style_get(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = NodeId(args.get_or_undefined(0).to_u32(ctx)?);
    let prop = js_value_to_string(args.get_or_undefined(1), ctx);
    let val = with_dom(ctx, |dom| {
        let raw = dom.get_attribute(nid, "style").unwrap_or("");
        if prop == "__cssText" {
            return raw.to_owned();
        }
        let target = if prop.starts_with("--") {
            prop.clone()
        } else {
            prop.to_ascii_lowercase()
        };
        let mut found = String::new();
        for decl in parse_inline_declarations(raw) {
            if decl.name == target {
                found = decl.value;
            }
        }
        found
    })?;
    Ok(JsValue::from(JsString::from(val)))
}

fn native_style_set(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let nid = NodeId(args.get_or_undefined(0).to_u32(ctx)?);
    let prop = js_value_to_string(args.get_or_undefined(1), ctx);
    let val = js_value_to_string(args.get_or_undefined(2), ctx);

    with_dom_mut(ctx, true, |dom| {
        if prop == "__cssText" {
            dom.set_attribute(nid, "style", &val);
            return;
        }
        let key = if prop.starts_with("--") {
            prop
        } else {
            prop.to_ascii_lowercase()
        };
        let raw = dom.get_attribute(nid, "style").unwrap_or("").to_owned();
        let mut decls = parse_inline_declarations(&raw);
        decls.retain(|d| d.name != key);
        if !val.trim().is_empty() {
            decls.push(crate::css::Declaration {
                name: key,
                value: val,
                important: false,
            });
        }
        let serialized: String = decls
            .into_iter()
            .map(|d| {
                if d.important {
                    format!("{}: {} !important;", d.name, d.value)
                } else {
                    format!("{}: {};", d.name, d.value)
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        dom.set_attribute(nid, "style", &serialized);
    })?;
    Ok(JsValue::undefined())
}

// --- `localStorage` native callbacks ---

fn native_storage_length(_: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let len = with_bridge(ctx, |b| Ok(b.local_storage.len() as u32))?;
    Ok(JsValue::from(len))
}

fn native_storage_get_item(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let key = js_value_to_string(args.get_or_undefined(0), ctx);
    let val = with_bridge(ctx, |b| Ok(b.local_storage.get(&key).cloned()))?;
    Ok(val.map_or(JsValue::null(), |v| JsValue::from(JsString::from(v))))
}

fn native_storage_set_item(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let key = js_value_to_string(args.get_or_undefined(0), ctx);
    let val = js_value_to_string(args.get_or_undefined(1), ctx);
    with_bridge(ctx, |b| {
        b.local_storage.insert(key, val);
        Ok(())
    })?;
    Ok(JsValue::undefined())
}

fn native_storage_remove_item(
    _: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let key = js_value_to_string(args.get_or_undefined(0), ctx);
    with_bridge(ctx, |b| {
        b.local_storage.remove(&key);
        Ok(())
    })?;
    Ok(JsValue::undefined())
}

fn native_storage_clear(_: &JsValue, _: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    with_bridge(ctx, |b| {
        b.local_storage.clear();
        Ok(())
    })?;
    Ok(JsValue::undefined())
}

// ============================================================================
// Send + Sync Per-Page JS Handle (Demand-Spawned Auto-Reaping JS Worker Thread)
// ============================================================================

pub(super) enum JsWorkerCmd {
    Create {
        id: u64,
        url: String,
        viewport: Viewport,
        config: JsConfig,
        reply: mpsc::SyncSender<()>,
    },
    SetViewport {
        id: u64,
        viewport: Viewport,
    },
    EvalScripts {
        id: u64,
        dom: ArenaDom,
        scripts: Vec<String>,
        reply: mpsc::SyncSender<(ArenaDom, JsExecReport)>,
    },
    DispatchClick {
        id: u64,
        dom: ArenaDom,
        target: NodeId,
        reply: mpsc::SyncSender<(ArenaDom, JsExecReport)>,
    },
    Destroy {
        id: u64,
        reply: mpsc::SyncSender<()>,
    },
    Shutdown,
}

pub(super) struct JsWorker {
    pub(super) generation: u64,
    pub(super) tx: mpsc::Sender<JsWorkerCmd>,
    pub(super) join: Option<std::thread::JoinHandle<()>>,
    pub(super) active_pages: usize,
}

pub(super) static JS_WORKER: Mutex<Option<JsWorker>> = Mutex::new(None);
pub(super) static NEXT_JS_PAGE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_JS_WORKER_GEN: AtomicU64 = AtomicU64::new(1);

pub(super) fn spawn_js_worker() -> JsWorker {
    let generation = NEXT_JS_WORKER_GEN.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel::<JsWorkerCmd>();
    let join = std::thread::Builder::new()
        .name("kestrel-js-worker".to_owned())
        .spawn(move || {
            let mut pages: HashMap<u64, JsRuntime> = HashMap::new();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    JsWorkerCmd::Create {
                        id,
                        url,
                        viewport,
                        config,
                        reply,
                    } => {
                        pages.insert(id, JsRuntime::new(&url, viewport, config));
                        let _ = reply.send(());
                    }
                    JsWorkerCmd::SetViewport { id, viewport } => {
                        if let Some(rt) = pages.get_mut(&id) {
                            rt.set_viewport(viewport);
                        }
                    }
                    JsWorkerCmd::EvalScripts {
                        id,
                        mut dom,
                        scripts,
                        reply,
                    } => {
                        let report = if let Some(rt) = pages.get_mut(&id) {
                            let refs: Vec<&str> = scripts.iter().map(String::as_str).collect();
                            rt.eval_scripts(&mut dom, &refs)
                        } else {
                            JsExecReport::default()
                        };
                        let _ = reply.send((dom, report));
                    }
                    JsWorkerCmd::DispatchClick {
                        id,
                        mut dom,
                        target,
                        reply,
                    } => {
                        let report = if let Some(rt) = pages.get_mut(&id) {
                            rt.dispatch_click(&mut dom, target)
                        } else {
                            JsExecReport::default()
                        };
                        let _ = reply.send((dom, report));
                    }
                    JsWorkerCmd::Destroy { id, reply } => {
                        pages.remove(&id);
                        pages.shrink_to_fit();
                        boa_engine::gc::force_collect();
                        let _ = reply.send(());
                    }
                    JsWorkerCmd::Shutdown => {
                        pages.clear();
                        boa_engine::gc::force_collect();
                        break;
                    }
                }
            }
            // Release all thread-local Boa GC state before thread termination.
            pages.clear();
            boa_engine::gc::force_collect();
        })
        .expect("failed to spawn kestrel-js-worker thread");
    JsWorker {
        generation,
        tx,
        join: Some(join),
        active_pages: 0,
    }
}

} // end mod boa_impl

static ACTIVE_KESTREL_CONTEXTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
enum JsPageBackend {
    /// Naturally `Send` `kestrel-js` runtime held directly inline — ZERO OS worker thread!
    Kestrel(Mutex<Option<Box<KestrelJsRuntime>>>),
    /// Legacy `boa_engine` worker-thread backend.
    #[cfg(feature = "boa-legacy")]
    Boa {
        id: u64,
        worker_gen: u64,
        tx: Mutex<Option<mpsc::Sender<boa_impl::JsWorkerCmd>>>,
    },
}

/// Thread-safe (`Send + Sync`) handle to a live per-page JS context.
///
/// Under the default [`JsEngineKind::KestrelJs`] engine, the VM lives directly inside a `Mutex`
/// with **zero background OS worker threads** and ~60-90 KiB RAM footprint.
/// Pages with no scripts never allocate a `JsPageHandle` (zero JS RAM overhead).
#[derive(Debug)]
pub struct JsPageHandle {
    backend: JsPageBackend,
}

impl JsPageHandle {
    /// Conservative estimated RAM footprint of one live Boa JS realm/context (~1 MiB).
    pub const ESTIMATED_CONTEXT_BYTES: usize = 1024 * 1024;

    /// Returns the number of currently live JS page contexts across the process.
    pub fn active_context_count() -> usize {
        #[cfg(feature = "boa-legacy")]
        let boa = {
            let guard = boa_impl::JS_WORKER
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map_or(0, |w| w.active_pages)
        };
        #[cfg(not(feature = "boa-legacy"))]
        let boa = 0usize;
        boa + ACTIVE_KESTREL_CONTEXTS.load(Ordering::Relaxed)
    }

    /// Returns `true` if the legacy Boa background `"kestrel-js-worker"` thread is currently running.
    pub fn is_worker_running() -> bool {
        #[cfg(feature = "boa-legacy")]
        {
            let guard = boa_impl::JS_WORKER
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.is_some()
        }
        #[cfg(not(feature = "boa-legacy"))]
        {
            false
        }
    }

    pub fn create(url: &str, viewport: Viewport, config: JsConfig) -> Self {
        match config.engine {
            JsEngineKind::KestrelJs => {
                let rt = KestrelJsRuntime::new(url, viewport, config);
                ACTIVE_KESTREL_CONTEXTS.fetch_add(1, Ordering::Relaxed);
                Self {
                    backend: JsPageBackend::Kestrel(Mutex::new(Some(Box::new(rt)))),
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsEngineKind::Boa => {
                let id = boa_impl::NEXT_JS_PAGE_ID.fetch_add(1, Ordering::Relaxed);
                let (worker_gen, tx) = {
                    let mut guard = boa_impl::JS_WORKER
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let worker = guard.get_or_insert_with(boa_impl::spawn_js_worker);
                    worker.active_pages += 1;
                    (worker.generation, worker.tx.clone())
                };
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                let _ = tx.send(boa_impl::JsWorkerCmd::Create {
                    id,
                    url: url.to_owned(),
                    viewport,
                    config,
                    reply: reply_tx,
                });
                let _ = reply_rx.recv();
                Self {
                    backend: JsPageBackend::Boa {
                        id,
                        worker_gen,
                        tx: Mutex::new(Some(tx)),
                    },
                }
            }
            #[cfg(not(feature = "boa-legacy"))]
            JsEngineKind::Boa => {
                tracing::warn!("boa-legacy feature disabled in this build; using kestrel-js");
                let rt = KestrelJsRuntime::new(url, viewport, config);
                ACTIVE_KESTREL_CONTEXTS.fetch_add(1, Ordering::Relaxed);
                Self {
                    backend: JsPageBackend::Kestrel(Mutex::new(Some(Box::new(rt)))),
                }
            }
        }
    }

    /// Accurate resident memory estimate for this page's live JS engine instance.
    pub fn estimated_memory_bytes(&self) -> usize {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                guard.as_deref().map_or(0, KestrelJsRuntime::estimated_memory_bytes)
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { tx, .. } => {
                if tx.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                    Self::ESTIMATED_CONTEXT_BYTES
                } else {
                    0
                }
            }
        }
    }

    pub fn set_viewport(&self, viewport: Viewport) {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    rt.set_viewport(viewport);
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { id, tx, .. } => {
                let sender = tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(tx) = sender {
                    let _ = tx.send(boa_impl::JsWorkerCmd::SetViewport { id: *id, viewport });
                }
            }
        }
    }

    pub fn eval_scripts(&self, dom: &mut ArenaDom, scripts: Vec<String>) -> JsExecReport {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    let refs: Vec<&str> = scripts.iter().map(String::as_str).collect();
                    rt.eval_scripts(dom, &refs)
                } else {
                    JsExecReport::default()
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { id, tx, .. } => {
                let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                    return JsExecReport::default();
                };
                let moved = std::mem::take(dom);
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                let _ = tx.send(boa_impl::JsWorkerCmd::EvalScripts {
                    id: *id,
                    dom: moved,
                    scripts,
                    reply: reply_tx,
                });
                if let Ok((updated_dom, report)) = reply_rx.recv() {
                    *dom = updated_dom;
                    report
                } else {
                    JsExecReport::default()
                }
            }
        }
    }

    pub fn eval_script_units(&self, dom: &mut ArenaDom, units: Vec<ScriptUnit>) -> JsExecReport {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    rt.eval_script_units(dom, &units)
                } else {
                    JsExecReport::default()
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { .. } => {
                let classic: Vec<String> = units
                    .into_iter()
                    .map(|u| match u {
                        ScriptUnit::Classic(s) | ScriptUnit::Module { source: s, .. } => s,
                    })
                    .collect();
                self.eval_scripts(dom, classic)
            }
        }
    }

    pub fn register_module(&self, specifier: impl Into<String>, source: impl Into<String>) {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    rt.register_module(specifier, source);
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { .. } => {
                let _ = (specifier, source);
            }
        }
    }

    pub fn tick_event_loop(&self, dom: &mut ArenaDom, advance_ms: u64) -> JsExecReport {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    rt.tick_event_loop(dom, advance_ms)
                } else {
                    JsExecReport::default()
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { .. } => JsExecReport::default(),
        }
    }

    pub fn dispatch_click(&self, dom: &mut ArenaDom, target: NodeId) -> JsExecReport {
        match &self.backend {
            JsPageBackend::Kestrel(mu) => {
                let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rt) = guard.as_deref_mut() {
                    rt.dispatch_click(dom, target)
                } else {
                    JsExecReport::default()
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { id, tx, .. } => {
                let Some(tx) = tx.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                    return JsExecReport::default();
                };
                let moved = std::mem::take(dom);
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                let _ = tx.send(boa_impl::JsWorkerCmd::DispatchClick {
                    id: *id,
                    dom: moved,
                    target,
                    reply: reply_tx,
                });
                if let Ok((updated_dom, report)) = reply_rx.recv() {
                    *dom = updated_dom;
                    report
                } else {
                    JsExecReport::default()
                }
            }
        }
    }

    /// Synchronously destroys this page's JS context and returns its memory immediately.
    pub fn shutdown(&mut self) {
        match &mut self.backend {
            JsPageBackend::Kestrel(mu) => {
                let guard = mu.get_mut().unwrap_or_else(|e| e.into_inner());
                if guard.take().is_some() {
                    ACTIVE_KESTREL_CONTEXTS.fetch_sub(1, Ordering::Relaxed);
                }
            }
            #[cfg(feature = "boa-legacy")]
            JsPageBackend::Boa { id, worker_gen, tx } => {
                let Some(tx) = tx.get_mut().unwrap_or_else(|e| e.into_inner()).take() else {
                    return;
                };

                let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                if tx
                    .send(boa_impl::JsWorkerCmd::Destroy {
                        id: *id,
                        reply: ack_tx,
                    })
                    .is_ok()
                {
                    let _ = ack_rx.recv();
                }
                drop(tx);

                let worker_to_stop = {
                    let mut guard = boa_impl::JS_WORKER
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(worker) = guard.as_mut() {
                        if worker.generation == *worker_gen {
                            worker.active_pages = worker.active_pages.saturating_sub(1);
                            if worker.active_pages == 0 {
                                guard.take()
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some(mut worker) = worker_to_stop {
                    let _ = worker.tx.send(boa_impl::JsWorkerCmd::Shutdown);
                    drop(worker.tx);
                    if let Some(join) = worker.join.take() {
                        if join.thread().id() != std::thread::current().id() {
                            let _ = join.join();
                        }
                    }
                }
            }
        }
    }
}

impl Drop for JsPageHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
