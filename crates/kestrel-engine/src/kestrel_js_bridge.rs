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

use ahash::{AHashMap, AHashSet};
use kestrel_js::{JsEngine, JsError, JsLimits, JsObject, JsValue, ObjId, ObjectKind, PropFlags};
use kestrel_types::{KestrelError, KestrelResult, Viewport};
use url::Url;

use crate::css::parse_inline_declarations;
use crate::dom::{ArenaDom, NodeId, NodeKind};
use crate::js::{ConsoleLevel, ConsoleMessage, JsConfig, JsExecReport, ScriptUnit};
use crate::web_apis::{self, DomMutationEvent, WebApiState};

pub(crate) const WINDOW_EVENT_KEY: u32 = u32::MAX;
pub(crate) const HOST_KIND_ELEMENT: u32 = 1;
const HOST_KIND_CLASSLIST: u32 = 2;

pub(crate) struct KestrelDomHost {
    pub(crate) dom: Option<ArenaDom>,
    pub(crate) dom_mutated: bool,
    pub(crate) console_logs: Vec<ConsoleMessage>,
    pub(crate) local_storage: AHashMap<String, String>,
    pub(crate) session_storage: AHashMap<String, String>,
    pub(crate) viewport: Viewport,
    pub(crate) default_prevented: bool,
    pub(crate) propagation_stopped: bool,
    pub(crate) listeners: HashMap<(u32, String), Vec<ObjId>>,
    pub(crate) element_proto: ObjId,
    pub(crate) classlist_proto: ObjId,
    pub(crate) style_proxy_handler: Option<ObjId>,
    pub(crate) custom_elements: AHashMap<String, ObjId>,
    pub(crate) custom_element_waiters: AHashMap<String, Vec<ObjId>>,
    pub(crate) element_wrappers: AHashMap<u32, ObjId>,
    pub(crate) upgraded_nodes: AHashSet<u32>,
    pub(crate) shadow_modes: AHashMap<u32, bool>,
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
            session_storage: AHashMap::new(),
            viewport,
            default_prevented: false,
            propagation_stopped: false,
            listeners: HashMap::new(),
            element_proto,
            classlist_proto,
            style_proxy_handler: None,
            custom_elements: AHashMap::new(),
            custom_element_waiters: AHashMap::new(),
            element_wrappers: AHashMap::new(),
            upgraded_nodes: AHashSet::new(),
            shadow_modes: AHashMap::new(),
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
    if let Some(existing) = with_host(engine, |h| Ok(h.element_wrappers.get(&node_id.0).copied()))? {
        return Ok(JsValue::from_obj_id(existing));
    }
    let proto = with_host(engine, |h| Ok(h.element_proto))?;
    let oid = engine.alloc_host_object(node_id.0 as u64, HOST_KIND_ELEMENT, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn upgrade_custom_element_node(engine: &mut JsEngine, node_id: NodeId) {
    let tag_opt = with_dom(engine, |dom| {
        dom.get(node_id)
            .and_then(|n| n.as_element())
            .map(|el| el.tag_name().to_ascii_lowercase())
    })
    .ok()
    .flatten();
    let Some(tag) = tag_opt else { return };
    if !tag.contains('-') {
        return;
    }

    let ctor_opt = with_host(engine, |h| {
        if h.upgraded_nodes.contains(&node_id.0) {
            return Ok(None);
        }
        Ok(h.custom_elements.get(&tag).copied())
    })
    .ok()
    .flatten();
    let Some(ctor_id) = ctor_opt else { return };

    // Mark as upgraded up-front to avoid re-entrant upgrade loops.
    let _ = with_host_mut(engine, |h| {
        h.upgraded_nodes.insert(node_id.0);
        Ok(())
    });

    // Resolve `ctor.prototype` (falling back to `element_proto`).
    let proto_k = engine.interner.well_known.prototype;
    let fallback_proto = with_host(engine, |h| Ok(h.element_proto)).ok();
    let inst_proto = engine
        .get_property(JsValue::from_obj_id(ctor_id), proto_k)
        .ok()
        .and_then(|v| v.as_obj_id())
        .or(fallback_proto);

    let Ok(oid) = engine.alloc_host_object(node_id.0 as u64, HOST_KIND_ELEMENT, inst_proto) else {
        return;
    };
    engine.add_gc_root(oid);
    let _ = with_host_mut(engine, |h| {
        h.element_wrappers.insert(node_id.0, oid);
        Ok(())
    });

    let this_val = JsValue::from_obj_id(oid);
    let _ = engine.call_value(JsValue::from_obj_id(ctor_id), this_val, &[]);

    // Fire `attributeChangedCallback` for initial observed attributes.
    let observed = read_observed_attributes(engine, ctor_id);
    if !observed.is_empty() {
        let initial_attrs: Vec<(String, String)> = with_dom(engine, |dom| {
            dom.get(node_id)
                .and_then(|n| n.as_element())
                .map(|el| {
                    observed
                        .iter()
                        .filter_map(|name| {
                            el.get_attr(name)
                                .map(|val| (name.clone(), val.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
        for (name, val) in initial_attrs {
            invoke_attr_changed_callback(engine, oid, &name, None, Some(&val));
        }
    }

    // Fire `connectedCallback()` if node is currently connected to the Document.
    let is_conn = with_dom(engine, |dom| dom.is_connected(node_id)).unwrap_or(false);
    if is_conn {
        invoke_lifecycle_callback(engine, oid, "connectedCallback");
    }
}

fn read_observed_attributes(engine: &mut JsEngine, ctor_id: ObjId) -> Vec<String> {
    let key = engine.interner.intern("observedAttributes");
    let Ok(val) = engine.get_property(JsValue::from_obj_id(ctor_id), key) else {
        return Vec::new();
    };
    let Some(arr_id) = val.as_obj_id() else {
        return Vec::new();
    };
    let Some(elems) = engine.heap.get_obj(arr_id).and_then(|o| match &o.kind {
        ObjectKind::Array(v) => Some(v.clone()),
        _ => None,
    }) else {
        return Vec::new();
    };
    elems
        .into_iter()
        .map(|v| engine.value_to_string(v).to_ascii_lowercase())
        .collect()
}

fn invoke_lifecycle_callback(engine: &mut JsEngine, obj_id: ObjId, method: &str) {
    let key = engine.interner.intern(method);
    if let Ok(cb) = engine.get_property(JsValue::from_obj_id(obj_id), key) {
        if engine.is_callable(cb) {
            let _ = engine.call_value(cb, JsValue::from_obj_id(obj_id), &[]);
        }
    }
}

fn invoke_attr_changed_callback(
    engine: &mut JsEngine,
    obj_id: ObjId,
    name: &str,
    old_val: Option<&str>,
    new_val: Option<&str>,
) {
    let key = engine.interner.intern("attributeChangedCallback");
    let Ok(cb) = engine.get_property(JsValue::from_obj_id(obj_id), key) else {
        return;
    };
    if !engine.is_callable(cb) {
        return;
    }
    let Ok(name_v) = engine.alloc_string_val(name.to_owned()) else {
        return;
    };
    let old_v = match old_val {
        Some(s) => engine
            .alloc_string_val(s.to_owned())
            .unwrap_or(JsValue::NULL),
        None => JsValue::NULL,
    };
    let new_v = match new_val {
        Some(s) => engine
            .alloc_string_val(s.to_owned())
            .unwrap_or(JsValue::NULL),
        None => JsValue::NULL,
    };
    let _ = engine.call_value(cb, JsValue::from_obj_id(obj_id), &[name_v, old_v, new_v]);
}

fn notify_custom_element_attr_change(
    engine: &mut JsEngine,
    node_id: NodeId,
    name: &str,
    old_val: Option<&str>,
    new_val: Option<&str>,
) {
    let info = with_host(engine, |h| {
        let Some(&wrapper) = h.element_wrappers.get(&node_id.0) else {
            return Ok(None);
        };
        let tag = h
            .dom
            .as_ref()
            .and_then(|d| d.get(node_id))
            .and_then(|n| n.as_element())
            .map(|el| el.tag_name().to_ascii_lowercase());
        let ctor = tag.and_then(|t| h.custom_elements.get(&t).copied());
        Ok(ctor.map(|c| (wrapper, c)))
    })
    .ok()
    .flatten();
    let Some((wrapper, ctor_id)) = info else {
        return;
    };
    let observed = read_observed_attributes(engine, ctor_id);
    if observed.iter().any(|o| o.eq_ignore_ascii_case(name)) {
        invoke_attr_changed_callback(engine, wrapper, name, old_val, new_val);
    }
}

fn upgrade_subtree_custom_elements(engine: &mut JsEngine, root: NodeId) {
    let has_any = with_host(engine, |h| Ok(!h.custom_elements.is_empty())).unwrap_or(false);
    if !has_any {
        return;
    }
    let nodes: Vec<NodeId> = with_dom(engine, |dom| {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if let Some(el) = dom.get(id).and_then(|n| n.as_element()) {
                if el.tag_name().contains('-') {
                    out.push(id);
                }
            }
            if let Some(sr) = dom.shadow_root(id) {
                stack.push(sr);
            }
            if let Some(n) = dom.get(id) {
                let mut cur = n.last_child();
                while let Some(c) = cur {
                    stack.push(c);
                    cur = dom.node(c).prev_sibling();
                }
            }
        }
        out
    })
    .unwrap_or_default();

    for nid in nodes {
        let already = with_host(engine, |h| Ok(h.upgraded_nodes.contains(&nid.0))).unwrap_or(false);
        if !already {
            upgrade_custom_element_node(engine, nid);
        } else if let Some(wrapper) =
            with_host(engine, |h| Ok(h.element_wrappers.get(&nid.0).copied()))
                .ok()
                .flatten()
        {
            if with_dom(engine, |dom| dom.is_connected(nid)).unwrap_or(false) {
                invoke_lifecycle_callback(engine, wrapper, "connectedCallback");
            }
        }
    }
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
    engine.define_accessor(proto, "nodeType", 0, Some(el_get_node_type), None)?;
    engine.define_accessor(proto, "isConnected", 0, Some(el_get_is_connected), None)?;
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
    engine.define_accessor(proto, "childNodes", 0, Some(el_get_child_nodes), None)?;
    engine.define_accessor(proto, "firstChild", 0, Some(el_get_first_child), None)?;
    engine.define_accessor(proto, "lastChild", 0, Some(el_get_last_child), None)?;
    engine.define_accessor(proto, "nextSibling", 0, Some(el_get_next_sibling), None)?;
    engine.define_accessor(
        proto,
        "previousSibling",
        0,
        Some(el_get_prev_sibling),
        None,
    )?;
    engine.define_accessor(proto, "style", 0, Some(el_get_style), None)?;
    engine.define_accessor(proto, "classList", 0, Some(el_get_class_list), None)?;
    engine.define_accessor(proto, "shadowRoot", 0, Some(el_get_shadow_root), None)?;
    engine.define_accessor(proto, "host", 0, Some(el_get_shadow_host), None)?;
    engine.define_accessor(proto, "content", 0, Some(el_get_template_content), None)?;
    engine.define_accessor(proto, "value", 0, Some(el_get_value), Some(el_set_value))?;
    engine.define_accessor(proto, "href", 0, Some(el_get_href), Some(el_set_href))?;
    engine.define_accessor(proto, "src", 0, Some(el_get_src), Some(el_set_src))?;
    engine.define_accessor(
        proto,
        "poster",
        0,
        Some(el_get_poster),
        Some(el_set_poster),
    )?;

    engine.define_method(proto, "getAttribute", 1, el_get_attribute)?;
    engine.define_method(proto, "setAttribute", 2, el_set_attribute)?;
    engine.define_method(proto, "removeAttribute", 1, el_remove_attribute)?;
    engine.define_method(proto, "hasAttribute", 1, el_has_attribute)?;
    engine.define_method(proto, "appendChild", 1, el_append_child)?;
    engine.define_method(proto, "insertBefore", 2, el_insert_before)?;
    engine.define_method(proto, "replaceChild", 2, el_replace_child)?;
    engine.define_method(proto, "removeChild", 1, el_remove_child)?;
    engine.define_method(proto, "remove", 0, el_remove)?;
    engine.define_method(proto, "cloneNode", 1, el_clone_node)?;
    engine.define_method(proto, "contains", 1, el_contains)?;
    engine.define_method(proto, "attachShadow", 1, el_attach_shadow)?;
    engine.define_method(proto, "querySelector", 1, el_query_selector)?;
    engine.define_method(proto, "querySelectorAll", 1, el_query_selector_all)?;
    engine.define_method(proto, "getElementsByTagName", 1, el_get_elements_by_tag_name)?;
    engine.define_method(
        proto,
        "getElementsByClassName",
        1,
        el_get_elements_by_class_name,
    )?;
    engine.define_method(proto, "matches", 1, el_matches)?;
    engine.define_method(proto, "closest", 1, el_closest)?;
    engine.define_method(proto, "addEventListener", 2, el_add_event_listener)?;
    engine.define_method(
        proto,
        "removeEventListener",
        2,
        web_apis::native_el_remove_event_listener,
    )?;
    engine.define_method(proto, "dispatchEvent", 1, web_apis::native_el_dispatch_event)?;
    engine.define_method(proto, "click", 0, el_click)?;
    let noop_fn = engine.register_static_method("noop", 0, 0, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    for name in ["focus", "blur", "pause"] {
        let k = engine.interner.intern(name);
        engine.define_own_data(proto, k, JsValue::from_obj_id(noop_fn), PropFlags::DATA_NON_ENUM);
    }
    engine.define_method(proto, "play", 0, |eng, _, _, _| {
        let p = eng.alloc_promise()?;
        eng.settle_promise(p, false, JsValue::UNDEFINED)?;
        Ok(JsValue::from_obj_id(p))
    })?;
    engine.define_method(proto, "getBoundingClientRect", 0, |eng, _, _, _| {
        let r = eng.alloc_ordinary_object()?;
        for k in ["x", "y", "top", "left", "right", "bottom", "width", "height"] {
            let kk = eng.interner.intern(k);
            eng.define_own_data(r, kk, JsValue::from_i32(0), PropFlags::DATA_DEFAULT);
        }
        Ok(JsValue::from_obj_id(r))
    })?;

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
    // 1. `console` bridged directly to `KestrelDomHost::console_logs` (zero JS eval bootstrap!)
    let console = engine.alloc_dict_object()?;
    for &(method, tag) in &[("log", 0u64), ("info", 1), ("warn", 2), ("error", 3), ("debug", 0)] {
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
    engine.define_accessor(doc, "head", 0, Some(doc_get_head), None)?;
    engine.define_accessor(doc, "documentElement", 0, Some(doc_get_document_element), None)?;
    engine.define_accessor(
        doc,
        "readyState",
        0,
        Some(|eng, _, _, _| eng.alloc_string_val("complete".to_owned())),
        None,
    )?;
    engine.define_accessor(
        doc,
        "cookie",
        0,
        Some(|eng, _, _, _| eng.alloc_string_val(String::new())),
        Some(|_, _, _, _| Ok(JsValue::UNDEFINED)),
    )?;
    engine.define_method(doc, "getElementById", 1, doc_get_element_by_id)?;
    engine.define_method(doc, "querySelector", 1, doc_query_selector)?;
    engine.define_method(doc, "querySelectorAll", 1, doc_query_selector_all)?;
    engine.define_method(doc, "getElementsByTagName", 1, doc_get_elements_by_tag_name)?;
    engine.define_method(
        doc,
        "getElementsByClassName",
        1,
        doc_get_elements_by_class_name,
    )?;
    engine.define_method(doc, "createElement", 1, doc_create_element)?;
    engine.define_method(doc, "createElementNS", 2, doc_create_element_ns)?;
    engine.define_method(doc, "createDocumentFragment", 0, doc_create_document_fragment)?;
    engine.define_method(doc, "createTextNode", 1, doc_create_text_node)?;
    engine.define_method(doc, "createComment", 1, doc_create_comment)?;
    engine.define_method(doc, "importNode", 2, doc_import_node)?;
    engine.define_method(doc, "adoptNode", 1, |_, _, args, _| {
        Ok(args.first().copied().unwrap_or(JsValue::NULL))
    })?;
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
    let online_k = engine.interner.intern("onLine");
    engine.define_own_data(nav, ua_k, ua_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(nav, lang_k, lang_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(nav, plat_k, plat_v, PropFlags::DATA_DEFAULT);
    engine.define_own_data(nav, online_k, JsValue::TRUE, PropFlags::DATA_DEFAULT);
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
    let origin = parsed_url
        .as_ref()
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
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
        ("origin", origin),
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

    // 6. DOM Class Hierarchy (`HTMLElement` shared base + `Node` constants)
    let element_proto = with_host(engine, |h| Ok(h.element_proto))?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    let html_el_ctor = engine.register_static_ctor("HTMLElement", 0, 0, dom_element_base_ctor)?;
    engine.define_own_data(
        html_el_ctor,
        proto_k,
        JsValue::from_obj_id(element_proto),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_own_data(
        element_proto,
        ctor_k,
        JsValue::from_obj_id(html_el_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    let html_el_val = JsValue::from_obj_id(html_el_ctor);
    for name in [
        "EventTarget",
        "Element",
        "HTMLElement",
        "HTMLMediaElement",
        "HTMLVideoElement",
        "HTMLAudioElement",
        "DocumentFragment",
        "ShadowRoot",
    ] {
        engine.set_global(name, html_el_val);
    }
    let node_ctor = engine.register_static_ctor("Node", 0, 0, dom_element_base_ctor)?;
    engine.define_own_data(
        node_ctor,
        proto_k,
        JsValue::from_obj_id(element_proto),
        PropFlags::DATA_NON_ENUM,
    );
    for (cn, cv) in [
        ("ELEMENT_NODE", 1),
        ("TEXT_NODE", 3),
        ("COMMENT_NODE", 8),
        ("DOCUMENT_NODE", 9),
        ("DOCUMENT_FRAGMENT_NODE", 11),
    ] {
        let ck = engine.interner.intern(cn);
        engine.define_own_data(node_ctor, ck, JsValue::from_i32(cv), PropFlags::DATA_READONLY);
    }
    engine.set_global("Node", JsValue::from_obj_id(node_ctor));

    // 7. `window.matchMedia`, `getComputedStyle`, `scrollTo`/`scrollBy`
    let match_media_fn = engine.register_static_fn("matchMedia", 1, 0, native_match_media)?;
    engine.set_global("matchMedia", JsValue::from_obj_id(match_media_fn));
    let get_computed_fn = engine.register_static_fn("getComputedStyle", 1, 0, |eng, _, args, _| {
        if let Some(el) = args.first().copied() {
            if let Ok(nid) = extract_node_id(eng, el, HOST_KIND_ELEMENT) {
                return make_style_proxy(eng, nid);
            }
        }
        let empty = eng.alloc_ordinary_object()?;
        Ok(JsValue::from_obj_id(empty))
    })?;
    engine.set_global("getComputedStyle", JsValue::from_obj_id(get_computed_fn));
    let noop_scroll = engine.register_static_fn("scrollTo", 2, 0, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    engine.set_global("scrollTo", JsValue::from_obj_id(noop_scroll));
    engine.set_global("scrollBy", JsValue::from_obj_id(noop_scroll));
    engine.set_global("scroll", JsValue::from_obj_id(noop_scroll));

    // 8. `window` / `self` / viewport / events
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

    // 9. Modern Web APIs (`URL`, `URLSearchParams`, real timers/rAF, `fetch`/`Headers`/`Response`,
    //    `AbortController`, `Event`/`CustomEvent`, `MutationObserver`, `atob`/`btoa`, `structuredClone`)
    web_apis::install_web_apis(engine)?;

    // 10. Lazy self-replacing native SPA platform globals (`localStorage`, `sessionStorage`,
    //     `customElements`, `history`, `XMLHttpRequest`, `IntersectionObserver`, `ResizeObserver`,
    //     `requestIdleCallback`, `cancelIdleCallback`, `DOMParser`, `trustedTypes`) — 0 prototype
    //     allocations until first access!
    install_lazy_spa_globals(engine)?;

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

fn doc_get_head(eng: &mut JsEngine, _: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let head = with_dom(eng, ArenaDom::head_element)?;
    match head {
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

fn doc_get_elements_by_tag_name(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = arg_str(eng, args, 0);
    let sel = if tag == "*" { "*".to_owned() } else { tag.to_ascii_lowercase() };
    let nodes = with_dom(eng, |dom| dom.query_selector_all(&sel))?;
    let mut out = Vec::with_capacity(nodes.len());
    for nid in nodes {
        out.push(make_element_object(eng, nid)?);
    }
    eng.alloc_array(out)
}

fn doc_get_elements_by_class_name(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let raw = arg_str(eng, args, 0);
    let sel: String = raw
        .split_ascii_whitespace()
        .map(|c| format!(".{c}"))
        .collect();
    if sel.is_empty() {
        return eng.alloc_array(Vec::new());
    }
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
    upgrade_custom_element_node(eng, nid);
    make_element_object(eng, nid)
}

fn doc_create_element_ns(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ns_uri = arg_str(eng, args, 0);
    let tag = arg_str(eng, args, 1);
    let nid = with_dom_mut(eng, false, |dom| dom.create_element_ns(&ns_uri, &tag))?;
    upgrade_custom_element_node(eng, nid);
    make_element_object(eng, nid)
}

fn doc_create_document_fragment(
    eng: &mut JsEngine,
    _: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = with_dom_mut(eng, false, ArenaDom::create_document_fragment)?;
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

fn doc_create_comment(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let text = arg_str(eng, args, 0);
    let nid = with_dom_mut(eng, false, |dom| dom.create_comment(text))?;
    make_element_object(eng, nid)
}

fn doc_import_node(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let src_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let src_id = extract_node_id(eng, src_val, HOST_KIND_ELEMENT)?;
    let deep = args.get(1).copied().is_some_and(|v| eng.is_truthy(v));
    let cloned = with_dom_mut(eng, false, |dom| dom.clone_node(src_id, deep))?;
    make_element_object(eng, cloned)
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
    let html = with_dom(eng, |dom| {
        let target = dom.template_content(nid).unwrap_or(nid);
        dom.inner_html(target)
    })?;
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
    let (target, removed, added) = with_dom_mut(eng, true, |dom| {
        let target = dom.template_content(nid).unwrap_or(nid);
        let old_kids: Vec<NodeId> = dom.children(target).collect();
        dom.set_inner_html(target, &html);
        let new_kids: Vec<NodeId> = dom.children(target).collect();
        (target, old_kids, new_kids)
    })?;
    if target == nid {
        upgrade_subtree_custom_elements(eng, nid);
    }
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
    make_style_proxy(eng, nid)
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
    notify_custom_element_attr_change(eng, nid, &name, old.as_deref(), Some(&val));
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
    notify_custom_element_attr_change(eng, nid, &name, old.as_deref(), None);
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
    let added = with_dom_mut(eng, true, |dom| dom.append_node_or_fragment(parent_id, child_id))?;
    for &c in &added {
        upgrade_subtree_custom_elements(eng, c);
    }
    web_apis::notify_dom_mutation(
        eng,
        parent_id,
        DomMutationEvent::ChildList {
            added,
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
// Inline Style Proxy (100% Native Rust Proxy — Zero JS Bytecode Bootstrap!)
// ============================================================================

fn camel_to_kebab(prop: &str) -> String {
    if prop.starts_with("--") {
        return prop.to_owned();
    }
    let mut out = String::with_capacity(prop.len() + 4);
    for ch in prop.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn make_style_proxy(eng: &mut JsEngine, nid: NodeId) -> Result<JsValue, JsError> {
    let handler = match with_host(eng, |h| Ok(h.style_proxy_handler))? {
        Some(h) => h,
        None => {
            let h = eng.alloc_dict_object()?;
            eng.define_method(h, "get", 3, style_proxy_trap_get)?;
            eng.define_method(h, "set", 4, style_proxy_trap_set)?;
            eng.add_gc_root(h);
            with_host_mut(eng, |host| {
                host.style_proxy_handler = Some(h);
                Ok(())
            })?;
            h
        }
    };
    let target = eng.alloc_host_object(nid.0 as u64, HOST_KIND_ELEMENT, None)?;
    let proxy = eng.alloc_object(JsObject::new(
        None,
        ObjectKind::Proxy { target, handler },
    ))?;
    Ok(JsValue::from_obj_id(proxy))
}

fn style_proxy_trap_get(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let nid = extract_node_id(eng, target, HOST_KIND_ELEMENT)?;
    let prop_val = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    if !prop_val.is_string() && prop_val.as_key_id().is_none() {
        return Ok(JsValue::UNDEFINED);
    }
    let prop = eng.value_to_string(prop_val);
    match prop.as_str() {
        "setProperty" => {
            let f = eng.register_static_method("setProperty", 2, nid.0 as u64, |e, _, a, tag| {
                style_set_inner(e, NodeId(tag as u32), &arg_str(e, a, 0), &arg_str(e, a, 1))?;
                Ok(JsValue::UNDEFINED)
            })?;
            Ok(JsValue::from_obj_id(f))
        }
        "getPropertyValue" => {
            let f = eng.register_static_method("getPropertyValue", 1, nid.0 as u64, |e, _, a, tag| {
                style_get_inner(e, NodeId(tag as u32), &arg_str(e, a, 0))
            })?;
            Ok(JsValue::from_obj_id(f))
        }
        "removeProperty" => {
            let f = eng.register_static_method("removeProperty", 1, nid.0 as u64, |e, _, a, tag| {
                style_set_inner(e, NodeId(tag as u32), &arg_str(e, a, 0), "")?;
                Ok(JsValue::UNDEFINED)
            })?;
            Ok(JsValue::from_obj_id(f))
        }
        "cssText" => style_get_inner(eng, nid, "__cssText"),
        _ => style_get_inner(eng, nid, &camel_to_kebab(&prop)),
    }
}

fn style_proxy_trap_set(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let nid = extract_node_id(eng, target, HOST_KIND_ELEMENT)?;
    let prop_val = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    if prop_val.is_string() || prop_val.as_key_id().is_some() {
        let prop = eng.value_to_string(prop_val);
        let val = arg_str(eng, args, 2);
        if prop == "cssText" {
            style_set_inner(eng, nid, "__cssText", &val)?;
        } else {
            style_set_inner(eng, nid, &camel_to_kebab(&prop), &val)?;
        }
    }
    Ok(JsValue::TRUE)
}

fn style_get_inner(eng: &mut JsEngine, nid: NodeId, prop: &str) -> Result<JsValue, JsError> {
    let val = with_dom(eng, |dom| {
        let raw = dom.get_attribute(nid, "style").unwrap_or("");
        if prop == "__cssText" {
            return raw.to_owned();
        }
        let target = if prop.starts_with("--") {
            prop.to_owned()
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

fn style_set_inner(eng: &mut JsEngine, nid: NodeId, prop: &str, val: &str) -> Result<(), JsError> {
    let old = with_dom_mut(eng, true, |dom| {
        let prev = dom.get_attribute(nid, "style").map(ToOwned::to_owned);
        if prop == "__cssText" {
            dom.set_attribute(nid, "style", val);
            return prev;
        }
        let key = if prop.starts_with("--") {
            prop.to_owned()
        } else {
            prop.to_ascii_lowercase()
        };
        let raw = prev.clone().unwrap_or_default();
        let mut decls = parse_inline_declarations(&raw);
        decls.retain(|d| d.name != key);
        if !val.trim().is_empty() {
            decls.push(crate::css::Declaration {
                name: key,
                value: val.to_owned(),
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
    Ok(())
}

// ============================================================================
// Shadow DOM, Custom Elements, DOM Traversal, History & Media Query Callbacks
// ============================================================================

fn el_get_node_type(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let nt = with_dom(eng, |dom| match dom.get(nid).map(|n| &n.kind) {
        Some(NodeKind::Element(_)) => 1,
        Some(NodeKind::Text(_)) => 3,
        Some(NodeKind::Comment(_)) => 8,
        Some(NodeKind::Document) => 9,
        Some(NodeKind::DocumentFragment) => 11,
        _ => 1,
    })?;
    Ok(JsValue::from_i32(nt))
}

fn el_get_is_connected(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let conn = with_dom(eng, |dom| dom.is_connected(nid))?;
    Ok(JsValue::from_bool(conn))
}

fn el_get_child_nodes(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let kids: Vec<NodeId> = with_dom(eng, |dom| dom.children(nid).collect())?;
    let mut vals = Vec::with_capacity(kids.len());
    for c in kids {
        vals.push(make_element_object(eng, c)?);
    }
    eng.alloc_array(vals)
}

fn el_get_first_child(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let c = with_dom(eng, |dom| dom.get(nid).and_then(|n| n.first_child()))?;
    match c {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_get_last_child(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let c = with_dom(eng, |dom| dom.get(nid).and_then(|n| n.last_child()))?;
    match c {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_get_next_sibling(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let c = with_dom(eng, |dom| dom.get(nid).and_then(|n| n.next_sibling()))?;
    match c {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_get_prev_sibling(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let c = with_dom(eng, |dom| dom.get(nid).and_then(|n| n.prev_sibling()))?;
    match c {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_attach_shadow(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let host_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let mut is_open = true;
    if let Some(opts) = args.first().copied().filter(|v| v.as_obj_id().is_some()) {
        let mode_k = eng.interner.intern("mode");
        if let Ok(mv) = eng.get_property(opts, mode_k) {
            if eng.value_to_string(mv).eq_ignore_ascii_case("closed") {
                is_open = false;
            }
        }
    }
    let sr_id = with_dom_mut(eng, true, |dom| dom.attach_shadow(host_id))?;
    with_host_mut(eng, |h| {
        h.shadow_modes.insert(host_id.0, is_open);
        Ok(())
    })?;
    make_element_object(eng, sr_id)
}

fn el_get_shadow_root(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let host_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let is_open = with_host(eng, |h| Ok(h.shadow_modes.get(&host_id.0).copied().unwrap_or(true)))?;
    if !is_open {
        return Ok(JsValue::NULL);
    }
    let sr = with_dom(eng, |dom| dom.shadow_root(host_id))?;
    match sr {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn el_get_shadow_host(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let host = with_dom(eng, |dom| dom.shadow_host(nid))?;
    match host {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn el_get_template_content(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let content = with_dom(eng, |dom| dom.template_content(nid))?;
    match content {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn el_get_attr_prop(eng: &mut JsEngine, this: JsValue, attr: &str) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = with_dom(eng, |dom| dom.get_attribute(nid, attr).unwrap_or("").to_owned())?;
    eng.alloc_string_val(val)
}

fn el_set_attr_prop(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    attr: &str,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let val = arg_str(eng, args, 0);
    with_dom_mut(eng, true, |dom| dom.set_attribute(nid, attr, &val))?;
    Ok(JsValue::UNDEFINED)
}

fn el_get_value(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_get_attr_prop(eng, this, "value")
}
fn el_set_value(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_set_attr_prop(eng, this, args, "value")
}
fn el_get_href(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_get_attr_prop(eng, this, "href")
}
fn el_set_href(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_set_attr_prop(eng, this, args, "href")
}
fn el_get_src(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_get_attr_prop(eng, this, "src")
}
fn el_set_src(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_set_attr_prop(eng, this, args, "src")
}
fn el_get_poster(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_get_attr_prop(eng, this, "poster")
}
fn el_set_poster(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    el_set_attr_prop(eng, this, args, "poster")
}

fn el_insert_before(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let parent_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let new_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let new_id = extract_node_id(eng, new_val, HOST_KIND_ELEMENT)?;
    let ref_id = args
        .get(1)
        .copied()
        .filter(|v| !v.is_null() && !v.is_undefined())
        .and_then(|v| extract_node_id(eng, v, HOST_KIND_ELEMENT).ok());
    let added = with_dom_mut(eng, true, |dom| {
        dom.insert_node_or_fragment_before(parent_id, new_id, ref_id)
    })?;
    for &c in &added {
        upgrade_subtree_custom_elements(eng, c);
    }
    web_apis::notify_dom_mutation(
        eng,
        parent_id,
        DomMutationEvent::ChildList {
            added,
            removed: Vec::new(),
        },
    );
    Ok(new_val)
}

fn el_replace_child(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let parent_id = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let new_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let old_val = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let new_id = extract_node_id(eng, new_val, HOST_KIND_ELEMENT)?;
    let old_id = extract_node_id(eng, old_val, HOST_KIND_ELEMENT)?;
    let added = with_dom_mut(eng, true, |dom| dom.replace_child(parent_id, new_id, old_id))?;
    for &c in &added {
        upgrade_subtree_custom_elements(eng, c);
    }
    web_apis::notify_dom_mutation(
        eng,
        parent_id,
        DomMutationEvent::ChildList {
            added,
            removed: vec![old_id],
        },
    );
    Ok(old_val)
}

fn el_clone_node(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let deep = args.first().copied().is_some_and(|v| eng.is_truthy(v));
    let cloned = with_dom_mut(eng, false, |dom| dom.clone_node(nid, deep))?;
    make_element_object(eng, cloned)
}

fn el_contains(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let Some(other_val) = args.first().copied() else {
        return Ok(JsValue::FALSE);
    };
    let Ok(other_id) = extract_node_id(eng, other_val, HOST_KIND_ELEMENT) else {
        return Ok(JsValue::FALSE);
    };
    let res = with_dom(eng, |dom| dom.contains(nid, other_id))?;
    Ok(JsValue::from_bool(res))
}

fn el_get_elements_by_tag_name(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let tag = arg_str(eng, args, 0);
    let sel = if tag == "*" { "*".to_owned() } else { tag.to_ascii_lowercase() };
    let nodes = with_dom(eng, |dom| dom.query_selector_all_within(nid, &sel))?;
    let mut vals = Vec::with_capacity(nodes.len());
    for id in nodes {
        vals.push(make_element_object(eng, id)?);
    }
    eng.alloc_array(vals)
}

fn el_get_elements_by_class_name(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let raw = arg_str(eng, args, 0);
    let sel: String = raw
        .split_ascii_whitespace()
        .map(|c| format!(".{c}"))
        .collect();
    if sel.is_empty() {
        return eng.alloc_array(Vec::new());
    }
    let nodes = with_dom(eng, |dom| dom.query_selector_all_within(nid, &sel))?;
    let mut vals = Vec::with_capacity(nodes.len());
    for id in nodes {
        vals.push(make_element_object(eng, id)?);
    }
    eng.alloc_array(vals)
}

fn el_matches(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let sel = arg_str(eng, args, 0);
    let parsed = crate::css::parse_selector_list(&sel);
    let matched = with_dom(eng, |dom| {
        !parsed.is_empty() && crate::css::matches_selector_list(dom, nid, &parsed)
    })?;
    Ok(JsValue::from_bool(matched))
}

fn el_closest(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let sel = arg_str(eng, args, 0);
    let parsed = crate::css::parse_selector_list(&sel);
    if parsed.is_empty() {
        return Ok(JsValue::NULL);
    }
    let found = with_dom(eng, |dom| {
        let mut cur = Some(nid);
        while let Some(id) = cur {
            if dom.node(id).as_element().is_some()
                && crate::css::matches_selector_list(dom, id, &parsed)
            {
                return Some(id);
            }
            cur = dom.parent(id);
        }
        None
    })?;
    match found {
        Some(id) => make_element_object(eng, id),
        None => Ok(JsValue::NULL),
    }
}

fn dom_element_base_ctor(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let Some(this_oid) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    let already_host = eng
        .heap
        .get_obj(this_oid)
        .is_some_and(|o| matches!(o.kind, ObjectKind::HostObject { host_kind: HOST_KIND_ELEMENT, .. }));
    if already_host {
        return Ok(this);
    }
    // Direct `new MyElement()` construction: bind this object to a fresh DOM element node.
    let ctor_k = eng.interner.well_known.constructor;
    let this_ctor = eng.get_property(this, ctor_k).ok().and_then(|v| v.as_obj_id());
    let tag_name = with_host(eng, |h| {
        if let Some(cid) = this_ctor {
            for (name, &reg_ctor) in &h.custom_elements {
                if reg_ctor == cid {
                    return Ok(name.clone());
                }
            }
        }
        Ok("div".to_owned())
    })?;
    let nid = with_dom_mut(eng, false, |dom| dom.create_element(&tag_name))?;
    if let Some(obj) = eng.heap.get_obj_mut(this_oid) {
        obj.kind = ObjectKind::HostObject {
            host_tag: nid.0 as u64,
            host_kind: HOST_KIND_ELEMENT,
        };
    }
    eng.add_gc_root(this_oid);
    with_host_mut(eng, |h| {
        h.element_wrappers.insert(nid.0, this_oid);
        h.upgraded_nodes.insert(nid.0);
        Ok(())
    })?;
    Ok(this)
}

fn ce_define(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let name = arg_str(eng, args, 0).to_ascii_lowercase();
    if !name.contains('-') {
        return Err(JsError::SyntaxError(format!(
            "Custom element name `{name}` must contain a hyphen"
        )));
    }
    let Some(ctor_id) = args.get(1).and_then(|v| v.as_obj_id()) else {
        return Err(JsError::TypeError(
            "customElements.define requires a constructor".into(),
        ));
    };
    eng.add_gc_root(ctor_id);
    let waiters = with_host_mut(eng, |h| {
        h.custom_elements.insert(name.clone(), ctor_id);
        if let Some(ref mut dom) = h.dom {
            dom.register_custom_element(&name);
        }
        Ok(h.custom_element_waiters.remove(&name).unwrap_or_default())
    })?;

    // Upgrade all existing matching custom elements in document order.
    let existing: Vec<NodeId> = with_dom(eng, |dom| dom.query_selector_all(&name))?;
    for nid in existing {
        upgrade_custom_element_node(eng, nid);
    }

    // Resolve any pending `customElements.whenDefined(name)` promises.
    for prom_id in waiters {
        let _ = eng.settle_promise(prom_id, false, JsValue::from_obj_id(ctor_id));
    }
    Ok(JsValue::UNDEFINED)
}

fn ce_get(eng: &mut JsEngine, _: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let name = arg_str(eng, args, 0).to_ascii_lowercase();
    let ctor = with_host(eng, |h| Ok(h.custom_elements.get(&name).copied()))?;
    Ok(match ctor {
        Some(id) => JsValue::from_obj_id(id),
        None => JsValue::UNDEFINED,
    })
}

fn ce_when_defined(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let name = arg_str(eng, args, 0).to_ascii_lowercase();
    let prom = eng.alloc_promise()?;
    if let Some(ctor) = with_host(eng, |h| Ok(h.custom_elements.get(&name).copied()))? {
        eng.settle_promise(prom, false, JsValue::from_obj_id(ctor))?;
    } else {
        eng.add_gc_root(prom);
        with_host_mut(eng, |h| {
            h.custom_element_waiters.entry(name).or_default().push(prom);
            Ok(())
        })?;
    }
    Ok(JsValue::from_obj_id(prom))
}

fn ce_upgrade(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    if let Some(root_val) = args.first().copied() {
        if let Ok(root_id) = extract_node_id(eng, root_val, HOST_KIND_ELEMENT) {
            upgrade_subtree_custom_elements(eng, root_id);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn history_push_or_replace(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let state = args.first().copied().unwrap_or(JsValue::NULL);
    if let Some(hist_oid) = this.as_obj_id() {
        let sk = eng.interner.intern("state");
        eng.define_own_data(hist_oid, sk, state, PropFlags::DATA_DEFAULT);
    }
    if let Some(raw_url_val) = args.get(2).copied().filter(|v| !v.is_undefined() && !v.is_null()) {
        let raw_url = eng.value_to_string(raw_url_val);
        let base_url = with_host(eng, |h| Ok(h.web.page_url.clone()))?;
        let resolved = crate::dom::resolve_url(&base_url, &raw_url);
        let _ = with_host_mut(eng, |h| {
            h.web.page_url = resolved.clone();
            Ok(())
        });
        if let Ok(loc_val) = eng.get_global("location") {
            if let Some(loc_oid) = loc_val.as_obj_id() {
                if let Ok(parsed) = Url::parse(&resolved) {
                    let updates = [
                        ("href", resolved),
                        ("pathname", parsed.path().to_owned()),
                        (
                            "search",
                            parsed
                                .query()
                                .map(|q| format!("?{q}"))
                                .unwrap_or_default(),
                        ),
                        (
                            "hash",
                            parsed
                                .fragment()
                                .map(|f| format!("#{f}"))
                                .unwrap_or_default(),
                        ),
                    ];
                    for (k_name, s_val) in updates {
                        let v = eng.alloc_string_val(s_val)?;
                        let k = eng.interner.intern(k_name);
                        eng.define_own_data(loc_oid, k, v, PropFlags::DATA_DEFAULT);
                    }
                }
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn native_match_media(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let query = arg_str(eng, args, 0);
    let viewport = with_host(eng, |h| Ok(h.viewport))?;
    let low = query.to_ascii_lowercase();
    let matches = if let Some(idx) = low.find("max-width:") {
        let num: f32 = low[idx + 10..]
            .trim()
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(9999.0);
        (viewport.width as f32) <= num
    } else if let Some(idx) = low.find("min-width:") {
        let num: f32 = low[idx + 10..]
            .trim()
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        (viewport.width as f32) >= num
    } else {
        !low.contains("prefers-color-scheme: dark")
    };
    let mql = eng.alloc_dict_object()?;
    let mk = eng.interner.intern("matches");
    let medk = eng.interner.intern("media");
    let qv = eng.alloc_string_val(query)?;
    eng.define_own_data(mql, mk, JsValue::from_bool(matches), PropFlags::DATA_DEFAULT);
    eng.define_own_data(mql, medk, qv, PropFlags::DATA_DEFAULT);
    eng.define_method(mql, "addEventListener", 2, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    eng.define_method(mql, "removeEventListener", 2, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    eng.define_method(mql, "addListener", 1, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    eng.define_method(mql, "removeListener", 1, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
    Ok(JsValue::from_obj_id(mql))
}

const LAZY_LOCAL_STORAGE: u64 = 1;
const LAZY_SESSION_STORAGE: u64 = 2;
const LAZY_CUSTOM_ELEMENTS: u64 = 3;
const LAZY_HISTORY: u64 = 4;
const LAZY_XHR: u64 = 5;
const LAZY_INTERSECTION_OBSERVER: u64 = 6;
const LAZY_RESIZE_OBSERVER: u64 = 7;
const LAZY_RIC: u64 = 8;
const LAZY_CIC: u64 = 9;
const LAZY_DOM_PARSER: u64 = 10;
const LAZY_TRUSTED_TYPES: u64 = 11;

fn lazy_global_name(tag: u64) -> &'static str {
    match tag {
        LAZY_LOCAL_STORAGE => "localStorage",
        LAZY_SESSION_STORAGE => "sessionStorage",
        LAZY_CUSTOM_ELEMENTS => "customElements",
        LAZY_HISTORY => "history",
        LAZY_XHR => "XMLHttpRequest",
        LAZY_INTERSECTION_OBSERVER => "IntersectionObserver",
        LAZY_RESIZE_OBSERVER => "ResizeObserver",
        LAZY_RIC => "requestIdleCallback",
        LAZY_CIC => "cancelIdleCallback",
        LAZY_DOM_PARSER => "DOMParser",
        LAZY_TRUSTED_TYPES => "trustedTypes",
        _ => "",
    }
}

fn install_lazy_spa_globals(engine: &mut JsEngine) -> Result<(), JsError> {
    let g = engine.global;
    for tag in [
        LAZY_LOCAL_STORAGE,
        LAZY_SESSION_STORAGE,
        LAZY_CUSTOM_ELEMENTS,
        LAZY_HISTORY,
        LAZY_XHR,
        LAZY_INTERSECTION_OBSERVER,
        LAZY_RESIZE_OBSERVER,
        LAZY_RIC,
        LAZY_CIC,
        LAZY_DOM_PARSER,
        LAZY_TRUSTED_TYPES,
    ] {
        let name = lazy_global_name(tag);
        engine.define_accessor(g, name, tag, Some(lazy_global_get), Some(lazy_global_set))?;
    }
    Ok(())
}

fn lazy_global_set(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let name = lazy_global_name(tag);
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = eng.interner.intern(name);
    eng.define_own_data(eng.global, key, val, PropFlags::DATA_DEFAULT);
    Ok(JsValue::UNDEFINED)
}

fn lazy_global_get(
    eng: &mut JsEngine,
    _: JsValue,
    _: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let val = build_lazy_global(eng, tag)?;
    let key = eng.interner.intern(lazy_global_name(tag));
    eng.define_own_data(eng.global, key, val, PropFlags::DATA_DEFAULT);
    Ok(val)
}

fn build_storage_object(engine: &mut JsEngine, is_session: bool) -> Result<JsValue, JsError> {
    let tag = u64::from(is_session);
    let storage = engine.alloc_dict_object()?;
    engine.define_accessor(
        storage,
        "length",
        tag,
        Some(|eng, _, _, t| {
            let n = with_host(eng, |h| {
                Ok(if t != 0 {
                    h.session_storage.len()
                } else {
                    h.local_storage.len()
                })
            })?;
            Ok(JsValue::from_usize(n))
        }),
        None,
    )?;
    engine.define_tagged_method(storage, "getItem", 1, tag, |eng, _, args, t| {
        let key = arg_str(eng, args, 0);
        let val = with_host(eng, |h| {
            Ok(if t != 0 {
                h.session_storage.get(&key).cloned()
            } else {
                h.local_storage.get(&key).cloned()
            })
        })?;
        match val {
            Some(s) => eng.alloc_string_val(s),
            None => Ok(JsValue::NULL),
        }
    })?;
    engine.define_tagged_method(storage, "setItem", 2, tag, |eng, _, args, t| {
        let key = arg_str(eng, args, 0);
        let val = arg_str(eng, args, 1);
        with_host_mut(eng, |h| {
            if t != 0 {
                h.session_storage.insert(key, val);
            } else {
                h.local_storage.insert(key, val);
            }
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_tagged_method(storage, "removeItem", 1, tag, |eng, _, args, t| {
        let key = arg_str(eng, args, 0);
        with_host_mut(eng, |h| {
            if t != 0 {
                h.session_storage.remove(&key);
            } else {
                h.local_storage.remove(&key);
            }
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_tagged_method(storage, "clear", 0, tag, |eng, _, _, t| {
        with_host_mut(eng, |h| {
            if t != 0 {
                h.session_storage.clear();
            } else {
                h.local_storage.clear();
            }
            Ok(())
        })?;
        Ok(JsValue::UNDEFINED)
    })?;
    Ok(JsValue::from_obj_id(storage))
}

fn build_lazy_global(engine: &mut JsEngine, tag: u64) -> Result<JsValue, JsError> {
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    match tag {
        LAZY_LOCAL_STORAGE => build_storage_object(engine, false),
        LAZY_SESSION_STORAGE => build_storage_object(engine, true),
        LAZY_CUSTOM_ELEMENTS => {
            let ce_reg = engine.alloc_dict_object()?;
            engine.define_method(ce_reg, "define", 2, ce_define)?;
            engine.define_method(ce_reg, "get", 1, ce_get)?;
            engine.define_method(ce_reg, "whenDefined", 1, ce_when_defined)?;
            engine.define_method(ce_reg, "upgrade", 1, ce_upgrade)?;
            Ok(JsValue::from_obj_id(ce_reg))
        }
        LAZY_HISTORY => {
            let history = engine.alloc_dict_object()?;
            let state_k = engine.interner.intern("state");
            let len_k = engine.interner.intern("length");
            engine.define_own_data(history, state_k, JsValue::NULL, PropFlags::DATA_DEFAULT);
            engine.define_own_data(history, len_k, JsValue::from_i32(1), PropFlags::DATA_DEFAULT);
            engine.define_method(history, "pushState", 3, history_push_or_replace)?;
            engine.define_method(history, "replaceState", 3, history_push_or_replace)?;
            let noop = engine.register_static_method("noop", 0, 0, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
            for m in ["back", "forward", "go"] {
                let k = engine.interner.intern(m);
                engine.define_own_data(history, k, JsValue::from_obj_id(noop), PropFlags::DATA_NON_ENUM);
            }
            Ok(JsValue::from_obj_id(history))
        }
        LAZY_XHR => {
            let xhr_proto = engine.alloc_dict_object()?;
            engine.define_method(xhr_proto, "open", 2, xhr_open)?;
            engine.define_method(xhr_proto, "setRequestHeader", 2, xhr_set_request_header)?;
            engine.define_method(xhr_proto, "getResponseHeader", 1, xhr_get_response_header)?;
            engine.define_method(xhr_proto, "getAllResponseHeaders", 0, xhr_get_all_headers)?;
            engine.define_method(xhr_proto, "addEventListener", 2, xhr_add_event_listener)?;
            engine.define_method(xhr_proto, "removeEventListener", 2, |_, _, _, _| {
                Ok(JsValue::UNDEFINED)
            })?;
            engine.define_method(xhr_proto, "abort", 0, |eng, this, _, _| {
                if let Some(oid) = this.as_obj_id() {
                    let rk = eng.interner.intern("readyState");
                    eng.define_own_data(oid, rk, JsValue::from_i32(0), PropFlags::DATA_DEFAULT);
                }
                Ok(JsValue::UNDEFINED)
            })?;
            engine.define_method(xhr_proto, "send", 1, xhr_send)?;

            let xhr_ctor = engine.register_static_ctor("XMLHttpRequest", 0, 0, xhr_ctor)?;
            engine.define_own_data(
                xhr_ctor,
                proto_k,
                JsValue::from_obj_id(xhr_proto),
                PropFlags::DATA_READONLY,
            );
            engine.define_own_data(
                xhr_proto,
                ctor_k,
                JsValue::from_obj_id(xhr_ctor),
                PropFlags::DATA_NON_ENUM,
            );
            for (cname, cval) in [
                ("UNSENT", 0),
                ("OPENED", 1),
                ("HEADERS_RECEIVED", 2),
                ("LOADING", 3),
                ("DONE", 4),
            ] {
                let ck = engine.interner.intern(cname);
                engine.define_own_data(xhr_ctor, ck, JsValue::from_i32(cval), PropFlags::DATA_READONLY);
            }
            Ok(JsValue::from_obj_id(xhr_ctor))
        }
        LAZY_INTERSECTION_OBSERVER => {
            let io_proto = engine.alloc_dict_object()?;
            engine.define_method(io_proto, "observe", 1, io_observe)?;
            let noop = engine.register_static_method("noop", 0, 0, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
            for m in ["unobserve", "disconnect"] {
                let k = engine.interner.intern(m);
                engine.define_own_data(io_proto, k, JsValue::from_obj_id(noop), PropFlags::DATA_NON_ENUM);
            }
            engine.define_method(io_proto, "takeRecords", 0, |eng, _, _, _| eng.alloc_array(Vec::new()))?;
            let io_ctor = engine.register_static_ctor("IntersectionObserver", 1, 0, observer_ctor)?;
            engine.define_own_data(
                io_ctor,
                proto_k,
                JsValue::from_obj_id(io_proto),
                PropFlags::DATA_READONLY,
            );
            Ok(JsValue::from_obj_id(io_ctor))
        }
        LAZY_RESIZE_OBSERVER => {
            let ro_proto = engine.alloc_dict_object()?;
            engine.define_method(ro_proto, "observe", 1, ro_observe)?;
            let noop = engine.register_static_method("noop", 0, 0, |_, _, _, _| Ok(JsValue::UNDEFINED))?;
            for m in ["unobserve", "disconnect"] {
                let k = engine.interner.intern(m);
                engine.define_own_data(ro_proto, k, JsValue::from_obj_id(noop), PropFlags::DATA_NON_ENUM);
            }
            let ro_ctor = engine.register_static_ctor("ResizeObserver", 1, 0, observer_ctor)?;
            engine.define_own_data(
                ro_ctor,
                proto_k,
                JsValue::from_obj_id(ro_proto),
                PropFlags::DATA_READONLY,
            );
            Ok(JsValue::from_obj_id(ro_ctor))
        }
        LAZY_RIC => {
            let ric_fn = engine.register_static_fn("requestIdleCallback", 1, 0, native_request_idle_cb)?;
            Ok(JsValue::from_obj_id(ric_fn))
        }
        LAZY_CIC => {
            let cic_fn = engine.register_static_fn("cancelIdleCallback", 1, 0, |eng, _, args, _| {
                let ct = eng.get_global("clearTimeout")?;
                eng.call_value(ct, JsValue::UNDEFINED, args)
            })?;
            Ok(JsValue::from_obj_id(cic_fn))
        }
        LAZY_DOM_PARSER => {
            let dp_proto = engine.alloc_dict_object()?;
            engine.define_method(dp_proto, "parseFromString", 2, dom_parser_parse_from_string)?;
            let dp_ctor = engine.register_static_ctor("DOMParser", 0, 0, |_, this, _, _| Ok(this))?;
            engine.define_own_data(
                dp_ctor,
                proto_k,
                JsValue::from_obj_id(dp_proto),
                PropFlags::DATA_READONLY,
            );
            Ok(JsValue::from_obj_id(dp_ctor))
        }
        LAZY_TRUSTED_TYPES => {
            let tt = engine.alloc_dict_object()?;
            engine.define_method(tt, "createPolicy", 2, trusted_types_create_policy)?;
            let false_fn = engine.register_static_method("isTrusted", 1, 0, |_, _, _, _| Ok(JsValue::FALSE))?;
            for m in ["isHTML", "isScript", "isScriptURL"] {
                let k = engine.interner.intern(m);
                engine.define_own_data(tt, k, JsValue::from_obj_id(false_fn), PropFlags::DATA_NON_ENUM);
            }
            Ok(JsValue::from_obj_id(tt))
        }
        _ => Ok(JsValue::UNDEFINED),
    }
}

fn xhr_ctor(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        let empty = eng.alloc_string_val(String::new())?;
        let get_s = eng.alloc_string_val("GET".to_owned())?;
        let hdrs = eng.alloc_ordinary_object()?;
        let resp_hdrs = eng.alloc_ordinary_object()?;
        let listeners = eng.alloc_ordinary_object()?;
        for (k, v) in [
            ("readyState", JsValue::from_i32(0)),
            ("status", JsValue::from_i32(0)),
            ("statusText", empty),
            ("responseText", empty),
            ("response", empty),
            ("responseType", empty),
            ("responseURL", empty),
            ("_method", get_s),
            ("_url", empty),
            ("_headers", JsValue::from_obj_id(hdrs)),
            ("_respHeaders", JsValue::from_obj_id(resp_hdrs)),
            ("_listeners", JsValue::from_obj_id(listeners)),
            ("onreadystatechange", JsValue::NULL),
            ("onload", JsValue::NULL),
            ("onerror", JsValue::NULL),
        ] {
            let kk = eng.interner.intern(k);
            eng.define_own_data(oid, kk, v, PropFlags::DATA_DEFAULT);
        }
    }
    Ok(this)
}

fn xhr_open(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    let method = arg_str(eng, args, 0).to_ascii_uppercase();
    let url = arg_str(eng, args, 1);
    let mv = eng.alloc_string_val(method)?;
    let uv = eng.alloc_string_val(url)?;
    let mk = eng.interner.intern("_method");
    let uk = eng.interner.intern("_url");
    let rk = eng.interner.intern("readyState");
    eng.define_own_data(oid, mk, mv, PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, uk, uv, PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, rk, JsValue::from_i32(1), PropFlags::DATA_DEFAULT);
    let cb_k = eng.interner.intern("onreadystatechange");
    if let Ok(cb) = eng.get_property(this, cb_k) {
        if eng.is_callable(cb) {
            let _ = eng.call_value(cb, this, &[]);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn xhr_set_request_header(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let hk = eng.interner.intern("_headers");
    if let Ok(hobj) = eng.get_property(this, hk) {
        if let Some(hoid) = hobj.as_obj_id() {
            let k = eng.interner.intern(&arg_str(eng, args, 0));
            let v = eng.alloc_string_val(arg_str(eng, args, 1))?;
            eng.define_own_data(hoid, k, v, PropFlags::DATA_DEFAULT);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn xhr_get_response_header(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let rk = eng.interner.intern("_respHeaders");
    let want = arg_str(eng, args, 0).to_ascii_lowercase();
    if let Ok(hobj) = eng.get_property(this, rk) {
        let kk = eng.interner.intern(&want);
        if let Ok(val) = eng.get_property(hobj, kk) {
            if !val.is_undefined() {
                return Ok(val);
            }
        }
    }
    Ok(JsValue::NULL)
}

fn xhr_get_all_headers(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let rk = eng.interner.intern("_respHeaders");
    let mut lines = Vec::new();
    if let Ok(hobj) = eng.get_property(this, rk) {
        if let Some(hoid) = hobj.as_obj_id() {
            let keys = eng
                .heap
                .get_obj(hoid)
                .map(|o| o.own_keys(&eng.heap.shapes, true))
                .unwrap_or_default();
            for k in keys {
                let name = eng.interner.resolve(k).to_owned();
                if let Ok(v) = eng.get_property(hobj, k) {
                    lines.push(format!("{name}: {}", eng.value_to_string(v)));
                }
            }
        }
    }
    eng.alloc_string_val(lines.join("\r\n"))
}

fn xhr_add_event_listener(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev = arg_str(eng, args, 0).to_ascii_lowercase();
    let Some(cb) = args.get(1).copied().filter(|v| eng.is_callable(*v)) else {
        return Ok(JsValue::UNDEFINED);
    };
    let lk = eng.interner.intern("_listeners");
    if let Ok(lobj) = eng.get_property(this, lk) {
        if let Some(loid) = lobj.as_obj_id() {
            let ek = eng.interner.intern(&ev);
            let arr_val = eng.get_property(lobj, ek).unwrap_or(JsValue::UNDEFINED);
            if let Some(aid) = arr_val.as_obj_id() {
                if let Some(obj) = eng.heap.get_obj_mut(aid) {
                    if let ObjectKind::Array(ref mut v) = obj.kind {
                        v.push(cb);
                    }
                }
            } else {
                let arr = eng.alloc_array(vec![cb])?;
                eng.define_own_data(loid, ek, arr, PropFlags::DATA_DEFAULT);
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn xhr_send(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    let mk = eng.interner.intern("_method");
    let uk = eng.interner.intern("_url");
    let hk = eng.interner.intern("_headers");
    let method = eng
        .get_property(this, mk)
        .map(|v| eng.value_to_string(v))
        .unwrap_or_else(|_| "GET".to_owned());
    let raw_url = eng
        .get_property(this, uk)
        .map(|v| eng.value_to_string(v))
        .unwrap_or_default();
    let mut headers = Vec::new();
    if let Ok(hobj) = eng.get_property(this, hk) {
        if let Some(hoid) = hobj.as_obj_id() {
            let keys = eng
                .heap
                .get_obj(hoid)
                .map(|o| o.own_keys(&eng.heap.shapes, true))
                .unwrap_or_default();
            for k in keys {
                let name = eng.interner.resolve(k).to_owned();
                if let Ok(v) = eng.get_property(hobj, k) {
                    headers.push((name, eng.value_to_string(v)));
                }
            }
        }
    }
    let body = args
        .first()
        .copied()
        .filter(|v| !v.is_undefined() && !v.is_null())
        .map(|v| eng.value_to_string(v).into_bytes());

    let (page_url, handler) = with_host(eng, |h| Ok((h.web.page_url.clone(), h.web.fetch_handler.clone())))?;
    let resolved_url = crate::dom::resolve_url(&page_url, &raw_url);

    let fetch_res = match handler {
        Some(fh) => fh.fetch(&crate::js::FetchRequest {
            url: resolved_url.clone(),
            method,
            headers,
            body,
        }),
        None => Err("No FetchHandler configured".to_owned()),
    };

    match fetch_res {
        Ok(resp) => {
            let txt = String::from_utf8_lossy(&resp.body).into_owned();
            let st_k = eng.interner.intern("status");
            let stt_k = eng.interner.intern("statusText");
            let url_k = eng.interner.intern("responseURL");
            let rt_k = eng.interner.intern("responseText");
            let r_k = eng.interner.intern("response");
            let rtype_k = eng.interner.intern("responseType");
            let rs_k = eng.interner.intern("readyState");
            let rh_k = eng.interner.intern("_respHeaders");

            let stt_v = eng.alloc_string_val(resp.status_text)?;
            let url_v = eng.alloc_string_val(resp.url)?;
            let txt_v = eng.alloc_string_val(txt)?;
            let rtype = eng
                .get_property(this, rtype_k)
                .map(|v| eng.value_to_string(v))
                .unwrap_or_default();
            let resp_v = if rtype.eq_ignore_ascii_case("json") {
                let json_g = eng.get_global("JSON")?;
                let parse_k = eng.interner.intern("parse");
                let parse_fn = eng.get_property(json_g, parse_k)?;
                eng.call_value(parse_fn, json_g, &[txt_v]).unwrap_or(txt_v)
            } else {
                txt_v
            };

            if let Ok(rhobj) = eng.get_property(this, rh_k) {
                if let Some(rhoid) = rhobj.as_obj_id() {
                    for (hn, hv) in resp.headers {
                        let hk2 = eng.interner.intern(&hn.to_ascii_lowercase());
                        let hv2 = eng.alloc_string_val(hv)?;
                        eng.define_own_data(rhoid, hk2, hv2, PropFlags::DATA_DEFAULT);
                    }
                }
            }

            eng.define_own_data(oid, st_k, JsValue::from_i32(resp.status as i32), PropFlags::DATA_DEFAULT);
            eng.define_own_data(oid, stt_k, stt_v, PropFlags::DATA_DEFAULT);
            eng.define_own_data(oid, url_k, url_v, PropFlags::DATA_DEFAULT);
            eng.define_own_data(oid, rt_k, txt_v, PropFlags::DATA_DEFAULT);
            eng.define_own_data(oid, r_k, resp_v, PropFlags::DATA_DEFAULT);
            eng.define_own_data(oid, rs_k, JsValue::from_i32(4), PropFlags::DATA_DEFAULT);

            let cb = eng.register_static_fn("__kestrelXhrDone", 0, oid.0 as u64, |e, _, _, tag| {
                let x = JsValue::from_obj_id(ObjId(tag as u32));
                fire_xhr_event(e, x, "readystatechange", "onreadystatechange")?;
                fire_xhr_event(e, x, "load", "onload")?;
                Ok(JsValue::UNDEFINED)
            })?;
            eng.enqueue_microtask_cb(cb);
        }
        Err(_) => {
            let rs_k = eng.interner.intern("readyState");
            eng.define_own_data(oid, rs_k, JsValue::from_i32(4), PropFlags::DATA_DEFAULT);
            let cb = eng.register_static_fn("__kestrelXhrErr", 0, oid.0 as u64, |e, _, _, tag| {
                let x = JsValue::from_obj_id(ObjId(tag as u32));
                fire_xhr_event(e, x, "error", "onerror")?;
                Ok(JsValue::UNDEFINED)
            })?;
            eng.enqueue_microtask_cb(cb);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn fire_xhr_event(
    eng: &mut JsEngine,
    xhr: JsValue,
    ev_name: &str,
    prop_name: &str,
) -> Result<(), JsError> {
    let ev = eng.alloc_ordinary_object()?;
    let tk = eng.interner.intern("target");
    eng.define_own_data(ev, tk, xhr, PropFlags::DATA_DEFAULT);
    let ev_val = JsValue::from_obj_id(ev);
    let pk = eng.interner.intern(prop_name);
    if let Ok(handler) = eng.get_property(xhr, pk) {
        if eng.is_callable(handler) {
            let _ = eng.call_value(handler, xhr, &[ev_val]);
        }
    }
    let lk = eng.interner.intern("_listeners");
    if let Ok(lobj) = eng.get_property(xhr, lk) {
        let ek = eng.interner.intern(ev_name);
        if let Ok(arr_val) = eng.get_property(lobj, ek) {
            if let Some(aid) = arr_val.as_obj_id() {
                let cbs = eng
                    .heap
                    .get_obj(aid)
                    .and_then(|o| match &o.kind {
                        ObjectKind::Array(v) => Some(v.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                for cb in cbs {
                    if eng.is_callable(cb) {
                        let _ = eng.call_value(cb, xhr, &[ev_val]);
                    }
                }
            }
        }
    }
    Ok(())
}

fn observer_ctor(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
        let k = eng.interner.intern("_cb");
        eng.define_own_data(oid, k, cb, PropFlags::DATA_DEFAULT);
    }
    Ok(this)
}

fn io_observe(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let Some(obs_id) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if target.is_undefined() || target.is_null() {
        return Ok(JsValue::UNDEFINED);
    }
    let tk = eng.interner.intern("_lastTarget");
    eng.define_own_data(obs_id, tk, target, PropFlags::DATA_DEFAULT);
    let flush = eng.register_static_fn("__kestrelIoFlush", 0, obs_id.0 as u64, |e, _, _, tag| {
        let obs = JsValue::from_obj_id(ObjId(tag as u32));
        let cbk = e.interner.intern("_cb");
        let tk2 = e.interner.intern("_lastTarget");
        let cb = e.get_property(obs, cbk)?;
        let tgt = e.get_property(obs, tk2)?;
        if e.is_callable(cb) {
            let entry = e.alloc_ordinary_object()?;
            let rect = e.alloc_ordinary_object()?;
            for rk in ["x", "y", "top", "left", "right", "bottom", "width", "height"] {
                let k = e.interner.intern(rk);
                e.define_own_data(rect, k, JsValue::from_i32(0), PropFlags::DATA_DEFAULT);
            }
            for (k, v) in [
                ("target", tgt),
                ("isIntersecting", JsValue::TRUE),
                ("intersectionRatio", JsValue::from_i32(1)),
                ("boundingClientRect", JsValue::from_obj_id(rect)),
            ] {
                let kk = e.interner.intern(k);
                e.define_own_data(entry, kk, v, PropFlags::DATA_DEFAULT);
            }
            let arr = e.alloc_array(vec![JsValue::from_obj_id(entry)])?;
            let _ = e.call_value(cb, obs, &[arr, obs]);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    eng.enqueue_microtask_cb(flush);
    Ok(JsValue::UNDEFINED)
}

fn ro_observe(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let Some(obs_id) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if target.is_undefined() || target.is_null() {
        return Ok(JsValue::UNDEFINED);
    }
    let tk = eng.interner.intern("_lastTarget");
    eng.define_own_data(obs_id, tk, target, PropFlags::DATA_DEFAULT);
    let flush = eng.register_static_fn("__kestrelRoFlush", 0, obs_id.0 as u64, |e, _, _, tag| {
        let obs = JsValue::from_obj_id(ObjId(tag as u32));
        let cbk = e.interner.intern("_cb");
        let tk2 = e.interner.intern("_lastTarget");
        let cb = e.get_property(obs, cbk)?;
        let tgt = e.get_property(obs, tk2)?;
        if e.is_callable(cb) {
            let entry = e.alloc_ordinary_object()?;
            let rect = e.alloc_ordinary_object()?;
            for rk in ["x", "y", "top", "left", "right", "bottom", "width", "height"] {
                let k = e.interner.intern(rk);
                e.define_own_data(rect, k, JsValue::from_i32(0), PropFlags::DATA_DEFAULT);
            }
            for (k, v) in [
                ("target", tgt),
                ("contentRect", JsValue::from_obj_id(rect)),
            ] {
                let kk = e.interner.intern(k);
                e.define_own_data(entry, kk, v, PropFlags::DATA_DEFAULT);
            }
            let arr = e.alloc_array(vec![JsValue::from_obj_id(entry)])?;
            let _ = e.call_value(cb, obs, &[arr, obs]);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    eng.enqueue_microtask_cb(flush);
    Ok(JsValue::UNDEFINED)
}

fn native_request_idle_cb(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let Some(cb_id) = args.first().and_then(|v| v.as_obj_id()) else {
        return Ok(JsValue::from_i32(0));
    };
    eng.add_gc_root(cb_id);
    let wrapper = eng.register_static_fn("__kestrelIdleRun", 0, cb_id.0 as u64, |e, _, _, tag| {
        let deadline = e.alloc_ordinary_object()?;
        let dk = e.interner.intern("didTimeout");
        e.define_own_data(deadline, dk, JsValue::FALSE, PropFlags::DATA_DEFAULT);
        e.define_method(deadline, "timeRemaining", 0, |_, _, _, _| {
            Ok(JsValue::from_i32(16))
        })?;
        let cb = JsValue::from_obj_id(ObjId(tag as u32));
        if e.is_callable(cb) {
            let _ = e.call_value(cb, JsValue::UNDEFINED, &[JsValue::from_obj_id(deadline)]);
        }
        Ok(JsValue::UNDEFINED)
    })?;
    let st = eng.get_global("setTimeout")?;
    eng.call_value(
        st,
        JsValue::UNDEFINED,
        &[JsValue::from_obj_id(wrapper), JsValue::from_i32(0)],
    )
}

fn dom_parser_parse_from_string(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let html = arg_str(eng, args, 0);
    let frag_id = with_dom_mut(eng, false, |dom| {
        let frag = dom.create_document_fragment();
        dom.set_inner_html(frag, &html);
        frag
    })?;
    let frag_val = make_element_object(eng, frag_id)?;
    let doc = eng.alloc_dict_object()?;
    let bk = eng.interner.intern("body");
    let dek = eng.interner.intern("documentElement");
    eng.define_own_data(doc, bk, frag_val, PropFlags::DATA_DEFAULT);
    eng.define_own_data(doc, dek, frag_val, PropFlags::DATA_DEFAULT);
    eng.define_tagged_method(doc, "querySelector", 1, frag_id.0 as u64, |e, _, a, tag| {
        let sel = arg_str(e, a, 0);
        let found = with_dom(e, |dom| dom.query_selector_within(NodeId(tag as u32), &sel))?;
        match found {
            Some(id) => make_element_object(e, id),
            None => Ok(JsValue::NULL),
        }
    })?;
    eng.define_tagged_method(
        doc,
        "querySelectorAll",
        1,
        frag_id.0 as u64,
        |e, _, a, tag| {
            let sel = arg_str(e, a, 0);
            let nodes = with_dom(e, |dom| dom.query_selector_all_within(NodeId(tag as u32), &sel))?;
            let mut vals = Vec::with_capacity(nodes.len());
            for id in nodes {
                vals.push(make_element_object(e, id)?);
            }
            e.alloc_array(vals)
        },
    )?;
    Ok(JsValue::from_obj_id(doc))
}

fn trusted_types_create_policy(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let name = arg_str(eng, args, 0);
    let rules = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let policy = eng.alloc_dict_object()?;
    let nk = eng.interner.intern("name");
    let nv = eng.alloc_string_val(name)?;
    eng.define_own_data(policy, nk, nv, PropFlags::DATA_DEFAULT);
    for method in ["createHTML", "createScript", "createScriptURL"] {
        let mk = eng.interner.intern(method);
        if let Ok(custom_fn) = eng.get_property(rules, mk) {
            if eng.is_callable(custom_fn) {
                eng.define_own_data(policy, mk, custom_fn, PropFlags::DATA_DEFAULT);
                continue;
            }
        }
        engine_define_identity_str(eng, policy, method)?;
    }
    Ok(JsValue::from_obj_id(policy))
}

fn engine_define_identity_str(
    eng: &mut JsEngine,
    obj: ObjId,
    method: &str,
) -> Result<(), JsError> {
    eng.define_method(obj, method, 1, |e, _, a, _| {
        let s = arg_str(e, a, 0);
        e.alloc_string_val(s)
    })?;
    Ok(())
}
