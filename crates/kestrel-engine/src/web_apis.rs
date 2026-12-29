//! Modern Web Platform APIs & HTML Event Loop for `kestrel-engine` (`100% safe Rust`, `Send`).
//!
//! Implements:
//! - WHATWG `URL` & live `URLSearchParams` (backed by `url::Url`)
//! - Prioritized Timer Queue & HTML Event Loop (`setTimeout`, `clearTimeout`, `setInterval`,
//!   `clearInterval`, `requestAnimationFrame`, `cancelAnimationFrame`, `performance.now()`,
//!   `atob`, `btoa`, `structuredClone`) draining microtasks after every macrotask
//! - `fetch(input, init)` + `Headers` + `Request` + `Response` (`text`, `json`, `arrayBuffer`,
//!   `bytes`, `clone`) + `AbortController` / `AbortSignal`
//! - `Event`, `CustomEvent`, `dispatchEvent` (bubbling + `preventDefault` / `stopPropagation`)
//! - `MutationObserver` (`observe`, `disconnect`, `takeRecords`, microtask batch delivery)

use std::collections::HashMap;
use std::sync::Arc;

use ahash::AHashSet;
use kestrel_js::{JsEngine, JsError, JsValue, ModuleLoader, ObjId, ObjectKind, PropFlags};
use url::Url;

use crate::dom::NodeId;
use crate::js::{FetchHandler, FetchRequest, JsConfig};
use crate::kestrel_js_bridge::{
    arg_str, extract_node_id, get_listeners, make_element_object, remove_listener,
    with_dom, with_host, with_host_mut, HOST_KIND_ELEMENT, WINDOW_EVENT_KEY,
};

pub(crate) const HOST_KIND_URL: u32 = 3;
pub(crate) const HOST_KIND_USP: u32 = 4;
pub(crate) const HOST_KIND_HEADERS: u32 = 5;
pub(crate) const HOST_KIND_RESPONSE: u32 = 6;
pub(crate) const HOST_KIND_REQUEST: u32 = 7;
pub(crate) const HOST_KIND_ABORT_SIGNAL: u32 = 8;
pub(crate) const HOST_KIND_ABORT_CONTROLLER: u32 = 9;
pub(crate) const HOST_KIND_MUTATION_OBSERVER: u32 = 10;

#[derive(Debug, Clone)]
pub(crate) struct ScheduledTimer {
    pub id: u32,
    pub callback: ObjId,
    pub args: Vec<JsValue>,
    pub due_ms: f64,
    pub interval_ms: Option<f64>,
    pub is_raf: bool,
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct UrlSearchParamsData {
    pub entries: Vec<(String, String)>,
    pub parent_url_tag: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResponseData {
    pub status: u16,
    pub status_text: String,
    pub url: String,
    pub headers_obj: ObjId,
    pub body: Vec<u8>,
    pub body_used: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RequestData {
    pub url: String,
    pub method: String,
    pub headers_obj: ObjId,
    pub signal_obj: Option<ObjId>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(crate) struct AbortSignalData {
    pub aborted: bool,
    pub reason: JsValue,
    pub listeners: Vec<ObjId>,
    pub onabort: JsValue,
}

#[derive(Debug, Clone)]
pub(crate) struct ObservedTarget {
    pub target: NodeId,
    pub child_list: bool,
    pub attributes: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub attribute_filter: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedMutationRecord {
    pub kind: &'static str,
    pub target: NodeId,
    pub attribute_name: Option<String>,
    pub old_value: Option<String>,
    pub added_nodes: Vec<NodeId>,
    pub removed_nodes: Vec<NodeId>,
}

#[derive(Debug, Clone)]
pub(crate) struct MutationObserverData {
    pub callback: ObjId,
    pub observer_obj: ObjId,
    pub targets: Vec<ObservedTarget>,
    pub pending_records: Vec<QueuedMutationRecord>,
}

pub(crate) enum DomMutationEvent {
    Attribute {
        name: String,
        old_value: Option<String>,
    },
    ChildList {
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
    },
}

pub(crate) struct WebApiState {
    pub page_url: String,
    pub fetch_handler: Option<Arc<dyn FetchHandler>>,
    pub max_event_loop_ticks: usize,
    pub max_virtual_clock_ms: u64,
    pub virtual_now_ms: f64,
    pub next_timer_id: u32,
    pub timers: Vec<ScheduledTimer>,
    pub next_handle_tag: u64,
    pub url_store: HashMap<u64, Url>,
    pub usp_store: HashMap<u64, UrlSearchParamsData>,
    pub headers_store: HashMap<u64, Vec<(String, String)>>,
    pub response_store: HashMap<u64, ResponseData>,
    pub request_store: HashMap<u64, RequestData>,
    pub abort_signals: HashMap<u64, AbortSignalData>,
    pub abort_controllers: HashMap<u64, ObjId>,
    pub observers: HashMap<u64, MutationObserverData>,
    pub observer_microtask_scheduled: bool,
    // Lazily materialized shared prototypes (0 bytes until first access/instantiation!)
    pub url_proto: Option<ObjId>,
    pub usp_proto: Option<ObjId>,
    pub headers_proto: Option<ObjId>,
    pub response_proto: Option<ObjId>,
    pub request_proto: Option<ObjId>,
    pub abort_signal_proto: Option<ObjId>,
    pub abort_controller_proto: Option<ObjId>,
    pub event_proto: Option<ObjId>,
    pub custom_event_proto: Option<ObjId>,
    pub mutation_observer_proto: Option<ObjId>,
}

impl WebApiState {
    pub(crate) fn new(_engine: &mut JsEngine, url: &str, config: &JsConfig) -> Result<Self, JsError> {
        Ok(Self {
            page_url: url.to_owned(),
            fetch_handler: config.fetch_handler.clone(),
            max_event_loop_ticks: config.max_event_loop_ticks,
            max_virtual_clock_ms: config.max_virtual_clock_ms,
            virtual_now_ms: 0.0,
            next_timer_id: 1,
            timers: Vec::new(),
            next_handle_tag: 1,
            url_store: HashMap::new(),
            usp_store: HashMap::new(),
            headers_store: HashMap::new(),
            response_store: HashMap::new(),
            request_store: HashMap::new(),
            abort_signals: HashMap::new(),
            abort_controllers: HashMap::new(),
            observers: HashMap::new(),
            observer_microtask_scheduled: false,
            url_proto: None,
            usp_proto: None,
            headers_proto: None,
            response_proto: None,
            request_proto: None,
            abort_signal_proto: None,
            abort_controller_proto: None,
            event_proto: None,
            custom_event_proto: None,
            mutation_observer_proto: None,
        })
    }

    #[inline]
    pub(crate) fn alloc_tag(&mut self) -> u64 {
        let tag = self.next_handle_tag;
        self.next_handle_tag += 1;
        tag
    }
}

fn ensure_url_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.url_proto))? {
        return Ok(p);
    }
    let p = build_url_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.url_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_usp_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.usp_proto))? {
        return Ok(p);
    }
    let p = build_usp_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.usp_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_headers_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.headers_proto))? {
        return Ok(p);
    }
    let p = build_headers_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.headers_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_response_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.response_proto))? {
        return Ok(p);
    }
    let p = build_response_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.response_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_request_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.request_proto))? {
        return Ok(p);
    }
    let p = build_request_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.request_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_abort_signal_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.abort_signal_proto))? {
        return Ok(p);
    }
    let p = build_abort_signal_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.abort_signal_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_abort_controller_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.abort_controller_proto))? {
        return Ok(p);
    }
    let p = build_abort_controller_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.abort_controller_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_event_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.event_proto))? {
        return Ok(p);
    }
    let p = build_event_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.event_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_custom_event_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.custom_event_proto))? {
        return Ok(p);
    }
    let ev_proto = ensure_event_proto(eng)?;
    let p = eng.alloc_object(kestrel_js::JsObject::new_dict(
        Some(ev_proto),
        ObjectKind::Ordinary,
    ))?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.custom_event_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

fn ensure_mutation_observer_proto(eng: &mut JsEngine) -> Result<ObjId, JsError> {
    if let Some(p) = with_host(eng, |h| Ok(h.web.mutation_observer_proto))? {
        return Ok(p);
    }
    let p = build_mutation_observer_prototype(eng)?;
    eng.add_gc_root(p);
    with_host_mut(eng, |h| {
        h.web.mutation_observer_proto = Some(p);
        Ok(())
    })?;
    Ok(p)
}

// ============================================================================
// ModuleLoader Adapters (Arc<dyn ModuleLoader> & FetchHandler fallback)
// ============================================================================

struct ArcModuleLoader(Arc<dyn ModuleLoader>);

impl ModuleLoader for ArcModuleLoader {
    fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String> {
        self.0.resolve(referrer, specifier)
    }

    fn load(&self, resolved_specifier: &str) -> Result<String, String> {
        self.0.load(resolved_specifier)
    }
}

struct FetchModuleLoader(Arc<dyn FetchHandler>);

impl ModuleLoader for FetchModuleLoader {
    fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String> {
        Ok(kestrel_js::module::resolve_specifier(referrer, specifier))
    }

    fn load(&self, resolved_specifier: &str) -> Result<String, String> {
        let req = FetchRequest {
            url: resolved_specifier.to_owned(),
            method: "GET".to_owned(),
            headers: vec![("accept".to_owned(), "application/javascript, */*".to_owned())],
            body: None,
        };
        let resp = self.0.fetch(&req)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "Failed to fetch module '{resolved_specifier}': HTTP {}",
                resp.status
            ));
        }
        String::from_utf8(resp.body)
            .map_err(|e| format!("Module '{resolved_specifier}' is not valid UTF-8: {e}"))
    }
}

pub(crate) fn wrap_arc_module_loader(loader: Arc<dyn ModuleLoader>) -> Box<dyn ModuleLoader> {
    Box::new(ArcModuleLoader(loader))
}

pub(crate) fn wrap_fetch_module_loader(handler: Arc<dyn FetchHandler>) -> Box<dyn ModuleLoader> {
    Box::new(FetchModuleLoader(handler))
}

// ============================================================================
// Global Installation
// ============================================================================

fn build_ctor_obj(
    engine: &mut JsEngine,
    name: &str,
    arity: u16,
    proto: ObjId,
    ctor_fn: kestrel_js::StaticNativeFn,
) -> Result<ObjId, JsError> {
    let ctor = engine.register_static_ctor(name, arity, 0, ctor_fn)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        ctor,
        proto_k,
        JsValue::from_obj_id(proto),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_own_data(
        proto,
        ctor_k,
        JsValue::from_obj_id(ctor),
        PropFlags::DATA_NON_ENUM,
    );
    Ok(ctor)
}

const LAZY_WEB_URL: u64 = 1;
const LAZY_WEB_USP: u64 = 2;
const LAZY_WEB_HEADERS: u64 = 3;
const LAZY_WEB_REQUEST: u64 = 4;
const LAZY_WEB_RESPONSE: u64 = 5;
const LAZY_WEB_ABORT_SIGNAL: u64 = 6;
const LAZY_WEB_ABORT_CONTROLLER: u64 = 7;
const LAZY_WEB_EVENT: u64 = 8;
const LAZY_WEB_CUSTOM_EVENT: u64 = 9;
const LAZY_WEB_MUTATION_OBSERVER: u64 = 10;
const LAZY_WEB_PERFORMANCE: u64 = 11;

fn lazy_web_name(tag: u64) -> &'static str {
    match tag {
        LAZY_WEB_URL => "URL",
        LAZY_WEB_USP => "URLSearchParams",
        LAZY_WEB_HEADERS => "Headers",
        LAZY_WEB_REQUEST => "Request",
        LAZY_WEB_RESPONSE => "Response",
        LAZY_WEB_ABORT_SIGNAL => "AbortSignal",
        LAZY_WEB_ABORT_CONTROLLER => "AbortController",
        LAZY_WEB_EVENT => "Event",
        LAZY_WEB_CUSTOM_EVENT => "CustomEvent",
        LAZY_WEB_MUTATION_OBSERVER => "MutationObserver",
        LAZY_WEB_PERFORMANCE => "performance",
        _ => "",
    }
}

fn lazy_web_global_set(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = eng.interner.intern(lazy_web_name(tag));
    eng.define_own_data(eng.global, key, val, PropFlags::DATA_DEFAULT);
    Ok(JsValue::UNDEFINED)
}

fn lazy_web_global_get(
    eng: &mut JsEngine,
    _: JsValue,
    _: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let val = match tag {
        LAZY_WEB_URL => {
            let p = ensure_url_proto(eng)?;
            let c = build_ctor_obj(eng, "URL", 1, p, url_ctor_fn)?;
            eng.define_method(c, "canParse", 1, url_static_can_parse)?;
            JsValue::from_obj_id(c)
        }
        LAZY_WEB_USP => {
            let p = ensure_usp_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(eng, "URLSearchParams", 0, p, usp_ctor_fn)?)
        }
        LAZY_WEB_HEADERS => {
            let p = ensure_headers_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(eng, "Headers", 0, p, headers_ctor_fn)?)
        }
        LAZY_WEB_REQUEST => {
            let p = ensure_request_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(eng, "Request", 1, p, request_ctor_fn)?)
        }
        LAZY_WEB_RESPONSE => {
            let p = ensure_response_proto(eng)?;
            let c = build_ctor_obj(eng, "Response", 0, p, response_ctor_fn)?;
            eng.define_method(c, "json", 1, response_static_json)?;
            JsValue::from_obj_id(c)
        }
        LAZY_WEB_ABORT_SIGNAL => {
            let p = ensure_abort_signal_proto(eng)?;
            let c = build_ctor_obj(eng, "AbortSignal", 0, p, |_, _, _, _| {
                Err(JsError::TypeError("Illegal constructor".into()))
            })?;
            eng.define_method(c, "abort", 0, abort_signal_static_abort)?;
            JsValue::from_obj_id(c)
        }
        LAZY_WEB_ABORT_CONTROLLER => {
            let p = ensure_abort_controller_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(
                eng,
                "AbortController",
                0,
                p,
                abort_controller_ctor_fn,
            )?)
        }
        LAZY_WEB_EVENT => {
            let p = ensure_event_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(eng, "Event", 1, p, event_ctor_fn)?)
        }
        LAZY_WEB_CUSTOM_EVENT => {
            let p = ensure_custom_event_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(
                eng,
                "CustomEvent",
                1,
                p,
                custom_event_ctor_fn,
            )?)
        }
        LAZY_WEB_MUTATION_OBSERVER => {
            let p = ensure_mutation_observer_proto(eng)?;
            JsValue::from_obj_id(build_ctor_obj(
                eng,
                "MutationObserver",
                1,
                p,
                mutation_observer_ctor_fn,
            )?)
        }
        LAZY_WEB_PERFORMANCE => {
            let perf = eng.alloc_dict_object()?;
            eng.define_method(perf, "now", 0, |e, _, _, _| {
                let ms = with_host(e, |h| Ok(h.web.virtual_now_ms))?;
                Ok(JsValue::from_f64(ms))
            })?;
            let to_k = eng.interner.intern("timeOrigin");
            eng.define_own_data(perf, to_k, JsValue::from_f64(0.0), PropFlags::DATA_DEFAULT);
            JsValue::from_obj_id(perf)
        }
        _ => JsValue::UNDEFINED,
    };
    let key = eng.interner.intern(lazy_web_name(tag));
    eng.define_own_data(eng.global, key, val, PropFlags::DATA_DEFAULT);
    Ok(val)
}

pub(crate) fn install_web_apis(engine: &mut JsEngine) -> Result<(), JsError> {
    // 1. Lightweight direct global functions (`setTimeout`, `rAF`, `fetch`, `atob`/`btoa`, `structuredClone`)
    let clear_timer = engine.register_static_fn("clearTimeout", 1, 0, native_clear_timer)?;
    engine.set_global("clearTimeout", JsValue::from_obj_id(clear_timer));
    engine.set_global("clearInterval", JsValue::from_obj_id(clear_timer));
    engine.set_global("cancelAnimationFrame", JsValue::from_obj_id(clear_timer));
    for &(name, arity, tag, func) in &[
        ("setTimeout", 2u16, 0u64, native_set_timeout as kestrel_js::StaticNativeFn),
        ("setInterval", 2, 1, native_set_timeout),
        ("requestAnimationFrame", 1, 0, native_raf),
        ("atob", 1, 0, native_atob),
        ("btoa", 1, 0, native_btoa),
        ("structuredClone", 1, 0, native_structured_clone),
        ("fetch", 1, 0, native_fetch),
    ] {
        let f = engine.register_static_fn(name, arity, tag, func)?;
        engine.set_global(name, JsValue::from_obj_id(f));
    }

    // 2. Heavy Web Platform constructors & `performance` as lazy self-replacing globals
    //    (0 prototype or method allocations until first access or instantiation!)
    let g = engine.global;
    for tag in [
        LAZY_WEB_URL,
        LAZY_WEB_USP,
        LAZY_WEB_HEADERS,
        LAZY_WEB_REQUEST,
        LAZY_WEB_RESPONSE,
        LAZY_WEB_ABORT_SIGNAL,
        LAZY_WEB_ABORT_CONTROLLER,
        LAZY_WEB_EVENT,
        LAZY_WEB_CUSTOM_EVENT,
        LAZY_WEB_MUTATION_OBSERVER,
        LAZY_WEB_PERFORMANCE,
    ] {
        engine.define_accessor(
            g,
            lazy_web_name(tag),
            tag,
            Some(lazy_web_global_get),
            Some(lazy_web_global_set),
        )?;
    }

    Ok(())
}

// ============================================================================
// Shared Host Tag Extractor & JS Iterator Helper
// ============================================================================

fn extract_host_tag(
    engine: &JsEngine,
    val: JsValue,
    expected_kind: u32,
    type_name: &str,
) -> Result<u64, JsError> {
    let oid = val
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError(format!("Expected {type_name}")))?;
    let obj = engine
        .heap
        .get_obj(oid)
        .ok_or_else(|| JsError::TypeError(format!("Invalid {type_name} handle")))?;
    match obj.kind {
        ObjectKind::HostObject {
            host_tag,
            host_kind,
        } if host_kind == expected_kind => Ok(host_tag),
        _ => Err(JsError::TypeError(format!("Expected {type_name} instance"))),
    }
}

fn make_js_iterator(engine: &mut JsEngine, items: Vec<JsValue>) -> Result<JsValue, JsError> {
    let arr = engine.alloc_array(items)?;
    let iter = engine.alloc_ordinary_object()?;
    let items_k = engine.interner.intern("__iter_items");
    let idx_k = engine.interner.intern("__iter_idx");
    engine.define_own_data(iter, items_k, arr, PropFlags::DATA_NON_ENUM);
    engine.define_own_data(iter, idx_k, JsValue::from_i32(0), PropFlags::DATA_NON_ENUM);
    engine.define_method(iter, "next", 0, |eng, this, _, _| {
        let (val, done) = eng.advance_iterator(this)?;
        let res = eng.alloc_ordinary_object()?;
        let vk = eng.interner.well_known.value;
        let dk = eng.interner.well_known.done;
        eng.define_own_data(res, vk, val, PropFlags::DATA_DEFAULT);
        eng.define_own_data(res, dk, JsValue::from_bool(done), PropFlags::DATA_DEFAULT);
        Ok(JsValue::from_obj_id(res))
    })?;
    let self_iter = engine.register_static_fn("[Symbol.iterator]", 0, 0, |_, this, _, _| Ok(this))?;
    let sym_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        iter,
        sym_k,
        JsValue::from_obj_id(self_iter),
        PropFlags::DATA_NON_ENUM,
    );
    Ok(JsValue::from_obj_id(iter))
}

// ============================================================================
// WHATWG `URL` & `URLSearchParams`
// ============================================================================

fn parse_url_with_base(input: &str, base: Option<&str>) -> Result<Url, JsError> {
    if let Some(b) = base {
        let base_url =
            Url::parse(b).map_err(|_| JsError::TypeError(format!("Invalid base URL: {b}")))?;
        base_url
            .join(input)
            .map_err(|_| JsError::TypeError(format!("Invalid URL: {input}")))
    } else {
        Url::parse(input).map_err(|_| JsError::TypeError(format!("Invalid URL: {input}")))
    }
}

fn build_url_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "href", 0, Some(url_get_href), Some(url_set_href))?;
    engine.define_accessor(
        proto,
        "protocol",
        0,
        Some(url_get_protocol),
        Some(url_set_protocol),
    )?;
    engine.define_accessor(
        proto,
        "username",
        0,
        Some(url_get_username),
        Some(url_set_username),
    )?;
    engine.define_accessor(
        proto,
        "password",
        0,
        Some(url_get_password),
        Some(url_set_password),
    )?;
    engine.define_accessor(proto, "host", 0, Some(url_get_host), Some(url_set_host))?;
    engine.define_accessor(
        proto,
        "hostname",
        0,
        Some(url_get_hostname),
        Some(url_set_hostname),
    )?;
    engine.define_accessor(proto, "port", 0, Some(url_get_port), Some(url_set_port))?;
    engine.define_accessor(
        proto,
        "pathname",
        0,
        Some(url_get_pathname),
        Some(url_set_pathname),
    )?;
    engine.define_accessor(
        proto,
        "search",
        0,
        Some(url_get_search),
        Some(url_set_search),
    )?;
    engine.define_accessor(proto, "hash", 0, Some(url_get_hash), Some(url_set_hash))?;
    engine.define_accessor(proto, "origin", 0, Some(url_get_origin), None)?;
    engine.define_accessor(proto, "searchParams", 0, Some(url_get_search_params), None)?;
    engine.define_method(proto, "toString", 0, url_get_href)?;
    engine.define_method(proto, "toJSON", 0, url_get_href)?;
    Ok(proto)
}

fn url_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let input = arg_str(eng, args, 0);
    let base = args
        .get(1)
        .filter(|v| !v.is_undefined())
        .map(|&v| eng.value_to_string(v));
    let parsed = parse_url_with_base(&input, base.as_deref())?;
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.url_store.insert(tag, parsed);
        Ok(tag)
    })?;
    let proto = ensure_url_proto(eng)?;
    let oid = eng.alloc_host_object(tag, HOST_KIND_URL, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn url_static_can_parse(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    if args.is_empty() {
        return Ok(JsValue::FALSE);
    }
    let input = arg_str(eng, args, 0);
    let base = args
        .get(1)
        .filter(|v| !v.is_undefined())
        .map(|&v| eng.value_to_string(v));
    Ok(JsValue::from_bool(
        parse_url_with_base(&input, base.as_deref()).is_ok(),
    ))
}

fn with_url<R>(eng: &JsEngine, this: JsValue, f: impl FnOnce(&Url) -> R) -> Result<R, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_URL, "URL")?;
    with_host(eng, |h| {
        let u = h
            .web
            .url_store
            .get(&tag)
            .ok_or_else(|| JsError::TypeError("Invalid URL".into()))?;
        Ok(f(u))
    })
}

fn with_url_mut<R>(
    eng: &mut JsEngine,
    this: JsValue,
    f: impl FnOnce(&mut Url) -> R,
) -> Result<R, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_URL, "URL")?;
    with_host_mut(eng, |h| {
        let u = h
            .web
            .url_store
            .get_mut(&tag)
            .ok_or_else(|| JsError::TypeError("Invalid URL".into()))?;
        Ok(f(u))
    })
}

fn url_get_href(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.as_str().to_owned())?;
    eng.alloc_string_val(s)
}

fn url_set_href(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let raw = arg_str(eng, args, 0);
    let parsed = Url::parse(&raw).map_err(|_| JsError::TypeError(format!("Invalid URL: {raw}")))?;
    with_url_mut(eng, this, |u| *u = parsed)?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_protocol(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| format!("{}:", u.scheme()))?;
    eng.alloc_string_val(s)
}

fn url_set_protocol(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let raw = arg_str(eng, args, 0);
    let scheme = raw.trim_end_matches(':');
    with_url_mut(eng, this, |u| {
        let _ = u.set_scheme(scheme);
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_username(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.username().to_owned())?;
    eng.alloc_string_val(s)
}

fn url_set_username(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| {
        let _ = u.set_username(&v);
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_password(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.password().unwrap_or("").to_owned())?;
    eng.alloc_string_val(s)
}

fn url_set_password(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| {
        let _ = u.set_password(if v.is_empty() { None } else { Some(&v) });
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_host(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        _ => String::new(),
    })?;
    eng.alloc_string_val(s)
}

fn url_set_host(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| {
        if let Some((host, port_str)) = v.rsplit_once(':') {
            let _ = u.set_host(Some(host));
            if let Ok(port) = port_str.parse::<u16>() {
                let _ = u.set_port(Some(port));
            }
        } else {
            let _ = u.set_host(Some(&v));
        }
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_hostname(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.host_str().unwrap_or("").to_owned())?;
    eng.alloc_string_val(s)
}

fn url_set_hostname(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| {
        let _ = u.set_host(Some(&v));
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_port(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| {
        u.port().map(|p| p.to_string()).unwrap_or_default()
    })?;
    eng.alloc_string_val(s)
}

fn url_set_port(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| {
        if v.is_empty() {
            let _ = u.set_port(None);
        } else if let Ok(p) = v.parse::<u16>() {
            let _ = u.set_port(Some(p));
        }
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_pathname(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.path().to_owned())?;
    eng.alloc_string_val(s)
}

fn url_set_pathname(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    with_url_mut(eng, this, |u| u.set_path(&v))?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_search(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| {
        u.query()
            .filter(|q| !q.is_empty())
            .map(|q| format!("?{q}"))
            .unwrap_or_default()
    })?;
    eng.alloc_string_val(s)
}

fn url_set_search(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    let trimmed = v.strip_prefix('?').unwrap_or(&v);
    with_url_mut(eng, this, |u| {
        u.set_query(if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        });
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_hash(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| {
        u.fragment()
            .filter(|f| !f.is_empty())
            .map(|f| format!("#{f}"))
            .unwrap_or_default()
    })?;
    eng.alloc_string_val(s)
}

fn url_set_hash(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = arg_str(eng, args, 0);
    let trimmed = v.strip_prefix('#').unwrap_or(&v);
    with_url_mut(eng, this, |u| {
        u.set_fragment(if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        });
    })?;
    Ok(JsValue::UNDEFINED)
}

fn url_get_origin(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = with_url(eng, this, |u| u.origin().ascii_serialization())?;
    eng.alloc_string_val(s)
}

fn url_get_search_params(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let url_tag = extract_host_tag(eng, this, HOST_KIND_URL, "URL")?;
    let usp_tag = with_host_mut(eng, |h| {
        let entries: Vec<(String, String)> = h
            .web
            .url_store
            .get(&url_tag)
            .map(|u| {
                u.query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let tag = h.web.alloc_tag();
        h.web.usp_store.insert(
            tag,
            UrlSearchParamsData {
                entries,
                parent_url_tag: Some(url_tag),
            },
        );
        Ok(tag)
    })?;
    let usp_proto = ensure_usp_proto(eng)?;
    let oid = eng.alloc_host_object(usp_tag, HOST_KIND_USP, Some(usp_proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn sync_usp_to_parent_url(h: &mut crate::kestrel_js_bridge::KestrelDomHost, usp_tag: u64) {
    let Some(data) = h.web.usp_store.get(&usp_tag) else {
        return;
    };
    let Some(parent_tag) = data.parent_url_tag else {
        return;
    };
    let serialized = serialize_query_pairs(&data.entries);
    if let Some(url) = h.web.url_store.get_mut(&parent_tag) {
        url.set_query(if serialized.is_empty() {
            None
        } else {
            Some(&serialized)
        });
    }
}

fn serialize_query_pairs(entries: &[(String, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in entries {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn build_usp_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "size", 0, Some(usp_get_size), None)?;
    engine.define_method(proto, "get", 1, usp_get)?;
    engine.define_method(proto, "getAll", 1, usp_get_all)?;
    engine.define_method(proto, "set", 2, usp_set)?;
    engine.define_method(proto, "append", 2, usp_append)?;
    engine.define_method(proto, "delete", 1, usp_delete)?;
    engine.define_method(proto, "has", 1, usp_has)?;
    engine.define_method(proto, "sort", 0, usp_sort)?;
    engine.define_method(proto, "toString", 0, usp_to_string)?;
    engine.define_method(proto, "keys", 0, usp_keys)?;
    engine.define_method(proto, "values", 0, usp_values)?;
    let entries_fn = engine.define_method(proto, "entries", 0, usp_entries)?;
    engine.define_method(proto, "forEach", 1, usp_for_each)?;
    let sym_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        proto,
        sym_k,
        JsValue::from_obj_id(entries_fn),
        PropFlags::DATA_NON_ENUM,
    );
    Ok(proto)
}

fn usp_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let mut entries: Vec<(String, String)> = Vec::new();
    if let Some(&init) = args.first() {
        if !init.is_undefined() && !init.is_null() {
            if let Ok(other_tag) = extract_host_tag(eng, init, HOST_KIND_USP, "URLSearchParams") {
                entries = with_host(eng, |h| {
                    Ok(h.web
                        .usp_store
                        .get(&other_tag)
                        .map(|d| d.entries.clone())
                        .unwrap_or_default())
                })?;
            } else if init.is_string() {
                let s = eng.value_to_string(init);
                let q = s.strip_prefix('?').unwrap_or(&s);
                entries = url::form_urlencoded::parse(q.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
            } else if let Some(oid) = init.as_obj_id() {
                if matches!(eng.heap.get_obj(oid).map(|o| &o.kind), Some(ObjectKind::Array(_))) {
                    let elems = match eng.heap.get_obj(oid).map(|o| &o.kind) {
                        Some(ObjectKind::Array(v)) => v.clone(),
                        _ => Vec::new(),
                    };
                    for item in elems {
                        let k0 = eng.get_index(item, 0)?;
                        let k1 = eng.get_index(item, 1)?;
                        entries.push((eng.value_to_string(k0), eng.value_to_string(k1)));
                    }
                } else {
                    let keys: Vec<kestrel_js::KeyId> = eng
                        .heap
                        .get_obj(oid)
                        .map(|o| o.own_keys(&eng.heap.shapes, true))
                        .unwrap_or_default();
                    for k in keys {
                        let k_str = eng.interner.resolve(k).to_owned();
                        let val = eng.get_property(init, k)?;
                        entries.push((k_str, eng.value_to_string(val)));
                    }
                }
            }
        }
    }

    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.usp_store.insert(
            tag,
            UrlSearchParamsData {
                entries,
                parent_url_tag: None,
            },
        );
        Ok(tag)
    })?;
    let proto = ensure_usp_proto(eng)?;
    let oid = eng.alloc_host_object(tag, HOST_KIND_USP, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn usp_get_size(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let n = with_host(eng, |h| {
        Ok(h.web.usp_store.get(&tag).map_or(0, |d| d.entries.len()))
    })?;
    Ok(JsValue::from_usize(n))
}

fn usp_get(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let found = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .and_then(|d| d.entries.iter().find(|(k, _)| k == &key))
            .map(|(_, v)| v.clone()))
    })?;
    match found {
        Some(v) => eng.alloc_string_val(v),
        None => Ok(JsValue::NULL),
    }
}

fn usp_get_all(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let vals: Vec<String> = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| {
                d.entries
                    .iter()
                    .filter(|(k, _)| k == &key)
                    .map(|(_, v)| v.clone())
                    .collect()
            })
            .unwrap_or_default())
    })?;
    let mut out = Vec::with_capacity(vals.len());
    for v in vals {
        out.push(eng.alloc_string_val(v)?);
    }
    eng.alloc_array(out)
}

fn usp_set(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let val = arg_str(eng, args, 1);
    with_host_mut(eng, |h| {
        if let Some(d) = h.web.usp_store.get_mut(&tag) {
            let mut replaced = false;
            d.entries.retain_mut(|(k, v)| {
                if k == &key {
                    if !replaced {
                        *v = val.clone();
                        replaced = true;
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            });
            if !replaced {
                d.entries.push((key, val));
            }
        }
        sync_usp_to_parent_url(h, tag);
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn usp_append(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let val = arg_str(eng, args, 1);
    with_host_mut(eng, |h| {
        if let Some(d) = h.web.usp_store.get_mut(&tag) {
            d.entries.push((key, val));
        }
        sync_usp_to_parent_url(h, tag);
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn usp_delete(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let val_filter = args
        .get(1)
        .filter(|v| !v.is_undefined())
        .map(|&v| eng.value_to_string(v));
    with_host_mut(eng, |h| {
        if let Some(d) = h.web.usp_store.get_mut(&tag) {
            d.entries.retain(|(k, v)| {
                if k != &key {
                    true
                } else if let Some(ref vf) = val_filter {
                    v != vf
                } else {
                    false
                }
            });
        }
        sync_usp_to_parent_url(h, tag);
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn usp_has(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let key = arg_str(eng, args, 0);
    let val_filter = args
        .get(1)
        .filter(|v| !v.is_undefined())
        .map(|&v| eng.value_to_string(v));
    let found = with_host(eng, |h| {
        Ok(h.web.usp_store.get(&tag).is_some_and(|d| {
            d.entries
                .iter()
                .any(|(k, v)| k == &key && val_filter.as_ref().is_none_or(|vf| v == vf))
        }))
    })?;
    Ok(JsValue::from_bool(found))
}

fn usp_sort(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    with_host_mut(eng, |h| {
        if let Some(d) = h.web.usp_store.get_mut(&tag) {
            d.entries.sort_by(|a, b| a.0.cmp(&b.0));
        }
        sync_usp_to_parent_url(h, tag);
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn usp_to_string(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let s = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| serialize_query_pairs(&d.entries))
            .unwrap_or_default())
    })?;
    eng.alloc_string_val(s)
}

fn usp_keys(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let entries = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| d.entries.clone())
            .unwrap_or_default())
    })?;
    let mut items = Vec::with_capacity(entries.len());
    for (k, _) in entries {
        items.push(eng.alloc_string_val(k)?);
    }
    make_js_iterator(eng, items)
}

fn usp_values(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let entries = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| d.entries.clone())
            .unwrap_or_default())
    })?;
    let mut items = Vec::with_capacity(entries.len());
    for (_, v) in entries {
        items.push(eng.alloc_string_val(v)?);
    }
    make_js_iterator(eng, items)
}

fn usp_entries(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let entries = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| d.entries.clone())
            .unwrap_or_default())
    })?;
    let mut items = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let kv = eng.alloc_string_val(k)?;
        let vv = eng.alloc_string_val(v)?;
        items.push(eng.alloc_array(vec![kv, vv])?);
    }
    make_js_iterator(eng, items)
}

fn usp_for_each(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_USP, "URLSearchParams")?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let entries = with_host(eng, |h| {
        Ok(h.web
            .usp_store
            .get(&tag)
            .map(|d| d.entries.clone())
            .unwrap_or_default())
    })?;
    for (k, v) in entries {
        let kv = eng.alloc_string_val(k)?;
        let vv = eng.alloc_string_val(v)?;
        eng.call_value(cb, this_arg, &[vv, kv, this])?;
    }
    Ok(JsValue::UNDEFINED)
}

// ============================================================================
// Timers, rAF, Event Loop, Base64 (`atob`/`btoa`), `structuredClone`
// ============================================================================

fn native_set_timeout(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let is_interval = tag == 1;
    let cb_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let cb_obj = match cb_val.as_obj_id() {
        Some(oid) if eng.is_callable(cb_val) => oid,
        _ => {
            // HTML legacy string callback support: `setTimeout("code", 10)`
            let code = eng.value_to_string(cb_val);
            let wrapped = format!("(function(){{ {code} }})");
            let fn_val = eng.eval(&wrapped)?;
            fn_val
                .as_obj_id()
                .ok_or_else(|| JsError::TypeError("Timer callback is not callable".into()))?
        }
    };
    let delay_raw = args.get(1).map(|&v| eng.to_number(v)).unwrap_or(0.0);
    let delay = if delay_raw.is_finite() && delay_raw > 0.0 {
        delay_raw
    } else {
        0.0
    };
    let extra_args: Vec<JsValue> = if args.len() > 2 {
        args[2..].to_vec()
    } else {
        Vec::new()
    };
    eng.add_gc_root(cb_obj);
    for a in &extra_args {
        if let Some(oid) = a.as_obj_id() {
            eng.add_gc_root(oid);
        }
    }
    let id = with_host_mut(eng, |h| {
        let id = h.web.next_timer_id;
        h.web.next_timer_id = h.web.next_timer_id.wrapping_add(1).max(1);
        let due_ms = h.web.virtual_now_ms + delay;
        h.web.timers.push(ScheduledTimer {
            id,
            callback: cb_obj,
            args: extra_args,
            due_ms,
            interval_ms: if is_interval {
                Some(delay.max(1.0))
            } else {
                None
            },
            is_raf: false,
            cancelled: false,
        });
        Ok(id)
    })?;
    Ok(JsValue::from_i32(id as i32))
}

fn native_raf(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let cb_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let cb_obj = cb_val
        .as_obj_id()
        .filter(|_| eng.is_callable(cb_val))
        .ok_or_else(|| JsError::TypeError("requestAnimationFrame requires a callback".into()))?;
    eng.add_gc_root(cb_obj);
    let id = with_host_mut(eng, |h| {
        let id = h.web.next_timer_id;
        h.web.next_timer_id = h.web.next_timer_id.wrapping_add(1).max(1);
        let due_ms = h.web.virtual_now_ms + 16.0;
        h.web.timers.push(ScheduledTimer {
            id,
            callback: cb_obj,
            args: Vec::new(),
            due_ms,
            interval_ms: None,
            is_raf: true,
            cancelled: false,
        });
        Ok(id)
    })?;
    Ok(JsValue::from_i32(id as i32))
}

fn native_clear_timer(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let id = args.first().map(|&v| eng.to_number(v) as u32).unwrap_or(0);
    if id != 0 {
        with_host_mut(eng, |h| {
            for t in &mut h.web.timers {
                if t.id == id {
                    t.cancelled = true;
                }
            }
            Ok(())
        })?;
    }
    Ok(JsValue::UNDEFINED)
}

/// Drain microtasks, MutationObservers, and prioritized due timers/rAF up to `max_virtual_ms`
/// and `max_ticks` (HTML Living Standard: drain microtask checkpoint after EVERY macrotask).
/// Properly supports `clearInterval(id)` called from inside the interval callback itself.
pub(crate) fn drain_event_loop(
    engine: &mut JsEngine,
    max_virtual_ms: f64,
    max_ticks: usize,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Err(err) = engine.drain_microtasks() {
        errors.push(engine.format_error(&err));
    }
    errors.extend(flush_mutation_observers(engine));

    for _ in 0..max_ticks {
        let next_timer = with_host_mut(engine, |h| {
            let mut best: Option<(usize, f64, u32)> = None;
            for (i, t) in h.web.timers.iter().enumerate() {
                if t.cancelled || t.due_ms > max_virtual_ms {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((_, best_due, best_id)) => {
                        t.due_ms < best_due || (t.due_ms == best_due && t.id < best_id)
                    }
                };
                if better {
                    best = Some((i, t.due_ms, t.id));
                }
            }
            let Some((idx, _, _)) = best else {
                return Ok(None);
            };
            let t = h.web.timers[idx].clone();
            if t.due_ms > h.web.virtual_now_ms {
                h.web.virtual_now_ms = t.due_ms;
            }
            if let Some(interval) = t.interval_ms {
                // Advance due_ms in place so `clearInterval(t.id)` inside the callback marks it cancelled!
                h.web.timers[idx].due_ms = h.web.virtual_now_ms + interval.max(1.0);
            } else {
                h.web.timers[idx].cancelled = true;
            }
            Ok(Some(t))
        })
        .ok()
        .flatten();

        let Some(timer) = next_timer else {
            break;
        };

        let this_val = JsValue::from_obj_id(engine.global);
        let call_args = if timer.is_raf {
            vec![JsValue::from_f64(timer.due_ms)]
        } else {
            timer.args.clone()
        };

        if let Err(err) = engine.call_value(JsValue::from_obj_id(timer.callback), this_val, &call_args)
        {
            errors.push(engine.format_error(&err));
        }

        if let Err(err) = engine.drain_microtasks() {
            errors.push(engine.format_error(&err));
        }
        errors.extend(flush_mutation_observers(engine));
    }

    let _ = with_host_mut(engine, |h| {
        h.web.timers.retain(|t| !t.cancelled);
        Ok(())
    });

    errors
}

fn native_btoa(eng: &mut JsEngine, _: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = arg_str(eng, args, 0);
    let mut bytes = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if code > 0xFF {
            return Err(JsError::RuntimeError(
                "InvalidCharacterError: String contains characters outside Latin-1 range".into(),
            ));
        }
        bytes.push(code as u8);
    }
    eng.alloc_string_val(base64_encode(&bytes))
}

fn native_atob(eng: &mut JsEngine, _: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let s = arg_str(eng, args, 0);
    let decoded = base64_decode(&s).map_err(|m| JsError::RuntimeError(format!("InvalidCharacterError: {m}")))?;
    let out: String = decoded.into_iter().map(|b| b as char).collect();
    eng.alloc_string_val(out)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0C))
        .collect();
    if clean.len() % 4 == 1 {
        return Err("Invalid base64 length");
    }
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut seen_pad = false;
    for &b in &clean {
        if b == b'=' {
            seen_pad = true;
            continue;
        }
        if seen_pad {
            return Err("Invalid padding in base64");
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("Invalid character in base64"),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn native_structured_clone(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let mut seen: HashMap<ObjId, ObjId> = HashMap::new();
    clone_js_value(eng, val, &mut seen)
}

fn clone_js_value(
    eng: &mut JsEngine,
    val: JsValue,
    seen: &mut HashMap<ObjId, ObjId>,
) -> Result<JsValue, JsError> {
    let Some(oid) = val.as_obj_id() else {
        return Ok(val);
    };
    if let Some(&cloned_id) = seen.get(&oid) {
        return Ok(JsValue::from_obj_id(cloned_id));
    }
    let Some(kind) = eng.heap.get_obj(oid).map(|o| o.kind.clone()) else {
        return Ok(JsValue::UNDEFINED);
    };
    match kind {
        ObjectKind::Array(elems) => {
            let new_arr = eng.alloc_array(Vec::with_capacity(elems.len()))?;
            let new_id = new_arr.as_obj_id().unwrap();
            seen.insert(oid, new_id);
            let mut cloned_elems = Vec::with_capacity(elems.len());
            for el in elems {
                cloned_elems.push(clone_js_value(eng, el, seen)?);
            }
            if let Some(obj) = eng.heap.get_obj_mut(new_id) {
                obj.kind = ObjectKind::Array(cloned_elems);
            }
            Ok(new_arr)
        }
        ObjectKind::ArrayBuffer { data } => {
            let new_id = eng.alloc_array_buffer(data)?;
            seen.insert(oid, new_id);
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::TypedArray {
            kind: ta_kind,
            buffer,
            byte_offset,
            length,
        } => {
            let new_buf = clone_js_value(eng, JsValue::from_obj_id(buffer), seen)?
                .as_obj_id()
                .unwrap();
            let new_id = eng.alloc_typed_array(ta_kind, new_buf, byte_offset, length)?;
            seen.insert(oid, new_id);
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::DataView {
            buffer,
            byte_offset,
            byte_length,
        } => {
            let new_buf = clone_js_value(eng, JsValue::from_obj_id(buffer), seen)?
                .as_obj_id()
                .unwrap();
            let new_id = eng.alloc_object(kestrel_js::JsObject::new(
                Some(eng.data_view_proto),
                ObjectKind::DataView {
                    buffer: new_buf,
                    byte_offset,
                    byte_length,
                },
            ))?;
            seen.insert(oid, new_id);
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::Date { timestamp_ms } => {
            let new_id = eng.alloc_object(kestrel_js::JsObject::new(
                Some(eng.date_proto),
                ObjectKind::Date { timestamp_ms },
            ))?;
            seen.insert(oid, new_id);
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::Map { entries } => {
            let new_id = eng.alloc_object(kestrel_js::JsObject::new(
                Some(eng.map_proto),
                ObjectKind::Map {
                    entries: Vec::with_capacity(entries.len()),
                },
            ))?;
            seen.insert(oid, new_id);
            let mut cloned = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                cloned.push((clone_js_value(eng, k, seen)?, clone_js_value(eng, v, seen)?));
            }
            if let Some(obj) = eng.heap.get_obj_mut(new_id) {
                obj.kind = ObjectKind::Map { entries: cloned };
            }
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::Set { entries } => {
            let new_id = eng.alloc_object(kestrel_js::JsObject::new(
                Some(eng.set_proto),
                ObjectKind::Set {
                    entries: Vec::with_capacity(entries.len()),
                },
            ))?;
            seen.insert(oid, new_id);
            let mut cloned = Vec::with_capacity(entries.len());
            for v in entries {
                cloned.push(clone_js_value(eng, v, seen)?);
            }
            if let Some(obj) = eng.heap.get_obj_mut(new_id) {
                obj.kind = ObjectKind::Set { entries: cloned };
            }
            Ok(JsValue::from_obj_id(new_id))
        }
        ObjectKind::Closure { .. } | ObjectKind::NativeFunction { .. } | ObjectKind::BoundFunction { .. } => {
            Err(JsError::RuntimeError(
                "DataCloneError: Function could not be cloned".into(),
            ))
        }
        _ => {
            let new_id = eng.alloc_ordinary_object()?;
            seen.insert(oid, new_id);
            let keys: Vec<kestrel_js::KeyId> = eng
                .heap
                .get_obj(oid)
                .map(|o| o.own_keys(&eng.heap.shapes, true))
                .unwrap_or_default();
            for k in keys {
                let v = eng.get_property(val, k)?;
                let cv = clone_js_value(eng, v, seen)?;
                eng.define_own_data(new_id, k, cv, PropFlags::DATA_DEFAULT);
            }
            Ok(JsValue::from_obj_id(new_id))
        }
    }
}

// ============================================================================
// `Headers`, `AbortSignal`, `AbortController`, `Request`, `Response`, `fetch`
// ============================================================================

fn build_headers_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_method(proto, "get", 1, headers_get)?;
    engine.define_method(proto, "set", 2, headers_set)?;
    engine.define_method(proto, "append", 2, headers_append)?;
    engine.define_method(proto, "has", 1, headers_has)?;
    engine.define_method(proto, "delete", 1, headers_delete)?;
    engine.define_method(proto, "keys", 0, headers_keys)?;
    engine.define_method(proto, "values", 0, headers_values)?;
    let entries_fn = engine.define_method(proto, "entries", 0, headers_entries)?;
    engine.define_method(proto, "forEach", 1, headers_for_each)?;
    let sym_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        proto,
        sym_k,
        JsValue::from_obj_id(entries_fn),
        PropFlags::DATA_NON_ENUM,
    );
    Ok(proto)
}

fn parse_headers_init(eng: &mut JsEngine, init: JsValue) -> Result<Vec<(String, String)>, JsError> {
    let mut out = Vec::new();
    if init.is_undefined() || init.is_null() {
        return Ok(out);
    }
    if let Ok(other_tag) = extract_host_tag(eng, init, HOST_KIND_HEADERS, "Headers") {
        return with_host(eng, |h| {
            Ok(h.web.headers_store.get(&other_tag).cloned().unwrap_or_default())
        });
    }
    if let Some(oid) = init.as_obj_id() {
        if let Some(ObjectKind::Array(elems)) = eng.heap.get_obj(oid).map(|o| o.kind.clone()) {
            for item in elems {
                let k = eng.get_index(item, 0)?;
                let v = eng.get_index(item, 1)?;
                headers_push_entry(&mut out, eng.value_to_string(k), eng.value_to_string(v));
            }
        } else {
            let keys: Vec<kestrel_js::KeyId> = eng
                .heap
                .get_obj(oid)
                .map(|o| o.own_keys(&eng.heap.shapes, true))
                .unwrap_or_default();
            for k in keys {
                let ks = eng.interner.resolve(k).to_owned();
                let v = eng.get_property(init, k)?;
                headers_push_entry(&mut out, ks, eng.value_to_string(v));
            }
        }
    }
    Ok(out)
}

fn headers_push_entry(list: &mut Vec<(String, String)>, name: String, value: String) {
    let lower = name.to_ascii_lowercase();
    let trimmed = value.trim().to_owned();
    if let Some((_, existing)) = list.iter_mut().find(|(k, _)| k == &lower) {
        existing.push_str(", ");
        existing.push_str(&trimmed);
    } else {
        list.push((lower, trimmed));
    }
}

fn alloc_headers_obj(
    eng: &mut JsEngine,
    entries: Vec<(String, String)>,
) -> Result<ObjId, JsError> {
    let mut normalized = Vec::new();
    for (k, v) in entries {
        headers_push_entry(&mut normalized, k, v);
    }
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.headers_store.insert(tag, normalized);
        Ok(tag)
    })?;
    let proto = ensure_headers_proto(eng)?;
    eng.alloc_host_object(tag, HOST_KIND_HEADERS, Some(proto))
}

fn headers_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let entries = parse_headers_init(eng, args.first().copied().unwrap_or(JsValue::UNDEFINED))?;
    let oid = alloc_headers_obj(eng, entries)?;
    Ok(JsValue::from_obj_id(oid))
}

fn headers_get(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let key = arg_str(eng, args, 0).to_ascii_lowercase();
    let found = with_host(eng, |h| {
        Ok(h.web
            .headers_store
            .get(&tag)
            .and_then(|v| v.iter().find(|(k, _)| k == &key))
            .map(|(_, val)| val.clone()))
    })?;
    match found {
        Some(v) => eng.alloc_string_val(v),
        None => Ok(JsValue::NULL),
    }
}

fn headers_set(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let key = arg_str(eng, args, 0).to_ascii_lowercase();
    let val = arg_str(eng, args, 1).trim().to_owned();
    with_host_mut(eng, |h| {
        if let Some(list) = h.web.headers_store.get_mut(&tag) {
            if let Some((_, existing)) = list.iter_mut().find(|(k, _)| k == &key) {
                *existing = val;
            } else {
                list.push((key, val));
            }
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn headers_append(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let key = arg_str(eng, args, 0);
    let val = arg_str(eng, args, 1);
    with_host_mut(eng, |h| {
        if let Some(list) = h.web.headers_store.get_mut(&tag) {
            headers_push_entry(list, key, val);
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn headers_has(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let key = arg_str(eng, args, 0).to_ascii_lowercase();
    let has = with_host(eng, |h| {
        Ok(h.web
            .headers_store
            .get(&tag)
            .is_some_and(|list| list.iter().any(|(k, _)| k == &key)))
    })?;
    Ok(JsValue::from_bool(has))
}

fn headers_delete(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let key = arg_str(eng, args, 0).to_ascii_lowercase();
    with_host_mut(eng, |h| {
        if let Some(list) = h.web.headers_store.get_mut(&tag) {
            list.retain(|(k, _)| k != &key);
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn headers_keys(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let list = with_host(eng, |h| Ok(h.web.headers_store.get(&tag).cloned().unwrap_or_default()))?;
    let mut items = Vec::with_capacity(list.len());
    for (k, _) in list {
        items.push(eng.alloc_string_val(k)?);
    }
    make_js_iterator(eng, items)
}

fn headers_values(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let list = with_host(eng, |h| Ok(h.web.headers_store.get(&tag).cloned().unwrap_or_default()))?;
    let mut items = Vec::with_capacity(list.len());
    for (_, v) in list {
        items.push(eng.alloc_string_val(v)?);
    }
    make_js_iterator(eng, items)
}

fn headers_entries(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let list = with_host(eng, |h| Ok(h.web.headers_store.get(&tag).cloned().unwrap_or_default()))?;
    let mut items = Vec::with_capacity(list.len());
    for (k, v) in list {
        let kv = eng.alloc_string_val(k)?;
        let vv = eng.alloc_string_val(v)?;
        items.push(eng.alloc_array(vec![kv, vv])?);
    }
    make_js_iterator(eng, items)
}

fn headers_for_each(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_HEADERS, "Headers")?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let list = with_host(eng, |h| Ok(h.web.headers_store.get(&tag).cloned().unwrap_or_default()))?;
    for (k, v) in list {
        let kv = eng.alloc_string_val(k)?;
        let vv = eng.alloc_string_val(v)?;
        eng.call_value(cb, this_arg, &[vv, kv, this])?;
    }
    Ok(JsValue::UNDEFINED)
}

// --- AbortSignal & AbortController ---

fn build_abort_signal_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "aborted", 0, Some(sig_get_aborted), None)?;
    engine.define_accessor(proto, "reason", 0, Some(sig_get_reason), None)?;
    engine.define_accessor(proto, "onabort", 0, Some(sig_get_onabort), Some(sig_set_onabort))?;
    engine.define_method(proto, "addEventListener", 2, sig_add_event_listener)?;
    engine.define_method(proto, "throwIfAborted", 0, sig_throw_if_aborted)?;
    Ok(proto)
}

fn build_abort_controller_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "signal", 0, Some(ac_get_signal), None)?;
    engine.define_method(proto, "abort", 0, ac_abort)?;
    Ok(proto)
}

fn alloc_abort_signal(eng: &mut JsEngine, aborted: bool, reason: JsValue) -> Result<ObjId, JsError> {
    if let Some(oid) = reason.as_obj_id() {
        eng.add_gc_root(oid);
    }
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.abort_signals.insert(
            tag,
            AbortSignalData {
                aborted,
                reason,
                listeners: Vec::new(),
                onabort: JsValue::NULL,
            },
        );
        Ok(tag)
    })?;
    let proto = ensure_abort_signal_proto(eng)?;
    let oid = eng.alloc_host_object(tag, HOST_KIND_ABORT_SIGNAL, Some(proto))?;
    eng.add_gc_root(oid);
    Ok(oid)
}

fn abort_signal_static_abort(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let reason = match args.first().copied().filter(|v| !v.is_undefined()) {
        Some(v) => v,
        None => JsValue::from_obj_id(eng.alloc_error("AbortError", "The operation was aborted.")?),
    };
    let sig = alloc_abort_signal(eng, true, reason)?;
    Ok(JsValue::from_obj_id(sig))
}

fn abort_controller_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let sig = alloc_abort_signal(eng, false, JsValue::UNDEFINED)?;
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.abort_controllers.insert(tag, sig);
        Ok(tag)
    })?;
    let proto = ensure_abort_controller_proto(eng)?;
    let oid = eng.alloc_host_object(tag, HOST_KIND_ABORT_CONTROLLER, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn sig_get_aborted(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    let aborted = with_host(eng, |h| Ok(h.web.abort_signals.get(&tag).is_some_and(|s| s.aborted)))?;
    Ok(JsValue::from_bool(aborted))
}

fn sig_get_reason(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    with_host(eng, |h| {
        Ok(h.web
            .abort_signals
            .get(&tag)
            .map_or(JsValue::UNDEFINED, |s| s.reason))
    })
}

fn sig_get_onabort(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    with_host(eng, |h| {
        Ok(h.web
            .abort_signals
            .get(&tag)
            .map_or(JsValue::NULL, |s| s.onabort))
    })
}

fn sig_set_onabort(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    let val = args.first().copied().unwrap_or(JsValue::NULL);
    if let Some(oid) = val.as_obj_id() {
        eng.add_gc_root(oid);
    }
    with_host_mut(eng, |h| {
        if let Some(s) = h.web.abort_signals.get_mut(&tag) {
            s.onabort = val;
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn sig_add_event_listener(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    let ev = arg_str(eng, args, 0);
    if ev.eq_ignore_ascii_case("abort") {
        if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
            eng.add_gc_root(cb);
            with_host_mut(eng, |h| {
                if let Some(s) = h.web.abort_signals.get_mut(&tag) {
                    s.listeners.push(cb);
                }
                Ok(())
            })?;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn sig_throw_if_aborted(
    eng: &mut JsEngine,
    this: JsValue,
    _: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;
    let aborted_reason = with_host(eng, |h| {
        Ok(h.web
            .abort_signals
            .get(&tag)
            .filter(|s| s.aborted)
            .map(|s| s.reason))
    })?;
    if let Some(reason) = aborted_reason {
        return Err(JsError::Thrown(reason));
    }
    Ok(JsValue::UNDEFINED)
}

fn ac_get_signal(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_CONTROLLER, "AbortController")?;
    let sig = with_host(eng, |h| {
        h.web
            .abort_controllers
            .get(&tag)
            .copied()
            .ok_or_else(|| JsError::TypeError("Invalid AbortController".into()))
    })?;
    Ok(JsValue::from_obj_id(sig))
}

fn ac_abort(eng: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_ABORT_CONTROLLER, "AbortController")?;
    let sig_oid = with_host(eng, |h| {
        h.web
            .abort_controllers
            .get(&tag)
            .copied()
            .ok_or_else(|| JsError::TypeError("Invalid AbortController".into()))
    })?;
    let sig_tag = extract_host_tag(eng, JsValue::from_obj_id(sig_oid), HOST_KIND_ABORT_SIGNAL, "AbortSignal")?;

    let reason = match args.first().copied().filter(|v| !v.is_undefined()) {
        Some(v) => v,
        None => JsValue::from_obj_id(eng.alloc_error("AbortError", "The operation was aborted.")?),
    };
    if let Some(oid) = reason.as_obj_id() {
        eng.add_gc_root(oid);
    }

    let (listeners, onabort) = with_host_mut(eng, |h| {
        if let Some(s) = h.web.abort_signals.get_mut(&sig_tag) {
            if s.aborted {
                return Ok((Vec::new(), JsValue::NULL));
            }
            s.aborted = true;
            s.reason = reason;
            return Ok((s.listeners.clone(), s.onabort));
        }
        Ok((Vec::new(), JsValue::NULL))
    })?;

    if !listeners.is_empty() || eng.is_callable(onabort) {
        let ev = create_event_instance(eng, "abort", false, false, JsValue::UNDEFINED, false)?;
        let sig_val = JsValue::from_obj_id(sig_oid);
        if eng.is_callable(onabort) {
            let _ = eng.call_value(onabort, sig_val, &[ev]);
        }
        for cb in listeners {
            let _ = eng.call_value(JsValue::from_obj_id(cb), sig_val, &[ev]);
        }
    }
    Ok(JsValue::UNDEFINED)
}

// --- Request, Response & fetch() ---

fn extract_body_bytes(eng: &JsEngine, val: JsValue) -> Result<Option<Vec<u8>>, JsError> {
    if val.is_undefined() || val.is_null() {
        return Ok(None);
    }
    if let Some(bytes) = eng.read_bytes_from_view(val) {
        return Ok(Some(bytes));
    }
    if let Ok(usp_tag) = extract_host_tag(eng, val, HOST_KIND_USP, "URLSearchParams") {
        let s = with_host(eng, |h| {
            Ok(h.web
                .usp_store
                .get(&usp_tag)
                .map(|d| serialize_query_pairs(&d.entries))
                .unwrap_or_default())
        })?;
        return Ok(Some(s.into_bytes()));
    }
    Ok(Some(eng.value_to_string(val).into_bytes()))
}

fn resolve_against_page_url(eng: &JsEngine, input: &str) -> Result<String, JsError> {
    let page_url = with_host(eng, |h| Ok(h.web.page_url.clone()))?;
    if let Ok(abs) = Url::parse(input) {
        return Ok(abs.into());
    }
    if let Ok(base) = Url::parse(&page_url) {
        if let Ok(joined) = base.join(input) {
            return Ok(joined.into());
        }
    }
    Ok(input.to_owned())
}

fn build_request_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "url", 0, Some(req_get_url), None)?;
    engine.define_accessor(proto, "method", 0, Some(req_get_method), None)?;
    engine.define_accessor(proto, "headers", 0, Some(req_get_headers), None)?;
    engine.define_accessor(proto, "signal", 0, Some(req_get_signal), None)?;
    engine.define_method(proto, "text", 0, req_text)?;
    engine.define_method(proto, "json", 0, req_json)?;
    engine.define_method(proto, "arrayBuffer", 0, req_array_buffer)?;
    engine.define_method(proto, "bytes", 0, req_bytes)?;
    Ok(proto)
}

fn request_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let input = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let init = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);

    let (mut url_str, mut method, mut headers_list, mut signal_obj, mut body) =
        if let Ok(req_tag) = extract_host_tag(eng, input, HOST_KIND_REQUEST, "Request") {
            let (u, m, h_oid, s_oid, b) = with_host(eng, |h| {
                let d = h
                    .web
                    .request_store
                    .get(&req_tag)
                    .ok_or_else(|| JsError::TypeError("Invalid Request".into()))?;
                Ok((
                    d.url.clone(),
                    d.method.clone(),
                    d.headers_obj,
                    d.signal_obj,
                    d.body.clone(),
                ))
            })?;
            let h_list = parse_headers_init(eng, JsValue::from_obj_id(h_oid))?;
            (u, m, h_list, s_oid, b)
        } else {
            let raw = eng.value_to_string(input);
            let resolved = resolve_against_page_url(eng, &raw)?;
            (resolved, "GET".to_owned(), Vec::new(), None, None)
        };

    if init.is_object() {
        let mk = eng.interner.intern("method");
        let mv = eng.get_property(init, mk)?;
        if !mv.is_undefined() {
            method = eng.value_to_string(mv).to_ascii_uppercase();
        }
        let hk = eng.interner.intern("headers");
        let hv = eng.get_property(init, hk)?;
        if !hv.is_undefined() {
            headers_list = parse_headers_init(eng, hv)?;
        }
        let bk = eng.interner.intern("body");
        let bv = eng.get_property(init, bk)?;
        if !bv.is_undefined() {
            body = extract_body_bytes(eng, bv)?;
        }
        let sk = eng.interner.intern("signal");
        let sv = eng.get_property(init, sk)?;
        if !sv.is_undefined() && !sv.is_null() {
            if let Some(oid) = sv.as_obj_id() {
                signal_obj = Some(oid);
            }
        }
    }
    // Keep URL non-empty
    if url_str.is_empty() {
        url_str = with_host(eng, |h| Ok(h.web.page_url.clone()))?;
    }

    let headers_obj = alloc_headers_obj(eng, headers_list)?;
    eng.add_gc_root(headers_obj);
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.request_store.insert(
            tag,
            RequestData {
                url: url_str,
                method,
                headers_obj,
                signal_obj,
                body,
            },
        );
        Ok(tag)
    })?;
    let proto = ensure_request_proto(eng)?;
    let oid = eng.alloc_host_object(tag, HOST_KIND_REQUEST, Some(proto))?;
    Ok(JsValue::from_obj_id(oid))
}

fn req_get_url(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let s = with_host(eng, |h| Ok(h.web.request_store.get(&tag).map(|d| d.url.clone()).unwrap_or_default()))?;
    eng.alloc_string_val(s)
}

fn req_get_method(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let s = with_host(eng, |h| Ok(h.web.request_store.get(&tag).map(|d| d.method.clone()).unwrap_or_default()))?;
    eng.alloc_string_val(s)
}

fn req_get_headers(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let oid = with_host(eng, |h| {
        h.web
            .request_store
            .get(&tag)
            .map(|d| d.headers_obj)
            .ok_or_else(|| JsError::TypeError("Invalid Request".into()))
    })?;
    Ok(JsValue::from_obj_id(oid))
}

fn req_get_signal(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let oid = with_host(eng, |h| Ok(h.web.request_store.get(&tag).and_then(|d| d.signal_obj)))?;
    Ok(oid.map_or(JsValue::NULL, JsValue::from_obj_id))
}

fn resolved_promise(eng: &mut JsEngine, val: JsValue) -> Result<JsValue, JsError> {
    let p = eng.alloc_promise()?;
    eng.settle_promise(p, false, val)?;
    Ok(JsValue::from_obj_id(p))
}

fn rejected_promise(eng: &mut JsEngine, reason: JsValue) -> Result<JsValue, JsError> {
    let p = eng.alloc_promise()?;
    eng.settle_promise(p, true, reason)?;
    Ok(JsValue::from_obj_id(p))
}

fn req_text(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let bytes = with_host(eng, |h| Ok(h.web.request_store.get(&tag).and_then(|d| d.body.clone()).unwrap_or_default()))?;
    let s = eng.alloc_string_val(String::from_utf8_lossy(&bytes).into_owned())?;
    resolved_promise(eng, s)
}

fn req_json(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let bytes = with_host(eng, |h| Ok(h.web.request_store.get(&tag).and_then(|d| d.body.clone()).unwrap_or_default()))?;
    let s = String::from_utf8_lossy(&bytes).into_owned();
    let json_obj = eng.get_global("JSON")?;
    let parse_k = eng.interner.intern("parse");
    let parse_fn = eng.get_property(json_obj, parse_k)?;
    let sv = eng.alloc_string_val(s)?;
    match eng.call_value(parse_fn, json_obj, &[sv]) {
        Ok(v) => resolved_promise(eng, v),
        Err(e) => {
            let reason = eng.error_to_js_value(e)?;
            rejected_promise(eng, reason)
        }
    }
}

fn req_array_buffer(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let bytes = with_host(eng, |h| Ok(h.web.request_store.get(&tag).and_then(|d| d.body.clone()).unwrap_or_default()))?;
    let ab = eng.alloc_array_buffer(bytes)?;
    resolved_promise(eng, JsValue::from_obj_id(ab))
}

fn req_bytes(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_REQUEST, "Request")?;
    let bytes = with_host(eng, |h| Ok(h.web.request_store.get(&tag).and_then(|d| d.body.clone()).unwrap_or_default()))?;
    let u8a = eng.alloc_uint8_array_from_bytes(bytes)?;
    resolved_promise(eng, JsValue::from_obj_id(u8a))
}

fn build_response_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_accessor(proto, "ok", 0, Some(resp_get_ok), None)?;
    engine.define_accessor(proto, "status", 0, Some(resp_get_status), None)?;
    engine.define_accessor(proto, "statusText", 0, Some(resp_get_status_text), None)?;
    engine.define_accessor(proto, "url", 0, Some(resp_get_url), None)?;
    engine.define_accessor(proto, "headers", 0, Some(resp_get_headers), None)?;
    engine.define_accessor(proto, "bodyUsed", 0, Some(resp_get_body_used), None)?;
    engine.define_accessor(proto, "type", 0, Some(|eng, _, _, _| eng.alloc_string_val("basic".to_owned())), None)?;
    engine.define_method(proto, "text", 0, resp_text)?;
    engine.define_method(proto, "json", 0, resp_json)?;
    engine.define_method(proto, "arrayBuffer", 0, resp_array_buffer)?;
    engine.define_method(proto, "bytes", 0, resp_bytes)?;
    engine.define_method(proto, "clone", 0, resp_clone)?;
    Ok(proto)
}

fn alloc_response_obj(
    eng: &mut JsEngine,
    status: u16,
    status_text: String,
    url: String,
    headers_list: Vec<(String, String)>,
    body: Vec<u8>,
) -> Result<ObjId, JsError> {
    let headers_obj = alloc_headers_obj(eng, headers_list)?;
    eng.add_gc_root(headers_obj);
    let tag = with_host_mut(eng, |h| {
        let tag = h.web.alloc_tag();
        h.web.response_store.insert(
            tag,
            ResponseData {
                status,
                status_text,
                url,
                headers_obj,
                body,
                body_used: false,
            },
        );
        Ok(tag)
    })?;
    let proto = ensure_response_proto(eng)?;
    eng.alloc_host_object(tag, HOST_KIND_RESPONSE, Some(proto))
}

fn response_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let body = extract_body_bytes(eng, args.first().copied().unwrap_or(JsValue::UNDEFINED))?
        .unwrap_or_default();
    let init = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let mut status = 200u16;
    let mut status_text = String::new();
    let mut headers_list = Vec::new();
    if init.is_object() {
        let sk = eng.interner.intern("status");
        let sv = eng.get_property(init, sk)?;
        if !sv.is_undefined() {
            let code = eng.to_number(sv) as i32;
            if !(200..=599).contains(&code) {
                return Err(JsError::RangeError(format!("Invalid HTTP status code: {code}")));
            }
            status = code as u16;
        }
        let stk = eng.interner.intern("statusText");
        let stv = eng.get_property(init, stk)?;
        if !stv.is_undefined() {
            status_text = eng.value_to_string(stv);
        }
        let hk = eng.interner.intern("headers");
        let hv = eng.get_property(init, hk)?;
        if !hv.is_undefined() {
            headers_list = parse_headers_init(eng, hv)?;
        }
    }
    let oid = alloc_response_obj(eng, status, status_text, String::new(), headers_list, body)?;
    Ok(JsValue::from_obj_id(oid))
}

fn response_static_json(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let data = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let json_obj = eng.get_global("JSON")?;
    let stringify_k = eng.interner.intern("stringify");
    let stringify_fn = eng.get_property(json_obj, stringify_k)?;
    let str_val = eng.call_value(stringify_fn, json_obj, &[data])?;
    let body = eng.value_to_string(str_val).into_bytes();

    let init = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let mut status = 200u16;
    let mut status_text = "OK".to_owned();
    let mut headers_list = vec![("content-type".to_owned(), "application/json".to_owned())];
    if init.is_object() {
        let sk = eng.interner.intern("status");
        let sv = eng.get_property(init, sk)?;
        if !sv.is_undefined() {
            status = (eng.to_number(sv) as u16).clamp(200, 599);
        }
        let stk = eng.interner.intern("statusText");
        let stv = eng.get_property(init, stk)?;
        if !stv.is_undefined() {
            status_text = eng.value_to_string(stv);
        }
        let hk = eng.interner.intern("headers");
        let hv = eng.get_property(init, hk)?;
        if !hv.is_undefined() {
            for (k, v) in parse_headers_init(eng, hv)? {
                headers_push_entry(&mut headers_list, k, v);
            }
        }
    }
    let oid = alloc_response_obj(eng, status, status_text, String::new(), headers_list, body)?;
    Ok(JsValue::from_obj_id(oid))
}

fn resp_get_ok(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let ok = with_host(eng, |h| {
        Ok(h.web
            .response_store
            .get(&tag)
            .is_some_and(|d| (200..300).contains(&d.status)))
    })?;
    Ok(JsValue::from_bool(ok))
}

fn resp_get_status(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let st = with_host(eng, |h| Ok(h.web.response_store.get(&tag).map_or(0, |d| d.status)))?;
    Ok(JsValue::from_i32(st as i32))
}

fn resp_get_status_text(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let s = with_host(eng, |h| {
        Ok(h.web
            .response_store
            .get(&tag)
            .map(|d| d.status_text.clone())
            .unwrap_or_default())
    })?;
    eng.alloc_string_val(s)
}

fn resp_get_url(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let s = with_host(eng, |h| {
        Ok(h.web
            .response_store
            .get(&tag)
            .map(|d| d.url.clone())
            .unwrap_or_default())
    })?;
    eng.alloc_string_val(s)
}

fn resp_get_headers(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let oid = with_host(eng, |h| {
        h.web
            .response_store
            .get(&tag)
            .map(|d| d.headers_obj)
            .ok_or_else(|| JsError::TypeError("Invalid Response".into()))
    })?;
    Ok(JsValue::from_obj_id(oid))
}

fn resp_get_body_used(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let used = with_host(eng, |h| Ok(h.web.response_store.get(&tag).is_some_and(|d| d.body_used)))?;
    Ok(JsValue::from_bool(used))
}

fn consume_response_body(eng: &mut JsEngine, this: JsValue) -> Result<Result<Vec<u8>, JsValue>, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let res = with_host_mut(eng, |h| {
        let d = h
            .web
            .response_store
            .get_mut(&tag)
            .ok_or_else(|| JsError::TypeError("Invalid Response".into()))?;
        if d.body_used {
            return Ok(None);
        }
        d.body_used = true;
        Ok(Some(d.body.clone()))
    })?;
    match res {
        Some(bytes) => Ok(Ok(bytes)),
        None => {
            let err = eng.alloc_error("TypeError", "Body has already been consumed.")?;
            Ok(Err(JsValue::from_obj_id(err)))
        }
    }
}

fn resp_text(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    match consume_response_body(eng, this)? {
        Ok(bytes) => {
            let sv = eng.alloc_string_val(String::from_utf8_lossy(&bytes).into_owned())?;
            resolved_promise(eng, sv)
        }
        Err(reason) => rejected_promise(eng, reason),
    }
}

fn resp_json(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    match consume_response_body(eng, this)? {
        Ok(bytes) => {
            let s = String::from_utf8_lossy(&bytes).into_owned();
            let json_obj = eng.get_global("JSON")?;
            let parse_k = eng.interner.intern("parse");
            let parse_fn = eng.get_property(json_obj, parse_k)?;
            let sv = eng.alloc_string_val(s)?;
            match eng.call_value(parse_fn, json_obj, &[sv]) {
                Ok(v) => resolved_promise(eng, v),
                Err(e) => {
                    let reason = eng.error_to_js_value(e)?;
                    rejected_promise(eng, reason)
                }
            }
        }
        Err(reason) => rejected_promise(eng, reason),
    }
}

fn resp_array_buffer(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    match consume_response_body(eng, this)? {
        Ok(bytes) => {
            let ab = eng.alloc_array_buffer(bytes)?;
            resolved_promise(eng, JsValue::from_obj_id(ab))
        }
        Err(reason) => rejected_promise(eng, reason),
    }
}

fn resp_bytes(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    match consume_response_body(eng, this)? {
        Ok(bytes) => {
            let u8a = eng.alloc_uint8_array_from_bytes(bytes)?;
            resolved_promise(eng, JsValue::from_obj_id(u8a))
        }
        Err(reason) => rejected_promise(eng, reason),
    }
}

fn resp_clone(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_RESPONSE, "Response")?;
    let (status, status_text, url, headers_obj, body, used) = with_host(eng, |h| {
        let d = h
            .web
            .response_store
            .get(&tag)
            .ok_or_else(|| JsError::TypeError("Invalid Response".into()))?;
        Ok((
            d.status,
            d.status_text.clone(),
            d.url.clone(),
            d.headers_obj,
            d.body.clone(),
            d.body_used,
        ))
    })?;
    if used {
        return Err(JsError::TypeError(
            "Response body is already used and cannot be cloned".into(),
        ));
    }
    let headers_list = parse_headers_init(eng, JsValue::from_obj_id(headers_obj))?;
    let oid = alloc_response_obj(eng, status, status_text, url, headers_list, body)?;
    Ok(JsValue::from_obj_id(oid))
}

fn native_fetch(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let req_val = request_ctor_fn(eng, JsValue::UNDEFINED, args, 0)?;
    let req_tag = extract_host_tag(eng, req_val, HOST_KIND_REQUEST, "Request")?;

    let (url, method, headers_obj, signal_obj, body, handler) = with_host(eng, |h| {
        let d = h
            .web
            .request_store
            .get(&req_tag)
            .ok_or_else(|| JsError::TypeError("Invalid Request".into()))?;
        Ok((
            d.url.clone(),
            d.method.clone(),
            d.headers_obj,
            d.signal_obj,
            d.body.clone(),
            h.web.fetch_handler.clone(),
        ))
    })?;

    // Check AbortSignal before issuing request
    if let Some(sig_oid) = signal_obj {
        if let Ok(sig_tag) =
            extract_host_tag(eng, JsValue::from_obj_id(sig_oid), HOST_KIND_ABORT_SIGNAL, "AbortSignal")
        {
            let aborted_reason = with_host(eng, |h| {
                Ok(h.web
                    .abort_signals
                    .get(&sig_tag)
                    .filter(|s| s.aborted)
                    .map(|s| s.reason))
            })?;
            if let Some(reason) = aborted_reason {
                return rejected_promise(eng, reason);
            }
        }
    }

    let Some(handler) = handler else {
        let err = eng.alloc_error("TypeError", "fetch failed: network handler not configured")?;
        return rejected_promise(eng, JsValue::from_obj_id(err));
    };

    let headers = parse_headers_init(eng, JsValue::from_obj_id(headers_obj))?;
    let fetch_req = FetchRequest {
        url: url.clone(),
        method,
        headers,
        body,
    };

    match handler.fetch(&fetch_req) {
        Ok(resp) => {
            let final_url = if resp.url.is_empty() { url } else { resp.url };
            let resp_oid = alloc_response_obj(
                eng,
                resp.status,
                resp.status_text,
                final_url,
                resp.headers,
                resp.body,
            )?;
            resolved_promise(eng, JsValue::from_obj_id(resp_oid))
        }
        Err(msg) => {
            let err = eng.alloc_error("TypeError", &format!("fetch failed: {msg}"))?;
            rejected_promise(eng, JsValue::from_obj_id(err))
        }
    }
}

// ============================================================================
// `Event`, `CustomEvent`, `dispatchEvent`, `removeEventListener`
// ============================================================================

fn build_event_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_method(proto, "preventDefault", 0, |eng, this, _, _| {
        if let Some(oid) = this.as_obj_id() {
            let ck = eng.interner.intern("cancelable");
            let cancelable = eng.get_property(this, ck)?;
            if eng.is_truthy(cancelable) {
                let dpk = eng.interner.intern("defaultPrevented");
                eng.define_own_data(oid, dpk, JsValue::TRUE, PropFlags::DATA_DEFAULT);
                let _ = with_host_mut(eng, |h| {
                    h.default_prevented = true;
                    Ok(())
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(proto, "stopPropagation", 0, |eng, this, _, _| {
        if let Some(oid) = this.as_obj_id() {
            let spk = eng.interner.intern("__propagationStopped");
            eng.define_own_data(oid, spk, JsValue::TRUE, PropFlags::DATA_NON_ENUM);
        }
        let _ = with_host_mut(eng, |h| {
            h.propagation_stopped = true;
            Ok(())
        });
        Ok(JsValue::UNDEFINED)
    })?;
    engine.define_method(proto, "stopImmediatePropagation", 0, |eng, this, _, _| {
        if let Some(oid) = this.as_obj_id() {
            let spk = eng.interner.intern("__propagationStopped");
            let isk = eng.interner.intern("__immediateStopped");
            eng.define_own_data(oid, spk, JsValue::TRUE, PropFlags::DATA_NON_ENUM);
            eng.define_own_data(oid, isk, JsValue::TRUE, PropFlags::DATA_NON_ENUM);
        }
        let _ = with_host_mut(eng, |h| {
            h.propagation_stopped = true;
            Ok(())
        });
        Ok(JsValue::UNDEFINED)
    })?;
    Ok(proto)
}

fn create_event_instance(
    eng: &mut JsEngine,
    ev_type: &str,
    bubbles: bool,
    cancelable: bool,
    detail: JsValue,
    is_custom: bool,
) -> Result<JsValue, JsError> {
    let proto = if is_custom {
        ensure_custom_event_proto(eng)?
    } else {
        ensure_event_proto(eng)?
    };
    let oid = eng.alloc_object(kestrel_js::JsObject::new(Some(proto), ObjectKind::Ordinary))?;
    let type_v = eng.alloc_string_val(ev_type.to_owned())?;
    let tk = eng.interner.intern("type");
    let bk = eng.interner.intern("bubbles");
    let ck = eng.interner.intern("cancelable");
    let dpk = eng.interner.intern("defaultPrevented");
    let target_k = eng.interner.intern("target");
    let cur_k = eng.interner.intern("currentTarget");
    eng.define_own_data(oid, tk, type_v, PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, bk, JsValue::from_bool(bubbles), PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, ck, JsValue::from_bool(cancelable), PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, dpk, JsValue::FALSE, PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, target_k, JsValue::NULL, PropFlags::DATA_DEFAULT);
    eng.define_own_data(oid, cur_k, JsValue::NULL, PropFlags::DATA_DEFAULT);
    if is_custom {
        let dk = eng.interner.intern("detail");
        eng.define_own_data(oid, dk, detail, PropFlags::DATA_DEFAULT);
    }
    Ok(JsValue::from_obj_id(oid))
}

fn event_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    if args.is_empty() {
        return Err(JsError::TypeError("Event constructor requires a type argument".into()));
    }
    let ev_type = arg_str(eng, args, 0);
    let init = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let mut bubbles = false;
    let mut cancelable = false;
    if init.is_object() {
        let bk = eng.interner.intern("bubbles");
        let ck = eng.interner.intern("cancelable");
        let bv = eng.get_property(init, bk)?;
        let cv = eng.get_property(init, ck)?;
        bubbles = eng.is_truthy(bv);
        cancelable = eng.is_truthy(cv);
    }
    create_event_instance(eng, &ev_type, bubbles, cancelable, JsValue::UNDEFINED, false)
}

fn custom_event_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    if args.is_empty() {
        return Err(JsError::TypeError(
            "CustomEvent constructor requires a type argument".into(),
        ));
    }
    let ev_type = arg_str(eng, args, 0);
    let init = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let mut bubbles = false;
    let mut cancelable = false;
    let mut detail = JsValue::NULL;
    if init.is_object() {
        let bk = eng.interner.intern("bubbles");
        let ck = eng.interner.intern("cancelable");
        let dk = eng.interner.intern("detail");
        let bv = eng.get_property(init, bk)?;
        let cv = eng.get_property(init, ck)?;
        bubbles = eng.is_truthy(bv);
        cancelable = eng.is_truthy(cv);
        let dv = eng.get_property(init, dk)?;
        if !dv.is_undefined() {
            detail = dv;
        }
    }
    create_event_instance(eng, &ev_type, bubbles, cancelable, detail, true)
}

pub(crate) fn dispatch_js_event(
    eng: &mut JsEngine,
    target_key: u32,
    target_node: Option<NodeId>,
    target_val: JsValue,
    ev_val: JsValue,
) -> Result<JsValue, JsError> {
    let ev_oid = ev_val
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("dispatchEvent requires an Event object".into()))?;
    let tk = eng.interner.intern("type");
    let bk = eng.interner.intern("bubbles");
    let target_k = eng.interner.intern("target");
    let cur_k = eng.interner.intern("currentTarget");
    let spk = eng.interner.intern("__propagationStopped");
    let isk = eng.interner.intern("__immediateStopped");
    let dpk = eng.interner.intern("defaultPrevented");

    let tv = eng.get_property(ev_val, tk)?;
    let ev_type = eng.value_to_string(tv);
    let bv = eng.get_property(ev_val, bk)?;
    let bubbles = eng.is_truthy(bv);
    eng.define_own_data(ev_oid, target_k, target_val, PropFlags::DATA_DEFAULT);
    eng.define_own_data(ev_oid, spk, JsValue::FALSE, PropFlags::DATA_NON_ENUM);
    eng.define_own_data(ev_oid, isk, JsValue::FALSE, PropFlags::DATA_NON_ENUM);

    // Build propagation path: element -> ancestors -> document (0) -> window (WINDOW_EVENT_KEY)
    let mut path: Vec<(u32, JsValue)> = Vec::new();
    if let Some(nid) = target_node {
        let mut chain = Vec::new();
        let _ = with_dom(eng, |dom| {
            let mut cur = Some(nid);
            while let Some(id) = cur {
                chain.push(id);
                if !bubbles {
                    break;
                }
                cur = dom.parent(id);
            }
        });
        for id in chain {
            if id.0 == 0 {
                let doc = eng.get_global("document")?;
                path.push((0, doc));
            } else {
                path.push((id.0, make_element_object(eng, id)?));
            }
        }
        if bubbles {
            path.push((WINDOW_EVENT_KEY, JsValue::from_obj_id(eng.global)));
        }
    } else {
        path.push((target_key, target_val));
        if target_key == 0 && bubbles {
            path.push((WINDOW_EVENT_KEY, JsValue::from_obj_id(eng.global)));
        }
    }

    for (key, cur_val) in path {
        let sp_v = eng.get_property(ev_val, spk)?;
        if eng.is_truthy(sp_v) {
            break;
        }
        eng.define_own_data(ev_oid, cur_k, cur_val, PropFlags::DATA_DEFAULT);
        let cbs = get_listeners(eng, key, &ev_type);
        for cb in cbs {
            let is_v = eng.get_property(ev_val, isk)?;
            if eng.is_truthy(is_v) {
                break;
            }
            eng.call_value(JsValue::from_obj_id(cb), cur_val, &[ev_val])?;
        }
    }

    let dp_v = eng.get_property(ev_val, dpk)?;
    let prevented = eng.is_truthy(dp_v);
    Ok(JsValue::from_bool(!prevented))
}

pub(crate) fn native_el_dispatch_event(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let ev = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    dispatch_js_event(eng, nid.0, Some(nid), this, ev)
}

pub(crate) fn native_el_remove_event_listener(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let nid = extract_node_id(eng, this, HOST_KIND_ELEMENT)?;
    let ev_type = arg_str(eng, args, 0);
    if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
        remove_listener(eng, nid.0, &ev_type, cb);
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn native_doc_dispatch_event(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    dispatch_js_event(eng, 0, None, this, ev)
}

pub(crate) fn native_doc_remove_event_listener(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev_type = arg_str(eng, args, 0);
    if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
        remove_listener(eng, 0, &ev_type, cb);
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn native_win_dispatch_event(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let win = JsValue::from_obj_id(eng.global);
    dispatch_js_event(eng, WINDOW_EVENT_KEY, None, win, ev)
}

pub(crate) fn native_win_remove_event_listener(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let ev_type = arg_str(eng, args, 0);
    if let Some(cb) = args.get(1).and_then(|v| v.as_obj_id()) {
        remove_listener(eng, WINDOW_EVENT_KEY, &ev_type, cb);
    }
    Ok(JsValue::UNDEFINED)
}

// ============================================================================
// `MutationObserver` (microtask-batched DOM mutation notifications)
// ============================================================================

fn build_mutation_observer_prototype(engine: &mut JsEngine) -> Result<ObjId, JsError> {
    let proto = engine.alloc_dict_object()?;
    engine.define_method(proto, "observe", 2, mo_observe)?;
    engine.define_method(proto, "disconnect", 0, mo_disconnect)?;
    engine.define_method(proto, "takeRecords", 0, mo_take_records)?;
    Ok(proto)
}

fn mutation_observer_ctor_fn(
    eng: &mut JsEngine,
    _: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let cb_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let cb_oid = cb_val
        .as_obj_id()
        .filter(|_| eng.is_callable(cb_val))
        .ok_or_else(|| JsError::TypeError("MutationObserver requires a callback function".into()))?;
    eng.add_gc_root(cb_oid);
    let proto = ensure_mutation_observer_proto(eng)?;
    let tag = with_host_mut(eng, |h| Ok(h.web.alloc_tag()))?;
    let obs_oid = eng.alloc_host_object(tag, HOST_KIND_MUTATION_OBSERVER, Some(proto))?;
    eng.add_gc_root(obs_oid);
    with_host_mut(eng, |h| {
        h.web.observers.insert(
            tag,
            MutationObserverData {
                callback: cb_oid,
                observer_obj: obs_oid,
                targets: Vec::new(),
                pending_records: Vec::new(),
            },
        );
        Ok(())
    })?;
    Ok(JsValue::from_obj_id(obs_oid))
}

fn mo_observe(
    eng: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _: u64,
) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_MUTATION_OBSERVER, "MutationObserver")?;
    let target_val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let target_nid = extract_node_id(eng, target_val, HOST_KIND_ELEMENT)?;
    let opts = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);

    let mut child_list = false;
    let mut attributes = false;
    let mut subtree = false;
    let mut attribute_old_value = false;
    let mut attribute_filter: Option<Vec<String>> = None;

    if opts.is_object() {
        let cl_k = eng.interner.intern("childList");
        let at_k = eng.interner.intern("attributes");
        let st_k = eng.interner.intern("subtree");
        let aov_k = eng.interner.intern("attributeOldValue");
        let af_k = eng.interner.intern("attributeFilter");

        let cl_v = eng.get_property(opts, cl_k)?;
        child_list = eng.is_truthy(cl_v);
        let at_v = eng.get_property(opts, at_k)?;
        let aov_v = eng.get_property(opts, aov_k)?;
        let af_v = eng.get_property(opts, af_k)?;
        attribute_old_value = eng.is_truthy(aov_v);
        if let Some(af_oid) = af_v.as_obj_id() {
            if let Some(ObjectKind::Array(elems)) = eng.heap.get_obj(af_oid).map(|o| o.kind.clone())
            {
                attribute_filter = Some(
                    elems
                        .into_iter()
                        .map(|v| eng.value_to_string(v).to_ascii_lowercase())
                        .collect(),
                );
            }
        }
        attributes = if !at_v.is_undefined() {
            eng.is_truthy(at_v)
        } else {
            attribute_old_value || attribute_filter.is_some()
        };
        let st_v = eng.get_property(opts, st_k)?;
        subtree = eng.is_truthy(st_v);
    }

    if !child_list && !attributes {
        return Err(JsError::TypeError(
            "MutationObserver.observe requires childList or attributes to be true".into(),
        ));
    }

    with_host_mut(eng, |h| {
        if let Some(obs) = h.web.observers.get_mut(&tag) {
            obs.targets.retain(|t| t.target != target_nid);
            obs.targets.push(ObservedTarget {
                target: target_nid,
                child_list,
                attributes,
                subtree,
                attribute_old_value,
                attribute_filter,
            });
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn mo_disconnect(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_MUTATION_OBSERVER, "MutationObserver")?;
    with_host_mut(eng, |h| {
        if let Some(obs) = h.web.observers.get_mut(&tag) {
            obs.targets.clear();
            obs.pending_records.clear();
        }
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn build_mutation_records_array(
    eng: &mut JsEngine,
    records: Vec<QueuedMutationRecord>,
) -> Result<JsValue, JsError> {
    let mut out = Vec::with_capacity(records.len());
    let type_k = eng.interner.intern("type");
    let target_k = eng.interner.intern("target");
    let attr_k = eng.interner.intern("attributeName");
    let old_k = eng.interner.intern("oldValue");
    let added_k = eng.interner.intern("addedNodes");
    let removed_k = eng.interner.intern("removedNodes");

    for r in records {
        let obj = eng.alloc_ordinary_object()?;
        let tv = eng.alloc_string_val(r.kind.to_owned())?;
        let target_v = make_element_object(eng, r.target)?;
        let attr_v = match r.attribute_name {
            Some(a) => eng.alloc_string_val(a)?,
            None => JsValue::NULL,
        };
        let old_v = match r.old_value {
            Some(o) => eng.alloc_string_val(o)?,
            None => JsValue::NULL,
        };
        let mut added_vals = Vec::with_capacity(r.added_nodes.len());
        for nid in r.added_nodes {
            added_vals.push(make_element_object(eng, nid)?);
        }
        let added_arr = eng.alloc_array(added_vals)?;
        let mut removed_vals = Vec::with_capacity(r.removed_nodes.len());
        for nid in r.removed_nodes {
            removed_vals.push(make_element_object(eng, nid)?);
        }
        let removed_arr = eng.alloc_array(removed_vals)?;

        eng.define_own_data(obj, type_k, tv, PropFlags::DATA_DEFAULT);
        eng.define_own_data(obj, target_k, target_v, PropFlags::DATA_DEFAULT);
        eng.define_own_data(obj, attr_k, attr_v, PropFlags::DATA_DEFAULT);
        eng.define_own_data(obj, old_k, old_v, PropFlags::DATA_DEFAULT);
        eng.define_own_data(obj, added_k, added_arr, PropFlags::DATA_DEFAULT);
        eng.define_own_data(obj, removed_k, removed_arr, PropFlags::DATA_DEFAULT);
        out.push(JsValue::from_obj_id(obj));
    }
    eng.alloc_array(out)
}

fn mo_take_records(eng: &mut JsEngine, this: JsValue, _: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let tag = extract_host_tag(eng, this, HOST_KIND_MUTATION_OBSERVER, "MutationObserver")?;
    let records = with_host_mut(eng, |h| {
        Ok(h.web
            .observers
            .get_mut(&tag)
            .map(|obs| std::mem::take(&mut obs.pending_records))
            .unwrap_or_default())
    })?;
    build_mutation_records_array(eng, records)
}

/// Record a DOM mutation and schedule a microtask delivery if any active `MutationObserver` matches.
pub(crate) fn notify_dom_mutation(eng: &mut JsEngine, target: NodeId, event: DomMutationEvent) {
    let has_observers = with_host(eng, |h| Ok(!h.web.observers.is_empty())).unwrap_or(false);
    if !has_observers {
        return;
    }

    // Collect ancestor chain of `target` for `subtree: true` matching.
    let mut ancestors: AHashSet<NodeId> = AHashSet::new();
    let _ = with_dom(eng, |dom| {
        let mut cur = Some(target);
        let mut guard = 0;
        while let Some(id) = cur {
            if !ancestors.insert(id) || guard > 512 {
                break;
            }
            guard += 1;
            cur = dom.parent(id);
        }
    });

    let should_schedule = with_host_mut(eng, |h| {
        let mut any_queued = false;
        for obs in h.web.observers.values_mut() {
            for t in &obs.targets {
                let matches_node = t.target == target || (t.subtree && ancestors.contains(&t.target));
                if !matches_node {
                    continue;
                }
                match &event {
                    DomMutationEvent::Attribute { name, old_value } => {
                        if !t.attributes {
                            continue;
                        }
                        if let Some(ref filter) = t.attribute_filter {
                            if !filter.iter().any(|f| f.eq_ignore_ascii_case(name)) {
                                continue;
                            }
                        }
                        obs.pending_records.push(QueuedMutationRecord {
                            kind: "attributes",
                            target,
                            attribute_name: Some(name.clone()),
                            old_value: if t.attribute_old_value {
                                old_value.clone()
                            } else {
                                None
                            },
                            added_nodes: Vec::new(),
                            removed_nodes: Vec::new(),
                        });
                        any_queued = true;
                        break;
                    }
                    DomMutationEvent::ChildList { added, removed } => {
                        if !t.child_list {
                            continue;
                        }
                        obs.pending_records.push(QueuedMutationRecord {
                            kind: "childList",
                            target,
                            attribute_name: None,
                            old_value: None,
                            added_nodes: added.clone(),
                            removed_nodes: removed.clone(),
                        });
                        any_queued = true;
                        break;
                    }
                }
            }
        }
        if any_queued && !h.web.observer_microtask_scheduled {
            h.web.observer_microtask_scheduled = true;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .unwrap_or(false);

    if should_schedule {
        if let Ok(flush_fn) = eng.register_static_fn("__kestrelFlushMO", 0, 0, |e, _, _, _| {
            let _ = flush_mutation_observers(e);
            Ok(JsValue::UNDEFINED)
        }) {
            eng.enqueue_microtask_cb(flush_fn);
        }
    }
}

/// Deliver all queued `MutationObserver` records synchronously at a microtask checkpoint.
pub(crate) fn flush_mutation_observers(eng: &mut JsEngine) -> Vec<String> {
    let mut errors = Vec::new();
    let batches: Vec<(ObjId, ObjId, Vec<QueuedMutationRecord>)> = with_host_mut(eng, |h| {
        h.web.observer_microtask_scheduled = false;
        let mut keys: Vec<u64> = h.web.observers.keys().copied().collect();
        keys.sort_unstable();
        let mut out = Vec::new();
        for k in keys {
            if let Some(obs) = h.web.observers.get_mut(&k) {
                if !obs.pending_records.is_empty() {
                    out.push((
                        obs.callback,
                        obs.observer_obj,
                        std::mem::take(&mut obs.pending_records),
                    ));
                }
            }
        }
        Ok(out)
    })
    .unwrap_or_default();

    for (cb, obs_obj, records) in batches {
        match build_mutation_records_array(eng, records) {
            Ok(arr) => {
                let obs_val = JsValue::from_obj_id(obs_obj);
                if let Err(err) = eng.call_value(JsValue::from_obj_id(cb), obs_val, &[arr, obs_val]) {
                    errors.push(eng.format_error(&err));
                }
            }
            Err(err) => errors.push(eng.format_error(&err)),
        }
    }
    errors
}
