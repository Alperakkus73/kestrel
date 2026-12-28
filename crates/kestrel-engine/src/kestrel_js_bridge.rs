//! Native `kestrel-js` Web DOM Bridge for `kestrel-engine`.
//!
//! Unlike `boa_engine` (`!Send`, requiring a dedicated OS worker thread + `mpsc` channel +
//! `thread_local!`), `kestrel_js::JsEngine` is **naturally `Send` and zero-`unsafe`**.
//! `KestrelJsRuntime` owns its `JsEngine` directly with:
//! - Shared `element_proto` & `classlist_proto` prototypes -> **1 tiny slotless `HostObject` per DOM element**
//! - Full lockstep Web DOM parity (`console`, `document`, `Element`, `style` Proxy, `classList`,
//!   `addEventListener`, inline `onclick`, event bubbling + `preventDefault`/`stopPropagation`,
//!   `window`, `navigator`, `location`, `localStorage`, `DOMContentLoaded`, `load`).

use std::collections::HashMap;
use std::time::Instant;

use ahash::AHashMap;
use kestrel_js::{JsEngine, JsError, JsLimits, JsValue, ObjId, ObjectKind, PropFlags};
use kestrel_types::{KestrelError, KestrelResult, Viewport};
use url::Url;

use crate::css::parse_inline_declarations;
use crate::dom::{ArenaDom, NodeId};
use crate::js::{ConsoleLevel, ConsoleMessage, JsConfig, JsExecReport, ScriptUnit};
use crate::web_apis::{
    self, DomMutationEvent, WebApiState,
};

pub(crate) const WINDOW_EVENT_KEY: u32 = u32::MAX;
pub(crate) const HOST_KIND_ELEMENT: u32 = 1;
const HOST_KIND_CLASSLIST: u32 = 2;

pub(crate) struct KestrelDomHost {
    pub(crate) dom: Option<ArenaDom>,
    pub(crate) dom_mutated: bool,
    pub(crate) console_logs: Vec<ConsoleMessage>,
    pub(crate) local_storage: AHashMap<String, String>,
    pub(crate) viewport: Viewport,
    pub(crate) default_prevented: bool,
    pub(crate) propagation_stopped: bool,
    pub(crate) listeners: HashMap<(u32, String), Vec<ObjId>>,
    pub(crate) element_proto: ObjId,
    pub(crate) classlist_proto: ObjId,
    pub(crate) web: WebApiState,
}

/// Naturally `Send`, zero-worker-thread per-page JS runtime backed by `kestrel-js`.
pub struct KestrelJsRuntime {
    engine: JsEngine,
}

impl std::fmt::Debug for KestrelJsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KestrelJsRuntime")
            .field("estimated_bytes", &self.engine.estimated_memory_bytes())
            .finish()
    }
}

impl KestrelJsRuntime {
    pub fn new(url: &str, viewport: Viewport, config: JsConfig) -> Self {
        let limits = JsLimits {
            max_instructions: config
                .loop_iteration_limit
                .saturating_mul(40)
                .clamp(500_000, 2_000_000),
            max_loop_iterations: config.loop_iteration_limit,
            max_call_depth: config.recursion_limit,
            max_stack_size: config.stack_size_limit,
            max_heap_bytes: 16 * 1024 * 1024,
        };
        let mut engine = JsEngine::with_limits(limits);

        if let Some(ref loader) = config.module_loader {
            engine.set_module_loader(web_apis::wrap_arc_module_loader(std::sync::Arc::clone(
                loader,
            )));
        } else if let Some(ref fh) = config.fetch_handler {
            engine.set_module_loader(web_apis::wrap_fetch_module_loader(std::sync::Arc::clone(
                fh,
            )));
        }

        let element_proto = build_element_prototype(&mut engine).expect("element_proto");
        let classlist_proto = build_classlist_prototype(&mut engine).expect("classlist_proto");
        engine.add_gc_root(element_proto);
        engine.add_gc_root(classlist_proto);

        let web = WebApiState::new(&mut engine, url, &config).expect("web api prototypes");

        engine.set_host_data(KestrelDomHost {
            dom: None,
            dom_mutated: false,
            console_logs: Vec::new(),
            local_storage: AHashMap::new(),
            viewport,
            default_prevented: false,
            propagation_stopped: false,
            listeners: HashMap::new(),
            element_proto,
            classlist_proto,
            web,
        });

        install_web_globals(&mut engine, url, viewport, &config.user_agent)
            .expect("install kestrel-js web globals");

        Self { engine }
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        self.engine.estimated_memory_bytes()
    }

    pub fn register_module(&mut self, specifier: impl Into<String>, source: impl Into<String>) {
        self.engine.register_module(specifier, source);
    }

    pub fn set_viewport(&mut self, viewport: Viewport) {
        if let Some(host) = self.engine.host_data_mut::<KestrelDomHost>() {
            host.viewport = viewport;
        }
        self.engine
            .set_global("innerWidth", JsValue::from_i32(viewport.width as i32));
        self.engine
            .set_global("innerHeight", JsValue::from_i32(viewport.height as i32));
        self.engine
            .set_global("devicePixelRatio", JsValue::from_f64(viewport.dpr as f64));
    }

    pub fn eval_scripts(&mut self, dom: &mut ArenaDom, scripts: &[&str]) -> JsExecReport {
        let units: Vec<ScriptUnit> = scripts
            .iter()
            .map(|s| ScriptUnit::Classic((*s).to_owned()))
            .collect();
        self.eval_script_units(dom, &units)
    }

    pub fn eval_script_units(&mut self, dom: &mut ArenaDom, units: &[ScriptUnit]) -> JsExecReport {
        const MAX_NAV_JS_WALL_MS: u128 = 450;
        const MAX_SINGLE_SCRIPT_BYTES: usize = 512 * 1024;

        let start = Instant::now();
        let taken = std::mem::take(dom);
        let (max_ticks, window_ms, start_virtual_ms) =
            if let Some(host) = self.engine.host_data_mut::<KestrelDomHost>() {
                host.dom = Some(taken);
                host.dom_mutated = false;
                host.console_logs.clear();
                (
                    host.web.max_event_loop_ticks,
                    host.web.max_virtual_clock_ms as f64,
                    host.web.virtual_now_ms,
                )
            } else {
                (256, 5_000.0, 0.0)
            };

        let mut errors = Vec::new();
        let mut last_value = String::new();

        for unit in units {
            if start.elapsed().as_millis() >= MAX_NAV_JS_WALL_MS {
                errors.push(format!(
                    "JS navigation time budget ({MAX_NAV_JS_WALL_MS} ms) reached; remaining scripts deferred"
                ));
                break;
            }
            match unit {
                ScriptUnit::Classic(code) => {
                    if code.trim().is_empty() {
                        continue;
                    }
                    if code.len() > MAX_SINGLE_SCRIPT_BYTES {
                        errors.push(format!(
                            "Skipped oversized script bundle ({} KiB > {} KiB mobile Lite cap)",
                            code.len() / 1024,
                            MAX_SINGLE_SCRIPT_BYTES / 1024
                        ));
                        continue;
                    }
                    match self.engine.eval(code) {
                        Ok(val) => {
                            last_value = self.engine.value_to_string(val);
                        }
                        Err(err) => {
                            errors.push(self.engine.format_error(&err));
                        }
                    }
                }
                ScriptUnit::Module { specifier, source } => {
                    if source.trim().is_empty() {
                        continue;
                    }
                    if source.len() > MAX_SINGLE_SCRIPT_BYTES {
                        errors.push(format!(
                            "Skipped oversized module `{specifier}` ({} KiB > {} KiB mobile Lite cap)",
                            source.len() / 1024,
                            MAX_SINGLE_SCRIPT_BYTES / 1024
                        ));
                        continue;
                    }
                    match self.engine.eval_module(specifier, source) {
                        Ok(_) => {
                            last_value = "undefined".to_owned();
                        }
                        Err(err) => {
                            errors.push(self.engine.format_error(&err));
                        }
                    }
                }
            }
        }

        if start.elapsed().as_millis() < MAX_NAV_JS_WALL_MS {
            errors.extend(dispatch_lifecycle_event(&mut self.engine, "DOMContentLoaded"));
        }
        if start.elapsed().as_millis() < MAX_NAV_JS_WALL_MS {
            errors.extend(dispatch_lifecycle_event(&mut self.engine, "load"));
        }
        if start.elapsed().as_millis() < MAX_NAV_JS_WALL_MS {
            errors.extend(web_apis::drain_event_loop(
                &mut self.engine,
                start_virtual_ms + window_ms,
                max_ticks,
            ));
        }

        let (updated_dom, console_logs, dom_mutated, local_storage) = {
            let host = self
                .engine
                .host_data_mut::<KestrelDomHost>()
                .expect("KestrelDomHost attached");
            (
                host.dom.take(),
                std::mem::take(&mut host.console_logs),
                host.dom_mutated,
                host.local_storage.clone(),
            )
        };
        if let Some(d) = updated_dom {
            *dom = d;
        }
        JsExecReport {
            console_logs,
            errors,
            dom_mutated,
            handled: false,
            default_prevented: false,
            last_value,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            local_storage,
        }
    }

    pub fn tick_event_loop(&mut self, dom: &mut ArenaDom, advance_ms: u64) -> JsExecReport {
        let start = Instant::now();
        let taken = std::mem::take(dom);
        let (target_ms, max_ticks) =
            if let Some(host) = self.engine.host_data_mut::<KestrelDomHost>() {
                host.dom = Some(taken);
                host.dom_mutated = false;
                host.console_logs.clear();
                let target = host.web.virtual_now_ms + advance_ms as f64;
                (target, host.web.max_event_loop_ticks)
            } else {
                (advance_ms as f64, 256)
            };

        let errors = web_apis::drain_event_loop(&mut self.engine, target_ms, max_ticks);
        if let Some(host) = self.engine.host_data_mut::<KestrelDomHost>() {
            if host.web.virtual_now_ms < target_ms {
                host.web.virtual_now_ms = target_ms;
            }
        }

        let (updated_dom, console_logs, dom_mutated, local_storage) = {
            let host = self
                .engine
                .host_data_mut::<KestrelDomHost>()
                .expect("KestrelDomHost attached");
            (
                host.dom.take(),
                std::mem::take(&mut host.console_logs),
                host.dom_mutated,
                host.local_storage.clone(),
            )
        };
        if let Some(d) = updated_dom {
            *dom = d;
        }
        JsExecReport {
            console_logs,
            errors,
            dom_mutated,
            handled: false,
            default_prevented: false,
            last_value: String::new(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            local_storage,
        }
    }

    pub fn eval(&mut self, dom: &mut ArenaDom, script: &str) -> KestrelResult<JsExecReport> {
        let report = self.eval_scripts(dom, &[script]);
        if let Some(first_err) = report.errors.first() {
            Err(KestrelError::JsExecution(first_err.clone()))
        } else {
            Ok(report)
        }
    }

    pub fn dispatch_click(&mut self, dom: &mut ArenaDom, target: NodeId) -> JsExecReport {
        let start = Instant::now();
        let taken = std::mem::take(dom);
        let (max_ticks, target_ms) =
            if let Some(host) = self.engine.host_data_mut::<KestrelDomHost>() {
                host.dom = Some(taken);
                host.dom_mutated = false;
                host.console_logs.clear();
                host.default_prevented = false;
                host.propagation_stopped = false;
                (
                    host.web.max_event_loop_ticks,
                    host.web.virtual_now_ms + host.web.max_virtual_clock_ms as f64,
                )
            } else {
                (256, 5_000.0)
            };

        let (handled, mut errors) = dispatch_click_inner(&mut self.engine, target);
        errors.extend(web_apis::drain_event_loop(&mut self.engine, target_ms, max_ticks));

        let (updated_dom, console_logs, dom_mutated, default_prevented, local_storage) = {
            let host = self
                .engine
                .host_data_mut::<KestrelDomHost>()
                .expect("KestrelDomHost attached");
            (
                host.dom.take(),
                std::mem::take(&mut host.console_logs),
                host.dom_mutated,
                host.default_prevented,
                host.local_storage.clone(),
            )
        };
        if let Some(d) = updated_dom {
            *dom = d;
        }
        JsExecReport {
            console_logs,
            errors,
            dom_mutated,
            handled,
            default_prevented,
            last_value: String::new(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            local_storage,
        }
    }
}

// ============================================================================
// Host Data & DOM Access Helpers
// ============================================================================

pub(crate) fn with_host<R>(
    engine: &JsEngine,
    f: impl FnOnce(&KestrelDomHost) -> Result<R, JsError>,
) -> Result<R, JsError> {
    let host = engine
        .host_data::<KestrelDomHost>()
        .ok_or_else(|| JsError::RuntimeError("Kestrel DOM host missing".into()))?;
    f(host)
}

pub(crate) fn with_host_mut<R>(
    engine: &mut JsEngine,
    f: impl FnOnce(&mut KestrelDomHost) -> Result<R, JsError>,
) -> Result<R, JsError> {
    let host = engine
        .host_data_mut::<KestrelDomHost>()
        .ok_or_else(|| JsError::RuntimeError("Kestrel DOM host missing".into()))?;
    f(host)
}

pub(crate) fn with_dom<R>(engine: &JsEngine, f: impl FnOnce(&ArenaDom) -> R) -> Result<R, JsError> {
    with_host(engine, |h| {
        let dom = h
            .dom
            .as_ref()
            .ok_or_else(|| JsError::RuntimeError("DOM not currently attached".into()))?;
        Ok(f(dom))
    })
}

pub(crate) fn with_dom_mut<R>(
    engine: &mut JsEngine,
    mark_mutated: bool,
    f: impl FnOnce(&mut ArenaDom) -> R,
) -> Result<R, JsError> {
    with_host_mut(engine, |h| {
        let dom = h
            .dom
            .as_mut()
            .ok_or_else(|| JsError::RuntimeError("DOM not currently attached".into()))?;
        let out = f(dom);
        if mark_mutated {
            h.dom_mutated = true;
        }
        Ok(out)
    })
}

pub(crate) fn extract_node_id(
    engine: &JsEngine,
    val: JsValue,
    expected_kind: u32,
) -> Result<NodeId, JsError> {
    let oid = val
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("Expected a Kestrel DOM object".into()))?;
    let obj = engine
        .heap
        .get_obj(oid)
        .ok_or_else(|| JsError::TypeError("Invalid DOM object handle".into()))?;
    match obj.kind {
        ObjectKind::HostObject {
            host_tag,
            host_kind,
        } if host_kind == expected_kind => Ok(NodeId(host_tag as u32)),
        _ => Err(JsError::TypeError("Object is not a Kestrel DOM Element".into())),
    }
}

pub(crate) fn make_element_object(engine: &mut JsEngine, node_id: NodeId) -> Result<JsValue, JsError> {
    let proto = with_host(engine, |h| Ok(h.element_proto))?;
    let oid = engine.alloc_host_object(node_id.0 as u64, HOST_KIND_ELEMENT, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn make_classlist_object(engine: &mut JsEngine, node_id: NodeId) -> Result<JsValue, JsError> {
    let proto = with_host(engine, |h| Ok(h.classlist_proto))?;
    let oid = engine.alloc_host_object(node_id.0 as u64, HOST_KIND_CLASSLIST, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

pub(crate) fn arg_str(engine: &JsEngine, args: &[JsValue], idx: usize) -> String {
    args.get(idx)
        .map(|&v| engine.value_to_string(v))
        .unwrap_or_else(|| "undefined".to_owned())
}

pub(crate) fn add_listener(engine: &mut JsEngine, key: u32, event_type: &str, cb: ObjId) {
    engine.add_gc_root(cb);
    if let Some(host) = engine.host_data_mut::<KestrelDomHost>() {
        host.listeners
            .entry((key, event_type.to_ascii_lowercase()))
            .or_default()
            .push(cb);
    }
}

pub(crate) fn remove_listener(engine: &mut JsEngine, key: u32, event_type: &str, cb: ObjId) {
    if let Some(host) = engine.host_data_mut::<KestrelDomHost>() {
        if let Some(list) = host.listeners.get_mut(&(key, event_type.to_ascii_lowercase())) {
            list.retain(|&existing| existing != cb);
        }
    }
}

pub(crate) fn get_listeners(engine: &JsEngine, key: u32, event_type: &str) -> Vec<ObjId> {
    engine
        .host_data::<KestrelDomHost>()
        .and_then(|h| h.listeners.get(&(key, event_type.to_ascii_lowercase())))
        .cloned()
        .unwrap_or_default()
}

// ============================================================================
// Event Dispatch
// ============================================================================

fn make_event_object(
    engine: &mut JsEngine,
    event_type: &str,
    target: Option<JsValue>,
    current_target: Option<JsValue>,
) -> Result<JsValue, JsError> {
    let ev = engine.alloc_ordinary_object()?;
    let type_v = engine.alloc_string_val(event_type.to_owned())?;
    let tk = engine.interner.intern("type");
    let target_k = engine.interner.intern("target");
    let cur_k = engine.interner.intern("currentTarget");
    engine.define_own_data(ev, tk, type_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(
        ev,
        target_k,
        target.unwrap_or(JsValue::NULL),
        PropFlags::DATA_DEFAULT,
    );
    engine.define_own_data(
        ev,
        cur_k,
        current_target.unwrap_or(JsValue::NULL),
        PropFlags::DATA_DEFAULT,
    );
    engine.define_accessor(
        ev,
        "defaultPrevented",
        0,
        Some(|eng, _, _, _| {
            let dp = with_host(eng, |h| Ok(h.default_prevented))?;
            Ok(JsValue::from_bool(dp))
        }),
        None,
    )?;
    engine.define_method(ev, "preventDefault", 0, |eng, _, _, _| {
        with_host_mut(eng, |h| {
            h.default_prevented = true;
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(ev, "stopPropagation", 0, |eng, _, _, _| {
        with_host_mut(eng, |h| {
            h.propagation_stopped = true;
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    Ok(JsValue::from_obj_id(ev))
}

fn dispatch_lifecycle_event(engine: &mut JsEngine, event_name: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let listeners: Vec<ObjId> = get_listeners(engine, 0, event_name)
        .into_iter()
        .chain(get_listeners(engine, WINDOW_EVENT_KEY, event_name))
        .collect();
    if listeners.is_empty() {
        return errors;
    }
    let Ok(ev_obj) = make_event_object(engine, event_name, None, None) else {
        return errors;
    };
    let this_val = JsValue::from_obj_id(engine.global);
    for cb in listeners {
        if let Err(err) = engine.call_value(JsValue::from_obj_id(cb), this_val, &[ev_obj]) {
            errors.push(engine.format_error(&err));
        }
    }
    let _ = engine.drain_microtasks();
    errors
}

fn dispatch_click_inner(engine: &mut JsEngine, target: NodeId) -> (bool, Vec<String>) {
    let mut chain = Vec::new();
    let _ = with_dom(engine, |dom| {
        let mut cur = Some(target);
        while let Some(id) = cur {
            chain.push(id);
            cur = dom.parent(id);
        }
    });

    let Ok(target_obj) = make_element_object(engine, target) else {
        return (false, Vec::new());
    };
    let mut handled = false;
    let mut errors = Vec::new();

    for node_id in chain {
        let stopped = with_host(engine, |h| Ok(h.propagation_stopped)).unwrap_or(false);
        if stopped {
            break;
        }

        let Ok(current_obj) = make_element_object(engine, node_id) else {
            break;
        };
        let Ok(event_obj) =
            make_event_object(engine, "click", Some(target_obj), Some(current_obj))
        else {
            break;
        };

        // 1. Registered `addEventListener("click", fn)` handlers.
        let callbacks = get_listeners(engine, node_id.0, "click");
        for cb in callbacks {
            handled = true;
            if let Err(err) =
                engine.call_value(JsValue::from_obj_id(cb), current_obj, &[event_obj])
            {
                errors.push(engine.format_error(&err));
            }
        }

        // 2. Inline `onclick="..."` HTML attribute handler.
        let inline_code = with_dom(engine, |dom| {
            dom.get_attribute(node_id, "onclick").map(ToOwned::to_owned)
        })
        .ok()
        .flatten();
        if let Some(code) = inline_code {
            if !code.trim().is_empty() {
                handled = true;
                let wrapped = format!("(function(event){{ {code} }})");
                match engine.eval(&wrapped) {
                    Ok(func_val) => {
                        if let Err(err) = engine.call_value(func_val, current_obj, &[event_obj]) {
                            errors.push(engine.format_error(&err));
                        }
                    }
                    Err(err) => errors.push(engine.format_error(&err)),
                }
            }
        }
    }

    let _ = engine.drain_microtasks();
    (handled, errors)
}

// ============================================================================
// Shared Element & ClassList Prototypes (Zero per-element closure allocations!)
// ============================================================================

fn build_element_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;

    engine.define_accessor(proto, "tagName", 0, Some(el_get_tag_name), None)?;
    engine.define_accessor(proto, "nodeName", 0, Some(el_get_tag_name), None)?;
    engine.define_accessor(proto, "id", 0, Some(el_get_id), Some(el_set_id))?;
    engine.define_accessor(
        proto,
        "className",
        0,
        Some(el_get_class_name),
        Some(el_set_class_name),
    )?;
    engine.define_accessor(
        proto,
        "textContent",
        0,
        Some(el_get_text_content),
        Some(el_set_text_content),
    )?;
    engine.define_accessor(
        proto,
        "innerText",
        0,
        Some(el_get_text_content),
        Some(el_set_text_content),
    )?;
    engine.define_accessor(
        proto,
        "innerHTML",
        0,
        Some(el_get_inner_html),
        Some(el_set_inner_html),
    )?;
    engine.define_accessor(proto, "parentNode", 0, Some(el_get_parent), None)?;
    engine.define_accessor(proto, "parentElement", 0, Some(el_get_parent), None)?;
    engine.define_accessor(proto, "children", 0, Some(el_get_children), None)?;
    engine.define_accessor(proto, "style", 0, Some(el_get_style), None)?;
    engine.define_accessor(proto, "classList", 0, Some(el_get_class_list), None)?;

    engine.define_method(proto, "getAttribute", 1, el_get_attribute)?;
    engine.define_method(proto, "setAttribute", 2, el_set_attribute)?;
    engine.define_method(proto, "removeAttribute", 1, el_remove_attribute)?;
    engine.define_method(proto, "hasAttribute", 1, el_has_attribute)?;
    engine.define_method(proto, "appendChild", 1, el_append_child)?;
    engine.define_method(proto, "removeChild", 1, el_remove_child)?;
    engine.define_method(proto, "remove", 0, el_remove)?;
    engine.define_method(proto, "querySelector", 1, el_query_selector)?;
    engine.define_method(proto, "querySelectorAll", 1, el_query_selector_all)?;
    engine.define_method(proto, "addEventListener", 2, el_add_event_listener)?;
    engine.define_method(
        proto,
        "removeEventListener",
        2,
        web_apis::native_el_remove_event_listener,
    )?;
    engine.define_method(proto, "dispatchEvent", 1, web_apis::native_el_dispatch_event)?;
    engine.define_method(proto, "click", 0, el_click)?;

    Ok(proto)
}

fn build_classlist_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_method(proto, "add", 1, cl_add)?;
    engine.define_method(proto, "remove", 1, cl_remove)?;
    engine.define_method(proto, "toggle", 1, cl_toggle)?;
    engine.define_method(proto, "contains", 1, cl_contains)?;
    Ok(proto)
}

// ============================================================================
// Web Globals Installation
// ============================================================================

fn install_web_globals(
    engine: &mut JsEngine,
    url: &str,
    viewport: Viewport,
    user_agent: &str,
) -> Result<(), JsError> {
    // 1. Style proxy helpers
    let style_get = engine.register_static_fn("__kestrelStyleGet", 2, 0, native_style_get)?;
    let style_set = engine.register_static_fn("__kestrelStyleSet", 3, 0, native_style_set)?;
    engine.set_global("__kestrelStyleGet", JsValue::from_obj_id(style_get));
    engine.set_global("__kestrelStyleSet", JsValue::from_obj_id(style_set));

    engine.eval(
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
    )?;

    // 2. `console` bridged directly to `KestrelDomHost::console_logs`
    let console = engine.alloc_dict_object()?;
    for &(method, tag) in &[("log", 0u64), ("info", 1), ("warn", 2), ("error", 3)] {
        engine.define_tagged_method(console, method, 0, tag, |eng, _, args, t| {
            let level = match t {
                1 => ConsoleLevel::Info,
                2 => ConsoleLevel::Warn,
                3 => ConsoleLevel::Error,
                _ => ConsoleLevel::Log,
            };
            let text = args
                .iter()
                .map(|&a| eng.value_to_string(a))
                .collect::<Vec<_>>()
                .join(" ");
            with_host_mut(eng, |h| {
                h.console_logs.push(ConsoleMessage { level, text });
                Ok(())
            })?;
            Ok(JsValue::UNDEFINED)
        })?;
    }
    engine.set_global("console", JsValue::from_obj_id(console));

    // 3. `document`
    let doc = engine.alloc_dict_object()?;
    engine.define_accessor(doc, "title", 0, Some(doc_get_title), Some(doc_set_title))?;
    engine.define_accessor(doc, "body", 0, Some(doc_get_body), None)?;
    engine.define_accessor(doc, "documentElement", 0, Some(doc_get_document_element), None)?;
    engine.define_method(doc, "getElementById", 1, doc_get_element_by_id)?;
    engine.define_method(doc, "querySelector", 1, doc_query_selector)?;
    engine.define_method(doc, "querySelectorAll", 1, doc_query_selector_all)?;
    engine.define_method(doc, "createElement", 1, doc_create_element)?;
    engine.define_method(doc, "createTextNode", 1, doc_create_text_node)?;
    engine.define_method(doc, "addEventListener", 2, doc_add_event_listener)?;
    engine.define_method(
        doc,
        "removeEventListener",
        2,
        web_apis::native_doc_remove_event_listener,
    )?;
    engine.define_method(doc, "dispatchEvent", 1, web_apis::native_doc_dispatch_event)?;
    engine.set_global("document", JsValue::from_obj_id(doc));

    // 4. `navigator`
    let nav = engine.alloc_dict_object()?;
    let ua_v = engine.alloc_string_val(user_agent.to_owned())?;
    let lang_v = engine.alloc_string_val("en-US".to_owned())?;
    let plat_v = engine.alloc_string_val("Linux armv8l".to_owned())?;
    let ua_k = engine.interner.intern("userAgent");
    let lang_k = engine.interner.intern("language");
    let plat_k = engine.interner.intern("platform");
    engine.define_own_data(nav, ua_k, ua_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(nav, lang_k, lang_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(nav, plat_k, plat_v, PropFlags::DATA_DEFAULT);
    engine.set_global("navigator", JsValue::from_obj_id(nav));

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
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let hash = parsed_url
        .as_ref()
        .and_then(|u| u.fragment())
        .map(|f| format!("#{f}"))
        .unwrap_or_default();

    let loc = engine.alloc_dict_object()?;
    for (k_name, s_val) in [
        ("href", url.to_owned()),
        ("protocol", protocol),
        ("hostname", hostname.clone()),
        ("host", hostname),
        ("pathname", pathname),
        ("search", search),
        ("hash", hash),
    ] {
        let v = engine.alloc_string_val(s_val)?;
        let k = engine.interner.intern(k_name);
        engine.define_own_data(loc, k, v, PropFlags::DATA_DEFAULT);
    }
    engine.set_global("location", JsValue::from_obj_id(loc));

    // 6. `localStorage`
    let storage = engine.alloc_dict_object()?;
    engine.define_accessor(
        storage,
        "length",
        0,
        Some(|eng, _, _, _| {
            let n = with_host(eng, |h| Ok(h.local_storage.len()))?;
            Ok(JsValue::from_usize(n))
        }),
        None,
    )?;
    engine.define_method(storage, "getItem", 1, |eng, _, args, _| {
        let key = arg_str(eng, args, 0);
        let val = with_host(eng, |h| Ok(h.local_storage.get(&key).cloned()))?;
        match val {
            Some(s) => eng.alloc_string_val(s),
            None => Ok(JsValue::NULL),
        }
    })?;
    engine.define_method(storage, "setItem", 2, |eng, _, args, _| {
        let key = arg_str(eng, args, 0);
        let val = arg_str(eng, args, 1);
        with_host_mut(eng, |h| {
            h.local_storage.insert(key, val);
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(storage, "removeItem", 1, |eng, _, args, _| {
        let key = arg_str(eng, args, 0);
        with_host_mut(eng, |h| {
            h.local_storage.remove(&key);
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(storage, "clear", 0, |eng, _, _, _| {
        with_host_mut(eng, |h| {
            h.local_storage.clear();
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.set_global("localStorage", JsValue::from_obj_id(storage));

    // 7. `window` / `self` / viewport / events
    engine.set_global("innerWidth", JsValue::from_i32(viewport.width as i32));
    engine.set_global("innerHeight", JsValue::from_i32(viewport.height as i32));
    engine.set_global("devicePixelRatio", JsValue::from_f64(viewport.dpr as f64));

    let win_add_ev = engine.register_static_fn("addEventListener", 2, 0, |eng, _, args, _| {
        let ev = arg_str(eng, args, 0);
        if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
            add_listener(eng, WINDOW_EVENT_KEY, &ev, cb);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    engine.set_global("addEventListener", JsValue::from_obj_id(win_add_ev));
    let win_rem_ev = engine.register_static_fn(
        "removeEventListener",
        2,
        0,
        web_apis::native_win_remove_event_listener,
    )?;
    engine.set_global("removeEventListener", JsValue::from_obj_id(win_rem_ev));
    let win_disp_ev = engine.register_static_fn(
        "dispatchEvent",
        1,
        0,
        web_apis::native_win_dispatch_event,
    )?;
    engine.set_global("dispatchEvent", JsValue::from_obj_id(win_disp_ev));

    // 8. Modern Web APIs (`URL`, `URLSearchParams`, real timers/rAF, `fetch`/`Headers`/`Response`,
    //    `AbortController`, `Event`/`CustomEvent`, `MutationObserver`, `atob`/`btoa`, `structuredClone`)
    web_apis::install_web_apis(engine)?;

    let g = engine.global;
    engine.set_global("window", JsValue::from_obj_id(g));
    engine.set_global("self", JsValue::from_obj_id(g));

    Ok(())
}

// ============================================================================
// `document` Callbacks
// ============================================================================

fn doc_get_title(eng: &mut JsEngine, _: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let t = with_dom(eng, ArenaDom::extract_title)?;
    eng.alloc_string_val(t)
}

fn doc_set_title(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let s = arg_str(eng, args, 0);
    with_dom_mut(eng, true, |dom| dom.set_title(&s))?;
    Ok(JsValue::UNDEFINED)
}

fn doc_get_body(eng: &mut JsEngine, _: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let body = with_dom(eng, ArenaDom::body_element)?;
    match body {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn doc_get_document_element(
    eng: &mut JsEngine,
    _: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let html = with_dom(eng, ArenaDom::html_element)?;
    match html {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn doc_get_element_by_id(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let id = arg_str(eng, args, 0);
    let found = with_dom(eng, |dom| dom.get_element_by_id(&id))?;
    match found {
        Some(nid) => make_element_object(eng, nid),
        None => Ok(JsValue::NULL),
    }
}

fn doc_query_selector(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let sel = arg_str(eng, args, 0);
    let found = with_dom(eng, |dom| dom.query_selector(&sel))?;
    match found {
        Some(nid) => make_element_object(eng, nid),
        None => Ok(JsValue::NULL),
    }
}

fn doc_query_selector_all(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let sel = arg_str(eng, args, 0);
    let nodes = with_dom(eng, |dom| dom.query_selector_all(&sel))?;
    let mut out = Vec::with_capacity(nodes.len());
    for nid in nodes {
        out.push(make_element_object(eng, nid)?);
    }
    eng.alloc_array(out)
}

fn doc_create_element(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = arg_str(eng, args, 0);
    let nid = with_dom_mut(eng, false, |dom| dom.create_element(&tag))?;
    make_element_object(eng, nid)
}

fn doc_create_text_node(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let text = arg_str(eng, args, 0);
    let nid = with_dom_mut(eng, false, |dom| dom.create_text(text))?;
    make_element_object(eng, nid)
}

fn doc_add_event_listener(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev = arg_str(eng, args, 0);
    if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
        add_listener(eng, 0, &ev, cb);
    }
    Ok(JsValue::UNDEFINED)
}

// ============================================================================
// `Element` Prototype Callbacks
// ============================================================================

fn el_get_tag_name(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let name = with_dom(eng, |dom| match dom.get(nid) {
        Some(n) => match n.as_element() {
            Some(el) => el.tag_name().to_ascii_uppercase(),
            None => "#text".to_owned(),
        },
        None => String::new(),
    })?;
    eng.alloc_string_val(name)
}

fn el_get_id(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = with_dom(eng, |dom| dom.get_attribute(nid, "id").unwrap_or("").to_owned())?;
    eng.alloc_string_val(val)
}

fn el_set_id(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = arg_str(eng, args, 0);
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "id").map(ToOwned::to_owned);
        dom.set_attribute(nid, "id", &val);
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "id".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn el_get_class_name(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = with_dom(eng, |dom| {
        dom.get_attribute(nid, "class").unwrap_or("").to_owned()
    })?;
    eng.alloc_string_val(val)
}

fn el_set_class_name(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = arg_str(eng, args, 0);
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "class").map(ToOwned::to_owned);
        dom.set_attribute(nid, "class", &val);
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "class".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn el_get_text_content(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let text = with_dom(eng, |dom| dom.text_content(nid))?;
    eng.alloc_string_val(text)
}

fn el_set_text_content(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let text = arg_str(eng, args, 0);
    let (removed, added) = with_dom_mut(eng, true, |dom| {
        let old_kids: Vec<NodeId> = dom.children(nid).collect();
        dom.set_text_content(nid, &text);
        let new_kids: Vec<NodeId> = dom.children(nid).collect();
        (old_kids, new_kids)
    })?;
    web_apis::notify_dom_mutation(eng, nid, DomMutationEvent::ChildList { added, removed });
    Ok(JsValue::UNDEFINED)
}

fn el_get_inner_html(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let html = with_dom(eng, |dom| dom.inner_html(nid))?;
    eng.alloc_string_val(html)
}

fn el_set_inner_html(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let html = arg_str(eng, args, 0);
    let (removed, added) = with_dom_mut(eng, true, |dom| {
        let old_kids: Vec<NodeId> = dom.children(nid).collect();
        dom.set_inner_html(nid, &html);
        let new_kids: Vec<NodeId> = dom.children(nid).collect();
        (old_kids, new_kids)
    })?;
    web_apis::notify_dom_mutation(eng, nid, DomMutationEvent::ChildList { added, removed });
    Ok(JsValue::UNDEFINED)
}

fn el_get_parent(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let parent = with_dom(eng, |dom| {
        dom.parent(nid)
            .filter(|&p| dom.node(p).as_element().is_some())
    })?;
    match parent {
        Some(p) => make_element_object(eng, p),
        None => Ok(JsValue::NULL),
    }
}

fn el_get_children(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let kids = with_dom(eng, |dom| {
        dom.children(nid)
            .filter(|&c| dom.node(c).as_element().is_some())
            .collect::<Vec<_>>()
    })?;
    let mut vals = Vec::with_capacity(kids.len());
    for c in kids {
        vals.push(make_element_object(eng, c)?);
    }
    eng.alloc_array(vals)
}

fn el_get_style(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let factory = eng.get_global("__kestrelMakeStyleProxy")?;
    eng.call_value(factory, JsValue::UNDEFINED, &[JsValue::from_i32(nid.0 as i32)])
}

fn el_get_class_list(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    make_classlist_object(eng, nid)
}

fn cl_add(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_CLASSLIST)?;
    let to_add: Vec<String> = args
        .iter()
        .map(|&a| eng.value_to_string(a))
        .filter(|s| !s.is_empty())
        .collect();
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "class").map(ToOwned::to_owned);
        let mut classes: Vec<String> = prev
            .as_deref()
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
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "class".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn cl_remove(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_CLASSLIST)?;
    let to_remove: Vec<String> = args.iter().map(|&a| eng.value_to_string(a)).collect();
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "class").map(ToOwned::to_owned);
        let classes: Vec<&str> = prev
            .as_deref()
            .unwrap_or("")
            .split_ascii_whitespace()
            .filter(|c| !to_remove.iter().any(|r| r == c))
            .collect();
        let joined = classes.join(" ");
        dom.set_attribute(nid, "class", &joined);
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "class".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn cl_toggle(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_CLASSLIST)?;
    let cls = arg_str(eng, args, 0);
    let (now_present, old) = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "class").map(ToOwned::to_owned);
        let mut classes: Vec<String> = prev
            .as_deref()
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
        (present, prev)
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "class".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::from_bool(now_present))
}

fn cl_contains(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_CLASSLIST)?;
    let cls = arg_str(eng, args, 0);
    let has = with_dom(eng, |dom| {
        dom.get(nid)
            .and_then(|n| n.as_element())
            .is_some_and(|e| e.has_class(&cls))
    })?;
    Ok(JsValue::from_bool(has))
}

fn el_get_attribute(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let name = arg_str(eng, args, 0);
    let val = with_dom(eng, |dom| dom.get_attribute(nid, &name).map(ToOwned::to_owned))?;
    match val {
        Some(v) => eng.alloc_string_val(v),
        None => Ok(JsValue::NULL),
    }
}

fn el_set_attribute(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let name = arg_str(eng, args, 0);
    let val = arg_str(eng, args, 1);
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, &name).map(ToOwned::to_owned);
        dom.set_attribute(nid, &name, &val);
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name,
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn el_remove_attribute(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let name = arg_str(eng, args, 0);
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, &name).map(ToOwned::to_owned);
        dom.remove_attribute(nid, &name);
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name,
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}

fn el_has_attribute(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let name = arg_str(eng, args, 0);
    let has = with_dom(eng, |dom| dom.get_attribute(nid, &name).is_some())?;
    Ok(JsValue::from_bool(has))
}

fn el_append_child(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let parent_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let child_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let child_id = extract_node_id(eng, child_val, HOST_KIND_ELEMENT)?;
    with_dom_mut(eng, true, |dom| dom.append_child(parent_id, child_id))?;
    web_apis::notify_dom_mutation(
        eng,
        parent_id,
        DomMutationEvent::ChildList {
            added: vec![child_id],
            removed: Vec::new(),
        },
    );
    Ok(child_val)
}

fn el_remove_child(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let parent_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let child_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let child_id = extract_node_id(eng, child_val, HOST_KIND_ELEMENT)?;
    with_dom_mut(eng, true, |dom| dom.remove_from_parent(child_id))?;
    web_apis::notify_dom_mutation(
        eng,
        parent_id,
        DomMutationEvent::ChildList {
            added: Vec::new(),
            removed: vec![child_id],
        },
    );
    Ok(child_val)
}

fn el_remove(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let old_parent = with_dom_mut(eng, true, |dom| {
        let p = dom.parent(nid);
        dom.remove_from_parent(nid);
        p
    })?;
    if let Some(parent_id) = old_parent {
        web_apis::notify_dom_mutation(
            eng,
            parent_id,
            DomMutationEvent::ChildList {
                added: Vec::new(),
                removed: vec![nid],
            },
        );
    }
    Ok(JsValue::UNDEFINED)
}

fn el_query_selector(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let sel = arg_str(eng, args, 0);
    let found = with_dom(eng, |dom| dom.query_selector_within(nid, &sel))?;
    match found {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_query_selector_all(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let sel = arg_str(eng, args, 0);
    let nodes = with_dom(eng, |dom| dom.query_selector_all_within(nid, &sel))?;
    let mut vals = Vec::with_capacity(nodes.len());
    for id in nodes {
        vals.push(make_element_object(eng, id)?);
    }
    eng.alloc_array(vals)
}

fn el_add_event_listener(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let event_type = arg_str(eng, args, 0).to_ascii_lowercase();
    if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
        add_listener(eng, nid.0, &event_type, cb);
        if event_type == "click" {
            with_dom_mut(eng, false, |dom| dom.set_has_click_listener(nid, true))?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn el_click(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let _ = dispatch_click_inner(eng, nid);
    Ok(JsValue::UNDEFINED)
}

// ============================================================================
// Inline Style Proxy Callbacks
// ============================================================================

fn native_style_get(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = NodeId(eng.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as u32);
    let prop = arg_str(eng, args, 1);
    let val = with_dom(eng, |dom| {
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
    eng.alloc_string_val(val)
}

fn native_style_set(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = NodeId(eng.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as u32);
    let prop = arg_str(eng, args, 1);
    let val = arg_str(eng, args, 2);

    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "style").map(ToOwned::to_owned);
        if prop == "__cssText" {
            dom.set_attribute(nid, "style", &val);
            return prev;
        }
        let key = if prop.starts_with("--") {
            prop
        } else {
            prop.to_ascii_lowercase()
        };
        let raw = prev.clone().unwrap_or_default();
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
        prev
    })?;
    web_apis::notify_dom_mutation(
        eng,
        nid,
        DomMutationEvent::Attribute {
            name: "style".to_owned(),
            old_value: old,
        },
    );
    Ok(JsValue::UNDEFINED)
}
