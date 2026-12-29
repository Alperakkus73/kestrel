//! Compact Stack/Hybrid Bytecode VM with Monomorphic Inline Caches, Hidden Classes,
//! Closures, Exceptions, Promises/Microtasks, Proxies, and Tri-Color Mark-Sweep GC (`Send`, 0 `unsafe`).

use std::any::Any;
use std::collections::VecDeque;

use ahash::{AHashMap, AHashSet};
use thiserror::Error;

use crate::builtins;
use crate::builtins::regexp::CompiledRegex;
use crate::bytecode::Op;
use crate::compiler::Compiler;
use crate::heap::{
    Heap, HeapStats, JsObject, NativeFnId, ObjectKind, PromiseState, SlotValue, TypedArrayKind,
    UpvalueCell, UpvalueId,
};
use crate::interner::StringInterner;
use crate::module::{
    collect_module_dependencies, normalize_module_specifier, resolve_specifier,
    InMemoryModuleLoader, ModuleLoader,
};
use crate::parser::Parser;
use crate::shape::{PropFlags, ShapeId};
use crate::value::{
    format_js_number, parse_js_number, to_int32, to_uint32, JsValue, KeyId, ObjId, SymId,
};

/// Errors produced by parsing, compiling, or executing JavaScript in `kestrel-js`.
#[derive(Debug, Error, Clone)]
pub enum JsError {
    #[error("SyntaxError: {0}")]
    SyntaxError(String),
    #[error("ReferenceError: {0}")]
    ReferenceError(String),
    #[error("TypeError: {0}")]
    TypeError(String),
    #[error("RangeError: {0}")]
    RangeError(String),
    #[error("RuntimeError: {0}")]
    RuntimeError(String),
    #[error("Uncaught exception: {0:?}")]
    Thrown(JsValue),
    #[error("LimitExceeded: {0}")]
    LimitExceeded(String),
}

/// Execution & memory safety budgets preventing runaway scripts and OOM on mobile devices.
#[derive(Debug, Clone)]
pub struct JsLimits {
    pub max_instructions: u64,
    pub max_loop_iterations: u64,
    pub max_call_depth: usize,
    pub max_stack_size: usize,
    pub max_heap_bytes: usize,
}

impl Default for JsLimits {
    fn default() -> Self {
        Self {
            max_instructions: 5_000_000,
            max_loop_iterations: 100_000,
            max_call_depth: 256,
            max_stack_size: 8192,
            max_heap_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Zero-allocation re-entrant native Rust callback (`Send`, infinitely re-entrant).
pub type StaticNativeFn =
    fn(&mut JsEngine, JsValue, &[JsValue], u64) -> Result<JsValue, JsError>;

/// Stateful boxed host callback (`Send`).
pub type BoxedHostFn =
    Box<dyn FnMut(&mut JsEngine, JsValue, &[JsValue], u64) -> Result<JsValue, JsError> + Send>;

enum NativeCallback {
    Static(StaticNativeFn),
    Boxed(Option<BoxedHostFn>),
}

/// Telemetry for Inline Cache efficiency.
#[derive(Debug, Clone, Copy, Default)]
pub struct IcStats {
    pub hits: u64,
    pub misses: u64,
}

#[derive(Debug, Clone)]
struct CallFrame {
    proto_idx: u32,
    pc: usize,
    base: usize,
    local_count: usize,
    this_val: JsValue,
    closure_obj: Option<ObjId>,
    args: Vec<JsValue>,
    is_construct: bool,
    pending_exception: Option<JsValue>,
}

#[derive(Debug, Clone)]
enum Microtask {
    PromiseReaction {
        callback: Option<ObjId>,
        child_promise: ObjId,
        is_reject: bool,
        value: JsValue,
    },
    Callback(ObjId),
}

/// Self-contained, naturally `Send`, zero-`unsafe` ECMAScript Virtual Machine.
pub struct JsEngine {
    pub heap: Heap,
    pub interner: StringInterner,
    pub global: ObjId,

    // Well-known prototypes & symbols
    pub object_proto: ObjId,
    pub function_proto: ObjId,
    pub array_proto: ObjId,
    pub string_proto: ObjId,
    pub number_proto: ObjId,
    pub boolean_proto: ObjId,
    pub error_proto: ObjId,
    pub type_error_proto: ObjId,
    pub reference_error_proto: ObjId,
    pub range_error_proto: ObjId,
    pub syntax_error_proto: ObjId,
    pub uri_error_proto: ObjId,
    pub eval_error_proto: ObjId,
    pub promise_proto: ObjId,
    pub map_proto: ObjId,
    pub set_proto: ObjId,
    pub weak_map_proto: ObjId,
    pub weak_set_proto: ObjId,
    pub regexp_proto: ObjId,
    pub date_proto: ObjId,
    pub array_buffer_proto: ObjId,
    pub typed_array_proto: ObjId,
    pub data_view_proto: ObjId,
    pub typed_array_protos: [ObjId; 9],
    pub iterator_proto: ObjId,
    pub symbol_iterator: SymId,
    pub symbol_to_string_tag: SymId,

    // VM runtime state
    stack: Vec<JsValue>,
    frames: Vec<CallFrame>,
    open_upvalues: Vec<UpvalueId>,
    native_fns: Vec<NativeCallback>,
    microtasks: VecDeque<Microtask>,
    extra_roots: Vec<ObjId>,

    // Telemetry & limits
    pub limits: JsLimits,
    instruction_count: u64,
    loop_count: u64,
    pub ic_hits: u64,
    pub ic_misses: u64,

    /// Captured `console.{log,info,warn,error}` messages as `(level, text)`.
    pub console_output: Vec<(String, String)>,

    /// Optional typed host state (e.g. `kestrel-engine` DOM bridge state), naturally `Send`!
    host_data: Option<Box<dyn Any + Send>>,

    // ES2024 Module Graph state
    module_loader: Option<Box<dyn ModuleLoader>>,
    in_memory_modules: InMemoryModuleLoader,
    module_cache: AHashMap<String, ObjId>,
    current_module_url: Option<String>,
}

impl JsEngine {
    /// Construct a fresh ultra-lightweight `JsEngine` with default mobile limits.
    pub fn new() -> Self {
        Self::with_limits(JsLimits::default())
    }

    /// Construct a fresh `JsEngine` with custom execution/memory limits.
    pub fn with_limits(limits: JsLimits) -> Self {
        let mut heap = Heap::new(limits.max_heap_bytes);
        let interner = StringInterner::new();

        let object_proto = heap
            .alloc_object(JsObject::new_dict(None, ObjectKind::Ordinary))
            .expect("initial object_proto");
        let function_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial function_proto");
        let array_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial array_proto");
        let string_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial string_proto");
        let number_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial number_proto");
        let boolean_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial boolean_proto");
        let error_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial error_proto");
        let type_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial type_error_proto");
        let reference_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial reference_error_proto");
        let range_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial range_error_proto");
        let syntax_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial syntax_error_proto");
        let uri_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial uri_error_proto");
        let eval_error_proto = heap
            .alloc_object(JsObject::new_dict(Some(error_proto), ObjectKind::Ordinary))
            .expect("initial eval_error_proto");
        let promise_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial promise_proto");
        let map_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial map_proto");
        let set_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial set_proto");
        let weak_map_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial weak_map_proto");
        let weak_set_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial weak_set_proto");
        let regexp_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial regexp_proto");
        let date_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial date_proto");
        let array_buffer_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial array_buffer_proto");
        let typed_array_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial typed_array_proto");
        let data_view_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial data_view_proto");
        let mut typed_array_protos = [ObjId(0); 9];
        for slot in &mut typed_array_protos {
            *slot = heap
                .alloc_object(JsObject::new_dict(
                    Some(typed_array_proto),
                    ObjectKind::Ordinary,
                ))
                .expect("initial typed_array sub-proto");
        }
        let iterator_proto = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial iterator_proto");
        let global = heap
            .alloc_object(JsObject::new_dict(Some(object_proto), ObjectKind::Ordinary))
            .expect("initial global");
        let symbol_iterator = heap.alloc_symbol(Some("Symbol.iterator".to_owned()));
        let symbol_to_string_tag = heap.alloc_symbol(Some("Symbol.toStringTag".to_owned()));

        let mut engine = Self {
            heap,
            interner,
            global,
            object_proto,
            function_proto,
            array_proto,
            string_proto,
            number_proto,
            boolean_proto,
            error_proto,
            type_error_proto,
            reference_error_proto,
            range_error_proto,
            syntax_error_proto,
            uri_error_proto,
            eval_error_proto,
            promise_proto,
            map_proto,
            set_proto,
            weak_map_proto,
            weak_set_proto,
            regexp_proto,
            date_proto,
            array_buffer_proto,
            typed_array_proto,
            data_view_proto,
            typed_array_protos,
            iterator_proto,
            symbol_iterator,
            symbol_to_string_tag,
            stack: Vec::with_capacity(128),
            frames: Vec::with_capacity(16),
            open_upvalues: Vec::new(),
            native_fns: Vec::with_capacity(128),
            microtasks: VecDeque::new(),
            extra_roots: Vec::new(),
            limits,
            instruction_count: 0,
            loop_count: 0,
            ic_hits: 0,
            ic_misses: 0,
            console_output: Vec::new(),
            host_data: None,
            module_loader: None,
            in_memory_modules: InMemoryModuleLoader::new(),
            module_cache: AHashMap::new(),
            current_module_url: None,
        };

        builtins::install_builtins(&mut engine);
        engine
    }

    /// Attach arbitrary `Send` host state (e.g. a DOM tree handle) accessible inside native callbacks.
    pub fn set_host_data<T: Any + Send + 'static>(&mut self, data: T) {
        self.host_data = Some(Box::new(data));
    }

    /// Borrow attached host state immutably.
    pub fn host_data<T: Any + 'static>(&self) -> Option<&T> {
        self.host_data.as_deref()?.downcast_ref::<T>()
    }

    /// Borrow attached host state mutably.
    pub fn host_data_mut<T: Any + 'static>(&mut self) -> Option<&mut T> {
        self.host_data.as_deref_mut()?.downcast_mut::<T>()
    }

    /// Take attached host state back out of the engine.
    pub fn take_host_data<T: Any + 'static>(&mut self) -> Option<T> {
        let boxed = self.host_data.take()?;
        match boxed.downcast::<T>() {
            Ok(v) => Some(*v),
            Err(orig) => {
                self.host_data = Some(orig);
                None
            }
        }
    }

    /// Pin an object as a GC root (e.g. a host-owned DOM node wrapper or event listener).
    pub fn add_gc_root(&mut self, oid: ObjId) {
        self.extra_roots.push(oid);
    }

    /// Clear extra host GC roots.
    pub fn clear_gc_roots(&mut self) {
        self.extra_roots.clear();
    }

    /// Reset per-evaluation instruction and loop budgets (called automatically at start of `eval`).
    pub fn reset_execution_counters(&mut self) {
        self.instruction_count = 0;
        self.loop_count = 0;
    }

    /// Parse, compile, execute a script, drain Promises/microtasks, and return completion value.
    pub fn eval(&mut self, source: &str) -> Result<JsValue, JsError> {
        let is_top_level = self.frames.is_empty();
        if is_top_level {
            self.reset_execution_counters();
        }
        let program = Parser::parse(source).map_err(|e| JsError::SyntaxError(e.to_string()))?;
        let proto_idx = Compiler::compile_program(&program, &mut self.heap, &mut self.interner)
            .map_err(|e| JsError::SyntaxError(e.to_string()))?;

        let result = self.run_script_proto(proto_idx)?;
        if is_top_level {
            self.drain_microtasks()?;
            if self.heap.should_gc() {
                self.gc_collect();
            }
        }
        Ok(result)
    }

    /// Evaluate a script and format its completion value as an ECMAScript string.
    pub fn eval_to_string(&mut self, source: &str) -> Result<String, JsError> {
        let val = self.eval(source)?;
        Ok(self.value_to_string(val))
    }

    /// Install a host-pluggable ES2024 module loader (`Send + Sync`).
    pub fn set_module_loader(&mut self, loader: Box<dyn ModuleLoader>) {
        self.module_loader = Some(loader);
    }

    /// Register an in-memory ES module source under `specifier` (takes precedence over external loader).
    pub fn register_module(
        &mut self,
        specifier: impl Into<String>,
        source: impl Into<String>,
    ) {
        self.in_memory_modules.insert(specifier, source);
    }

    /// Parse, link, evaluate an ES2024 module (`specifier`, `source`), cache its namespace, and drain microtasks.
    pub fn eval_module(&mut self, specifier: &str, source: &str) -> Result<ObjId, JsError> {
        let resolved = normalize_module_specifier(specifier);
        if self.frames.is_empty() {
            self.reset_execution_counters();
        }
        let program =
            Parser::parse_module(source).map_err(|e| JsError::SyntaxError(e.to_string()))?;

        // Allocate & cache namespace object BEFORE loading dependencies to support circular imports!
        let ns_obj = self.alloc_dict_object()?;
        self.module_cache.insert(resolved.clone(), ns_obj);

        let dep_specs = collect_module_dependencies(&program);
        let mut dep_vals = Vec::with_capacity(dep_specs.len());
        for dep in &dep_specs {
            match self.load_module(Some(&resolved), dep) {
                Ok(dep_ns) => dep_vals.push(JsValue::from_obj_id(dep_ns)),
                Err(e) => {
                    self.module_cache.remove(&resolved);
                    return Err(e);
                }
            }
        }

        let proto_idx = match Compiler::compile_module(
            &program,
            &dep_specs,
            &mut self.heap,
            &mut self.interner,
        ) {
            Ok(idx) => idx,
            Err(e) => {
                self.module_cache.remove(&resolved);
                return Err(JsError::SyntaxError(e.to_string()));
            }
        };

        let deps_arr = self.alloc_array(dep_vals)?;
        let prev_url = self.current_module_url.replace(resolved.clone());
        let run_res = self.run_closure_frame(
            proto_idx,
            None,
            JsValue::UNDEFINED,
            &[JsValue::from_obj_id(ns_obj), deps_arr],
            false,
        );
        self.current_module_url = prev_url;

        if let Err(e) = run_res {
            self.module_cache.remove(&resolved);
            return Err(e);
        }

        if self.frames.is_empty() {
            self.drain_microtasks()?;
            if self.heap.should_gc() {
                self.gc_collect();
            }
        }
        Ok(ns_obj)
    }

    /// Resolve, load (with cache reuse), and evaluate an ES2024 module by specifier.
    pub fn load_module(
        &mut self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<ObjId, JsError> {
        let resolved = if let Some(ref loader) = self.module_loader {
            loader
                .resolve(referrer, specifier)
                .map_err(JsError::TypeError)?
        } else {
            resolve_specifier(referrer, specifier)
        };

        if let Some(&cached) = self.module_cache.get(&resolved) {
            return Ok(cached);
        }

        let source = if let Some(src) = self.in_memory_modules.get(&resolved) {
            src.to_owned()
        } else if let Some(ref loader) = self.module_loader {
            loader.load(&resolved).map_err(JsError::TypeError)?
        } else {
            return Err(JsError::TypeError(format!(
                "Cannot find module '{resolved}'"
            )));
        };

        self.eval_module(&resolved, &source)
    }

    /// Dynamic `import(specifier)` returning a settled ES2024 `Promise`.
    fn dynamic_import(&mut self, specifier: &str) -> Result<JsValue, JsError> {
        let promise = self.alloc_promise()?;
        let referrer = self.current_module_url.clone();
        match self.load_module(referrer.as_deref(), specifier) {
            Ok(ns_obj) => {
                self.settle_promise(promise, false, JsValue::from_obj_id(ns_obj))?;
            }
            Err(err) => {
                let reason = self.error_to_js_value(err)?;
                self.settle_promise(promise, true, reason)?;
            }
        }
        Ok(JsValue::from_obj_id(promise))
    }

    /// Format any `JsError` into a human-readable string (resolving thrown JS `Error` objects).
    pub fn format_error(&self, err: &JsError) -> String {
        match err {
            JsError::Thrown(v) => {
                if let Some(oid) = v.as_obj_id() {
                    if let Some(obj) = self.heap.get_obj(oid) {
                        if let ObjectKind::Error { name, message } = &obj.kind {
                            return if message.is_empty() {
                                name.clone()
                            } else {
                                format!("{name}: {message}")
                            };
                        }
                        let name_k = self.interner.well_known.name;
                        let msg_k = self.interner.well_known.message;
                        let name_opt = obj
                            .get_own_entry(name_k, &self.heap.shapes)
                            .or_else(|| {
                                obj.prototype
                                    .and_then(|p| self.heap.get_obj(p))
                                    .and_then(|po| po.get_own_entry(name_k, &self.heap.shapes))
                            })
                            .map(|(s, _)| self.value_to_string(s.as_data()));
                        let msg_opt = obj
                            .get_own_entry(msg_k, &self.heap.shapes)
                            .map(|(s, _)| self.value_to_string(s.as_data()));
                        if let Some(name) = name_opt {
                            if let Some(msg) = msg_opt {
                                return if msg.is_empty() {
                                    name
                                } else {
                                    format!("{name}: {msg}")
                                };
                            }
                            return name;
                        }
                        if let Some(msg) = msg_opt {
                            let ctor_k = self.interner.well_known.constructor;
                            let ctor_name = obj
                                .get_own_entry(ctor_k, &self.heap.shapes)
                                .or_else(|| {
                                    obj.prototype
                                        .and_then(|p| self.heap.get_obj(p))
                                        .and_then(|po| po.get_own_entry(ctor_k, &self.heap.shapes))
                                })
                                .and_then(|(s, _)| s.as_data().as_obj_id())
                                .and_then(|cid| self.heap.get_obj(cid))
                                .and_then(|co| match &co.kind {
                                    ObjectKind::Closure { proto_idx, .. } => Some(
                                        self.interner
                                            .resolve(self.heap.protos[*proto_idx as usize].name)
                                            .to_owned(),
                                    ),
                                    ObjectKind::NativeFunction { name, .. } => {
                                        Some(self.interner.resolve(*name).to_owned())
                                    }
                                    _ => None,
                                })
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "Error".to_owned());
                            return if msg.is_empty() {
                                ctor_name
                            } else {
                                format!("{ctor_name}: {msg}")
                            };
                        }
                    }
                }
                self.value_to_string(*v)
            }
            other => other.to_string(),
        }
    }

    /// Live heap statistics (objects, strings, shapes, GC runs, estimated bytes).
    pub fn heap_stats(&self) -> HeapStats {
        self.heap.stats()
    }

    /// Inline cache hit/miss telemetry.
    pub fn ic_stats(&self) -> IcStats {
        IcStats {
            hits: self.ic_hits,
            misses: self.ic_misses,
        }
    }

    /// Total estimated memory footprint of this `JsEngine` instance in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let hs = self.heap.stats();
        let proto_bytes: usize = self
            .heap
            .protos
            .iter()
            .map(|p| {
                p.ops.capacity() * std::mem::size_of::<Op>()
                    + p.constants.capacity() * 8
                    + p.ic_slots.capacity() * 12
            })
            .sum();
        hs.estimated_bytes
            + self.interner.estimated_memory_bytes()
            + proto_bytes
            + self.stack.capacity() * 8
            + self.frames.capacity() * std::mem::size_of::<CallFrame>()
            + self.native_fns.capacity() * std::mem::size_of::<NativeCallback>()
    }

    /// Manually trigger a full Tri-Color Mark-Sweep GC cycle.
    pub fn gc_collect(&mut self) {
        let mut root_vals: Vec<JsValue> =
            Vec::with_capacity(self.stack.len() + self.frames.len() * 2 + self.microtasks.len());
        root_vals.extend_from_slice(&self.stack);
        let mut root_objs: Vec<ObjId> =
            Vec::with_capacity(36 + self.extra_roots.len() + self.module_cache.len());
        root_objs.extend_from_slice(&[
            self.global,
            self.object_proto,
            self.function_proto,
            self.array_proto,
            self.string_proto,
            self.number_proto,
            self.boolean_proto,
            self.error_proto,
            self.type_error_proto,
            self.reference_error_proto,
            self.range_error_proto,
            self.syntax_error_proto,
            self.uri_error_proto,
            self.eval_error_proto,
            self.promise_proto,
            self.map_proto,
            self.set_proto,
            self.weak_map_proto,
            self.weak_set_proto,
            self.regexp_proto,
            self.date_proto,
            self.array_buffer_proto,
            self.typed_array_proto,
            self.data_view_proto,
            self.iterator_proto,
        ]);
        root_objs.extend_from_slice(&self.typed_array_protos);
        root_objs.extend_from_slice(&self.extra_roots);
        root_objs.extend(self.module_cache.values().copied());

        for f in &self.frames {
            root_vals.push(f.this_val);
            root_vals.extend_from_slice(&f.args);
            if let Some(co) = f.closure_obj {
                root_objs.push(co);
            }
            if let Some(exc) = f.pending_exception {
                root_vals.push(exc);
            }
        }
        for mt in &self.microtasks {
            match mt {
                Microtask::PromiseReaction {
                    callback,
                    child_promise,
                    value,
                    ..
                } => {
                    if let Some(cb) = *callback {
                        root_objs.push(cb);
                    }
                    root_objs.push(*child_promise);
                    root_vals.push(*value);
                }
                Microtask::Callback(cb) => root_objs.push(*cb),
            }
        }

        self.heap
            .collect_garbage(&root_vals, &root_objs, &self.open_upvalues);
    }

    // -----------------------------------------------------------------------
    // Allocation helpers (with automatic GC retry before hard OOM limit)
    // -----------------------------------------------------------------------

    pub fn alloc_object(&mut self, obj: JsObject) -> Result<ObjId, JsError> {
        match self.heap.alloc_object(obj.clone()) {
            Ok(id) => Ok(id),
            Err(_) => {
                self.gc_collect();
                self.heap
                    .alloc_object(obj)
                    .map_err(|e| JsError::LimitExceeded(e.to_owned()))
            }
        }
    }

    pub fn alloc_ordinary_object(&mut self) -> Result<ObjId, JsError> {
        self.alloc_object(JsObject::new(Some(self.object_proto), ObjectKind::Ordinary))
    }

    pub fn alloc_host_object(
        &mut self,
        host_tag: u64,
        host_kind: u32,
        prototype: Option<ObjId>,
    ) -> Result<ObjId, JsError> {
        self.alloc_object(JsObject::new(
            prototype.or(Some(self.object_proto)),
            ObjectKind::HostObject {
                host_tag,
                host_kind,
            },
        ))
    }

    pub fn alloc_array(&mut self, elems: Vec<JsValue>) -> Result<JsValue, JsError> {
        let id = self.alloc_object(JsObject::new(
            Some(self.array_proto),
            ObjectKind::Array(elems),
        ))?;
        Ok(JsValue::from_obj_id(id))
    }

    /// Allocate an `ArrayBuffer` owning `data` (respecting `max_heap_bytes`).
    pub fn alloc_array_buffer(&mut self, data: Vec<u8>) -> Result<ObjId, JsError> {
        self.alloc_object(JsObject::new(
            Some(self.array_buffer_proto),
            ObjectKind::ArrayBuffer { data },
        ))
    }

    /// Allocate a `TypedArray` view over `buffer` at `byte_offset` with `length` elements.
    pub fn alloc_typed_array(
        &mut self,
        kind: TypedArrayKind,
        buffer: ObjId,
        byte_offset: usize,
        length: usize,
    ) -> Result<ObjId, JsError> {
        let proto = self.typed_array_protos[kind as usize];
        self.alloc_object(JsObject::new(
            Some(proto),
            ObjectKind::TypedArray {
                kind,
                buffer,
                byte_offset,
                length,
            },
        ))
    }

    /// Convenience helper allocating a `Uint8Array` owning `bytes` (`TextEncoder`, `fetch`, etc.).
    pub fn alloc_uint8_array_from_bytes(&mut self, bytes: Vec<u8>) -> Result<ObjId, JsError> {
        let len = bytes.len();
        let buf = self.alloc_array_buffer(bytes)?;
        self.alloc_typed_array(TypedArrayKind::Uint8, buf, 0, len)
    }

    /// Copy raw bytes from an `ArrayBuffer`, `TypedArray`, or `DataView` `JsValue`.
    pub fn read_bytes_from_view(&self, val: JsValue) -> Option<Vec<u8>> {
        let oid = val.as_obj_id()?;
        let obj = self.heap.get_obj(oid)?;
        match &obj.kind {
            ObjectKind::ArrayBuffer { data } => Some(data.clone()),
            ObjectKind::TypedArray {
                kind,
                buffer,
                byte_offset,
                length,
            } => {
                let byte_len = length.saturating_mul(kind.elem_size());
                let Some(ObjectKind::ArrayBuffer { data }) =
                    self.heap.get_obj(*buffer).map(|o| &o.kind)
                else {
                    return None;
                };
                Some(data.get(*byte_offset..*byte_offset + byte_len)?.to_vec())
            }
            ObjectKind::DataView {
                buffer,
                byte_offset,
                byte_length,
            } => {
                let Some(ObjectKind::ArrayBuffer { data }) =
                    self.heap.get_obj(*buffer).map(|o| &o.kind)
                else {
                    return None;
                };
                Some(data.get(*byte_offset..*byte_offset + *byte_length)?.to_vec())
            }
            _ => None,
        }
    }

    pub fn alloc_string_val(&mut self, s: String) -> Result<JsValue, JsError> {
        if s.is_empty() {
            return Ok(JsValue::from_key_id(self.interner.well_known.empty));
        }
        // Intern very short ASCII strings? Keep heap strings dynamic so temporary strings are GC'd!
        match self.heap.alloc_string(s.clone()) {
            Ok(id) => Ok(JsValue::from_str_id(id)),
            Err(_) => {
                self.gc_collect();
                self.heap
                    .alloc_string(s)
                    .map(JsValue::from_str_id)
                    .map_err(|e| JsError::LimitExceeded(e.to_owned()))
            }
        }
    }

    pub fn alloc_error(&mut self, name: &str, message: &str) -> Result<ObjId, JsError> {
        let (proto, custom_name) = match name {
            "Error" => (self.error_proto, false),
            "TypeError" => (self.type_error_proto, false),
            "ReferenceError" => (self.reference_error_proto, false),
            "RangeError" => (self.range_error_proto, false),
            "SyntaxError" => (self.syntax_error_proto, false),
            "URIError" => (self.uri_error_proto, false),
            "EvalError" => (self.eval_error_proto, false),
            _ => (self.error_proto, true),
        };
        let id = self.alloc_object(JsObject::new(
            Some(proto),
            ObjectKind::Error {
                name: name.to_owned(),
                message: message.to_owned(),
            },
        ))?;
        if custom_name {
            let name_val = self.alloc_string_val(name.to_owned())?;
            let name_k = self.interner.well_known.name;
            self.define_own_data(id, name_k, name_val, PropFlags::DATA_NON_ENUM);
        }
        if !message.is_empty() {
            let msg_val = self.alloc_string_val(message.to_owned())?;
            let msg_k = self.interner.well_known.message;
            self.define_own_data(id, msg_k, msg_val, PropFlags::DATA_NON_ENUM);
        }
        Ok(id)
    }

    pub fn alloc_promise(&mut self) -> Result<ObjId, JsError> {
        self.alloc_object(JsObject::new(
            Some(self.promise_proto),
            ObjectKind::Promise(PromiseState::Pending {
                on_fulfilled: Vec::new(),
                on_rejected: Vec::new(),
            }),
        ))
    }

    pub fn alloc_dict_object(&mut self) -> Result<ObjId, JsError> {
        self.alloc_object(JsObject::new_dict(
            Some(self.object_proto),
            ObjectKind::Ordinary,
        ))
    }

    pub fn register_static_fn(
        &mut self,
        name: &str,
        arity: u16,
        tag: u64,
        f: StaticNativeFn,
    ) -> Result<ObjId, JsError> {
        let fn_id = self.native_fns.len() as NativeFnId;
        self.native_fns.push(NativeCallback::Static(f));
        let name_k = self.interner.intern(name);
        self.alloc_object(JsObject::new(
            Some(self.function_proto),
            ObjectKind::NativeFunction {
                fn_id,
                name: name_k,
                arity,
                tag,
                is_constructor: true,
            },
        ))
    }

    /// Register a non-constructable built-in static/prototype method or getter (`is_constructor: false`).
    pub fn register_static_method(
        &mut self,
        name: &str,
        arity: u16,
        tag: u64,
        f: StaticNativeFn,
    ) -> Result<ObjId, JsError> {
        let fn_id = self.native_fns.len() as NativeFnId;
        self.native_fns.push(NativeCallback::Static(f));
        let name_k = self.interner.intern(name);
        self.alloc_object(JsObject::new(
            Some(self.function_proto),
            ObjectKind::NativeFunction {
                fn_id,
                name: name_k,
                arity,
                tag,
                is_constructor: false,
            },
        ))
    }

    /// Register a singleton built-in constructor (e.g. `Object`, `Number`, `Array`) in dictionary
    /// mode so attaching static methods creates zero wasted intermediate Hidden Class shapes.
    pub fn register_static_ctor(
        &mut self,
        name: &str,
        arity: u16,
        tag: u64,
        f: StaticNativeFn,
    ) -> Result<ObjId, JsError> {
        let fn_id = self.native_fns.len() as NativeFnId;
        self.native_fns.push(NativeCallback::Static(f));
        let name_k = self.interner.intern(name);
        self.alloc_object(JsObject::new_dict(
            Some(self.function_proto),
            ObjectKind::NativeFunction {
                fn_id,
                name: name_k,
                arity,
                tag,
                is_constructor: true,
            },
        ))
    }

    pub fn register_native_fn(
        &mut self,
        name: &str,
        arity: u16,
        tag: u64,
        f: BoxedHostFn,
    ) -> Result<ObjId, JsError> {
        let fn_id = self.native_fns.len() as NativeFnId;
        self.native_fns.push(NativeCallback::Boxed(Some(f)));
        let name_k = self.interner.intern(name);
        self.alloc_object(JsObject::new(
            Some(self.function_proto),
            ObjectKind::NativeFunction {
                fn_id,
                name: name_k,
                arity,
                tag,
                is_constructor: true,
            },
        ))
    }

    /// Convenience helper to attach a static native method directly onto a target object/prototype.
    pub fn define_method(
        &mut self,
        target: ObjId,
        name: &str,
        arity: u16,
        f: StaticNativeFn,
    ) -> Result<ObjId, JsError> {
        let fn_obj = self.register_static_method(name, arity, 0, f)?;
        let key = self.interner.intern(name);
        self.define_own_data(
            target,
            key,
            JsValue::from_obj_id(fn_obj),
            PropFlags::DATA_NON_ENUM,
        );
        Ok(fn_obj)
    }

    /// Convenience helper to attach a tagged static native method onto an object (e.g. DOM Element).
    pub fn define_tagged_method(
        &mut self,
        target: ObjId,
        name: &str,
        arity: u16,
        tag: u64,
        f: StaticNativeFn,
    ) -> Result<ObjId, JsError> {
        let fn_obj = self.register_static_method(name, arity, tag, f)?;
        let key = self.interner.intern(name);
        self.define_own_data(
            target,
            key,
            JsValue::from_obj_id(fn_obj),
            PropFlags::DATA_NON_ENUM,
        );
        Ok(fn_obj)
    }

    /// Define a getter/setter accessor property on `target` using static native functions.
    pub fn define_accessor(
        &mut self,
        target: ObjId,
        name: &str,
        tag: u64,
        getter: Option<StaticNativeFn>,
        setter: Option<StaticNativeFn>,
    ) -> Result<(), JsError> {
        let get_id = match getter {
            Some(g) => Some(self.register_static_method(&format!("get {name}"), 0, tag, g)?),
            None => None,
        };
        let set_id = match setter {
            Some(s) => Some(self.register_static_method(&format!("set {name}"), 1, tag, s)?),
            None => None,
        };
        let key = self.interner.intern(name);
        self.heap.set_obj_property(
            target,
            key,
            SlotValue::Accessor {
                get: get_id,
                set: set_id,
            },
            PropFlags::ACCESSOR_DEFAULT,
            true,
        );
        Ok(())
    }

    /// Define a non-enumerable, configurable getter accessor (standard ES2024 prototype getter).
    pub fn define_non_enum_getter(
        &mut self,
        target: ObjId,
        name: &str,
        tag: u64,
        getter: StaticNativeFn,
    ) -> Result<(), JsError> {
        let get_id = self.register_static_method(&format!("get {name}"), 0, tag, getter)?;
        let key = self.interner.intern(name);
        self.heap.set_obj_property(
            target,
            key,
            SlotValue::Accessor {
                get: Some(get_id),
                set: None,
            },
            PropFlags::from_bits(PropFlags::CONFIGURABLE | PropFlags::ACCESSOR),
            true,
        );
        Ok(())
    }

    /// Returns `true` if `val` is a JS constructor (`new` / `Reflect.construct` target).
    pub fn is_constructor(&self, val: JsValue) -> bool {
        let mut cur = val.as_obj_id();
        let mut depth = 0usize;
        while let Some(oid) = cur {
            if depth > 32 {
                return false;
            }
            depth += 1;
            let Some(obj) = self.heap.get_obj(oid) else {
                return false;
            };
            match obj.kind {
                ObjectKind::NativeFunction { is_constructor, .. }
                | ObjectKind::Closure { is_constructor, .. } => return is_constructor,
                ObjectKind::BoundFunction { target, .. } => cur = Some(target),
                _ => return false,
            }
        }
        false
    }

    /// Returns `true` if the currently executing call frame is in strict mode.
    #[inline]
    pub fn is_strict_mode(&self) -> bool {
        self.frames
            .last()
            .and_then(|f| self.heap.protos.get(f.proto_idx as usize))
            .is_some_and(|p| p.strict)
    }

    pub fn define_own_data(&mut self, target: ObjId, key: KeyId, val: JsValue, flags: PropFlags) {
        self.heap
            .set_obj_property(target, key, SlotValue::Data(val), flags, true);
    }

    pub fn set_global(&mut self, name: &str, val: JsValue) {
        let key = self.interner.intern(name);
        self.define_own_data(self.global, key, val, PropFlags::DATA_NON_ENUM);
    }

    pub fn get_global(&mut self, name: &str) -> Result<JsValue, JsError> {
        let key = self.interner.intern(name);
        self.get_property(JsValue::from_obj_id(self.global), key)
    }

    // -----------------------------------------------------------------------
    // Value conversion & ECMAScript coercion helpers
    // -----------------------------------------------------------------------

    #[inline]
    pub fn resolve_str(&self, val: JsValue) -> &str {
        if let Some(sid) = val.as_str_id() {
            self.heap.get_str(sid).unwrap_or("")
        } else if let Some(kid) = val.as_key_id() {
            self.interner.resolve(kid)
        } else {
            ""
        }
    }

    #[inline]
    pub fn is_truthy(&self, val: JsValue) -> bool {
        if val.is_undefined() || val.is_null() || val == JsValue::FALSE || val.is_empty() {
            return false;
        }
        if val == JsValue::TRUE {
            return true;
        }
        if let Some(i) = val.as_i32() {
            return i != 0;
        }
        if let Some(n) = val.as_f64() {
            return n != 0.0 && !n.is_nan();
        }
        if val.is_string() {
            return !self.resolve_str(val).is_empty();
        }
        true // Objects & Symbols are always truthy
    }

    pub fn to_number(&self, val: JsValue) -> f64 {
        if let Some(n) = val.as_f64() {
            return n;
        }
        if val.is_undefined() || val.is_empty() {
            return f64::NAN;
        }
        if val.is_null() {
            return 0.0;
        }
        if let Some(b) = val.as_bool() {
            return if b { 1.0 } else { 0.0 };
        }
        if val.is_string() {
            return parse_js_number(self.resolve_str(val));
        }
        if let Some(oid) = val.as_obj_id() {
            if let Some(obj) = self.heap.get_obj(oid) {
                if let ObjectKind::Array(elems) = &obj.kind {
                    if elems.is_empty() {
                        return 0.0;
                    }
                    if elems.len() == 1 {
                        return self.to_number(elems[0]);
                    }
                }
                if let ObjectKind::Date { timestamp_ms } = &obj.kind {
                    return *timestamp_ms;
                }
            }
        }
        f64::NAN
    }

    pub fn value_to_string(&self, val: JsValue) -> String {
        if val.is_undefined() || val.is_empty() {
            return "undefined".to_owned();
        }
        if val.is_null() {
            return "null".to_owned();
        }
        if let Some(b) = val.as_bool() {
            return if b { "true" } else { "false" }.to_owned();
        }
        if let Some(i) = val.as_i32() {
            return i.to_string();
        }
        if let Some(n) = val.as_f64() {
            return format_js_number(n);
        }
        if val.is_string() {
            return self.resolve_str(val).to_owned();
        }
        if let Some(sym) = val.as_sym_id() {
            let desc = self.heap.get_symbol_desc(sym).unwrap_or("");
            return format!("Symbol({desc})");
        }
        if let Some(oid) = val.as_obj_id() {
            if let Some(obj) = self.heap.get_obj(oid) {
                return match &obj.kind {
                    ObjectKind::Array(elems) => {
                        let mut parts = Vec::with_capacity(elems.len());
                        for &e in elems {
                            if e.is_nullish() {
                                parts.push(String::new());
                            } else {
                                parts.push(self.value_to_string(e));
                            }
                        }
                        parts.join(",")
                    }
                    ObjectKind::TypedArray {
                        kind,
                        buffer,
                        byte_offset,
                        length,
                    } => {
                        let elems = crate::builtins::typed_array::read_all_ta_elements(
                            self,
                            *kind,
                            *buffer,
                            *byte_offset,
                            *length,
                        );
                        elems
                            .into_iter()
                            .map(|e| self.value_to_string(e))
                            .collect::<Vec<_>>()
                            .join(",")
                    }
                    ObjectKind::Closure { proto_idx, .. } => {
                        let name = self
                            .heap
                            .protos
                            .get(*proto_idx as usize)
                            .map(|p| self.interner.resolve(p.name))
                            .unwrap_or("");
                        format!("function {name}() {{ [bytecode] }}")
                    }
                    ObjectKind::NativeFunction { name, .. } => {
                        format!("function {}() {{ [native code] }}", self.interner.resolve(*name))
                    }
                    ObjectKind::BoundFunction { .. } => "function bound() { [native code] }".to_owned(),
                    ObjectKind::RegExp { pattern, flags, .. } => format!("/{pattern}/{flags}"),
                    ObjectKind::Error { name, message } => {
                        if message.is_empty() {
                            name.clone()
                        } else {
                            format!("{name}: {message}")
                        }
                    }
                    ObjectKind::Date { timestamp_ms } => format!("Date({timestamp_ms})"),
                    ObjectKind::Promise(_) => "[object Promise]".to_owned(),
                    ObjectKind::Map { .. } => "[object Map]".to_owned(),
                    ObjectKind::Set { .. } => "[object Set]".to_owned(),
                    ObjectKind::WeakMap { .. } => "[object WeakMap]".to_owned(),
                    ObjectKind::WeakSet { .. } => "[object WeakSet]".to_owned(),
                    _ => "[object Object]".to_owned(),
                };
            }
        }
        "[object Object]".to_owned()
    }

    pub fn value_to_string_with_to_string(&mut self, val: JsValue) -> Result<String, JsError> {
        if let Some(oid) = val.as_obj_id() {
            // Check custom own `toString` method on plain objects
            if let Some(obj) = self.heap.get_obj(oid) {
                if matches!(obj.kind, ObjectKind::Ordinary | ObjectKind::HostObject { .. }) {
                    let ts_key = self.interner.well_known.to_string;
                    if let Some((SlotValue::Data(f), _)) = obj.get_own_entry(ts_key, &self.heap.shapes) {
                        if self.is_callable(f) {
                            let res = self.call_value(f, val, &[])?;
                            return Ok(self.value_to_string(res));
                        }
                    }
                }
            }
        }
        Ok(self.value_to_string(val))
    }

    pub fn value_to_key(&mut self, val: JsValue) -> KeyId {
        if let Some(kid) = val.as_key_id() {
            return kid;
        }
        if let Some(sym) = val.as_sym_id() {
            if sym == self.symbol_iterator {
                return self.interner.well_known.symbol_iterator;
            }
            if sym == self.symbol_to_string_tag {
                return self.interner.well_known.symbol_to_string_tag;
            }
            let s = format!("@@sym_{}", sym.0);
            return self.interner.intern(&s);
        }
        let s = self.value_to_string(val);
        self.interner.intern(&s)
    }

    pub fn is_callable(&self, val: JsValue) -> bool {
        val.as_obj_id()
            .and_then(|id| self.heap.get_obj(id))
            .is_some_and(|o| o.is_callable())
    }

    pub fn typeof_val(&self, val: JsValue) -> &'static str {
        if val.is_undefined() || val.is_empty() {
            "undefined"
        } else if val.is_null() {
            "object"
        } else if val.is_bool() {
            "boolean"
        } else if val.is_number() {
            "number"
        } else if val.is_string() {
            "string"
        } else if val.is_symbol() {
            "symbol"
        } else if let Some(oid) = val.as_obj_id() {
            if self.heap.get_obj(oid).is_some_and(|o| o.is_callable()) {
                "function"
            } else {
                "object"
            }
        } else {
            "undefined"
        }
    }

    pub fn strict_eq(&self, a: JsValue, b: JsValue) -> bool {
        if a.is_number() && b.is_number() {
            let fa = a.as_f64().unwrap_or(f64::NAN);
            let fb = b.as_f64().unwrap_or(f64::NAN);
            return fa == fb; // NaN != NaN, +0 == -0
        }
        if a.is_string() && b.is_string() {
            if a == b {
                return true;
            }
            return self.resolve_str(a) == self.resolve_str(b);
        }
        a == b
    }

    pub fn same_value_zero(&self, a: JsValue, b: JsValue) -> bool {
        if a.is_number() && b.is_number() {
            let fa = a.as_f64().unwrap_or(f64::NAN);
            let fb = b.as_f64().unwrap_or(f64::NAN);
            if fa.is_nan() && fb.is_nan() {
                return true;
            }
            return fa == fb;
        }
        self.strict_eq(a, b)
    }

    pub fn abstract_eq(&self, a: JsValue, b: JsValue) -> bool {
        if a.is_nullish() && b.is_nullish() {
            return true;
        }
        if a.is_nullish() || b.is_nullish() {
            return false;
        }
        if (a.is_number() && b.is_number())
            || (a.is_string() && b.is_string())
            || (a.is_bool() && b.is_bool())
            || (a.is_object() && b.is_object())
            || (a.is_symbol() && b.is_symbol())
        {
            return self.strict_eq(a, b);
        }
        if a.is_bool() {
            let na = JsValue::from_i32(if a == JsValue::TRUE { 1 } else { 0 });
            return self.abstract_eq(na, b);
        }
        if b.is_bool() {
            let nb = JsValue::from_i32(if b == JsValue::TRUE { 1 } else { 0 });
            return self.abstract_eq(a, nb);
        }
        if a.is_number() && b.is_string() {
            let fa = a.as_f64().unwrap_or(f64::NAN);
            let fb = parse_js_number(self.resolve_str(b));
            return fa == fb;
        }
        if a.is_string() && b.is_number() {
            let fa = parse_js_number(self.resolve_str(a));
            let fb = b.as_f64().unwrap_or(f64::NAN);
            return fa == fb;
        }
        false
    }

    // -----------------------------------------------------------------------
    // Property Access (Shapes + Prototypes + Accessors + Proxy Traps)
    // -----------------------------------------------------------------------

    pub fn get_property(&mut self, receiver: JsValue, key: KeyId) -> Result<JsValue, JsError> {
        if receiver.is_nullish() {
            let kname = self.interner.resolve(key).to_owned();
            return Err(JsError::TypeError(format!(
                "Cannot read properties of {} (reading '{kname}')",
                if receiver.is_null() { "null" } else { "undefined" }
            )));
        }

        // Primitive boxing
        if receiver.is_string() {
            let s = self.resolve_str(receiver).to_owned();
            if key == self.interner.well_known.length {
                return Ok(JsValue::from_usize(s.encode_utf16().count()));
            }
            if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                if let Some(ch) = s.chars().nth(idx) {
                    return self.alloc_string_val(ch.to_string());
                }
                return Ok(JsValue::UNDEFINED);
            }
            return self.get_property_on_obj(self.string_proto, receiver, key);
        }
        if receiver.is_number() {
            return self.get_property_on_obj(self.number_proto, receiver, key);
        }
        if receiver.is_bool() {
            return self.get_property_on_obj(self.boolean_proto, receiver, key);
        }
        if receiver.is_symbol() {
            return self.get_property_on_obj(self.object_proto, receiver, key);
        }

        let Some(oid) = receiver.as_obj_id() else {
            return Ok(JsValue::UNDEFINED);
        };
        self.get_property_on_obj(oid, receiver, key)
    }

    pub fn get_property_on_obj(
        &mut self,
        oid: ObjId,
        receiver: JsValue,
        key: KeyId,
    ) -> Result<JsValue, JsError> {
        // Handle Proxy `get` trap first
        if let Some(ObjectKind::Proxy { target, handler }) =
            self.heap.get_obj(oid).map(|o| o.kind.clone())
        {
            let get_k = self.interner.well_known.get;
            let trap = self.get_property_on_obj(handler, JsValue::from_obj_id(handler), get_k)?;
            if self.is_callable(trap) {
                return self.call_value(
                    trap,
                    JsValue::from_obj_id(handler),
                    &[
                        JsValue::from_obj_id(target),
                        JsValue::from_key_id(key),
                        receiver,
                    ],
                );
            }
            return self.get_property_on_obj(target, receiver, key);
        }

        // Handle special built-in virtual properties
        if let Some(obj) = self.heap.get_obj(oid) {
            if key == self.interner.well_known.proto {
                return Ok(obj
                    .prototype
                    .map(JsValue::from_obj_id)
                    .unwrap_or(JsValue::NULL));
            }
            match &obj.kind {
                ObjectKind::Array(elems) => {
                    if key == self.interner.well_known.length {
                        return Ok(JsValue::from_usize(elems.len()));
                    }
                    let ks = self.interner.resolve(key);
                    if let Ok(idx) = ks.parse::<usize>() {
                        return Ok(elems.get(idx).copied().unwrap_or(JsValue::UNDEFINED));
                    }
                }
                ObjectKind::TypedArray {
                    kind,
                    buffer,
                    byte_offset,
                    length,
                } => {
                    let ks = self.interner.resolve(key);
                    if let Ok(idx) = ks.parse::<usize>() {
                        if idx >= *length {
                            return Ok(JsValue::UNDEFINED);
                        }
                        let pos = *byte_offset + idx * kind.elem_size();
                        if let Some(ObjectKind::ArrayBuffer { data }) =
                            self.heap.get_obj(*buffer).map(|o| &o.kind)
                        {
                            return Ok(kind.read_elem(data, pos).unwrap_or(JsValue::UNDEFINED));
                        }
                        return Ok(JsValue::UNDEFINED);
                    }
                }
                ObjectKind::RegExp { pattern, flags, .. } => {
                    if key == self.interner.well_known.source {
                        let p = pattern.clone();
                        return self.alloc_string_val(p);
                    }
                    if key == self.interner.well_known.flags {
                        let f = flags.clone();
                        return self.alloc_string_val(f);
                    }
                }
                ObjectKind::NativeFunction { name, arity, .. } => {
                    if key == self.interner.well_known.name
                        && (obj.fn_deleted_mask & JsObject::FN_DEL_NAME) == 0
                        && obj.get_own_entry(key, &self.heap.shapes).is_none()
                    {
                        return Ok(JsValue::from_key_id(*name));
                    }
                    if key == self.interner.well_known.length
                        && (obj.fn_deleted_mask & JsObject::FN_DEL_LENGTH) == 0
                        && obj.get_own_entry(key, &self.heap.shapes).is_none()
                    {
                        return Ok(JsValue::from_i32(*arity as i32));
                    }
                }
                ObjectKind::Closure {
                    proto_idx,
                    is_constructor,
                    ..
                } => {
                    if key == self.interner.well_known.name
                        && (obj.fn_deleted_mask & JsObject::FN_DEL_NAME) == 0
                        && obj.get_own_entry(key, &self.heap.shapes).is_none()
                    {
                        let fn_name = self.heap.protos[*proto_idx as usize].name;
                        return Ok(JsValue::from_key_id(fn_name));
                    }
                    if key == self.interner.well_known.length
                        && (obj.fn_deleted_mask & JsObject::FN_DEL_LENGTH) == 0
                        && obj.get_own_entry(key, &self.heap.shapes).is_none()
                    {
                        let pc = self.heap.protos[*proto_idx as usize].param_count;
                        return Ok(JsValue::from_i32(pc as i32));
                    }
                    if *is_constructor
                        && key == self.interner.well_known.prototype
                        && obj.get_own_entry(key, &self.heap.shapes).is_none()
                    {
                        let proto_obj = self.alloc_ordinary_object()?;
                        let ctor_k = self.interner.well_known.constructor;
                        self.define_own_data(
                            proto_obj,
                            ctor_k,
                            JsValue::from_obj_id(oid),
                            PropFlags::DATA_NON_ENUM,
                        );
                        self.define_own_data(
                            oid,
                            key,
                            JsValue::from_obj_id(proto_obj),
                            PropFlags::DATA_NON_ENUM,
                        );
                        return Ok(JsValue::from_obj_id(proto_obj));
                    }
                }
                _ => {}
            }
        }

        // Walk prototype chain
        let mut cur = Some(oid);
        let mut depth = 0usize;
        while let Some(cur_id) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            let found = self
                .heap
                .get_obj(cur_id)
                .and_then(|o| o.get_own_entry(key, &self.heap.shapes).map(|(s, _)| s));
            if let Some(slot) = found {
                return match slot {
                    SlotValue::Data(v) => Ok(v),
                    SlotValue::Accessor { get, .. } => {
                        if let Some(getter) = get {
                            self.call_value(JsValue::from_obj_id(getter), receiver, &[])
                        } else {
                            Ok(JsValue::UNDEFINED)
                        }
                    }
                };
            }
            cur = self.heap.get_obj(cur_id).and_then(|o| o.prototype);
        }
        Ok(JsValue::UNDEFINED)
    }

    pub fn set_property(
        &mut self,
        receiver: JsValue,
        key: KeyId,
        val: JsValue,
    ) -> Result<(), JsError> {
        let ok = self.set_property_checked(receiver, key, val)?;
        if !ok && self.is_strict_mode() {
            let kname = self.interner.resolve(key).to_owned();
            return Err(JsError::TypeError(format!(
                "Cannot assign to read-only or non-extensible property '{kname}'"
            )));
        }
        Ok(())
    }

    pub fn set_property_checked(
        &mut self,
        receiver: JsValue,
        key: KeyId,
        val: JsValue,
    ) -> Result<bool, JsError> {
        if receiver.is_nullish() {
            let kname = self.interner.resolve(key).to_owned();
            return Err(JsError::TypeError(format!(
                "Cannot set properties of {} (setting '{kname}')",
                if receiver.is_null() { "null" } else { "undefined" }
            )));
        }
        let Some(oid) = receiver.as_obj_id() else {
            return Ok(false); // Sloppy no-op, strict throws TypeError
        };

        // Proxy `set` trap
        if let Some(ObjectKind::Proxy { target, handler }) =
            self.heap.get_obj(oid).map(|o| o.kind.clone())
        {
            let set_k = self.interner.well_known.set;
            let trap = self.get_property_on_obj(handler, JsValue::from_obj_id(handler), set_k)?;
            if self.is_callable(trap) {
                let res = self.call_value(
                    trap,
                    JsValue::from_obj_id(handler),
                    &[
                        JsValue::from_obj_id(target),
                        JsValue::from_key_id(key),
                        val,
                        receiver,
                    ],
                )?;
                return Ok(self.is_truthy(res));
            }
            return self.set_property_checked(JsValue::from_obj_id(target), key, val);
        }

        // `__proto__` mutation
        if key == self.interner.well_known.proto {
            let new_proto = val.as_obj_id();
            if let Some(obj) = self.heap.get_obj_mut(oid) {
                if val.is_null() || new_proto.is_some() {
                    if !obj.extensible && obj.prototype != new_proto {
                        return Ok(false);
                    }
                    obj.prototype = new_proto;
                }
            }
            self.heap.bump_proto_epoch();
            return Ok(true);
        }

        // Virtual non-writable Function `name`/`length` properties
        if let Some(obj) = self.heap.get_obj(oid) {
            if matches!(
                obj.kind,
                ObjectKind::NativeFunction { .. } | ObjectKind::Closure { .. }
            ) && obj.get_own_entry(key, &self.heap.shapes).is_none()
                && ((key == self.interner.well_known.name
                    && (obj.fn_deleted_mask & JsObject::FN_DEL_NAME) == 0)
                    || (key == self.interner.well_known.length
                        && (obj.fn_deleted_mask & JsObject::FN_DEL_LENGTH) == 0))
            {
                return Ok(false);
            }
        }

        // TypedArray numeric index writes
        let ta_target = self.heap.get_obj(oid).and_then(|o| match o.kind {
            ObjectKind::TypedArray {
                kind,
                buffer,
                byte_offset,
                length,
            } => Some((kind, buffer, byte_offset, length)),
            _ => None,
        });
        if let Some((kind, buffer, byte_offset, length)) = ta_target {
            if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                if idx < length {
                    let n = self.to_number(val);
                    let pos = byte_offset + idx * kind.elem_size();
                    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
                        self.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
                    {
                        kind.write_elem(data, pos, n);
                    }
                }
                return Ok(true);
            }
        }

        // Array index & `.length` fast-path
        if let Some(obj) = self.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                if key == self.interner.well_known.length {
                    let n = val.as_f64().unwrap_or(0.0);
                    let new_len = if n >= 0.0 && n.is_finite() {
                        (n as usize).min(1_000_000)
                    } else {
                        return Err(JsError::RangeError("Invalid array length".into()));
                    };
                    elems.resize(new_len, JsValue::UNDEFINED);
                    return Ok(true);
                }
                let ks = self.interner.resolve(key);
                if let Ok(idx) = ks.parse::<usize>() {
                    if idx < 1_000_000 {
                        if idx >= elems.len() {
                            if !obj.extensible {
                                return Ok(false);
                            }
                            elems.resize(idx + 1, JsValue::UNDEFINED);
                        }
                        elems[idx] = val;
                        return Ok(true);
                    }
                }
            }
        }

        // Check for setter accessor or non-writable data property on own or prototype chain
        let mut cur = Some(oid);
        let mut depth = 0usize;
        while let Some(cur_id) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            let entry = self
                .heap
                .get_obj(cur_id)
                .and_then(|o| o.get_own_entry(key, &self.heap.shapes));
            if let Some((slot, flags)) = entry {
                if let SlotValue::Accessor { set, .. } = slot {
                    if let Some(setter) = set {
                        self.call_value(JsValue::from_obj_id(setter), receiver, &[val])?;
                        return Ok(true);
                    }
                    return Ok(false); // Getter-only accessor
                }
                if !flags.writable() {
                    return Ok(false);
                }
                if cur_id == oid {
                    break; // Own writable data property -> write below
                }
                break; // Inherited writable data property -> shadow on receiver below
            }
            cur = self.heap.get_obj(cur_id).and_then(|o| o.prototype);
        }

        Ok(self.heap.set_obj_property(
            oid,
            key,
            SlotValue::Data(val),
            PropFlags::DATA_DEFAULT,
            false,
        ))
    }

    pub fn has_property(&mut self, obj_val: JsValue, key: KeyId) -> Result<bool, JsError> {
        let Some(oid) = obj_val.as_obj_id() else {
            return Err(JsError::TypeError(
                "Cannot use 'in' operator to search non-object".into(),
            ));
        };
        if let Some(ObjectKind::Proxy { target, handler }) =
            self.heap.get_obj(oid).map(|o| o.kind.clone())
        {
            let has_k = self.interner.well_known.has;
            let trap = self.get_property_on_obj(handler, JsValue::from_obj_id(handler), has_k)?;
            if self.is_callable(trap) {
                let res = self.call_value(
                    trap,
                    JsValue::from_obj_id(handler),
                    &[JsValue::from_obj_id(target), JsValue::from_key_id(key)],
                )?;
                return Ok(self.is_truthy(res));
            }
            return self.has_property(JsValue::from_obj_id(target), key);
        }

        let mut cur = Some(oid);
        let mut depth = 0usize;
        while let Some(cid) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            if let Some(obj) = self.heap.get_obj(cid) {
                match &obj.kind {
                    ObjectKind::Array(elems) => {
                        if key == self.interner.well_known.length {
                            return Ok(true);
                        }
                        if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                            if idx < elems.len() {
                                return Ok(true);
                            }
                        }
                    }
                    ObjectKind::TypedArray { length, .. } => {
                        if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                            if idx < *length {
                                return Ok(true);
                            }
                        }
                    }
                    ObjectKind::NativeFunction { .. } | ObjectKind::Closure { .. }
                        if (key == self.interner.well_known.name
                            && (obj.fn_deleted_mask & JsObject::FN_DEL_NAME) == 0)
                            || (key == self.interner.well_known.length
                                && (obj.fn_deleted_mask & JsObject::FN_DEL_LENGTH) == 0) =>
                    {
                        return Ok(true);
                    }
                    _ => {}
                }
                if obj.get_own_entry(key, &self.heap.shapes).is_some() {
                    return Ok(true);
                }
                cur = obj.prototype;
            } else {
                break;
            }
        }
        Ok(false)
    }

    pub fn delete_property(&mut self, obj_val: JsValue, key: KeyId) -> Result<bool, JsError> {
        let Some(oid) = obj_val.as_obj_id() else {
            return Ok(true);
        };
        if let Some(ObjectKind::Proxy { target, handler }) =
            self.heap.get_obj(oid).map(|o| o.kind.clone())
        {
            let del_k = self.interner.well_known.delete_property;
            let trap = self.get_property_on_obj(handler, JsValue::from_obj_id(handler), del_k)?;
            if self.is_callable(trap) {
                let res = self.call_value(
                    trap,
                    JsValue::from_obj_id(handler),
                    &[JsValue::from_obj_id(target), JsValue::from_key_id(key)],
                )?;
                return Ok(self.is_truthy(res));
            }
            return self.delete_property(JsValue::from_obj_id(target), key);
        }
        // Check virtual own properties on Array, TypedArray, Function
        let has_real_own = self
            .heap
            .get_obj(oid)
            .is_some_and(|o| o.get_own_entry(key, &self.heap.shapes).is_some());
        if let Some(obj) = self.heap.get_obj_mut(oid) {
            match &mut obj.kind {
                ObjectKind::Array(ref mut elems) => {
                    if key == self.interner.well_known.length {
                        return Ok(false); // Array.length is non-configurable
                    }
                    if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                        if idx < elems.len() {
                            elems[idx] = JsValue::UNDEFINED;
                            return Ok(true);
                        }
                    }
                }
                ObjectKind::TypedArray { length, .. } => {
                    if let Ok(idx) = self.interner.resolve(key).parse::<usize>() {
                        if idx < *length {
                            return Ok(false); // TypedArray indices cannot be deleted
                        }
                    }
                }
                ObjectKind::NativeFunction { .. } | ObjectKind::Closure { .. } if !has_real_own => {
                    if key == self.interner.well_known.name {
                        obj.fn_deleted_mask |= JsObject::FN_DEL_NAME;
                        return Ok(true);
                    }
                    if key == self.interner.well_known.length {
                        obj.fn_deleted_mask |= JsObject::FN_DEL_LENGTH;
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        Ok(self.heap.delete_obj_property(oid, key))
    }

    // -----------------------------------------------------------------------
    // Function Calling, Construction, Promises & Microtasks
    // -----------------------------------------------------------------------

    /// Invoke any callable `JsValue` (JS closure, native function, or bound function).
    pub fn call_value(
        &mut self,
        callee: JsValue,
        this_val: JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.call_internal(callee, this_val, args, false)
    }

    /// Invoke a constructor (`new Ctor(...args)`).
    pub fn construct_value(
        &mut self,
        callee: JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(callee_id) = callee.as_obj_id() else {
            return Err(JsError::TypeError("Value is not a constructor".into()));
        };
        let kind = self
            .heap
            .get_obj(callee_id)
            .map(|o| o.kind.clone())
            .ok_or_else(|| JsError::TypeError("Value is not a constructor".into()))?;

        match kind {
            ObjectKind::NativeFunction {
                is_constructor: true,
                ..
            } => {
                // Native constructors (Array, Map, Set, Promise, Date, RegExp, Error, Proxy, Object, etc.)
                let proto_k = self.interner.well_known.prototype;
                let proto_val = self.get_property_on_obj(callee_id, callee, proto_k)?;
                let inst_proto = proto_val.as_obj_id().or(Some(self.object_proto));
                let instance = self.alloc_object(JsObject::new(inst_proto, ObjectKind::Ordinary))?;
                let res = self.call_internal(callee, JsValue::from_obj_id(instance), args, true)?;
                if res.is_object() {
                    Ok(res)
                } else {
                    Ok(JsValue::from_obj_id(instance))
                }
            }
            ObjectKind::Closure {
                is_constructor: true,
                ..
            } => {
                let proto_k = self.interner.well_known.prototype;
                let proto_val = self.get_property_on_obj(callee_id, callee, proto_k)?;
                let inst_proto = proto_val.as_obj_id().or(Some(self.object_proto));
                let instance = self.alloc_object(JsObject::new(inst_proto, ObjectKind::Ordinary))?;
                let res = self.call_internal(callee, JsValue::from_obj_id(instance), args, true)?;
                if res.is_object() {
                    Ok(res)
                } else {
                    Ok(JsValue::from_obj_id(instance))
                }
            }
            ObjectKind::BoundFunction {
                target,
                bound_args,
                ..
            } => {
                let mut combined = bound_args;
                combined.extend_from_slice(args);
                self.construct_value(JsValue::from_obj_id(target), &combined)
            }
            _ => Err(JsError::TypeError("Value is not a constructor".into())),
        }
    }

    fn call_internal(
        &mut self,
        callee: JsValue,
        this_val: JsValue,
        args: &[JsValue],
        is_construct: bool,
    ) -> Result<JsValue, JsError> {
        let Some(callee_id) = callee.as_obj_id() else {
            return Err(JsError::TypeError(format!(
                "'{}' is not a function",
                self.value_to_string(callee)
            )));
        };
        if self.frames.len() >= self.limits.max_call_depth {
            return Err(JsError::LimitExceeded(
                "Maximum call stack size exceeded".into(),
            ));
        }

        let kind = self
            .heap
            .get_obj(callee_id)
            .map(|o| o.kind.clone())
            .ok_or_else(|| JsError::TypeError("Callee is not a function".into()))?;

        match kind {
            ObjectKind::NativeFunction { fn_id, tag, .. } => {
                self.invoke_native(fn_id, this_val, args, tag)
            }
            ObjectKind::BoundFunction {
                target,
                bound_this,
                bound_args,
            } => {
                let mut combined = bound_args;
                combined.extend_from_slice(args);
                let eff_this = if is_construct { this_val } else { bound_this };
                self.call_internal(JsValue::from_obj_id(target), eff_this, &combined, is_construct)
            }
            ObjectKind::Closure {
                proto_idx,
                lexical_this,
                is_async,
                ..
            } => {
                let eff_this = if let Some(lt) = lexical_this {
                    lt
                } else if this_val.is_nullish() {
                    JsValue::from_obj_id(self.global)
                } else {
                    this_val
                };
                if is_async {
                    let prom = self.alloc_promise()?;
                    let res = self.run_closure_frame(
                        proto_idx,
                        Some(callee_id),
                        eff_this,
                        args,
                        false,
                    );
                    match res {
                        Ok(val) => {
                            self.settle_promise(prom, false, val)?;
                        }
                        Err(JsError::LimitExceeded(msg)) => {
                            return Err(JsError::LimitExceeded(msg));
                        }
                        Err(err) => {
                            let reason = self.error_to_js_value(err)?;
                            self.settle_promise(prom, true, reason)?;
                        }
                    }
                    Ok(JsValue::from_obj_id(prom))
                } else {
                    self.run_closure_frame(
                        proto_idx,
                        Some(callee_id),
                        eff_this,
                        args,
                        is_construct,
                    )
                }
            }
            _ => Err(JsError::TypeError(format!(
                "'{}' is not a function",
                self.value_to_string(callee)
            ))),
        }
    }

    fn invoke_native(
        &mut self,
        fn_id: NativeFnId,
        this_val: JsValue,
        args: &[JsValue],
        tag: u64,
    ) -> Result<JsValue, JsError> {
        let idx = fn_id as usize;
        if idx >= self.native_fns.len() {
            return Err(JsError::RuntimeError("Invalid native function ID".into()));
        }
        match &mut self.native_fns[idx] {
            NativeCallback::Static(f) => {
                let func = *f;
                func(self, this_val, args, tag)
            }
            NativeCallback::Boxed(slot) => {
                let mut cb = slot.take().ok_or_else(|| {
                    JsError::RuntimeError("Re-entrant boxed host callback".into())
                })?;
                let res = cb(self, this_val, args, tag);
                if let NativeCallback::Boxed(slot_back) = &mut self.native_fns[idx] {
                    *slot_back = Some(cb);
                }
                res
            }
        }
    }

    pub fn settle_promise(
        &mut self,
        promise_id: ObjId,
        is_reject: bool,
        value: JsValue,
    ) -> Result<(), JsError> {
        // Unwrap nested thenable/Promise when fulfilling
        if !is_reject {
            if let Some(other_id) = value.as_obj_id() {
                if other_id != promise_id {
                    if let Some(ObjectKind::Promise(st)) =
                        self.heap.get_obj(other_id).map(|o| o.kind.clone())
                    {
                        match st {
                            PromiseState::Fulfilled(inner) => {
                                return self.settle_promise(promise_id, false, inner);
                            }
                            PromiseState::Rejected(reason) => {
                                return self.settle_promise(promise_id, true, reason);
                            }
                            PromiseState::Pending { .. } => {
                                if let Some(obj) = self.heap.get_obj_mut(other_id) {
                                    if let ObjectKind::Promise(PromiseState::Pending {
                                        ref mut on_fulfilled,
                                        ref mut on_rejected,
                                    }) = obj.kind
                                    {
                                        on_fulfilled.push((None, promise_id));
                                        on_rejected.push((None, promise_id));
                                    }
                                }
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }

        let reactions = if let Some(obj) = self.heap.get_obj_mut(promise_id) {
            if let ObjectKind::Promise(ref mut state) = obj.kind {
                if let PromiseState::Pending {
                    on_fulfilled,
                    on_rejected,
                } = state
                {
                    let list = if is_reject {
                        std::mem::take(on_rejected)
                    } else {
                        std::mem::take(on_fulfilled)
                    };
                    *state = if is_reject {
                        PromiseState::Rejected(value)
                    } else {
                        PromiseState::Fulfilled(value)
                    };
                    list
                } else {
                    return Ok(()); // Already settled
                }
            } else {
                return Ok(());
            }
        } else {
            return Ok(());
        };

        for (cb, child_promise) in reactions {
            self.microtasks.push_back(Microtask::PromiseReaction {
                callback: cb,
                child_promise,
                is_reject,
                value,
            });
        }
        Ok(())
    }

    pub fn enqueue_microtask_cb(&mut self, cb: ObjId) {
        self.microtasks.push_back(Microtask::Callback(cb));
    }

    pub fn promise_then(
        &mut self,
        promise_id: ObjId,
        on_fulfill: Option<ObjId>,
        on_reject: Option<ObjId>,
    ) -> Result<ObjId, JsError> {
        let child = self.alloc_promise()?;
        let state_snap = self
            .heap
            .get_obj(promise_id)
            .and_then(|o| match &o.kind {
                ObjectKind::Promise(s) => Some(s.clone()),
                _ => None,
            });

        match state_snap {
            Some(PromiseState::Fulfilled(v)) => {
                self.microtasks.push_back(Microtask::PromiseReaction {
                    callback: on_fulfill,
                    child_promise: child,
                    is_reject: false,
                    value: v,
                });
            }
            Some(PromiseState::Rejected(r)) => {
                self.microtasks.push_back(Microtask::PromiseReaction {
                    callback: on_reject,
                    child_promise: child,
                    is_reject: true,
                    value: r,
                });
            }
            Some(PromiseState::Pending { .. }) => {
                if let Some(obj) = self.heap.get_obj_mut(promise_id) {
                    if let ObjectKind::Promise(PromiseState::Pending {
                        ref mut on_fulfilled,
                        ref mut on_rejected,
                    }) = obj.kind
                    {
                        on_fulfilled.push((on_fulfill, child));
                        on_rejected.push((on_reject, child));
                    }
                }
            }
            None => {}
        }
        Ok(child)
    }

    pub fn drain_microtasks(&mut self) -> Result<(), JsError> {
        let mut steps = 0usize;
        while let Some(task) = self.microtasks.pop_front() {
            steps += 1;
            if steps > 50_000 {
                return Err(JsError::LimitExceeded(
                    "Microtask queue limit exceeded".into(),
                ));
            }
            match task {
                Microtask::Callback(cb) => {
                    self.call_value(JsValue::from_obj_id(cb), JsValue::UNDEFINED, &[])?;
                }
                Microtask::PromiseReaction {
                    callback,
                    child_promise,
                    is_reject,
                    value,
                } => {
                    if let Some(cb) = callback {
                        match self.call_value(JsValue::from_obj_id(cb), JsValue::UNDEFINED, &[value]) {
                            Ok(next_val) => {
                                self.settle_promise(child_promise, false, next_val)?;
                            }
                            Err(JsError::LimitExceeded(m)) => {
                                return Err(JsError::LimitExceeded(m));
                            }
                            Err(err) => {
                                let reason = self.error_to_js_value(err)?;
                                self.settle_promise(child_promise, true, reason)?;
                            }
                        }
                    } else {
                        self.settle_promise(child_promise, is_reject, value)?;
                    }
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Bytecode Execution Engine
    // -----------------------------------------------------------------------

    fn run_script_proto(&mut self, proto_idx: u32) -> Result<JsValue, JsError> {
        let global = JsValue::from_obj_id(self.global);
        self.run_closure_frame(proto_idx, None, global, &[], false)
    }

    fn run_closure_frame(
        &mut self,
        proto_idx: u32,
        closure_obj: Option<ObjId>,
        this_val: JsValue,
        args: &[JsValue],
        is_construct: bool,
    ) -> Result<JsValue, JsError> {
        let (local_count, param_count) = {
            let p = self
                .heap
                .protos
                .get(proto_idx as usize)
                .ok_or_else(|| JsError::RuntimeError("Invalid FunctionProto index".into()))?;
            (p.local_count as usize, p.param_count as usize)
        };

        let base = self.stack.len();
        if base + local_count + 16 > self.limits.max_stack_size {
            return Err(JsError::LimitExceeded("VM operand stack overflow".into()));
        }
        self.stack.resize(base + local_count, JsValue::UNDEFINED);
        let copy_len = param_count.min(args.len()).min(local_count);
        self.stack[base..base + copy_len].copy_from_slice(&args[..copy_len]);

        let target_depth = self.frames.len();
        self.frames.push(CallFrame {
            proto_idx,
            pc: 0,
            base,
            local_count,
            this_val,
            closure_obj,
            args: args.to_vec(),
            is_construct,
            pending_exception: None,
        });

        let res = self.execute_until_depth(target_depth);
        if res.is_err() {
            // Unwind any remaining frames down to `target_depth` cleanly.
            while self.frames.len() > target_depth {
                let f = self.frames.pop().unwrap();
                self.close_upvalues_from(f.base);
                self.stack.truncate(f.base);
            }
        }
        res
    }

    fn close_upvalues_from(&mut self, min_slot: usize) {
        let mut i = 0;
        while i < self.open_upvalues.len() {
            let uid = self.open_upvalues[i];
            let slot_opt = self.heap.get_upvalue(uid).and_then(|u| u.open_stack_slot);
            if let Some(slot) = slot_opt {
                if slot >= min_slot {
                    let val = self.stack.get(slot).copied().unwrap_or(JsValue::UNDEFINED);
                    if let Some(cell) = self.heap.get_upvalue_mut(uid) {
                        cell.value = val;
                        cell.open_stack_slot = None;
                    }
                    self.open_upvalues.swap_remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    fn close_upvalue_at(&mut self, abs_slot: usize) {
        let mut i = 0;
        while i < self.open_upvalues.len() {
            let uid = self.open_upvalues[i];
            if self.heap.get_upvalue(uid).and_then(|u| u.open_stack_slot) == Some(abs_slot) {
                let val = self
                    .stack
                    .get(abs_slot)
                    .copied()
                    .unwrap_or(JsValue::UNDEFINED);
                if let Some(cell) = self.heap.get_upvalue_mut(uid) {
                    cell.value = val;
                    cell.open_stack_slot = None;
                }
                self.open_upvalues.swap_remove(i);
                continue;
            }
            i += 1;
        }
    }

    fn capture_upvalue(&mut self, abs_slot: usize) -> UpvalueId {
        for &uid in &self.open_upvalues {
            if self.heap.get_upvalue(uid).and_then(|u| u.open_stack_slot) == Some(abs_slot) {
                return uid;
            }
        }
        let val = self
            .stack
            .get(abs_slot)
            .copied()
            .unwrap_or(JsValue::UNDEFINED);
        let uid = self.heap.alloc_upvalue(UpvalueCell {
            value: val,
            open_stack_slot: Some(abs_slot),
        });
        self.open_upvalues.push(uid);
        uid
    }

    pub fn error_to_js_value(&mut self, err: JsError) -> Result<JsValue, JsError> {
        match err {
            JsError::Thrown(v) => Ok(v),
            JsError::TypeError(m) => Ok(JsValue::from_obj_id(self.alloc_error("TypeError", &m)?)),
            JsError::ReferenceError(m) => {
                Ok(JsValue::from_obj_id(self.alloc_error("ReferenceError", &m)?))
            }
            JsError::RangeError(m) => Ok(JsValue::from_obj_id(self.alloc_error("RangeError", &m)?)),
            JsError::SyntaxError(m) => {
                Ok(JsValue::from_obj_id(self.alloc_error("SyntaxError", &m)?))
            }
            JsError::RuntimeError(m) => Ok(JsValue::from_obj_id(self.alloc_error("Error", &m)?)),
            JsError::LimitExceeded(m) => Err(JsError::LimitExceeded(m)),
        }
    }

    fn handle_exception(&mut self, err: JsError, target_depth: usize) -> Result<bool, JsError> {
        if let JsError::LimitExceeded(m) = err {
            return Err(JsError::LimitExceeded(m));
        }
        let exc_val = self.error_to_js_value(err)?;

        while self.frames.len() > target_depth {
            let (proto_idx, pc, base, local_count) = {
                let f = self.frames.last().unwrap();
                (f.proto_idx, f.pc, f.base, f.local_count)
            };
            let throw_pc = pc.saturating_sub(1) as u32;
            // Find innermost matching ExceptionHandler covering `throw_pc`.
            let handler = self.heap.protos[proto_idx as usize]
                .handlers
                .iter()
                .filter(|h| throw_pc >= h.try_start && throw_pc < h.try_end)
                .min_by_key(|h| h.try_end - h.try_start)
                .copied();

            if let Some(h) = handler {
                self.stack.truncate(base + local_count);
                if let Some(catch_pc) = h.catch_pc {
                    self.frames.last_mut().unwrap().pc = catch_pc as usize;
                    self.stack.push(exc_val);
                    return Ok(true);
                } else if let Some(finally_pc) = h.finally_pc {
                    let frame = self.frames.last_mut().unwrap();
                    frame.pending_exception = Some(exc_val);
                    frame.pc = finally_pc as usize;
                    return Ok(true);
                }
            }

            // No handler in this frame -> pop frame and propagate up!
            let f = self.frames.pop().unwrap();
            self.close_upvalues_from(f.base);
            self.stack.truncate(f.base);
        }

        Err(JsError::Thrown(exc_val))
    }

    #[inline]
    fn pop(&mut self) -> Result<JsValue, JsError> {
        self.stack
            .pop()
            .ok_or_else(|| JsError::RuntimeError("VM stack underflow".into()))
    }

    #[inline]
    fn push(&mut self, val: JsValue) -> Result<(), JsError> {
        if self.stack.len() >= self.limits.max_stack_size {
            return Err(JsError::LimitExceeded("VM operand stack overflow".into()));
        }
        self.stack.push(val);
        Ok(())
    }

    fn execute_until_depth(&mut self, target_depth: usize) -> Result<JsValue, JsError> {
        loop {
            if self.frames.len() <= target_depth {
                return Ok(JsValue::UNDEFINED);
            }
            self.instruction_count += 1;
            if self.instruction_count > self.limits.max_instructions {
                return Err(JsError::LimitExceeded(
                    "Instruction execution limit exceeded".into(),
                ));
            }

            let (proto_idx, pc, base) = {
                let f = self.frames.last_mut().unwrap();
                let cur_pc = f.pc;
                f.pc += 1;
                (f.proto_idx, cur_pc, f.base)
            };

            let op = match self.heap.protos[proto_idx as usize].ops.get(pc) {
                Some(&op) => op,
                None => Op::Return,
            };

            match self.step_op(op, proto_idx, base, target_depth) {
                Ok(Some(ret_val)) => return Ok(ret_val),
                Ok(None) => {}
                Err(err) => {
                    self.handle_exception(err, target_depth)?;
                }
            }
        }
    }

    #[inline]
    fn step_op(
        &mut self,
        op: Op,
        proto_idx: u32,
        base: usize,
        target_depth: usize,
    ) -> Result<Option<JsValue>, JsError> {
        match op {
            Op::Const(idx) => {
                let v = self.heap.protos[proto_idx as usize].constants[idx as usize];
                self.push(v)?;
            }
            Op::Undefined => self.push(JsValue::UNDEFINED)?,
            Op::Null => self.push(JsValue::NULL)?,
            Op::True => self.push(JsValue::TRUE)?,
            Op::False => self.push(JsValue::FALSE)?,
            Op::Empty => self.push(JsValue::EMPTY)?,
            Op::Int(n) => self.push(JsValue::from_i32(n))?,

            Op::Pop => {
                self.pop()?;
            }
            Op::Dup => {
                let v = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("Dup on empty stack".into()))?;
                self.push(v)?;
            }
            Op::Dup2 => {
                let len = self.stack.len();
                if len < 2 {
                    return Err(JsError::RuntimeError("Dup2 stack underflow".into()));
                }
                let a = self.stack[len - 2];
                let b = self.stack[len - 1];
                self.push(a)?;
                self.push(b)?;
            }
            Op::Swap => {
                let len = self.stack.len();
                if len < 2 {
                    return Err(JsError::RuntimeError("Swap stack underflow".into()));
                }
                self.stack.swap(len - 1, len - 2);
            }
            Op::Peek(depth) => {
                let len = self.stack.len();
                let idx = len
                    .checked_sub(1 + depth as usize)
                    .ok_or_else(|| JsError::RuntimeError("Peek underflow".into()))?;
                let v = self.stack[idx];
                self.push(v)?;
            }

            Op::GetLocal(slot) => {
                let v = self.stack[base + slot as usize];
                self.push(v)?;
            }
            Op::GetLocalTdz(slot) => {
                let v = self.stack[base + slot as usize];
                if v.is_empty() {
                    return Err(JsError::ReferenceError(
                        "Cannot access lexical variable before initialization".into(),
                    ));
                }
                self.push(v)?;
            }
            Op::SetLocal(slot) => {
                let v = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("SetLocal underflow".into()))?;
                self.stack[base + slot as usize] = v;
            }
            Op::GetUpvalue(uv_idx) => {
                let uid = self.current_upvalue_id(uv_idx)?;
                let val = match self.heap.get_upvalue(uid) {
                    Some(cell) => match cell.open_stack_slot {
                        Some(slot) => self.stack[slot],
                        None => cell.value,
                    },
                    None => JsValue::UNDEFINED,
                };
                self.push(val)?;
            }
            Op::SetUpvalue(uv_idx) => {
                let v = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("SetUpvalue underflow".into()))?;
                let uid = self.current_upvalue_id(uv_idx)?;
                let open_slot = self.heap.get_upvalue(uid).and_then(|c| c.open_stack_slot);
                if let Some(slot) = open_slot {
                    self.stack[slot] = v;
                } else if let Some(cell) = self.heap.get_upvalue_mut(uid) {
                    cell.value = v;
                }
            }
            Op::CloseUpvalue(slot) => {
                self.close_upvalue_at(base + slot as usize);
            }
            Op::GetGlobal(key) => {
                let has = self.has_property(JsValue::from_obj_id(self.global), key)?;
                if !has {
                    let name = self.interner.resolve(key).to_owned();
                    return Err(JsError::ReferenceError(format!("{name} is not defined")));
                }
                let val = self.get_property_on_obj(
                    self.global,
                    JsValue::from_obj_id(self.global),
                    key,
                )?;
                self.push(val)?;
            }
            Op::GetGlobalTypeof(key) => {
                let val = self.get_property_on_obj(
                    self.global,
                    JsValue::from_obj_id(self.global),
                    key,
                )?;
                self.push(val)?;
            }
            Op::SetGlobal(key) => {
                let v = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("SetGlobal underflow".into()))?;
                if self.is_strict_mode()
                    && !self.has_property(JsValue::from_obj_id(self.global), key)?
                {
                    let name = self.interner.resolve(key).to_owned();
                    return Err(JsError::ReferenceError(format!("{name} is not defined")));
                }
                self.set_property(JsValue::from_obj_id(self.global), key, v)?;
            }
            Op::DefGlobalVar(key) => {
                let exists = self
                    .heap
                    .get_obj(self.global)
                    .is_some_and(|o| o.get_own_entry(key, &self.heap.shapes).is_some());
                if !exists {
                    self.define_own_data(
                        self.global,
                        key,
                        JsValue::UNDEFINED,
                        PropFlags::DATA_DEFAULT,
                    );
                }
            }
            Op::GetThis => {
                let tv = self.frames.last().unwrap().this_val;
                self.push(tv)?;
            }
            Op::GetArguments => {
                let args_copy = self.frames.last().unwrap().args.clone();
                let arr = self.alloc_array(args_copy)?;
                self.push(arr)?;
            }

            Op::NewObject => {
                let oid = self.alloc_ordinary_object()?;
                self.push(JsValue::from_obj_id(oid))?;
            }
            Op::NewArray(count) => {
                let c = count as usize;
                let start = self
                    .stack
                    .len()
                    .checked_sub(c)
                    .ok_or_else(|| JsError::RuntimeError("NewArray underflow".into()))?;
                let elems: Vec<JsValue> = self.stack.drain(start..).collect();
                let arr = self.alloc_array(elems)?;
                self.push(arr)?;
            }
            Op::ArrayPush => {
                let val = self.pop()?;
                let arr_val = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("ArrayPush underflow".into()))?;
                if let Some(oid) = arr_val.as_obj_id() {
                    if let Some(obj) = self.heap.get_obj_mut(oid) {
                        if let ObjectKind::Array(ref mut elems) = obj.kind {
                            elems.push(val);
                        }
                    }
                }
            }
            Op::ArraySpread => {
                let iterable = self.pop()?;
                let items = self.collect_iterable(iterable)?;
                let arr_val = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("ArraySpread underflow".into()))?;
                if let Some(oid) = arr_val.as_obj_id() {
                    if let Some(obj) = self.heap.get_obj_mut(oid) {
                        if let ObjectKind::Array(ref mut elems) = obj.kind {
                            elems.extend(items);
                        }
                    }
                }
            }
            Op::ObjectSpread => {
                let src = self.pop()?;
                let dst = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("ObjectSpread underflow".into()))?;
                if let (Some(dst_id), Some(src_id)) = (dst.as_obj_id(), src.as_obj_id()) {
                    let keys = self
                        .heap
                        .get_obj(src_id)
                        .map(|o| o.own_keys(&self.heap.shapes, true))
                        .unwrap_or_default();
                    for k in keys {
                        let v = self.get_property_on_obj(src_id, src, k)?;
                        self.define_own_data(dst_id, k, v, PropFlags::DATA_DEFAULT);
                    }
                }
            }
            Op::GetProp { key, ic } => {
                let recv = self.pop()?;
                let val = self.get_prop_ic(recv, key, proto_idx, ic as usize)?;
                self.push(val)?;
            }
            Op::SetProp { key, ic } => {
                let val = self.pop()?;
                let recv = self.pop()?;
                self.set_prop_ic(recv, key, val, proto_idx, ic as usize)?;
                self.push(val)?;
            }
            Op::DefineDataProp(key) | Op::DefineMethodProp(key) => {
                let is_method = matches!(op, Op::DefineMethodProp(_));
                let val = self.pop()?;
                let target = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("DefineDataProp underflow".into()))?;
                if let Some(tid) = target.as_obj_id() {
                    // Wire `home_object` on class/object methods so `super.prop` works!
                    if let Some(fid) = val.as_obj_id() {
                        if let Some(fobj) = self.heap.get_obj_mut(fid) {
                            if let ObjectKind::Closure {
                                ref mut home_object,
                                ..
                            } = fobj.kind
                            {
                                if home_object.is_none() {
                                    *home_object = Some(tid);
                                }
                            }
                        }
                    }
                    let flags = if is_method {
                        PropFlags::DATA_NON_ENUM
                    } else {
                        PropFlags::DATA_DEFAULT
                    };
                    self.define_own_data(tid, key, val, flags);
                }
            }
            Op::DefineAccessorProp {
                key,
                is_getter,
                enumerable,
            } => {
                let fn_val = self.pop()?;
                let target = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("DefineAccessorProp underflow".into()))?;
                if let (Some(tid), Some(fid)) = (target.as_obj_id(), fn_val.as_obj_id()) {
                    if let Some(fobj) = self.heap.get_obj_mut(fid) {
                        if let ObjectKind::Closure {
                            ref mut home_object,
                            ..
                        } = fobj.kind
                        {
                            *home_object = Some(tid);
                        }
                    }
                    let existing = self
                        .heap
                        .get_obj(tid)
                        .and_then(|o| o.get_own_entry(key, &self.heap.shapes))
                        .map(|(s, _)| s);
                    let (get, set) = match existing {
                        Some(SlotValue::Accessor { get, set }) => {
                            if is_getter {
                                (Some(fid), set)
                            } else {
                                (get, Some(fid))
                            }
                        }
                        _ => {
                            if is_getter {
                                (Some(fid), None)
                            } else {
                                (None, Some(fid))
                            }
                        }
                    };
                    let flags = if enumerable {
                        PropFlags::ACCESSOR_DEFAULT
                    } else {
                        PropFlags::from_bits(PropFlags::CONFIGURABLE | PropFlags::ACCESSOR)
                    };
                    self.heap.set_obj_property(
                        tid,
                        key,
                        SlotValue::Accessor { get, set },
                        flags,
                        true,
                    );
                }
            }
            Op::GetElem => {
                let idx_val = self.pop()?;
                let recv = self.pop()?;
                let val = self.get_elem_fast(recv, idx_val)?;
                self.push(val)?;
            }
            Op::SetElem => {
                let val = self.pop()?;
                let idx_val = self.pop()?;
                let recv = self.pop()?;
                self.set_elem_fast(recv, idx_val, val)?;
                self.push(val)?;
            }
            Op::DefineComputedProp | Op::DefineComputedMethodProp => {
                let is_method = matches!(op, Op::DefineComputedMethodProp);
                let val = self.pop()?;
                let key_val = self.pop()?;
                let target = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("DefineComputedProp underflow".into()))?;
                let key = self.value_to_key(key_val);
                if let Some(tid) = target.as_obj_id() {
                    if let Some(fid) = val.as_obj_id() {
                        if let Some(fobj) = self.heap.get_obj_mut(fid) {
                            if let ObjectKind::Closure {
                                ref mut home_object,
                                ..
                            } = fobj.kind
                            {
                                if home_object.is_none() {
                                    *home_object = Some(tid);
                                }
                            }
                        }
                    }
                    let flags = if is_method {
                        PropFlags::DATA_NON_ENUM
                    } else {
                        PropFlags::DATA_DEFAULT
                    };
                    self.define_own_data(tid, key, val, flags);
                }
            }
            Op::DefineComputedAccessor {
                is_getter,
                enumerable,
            } => {
                let fn_val = self.pop()?;
                let key_val = self.pop()?;
                let target = *self
                    .stack
                    .last()
                    .ok_or_else(|| {
                        JsError::RuntimeError("DefineComputedAccessor underflow".into())
                    })?;
                let key = self.value_to_key(key_val);
                if let (Some(tid), Some(fid)) = (target.as_obj_id(), fn_val.as_obj_id()) {
                    if let Some(fobj) = self.heap.get_obj_mut(fid) {
                        if let ObjectKind::Closure {
                            ref mut home_object,
                            ..
                        } = fobj.kind
                        {
                            *home_object = Some(tid);
                        }
                    }
                    let existing = self
                        .heap
                        .get_obj(tid)
                        .and_then(|o| o.get_own_entry(key, &self.heap.shapes))
                        .map(|(s, _)| s);
                    let (get, set) = match existing {
                        Some(SlotValue::Accessor { get, set }) => {
                            if is_getter {
                                (Some(fid), set)
                            } else {
                                (get, Some(fid))
                            }
                        }
                        _ => {
                            if is_getter {
                                (Some(fid), None)
                            } else {
                                (None, Some(fid))
                            }
                        }
                    };
                    let flags = if enumerable {
                        PropFlags::ACCESSOR_DEFAULT
                    } else {
                        PropFlags::from_bits(PropFlags::CONFIGURABLE | PropFlags::ACCESSOR)
                    };
                    self.heap.set_obj_property(
                        tid,
                        key,
                        SlotValue::Accessor { get, set },
                        flags,
                        true,
                    );
                }
            }
            Op::DeleteProp(key) => {
                let obj = self.pop()?;
                let ok = self.delete_property(obj, key)?;
                if !ok && self.is_strict_mode() {
                    let kname = self.interner.resolve(key).to_owned();
                    return Err(JsError::TypeError(format!(
                        "Cannot delete non-configurable property '{kname}'"
                    )));
                }
                self.push(JsValue::from_bool(ok))?;
            }
            Op::DeleteElem => {
                let key_val = self.pop()?;
                let obj = self.pop()?;
                let key = self.value_to_key(key_val);
                let ok = self.delete_property(obj, key)?;
                if !ok && self.is_strict_mode() {
                    let kname = self.interner.resolve(key).to_owned();
                    return Err(JsError::TypeError(format!(
                        "Cannot delete non-configurable property '{kname}'"
                    )));
                }
                self.push(JsValue::from_bool(ok))?;
            }
            Op::GetSuperProp(key) => {
                let home = self
                    .frames
                    .last()
                    .and_then(|f| f.closure_obj)
                    .and_then(|cid| self.heap.get_obj(cid))
                    .and_then(|o| match o.kind {
                        ObjectKind::Closure { home_object, .. } => home_object,
                        _ => None,
                    });
                let super_proto = home
                    .and_then(|ho| self.heap.get_obj(ho))
                    .and_then(|o| o.prototype);
                let val = if let Some(sp) = super_proto {
                    let this_val = self.frames.last().unwrap().this_val;
                    self.get_property_on_obj(sp, this_val, key)?
                } else {
                    JsValue::UNDEFINED
                };
                self.push(val)?;
            }
            Op::ForInKeys => {
                let val = self.pop()?;
                let mut seen = AHashSet::new();
                let mut keys_out = Vec::new();
                if val.is_string() {
                    let slen = self.resolve_str(val).chars().count();
                    for i in 0..slen {
                        let k = self.interner.intern(&i.to_string());
                        if seen.insert(k) {
                            keys_out.push(JsValue::from_key_id(k));
                        }
                    }
                } else if let Some(oid) = val.as_obj_id() {
                    let mut cur = Some(oid);
                    let mut depth = 0usize;
                    while let Some(cid) = cur {
                        if depth > 64 {
                            break;
                        }
                        depth += 1;
                        let (arr_len, own_ks, next_p) = match self.heap.get_obj(cid) {
                            Some(o) => {
                                let al = match &o.kind {
                                    ObjectKind::Array(v) => v.len(),
                                    ObjectKind::TypedArray { length, .. } => *length,
                                    _ => 0,
                                };
                                (al, o.own_keys(&self.heap.shapes, true), o.prototype)
                            }
                            None => break,
                        };
                        for i in 0..arr_len {
                            let k = self.interner.intern(&i.to_string());
                            if seen.insert(k) {
                                keys_out.push(JsValue::from_key_id(k));
                            }
                        }
                        for k in own_ks {
                            if !self.interner.resolve(k).starts_with("@@") && seen.insert(k) {
                                keys_out.push(JsValue::from_key_id(k));
                            }
                        }
                        cur = next_p;
                    }
                }
                let arr = self.alloc_array(keys_out)?;
                self.push(arr)?;
            }
            Op::GetIterator => {
                let val = self.pop()?;
                let iter = self.create_iterator(val)?;
                self.push(iter)?;
            }
            Op::IteratorNext => {
                let iter = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("IteratorNext underflow".into()))?;
                let (val, done) = self.advance_iterator(iter)?;
                self.push(val)?;
                self.push(JsValue::from_bool(done))?;
            }
            Op::IteratorRest => {
                let iter = self.pop()?;
                let mut rest = Vec::new();
                loop {
                    let (v, done) = self.advance_iterator(iter)?;
                    if done {
                        break;
                    }
                    rest.push(v);
                    if rest.len() > 200_000 {
                        return Err(JsError::LimitExceeded("Iterator rest limit exceeded".into()));
                    }
                }
                let arr = self.alloc_array(rest)?;
                self.push(arr)?;
            }
            Op::ObjectRest(excl_count) => {
                let n = excl_count as usize;
                let start = self
                    .stack
                    .len()
                    .checked_sub(n)
                    .ok_or_else(|| JsError::RuntimeError("ObjectRest underflow".into()))?;
                let drained: Vec<JsValue> = self.stack.drain(start..).collect();
                let mut excluded = AHashSet::with_capacity(n);
                for v in drained {
                    excluded.insert(self.value_to_key(v));
                }
                let src = self.pop()?;
                let dst_id = self.alloc_ordinary_object()?;
                if let Some(src_id) = src.as_obj_id() {
                    let keys = self
                        .heap
                        .get_obj(src_id)
                        .map(|o| o.own_keys(&self.heap.shapes, true))
                        .unwrap_or_default();
                    for k in keys {
                        if !excluded.contains(&k) {
                            let v = self.get_property_on_obj(src_id, src, k)?;
                            self.define_own_data(dst_id, k, v, PropFlags::DATA_DEFAULT);
                        }
                    }
                }
                self.push(JsValue::from_obj_id(dst_id))?;
            }

            // Arithmetic & Bitwise & Logical
            Op::Add => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                if let (Some(a), Some(b)) = (lhs.as_i32(), rhs.as_i32()) {
                    if let Some(sum) = a.checked_add(b) {
                        self.push(JsValue::from_i32(sum))?;
                        return Ok(None);
                    }
                }
                if lhs.is_number() && rhs.is_number() {
                    let res = lhs.as_f64().unwrap() + rhs.as_f64().unwrap();
                    self.push(JsValue::from_f64(res))?;
                } else if lhs.is_string() || rhs.is_string() {
                    let mut s = self.value_to_string(lhs);
                    s.push_str(&self.value_to_string(rhs));
                    let v = self.alloc_string_val(s)?;
                    self.push(v)?;
                } else if lhs.is_object() || rhs.is_object() {
                    let mut s = self.value_to_string_with_to_string(lhs)?;
                    s.push_str(&self.value_to_string_with_to_string(rhs)?);
                    let v = self.alloc_string_val(s)?;
                    self.push(v)?;
                } else {
                    let res = self.to_number(lhs) + self.to_number(rhs);
                    self.push(JsValue::from_f64(res))?;
                }
            }
            Op::Sub => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                if let (Some(a), Some(b)) = (lhs.as_i32(), rhs.as_i32()) {
                    if let Some(diff) = a.checked_sub(b) {
                        self.push(JsValue::from_i32(diff))?;
                        return Ok(None);
                    }
                }
                let res = self.to_number(lhs) - self.to_number(rhs);
                self.push(JsValue::from_f64(res))?;
            }
            Op::Mul => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                if let (Some(a), Some(b)) = (lhs.as_i32(), rhs.as_i32()) {
                    if a != 0 || b >= 0 {
                        if let Some(prod) = a.checked_mul(b) {
                            if prod != 0 || (a >= 0 && b >= 0) {
                                self.push(JsValue::from_i32(prod))?;
                                return Ok(None);
                            }
                        }
                    }
                }
                let res = self.to_number(lhs) * self.to_number(rhs);
                self.push(JsValue::from_f64(res))?;
            }
            Op::Div => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                let res = self.to_number(lhs) / self.to_number(rhs);
                self.push(JsValue::from_f64(res))?;
            }
            Op::Rem => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                let res = self.to_number(lhs) % self.to_number(rhs);
                self.push(JsValue::from_f64(res))?;
            }
            Op::Pow => {
                let rhs = self.pop()?;
                let lhs = self.pop()?;
                let b = self.to_number(rhs);
                let a = self.to_number(lhs);
                let res = if b.is_nan() {
                    f64::NAN
                } else if b == 0.0 {
                    1.0
                } else if a.abs() == 1.0 && b.is_infinite() {
                    f64::NAN
                } else {
                    a.powf(b)
                };
                self.push(JsValue::from_f64(res))?;
            }
            Op::Neg => {
                let v = self.pop()?;
                let n = -self.to_number(v);
                self.push(JsValue::from_f64(n))?;
            }
            Op::Pos => {
                let v = self.pop()?;
                let n = self.to_number(v);
                self.push(JsValue::from_f64(n))?;
            }
            Op::BitNot => {
                let v = self.pop()?;
                let n = !to_int32(self.to_number(v));
                self.push(JsValue::from_i32(n))?;
            }
            Op::BitAnd => {
                let r = self.pop()?;
                let l = self.pop()?;
                let n = to_int32(self.to_number(l)) & to_int32(self.to_number(r));
                self.push(JsValue::from_i32(n))?;
            }
            Op::BitOr => {
                let r = self.pop()?;
                let l = self.pop()?;
                let n = to_int32(self.to_number(l)) | to_int32(self.to_number(r));
                self.push(JsValue::from_i32(n))?;
            }
            Op::BitXor => {
                let r = self.pop()?;
                let l = self.pop()?;
                let n = to_int32(self.to_number(l)) ^ to_int32(self.to_number(r));
                self.push(JsValue::from_i32(n))?;
            }
            Op::Shl => {
                let r = self.pop()?;
                let l = self.pop()?;
                let shift = to_uint32(self.to_number(r)) & 0x1F;
                let n = to_int32(self.to_number(l)).wrapping_shl(shift);
                self.push(JsValue::from_i32(n))?;
            }
            Op::Shr => {
                let r = self.pop()?;
                let l = self.pop()?;
                let shift = to_uint32(self.to_number(r)) & 0x1F;
                let n = to_int32(self.to_number(l)).wrapping_shr(shift);
                self.push(JsValue::from_i32(n))?;
            }
            Op::Ushr => {
                let r = self.pop()?;
                let l = self.pop()?;
                let shift = to_uint32(self.to_number(r)) & 0x1F;
                let n = to_uint32(self.to_number(l)).wrapping_shr(shift);
                self.push(JsValue::from_f64(n as f64))?;
            }
            Op::Not => {
                let v = self.pop()?;
                self.push(JsValue::from_bool(!self.is_truthy(v)))?;
            }
            Op::Typeof => {
                let v = self.pop()?;
                let t = self.typeof_val(v);
                let k = self.interner.intern(t);
                self.push(JsValue::from_key_id(k))?;
            }
            Op::Void => {
                self.pop()?;
                self.push(JsValue::UNDEFINED)?;
            }
            Op::In => {
                let obj = self.pop()?;
                let key_val = self.pop()?;
                let key = self.value_to_key(key_val);
                let ok = self.has_property(obj, key)?;
                self.push(JsValue::from_bool(ok))?;
            }
            Op::InstanceOf => {
                let ctor = self.pop()?;
                let lhs = self.pop()?;
                let ok = self.instance_of(lhs, ctor)?;
                self.push(JsValue::from_bool(ok))?;
            }

            // Comparisons
            Op::Eq => {
                let r = self.pop()?;
                let l = self.pop()?;
                self.push(JsValue::from_bool(self.abstract_eq(l, r)))?;
            }
            Op::Neq => {
                let r = self.pop()?;
                let l = self.pop()?;
                self.push(JsValue::from_bool(!self.abstract_eq(l, r)))?;
            }
            Op::StrictEq => {
                let r = self.pop()?;
                let l = self.pop()?;
                self.push(JsValue::from_bool(self.strict_eq(l, r)))?;
            }
            Op::StrictNeq => {
                let r = self.pop()?;
                let l = self.pop()?;
                self.push(JsValue::from_bool(!self.strict_eq(l, r)))?;
            }
            Op::Lt => {
                let r = self.pop()?;
                let l = self.pop()?;
                let res = if let (Some(a), Some(b)) = (l.as_i32(), r.as_i32()) {
                    a < b
                } else if l.is_string() && r.is_string() {
                    self.resolve_str(l) < self.resolve_str(r)
                } else {
                    self.to_number(l) < self.to_number(r)
                };
                self.push(JsValue::from_bool(res))?;
            }
            Op::Lte => {
                let r = self.pop()?;
                let l = self.pop()?;
                let res = if let (Some(a), Some(b)) = (l.as_i32(), r.as_i32()) {
                    a <= b
                } else if l.is_string() && r.is_string() {
                    self.resolve_str(l) <= self.resolve_str(r)
                } else {
                    self.to_number(l) <= self.to_number(r)
                };
                self.push(JsValue::from_bool(res))?;
            }
            Op::Gt => {
                let r = self.pop()?;
                let l = self.pop()?;
                let res = if let (Some(a), Some(b)) = (l.as_i32(), r.as_i32()) {
                    a > b
                } else if l.is_string() && r.is_string() {
                    self.resolve_str(l) > self.resolve_str(r)
                } else {
                    self.to_number(l) > self.to_number(r)
                };
                self.push(JsValue::from_bool(res))?;
            }
            Op::Gte => {
                let r = self.pop()?;
                let l = self.pop()?;
                let res = if let (Some(a), Some(b)) = (l.as_i32(), r.as_i32()) {
                    a >= b
                } else if l.is_string() && r.is_string() {
                    self.resolve_str(l) >= self.resolve_str(r)
                } else {
                    self.to_number(l) >= self.to_number(r)
                };
                self.push(JsValue::from_bool(res))?;
            }

            // Control flow
            Op::Jump(target) => {
                self.frames.last_mut().unwrap().pc = target as usize;
            }
            Op::JumpIfFalse(target) => {
                let cond = self.pop()?;
                if !self.is_truthy(cond) {
                    self.frames.last_mut().unwrap().pc = target as usize;
                }
            }
            Op::JumpIfTrue(target) => {
                let cond = self.pop()?;
                if self.is_truthy(cond) {
                    self.frames.last_mut().unwrap().pc = target as usize;
                }
            }
            Op::JumpIfNullish(target) => {
                let top = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("JumpIfNullish underflow".into()))?;
                if top.is_nullish() {
                    self.frames.last_mut().unwrap().pc = target as usize;
                }
            }
            Op::JumpIfNotUndefined(target) => {
                let top = *self
                    .stack
                    .last()
                    .ok_or_else(|| JsError::RuntimeError("JumpIfNotUndefined underflow".into()))?;
                if !top.is_undefined() {
                    self.frames.last_mut().unwrap().pc = target as usize;
                }
            }
            Op::LoopCheck => {
                self.loop_count += 1;
                if self.loop_count > self.limits.max_loop_iterations {
                    return Err(JsError::LimitExceeded(
                        "Loop iteration limit exceeded".into(),
                    ));
                }
                if self.heap.should_gc() {
                    self.gc_collect();
                }
            }

            // Functions, Classes, Calls & Async
            Op::MakeClosure {
                proto_idx: child_proto,
                capture_this,
                is_constructor,
                is_async,
            } => {
                let uv_descs = self.heap.protos[child_proto as usize].upvalues.clone();
                let mut upvalues = Vec::with_capacity(uv_descs.len());
                for desc in uv_descs {
                    if desc.is_local {
                        let uid = self.capture_upvalue(base + desc.index as usize);
                        upvalues.push(uid);
                    } else {
                        let uid = self.current_upvalue_id(desc.index)?;
                        upvalues.push(uid);
                    }
                }
                let lexical_this = if capture_this {
                    Some(self.frames.last().unwrap().this_val)
                } else {
                    None
                };
                let oid = self.alloc_object(JsObject::new(
                    Some(self.function_proto),
                    ObjectKind::Closure {
                        proto_idx: child_proto,
                        upvalues,
                        lexical_this,
                        home_object: None,
                        is_constructor,
                        is_async,
                    },
                ))?;
                self.push(JsValue::from_obj_id(oid))?;
            }
            Op::SetupClass { has_super } => {
                let ctor_val = self.pop()?;
                let super_val = if has_super { Some(self.pop()?) } else { None };
                let Some(ctor_id) = ctor_val.as_obj_id() else {
                    return Err(JsError::TypeError("Class constructor invalid".into()));
                };
                let super_proto_obj = if let Some(sv) = super_val {
                    if sv.is_null() {
                        None
                    } else if let Some(sid) = sv.as_obj_id() {
                        // Static inheritance: `SubClass.__proto__ = SuperClass`
                        if let Some(cobj) = self.heap.get_obj_mut(ctor_id) {
                            cobj.prototype = Some(sid);
                        }
                        let pk = self.interner.well_known.prototype;
                        let sp = self.get_property_on_obj(sid, sv, pk)?;
                        sp.as_obj_id()
                    } else {
                        return Err(JsError::TypeError("Class extends non-constructor".into()));
                    }
                } else {
                    Some(self.object_proto)
                };

                let cls_proto =
                    self.alloc_object(JsObject::new(super_proto_obj, ObjectKind::Ordinary))?;
                let ctor_k = self.interner.well_known.constructor;
                let proto_k = self.interner.well_known.prototype;
                self.define_own_data(cls_proto, ctor_k, ctor_val, PropFlags::DATA_NON_ENUM);
                self.define_own_data(
                    ctor_id,
                    proto_k,
                    JsValue::from_obj_id(cls_proto),
                    PropFlags::DATA_NON_ENUM,
                );
                if let Some(cobj) = self.heap.get_obj_mut(ctor_id) {
                    if let ObjectKind::Closure {
                        ref mut home_object,
                        ..
                    } = cobj.kind
                    {
                        *home_object = Some(cls_proto);
                    }
                }
                self.push(ctor_val)?;
            }
            Op::Call(argc) => {
                let n = argc as usize;
                let start = self
                    .stack
                    .len()
                    .checked_sub(n)
                    .ok_or_else(|| JsError::RuntimeError("Call args underflow".into()))?;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let callee = self.pop()?;
                self.dispatch_call_in_vm(callee, JsValue::UNDEFINED, &args, false)?;
            }
            Op::CallMethod(argc) => {
                let n = argc as usize;
                let start = self
                    .stack
                    .len()
                    .checked_sub(n)
                    .ok_or_else(|| JsError::RuntimeError("CallMethod args underflow".into()))?;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let callee = self.pop()?;
                let this_val = self.pop()?;
                self.dispatch_call_in_vm(callee, this_val, &args, false)?;
            }
            Op::CallSpread => {
                let args_arr = self.pop()?;
                let callee = self.pop()?;
                let this_val = self.pop()?;
                let args = self.extract_array_elements(args_arr);
                self.dispatch_call_in_vm(callee, this_val, &args, false)?;
            }
            Op::Construct(argc) => {
                let n = argc as usize;
                let start = self
                    .stack
                    .len()
                    .checked_sub(n)
                    .ok_or_else(|| JsError::RuntimeError("Construct args underflow".into()))?;
                let args: Vec<JsValue> = self.stack.drain(start..).collect();
                let callee = self.pop()?;
                self.dispatch_call_in_vm(callee, JsValue::UNDEFINED, &args, true)?;
            }
            Op::ConstructSpread => {
                let args_arr = self.pop()?;
                let callee = self.pop()?;
                let args = self.extract_array_elements(args_arr);
                self.dispatch_call_in_vm(callee, JsValue::UNDEFINED, &args, true)?;
            }
            Op::Return => {
                let ret_val = self.pop()?;
                let frame = self.frames.pop().unwrap();
                self.close_upvalues_from(frame.base);
                self.stack.truncate(frame.base);
                let final_val = if frame.is_construct && !ret_val.is_object() {
                    frame.this_val
                } else {
                    ret_val
                };
                if self.frames.len() == target_depth {
                    return Ok(Some(final_val));
                }
                self.push(final_val)?;
            }
            Op::Await => {
                let val = self.pop()?;
                self.drain_microtasks()?;
                if let Some(oid) = val.as_obj_id() {
                    if let Some(ObjectKind::Promise(st)) =
                        self.heap.get_obj(oid).map(|o| o.kind.clone())
                    {
                        match st {
                            PromiseState::Fulfilled(inner) => {
                                self.push(inner)?;
                                return Ok(None);
                            }
                            PromiseState::Rejected(reason) => {
                                return Err(JsError::Thrown(reason));
                            }
                            PromiseState::Pending { .. } => {
                                self.push(JsValue::UNDEFINED)?;
                                return Ok(None);
                            }
                        }
                    }
                }
                self.push(val)?;
            }
            Op::NewRegExp(pat_idx, flags_idx) => {
                let pv = self.heap.protos[proto_idx as usize].constants[pat_idx as usize];
                let fv = self.heap.protos[proto_idx as usize].constants[flags_idx as usize];
                let pattern = self.resolve_str(pv).to_owned();
                let flags = self.resolve_str(fv).to_owned();
                let re_obj = self.alloc_regexp(pattern, flags)?;
                self.push(JsValue::from_obj_id(re_obj))?;
            }
            Op::Throw => {
                let exc = self.pop()?;
                return Err(JsError::Thrown(exc));
            }
            Op::EndFinally => {
                let pending = self.frames.last_mut().unwrap().pending_exception.take();
                if let Some(exc) = pending {
                    return Err(JsError::Thrown(exc));
                }
            }
            Op::DynamicImport => {
                let spec_val = self.pop()?;
                let spec = self.value_to_string(spec_val);
                let promise = self.dynamic_import(&spec)?;
                self.push(promise)?;
            }
            Op::ImportMeta => {
                let meta = self.alloc_ordinary_object()?;
                let url_k = self.interner.intern("url");
                let url_str = self.current_module_url.clone().unwrap_or_default();
                let url_val = self.alloc_string_val(url_str)?;
                self.define_own_data(meta, url_k, url_val, PropFlags::DATA_DEFAULT);
                self.push(JsValue::from_obj_id(meta))?;
            }
            Op::ExportLiveBinding(key) => {
                let getter_val = self.pop()?;
                let exports_val = self.pop()?;
                if let (Some(exp_id), Some(get_id)) =
                    (exports_val.as_obj_id(), getter_val.as_obj_id())
                {
                    self.heap.set_obj_property(
                        exp_id,
                        key,
                        SlotValue::Accessor {
                            get: Some(get_id),
                            set: None,
                        },
                        PropFlags::ACCESSOR_DEFAULT,
                        true,
                    );
                }
            }
            Op::ExportStar => {
                let dep_val = self.pop()?;
                let exports_val = self.pop()?;
                if let (Some(exp_id), Some(dep_id)) =
                    (exports_val.as_obj_id(), dep_val.as_obj_id())
                {
                    let def_k = self.interner.well_known.default;
                    let entries: Vec<(KeyId, SlotValue, PropFlags)> = self
                        .heap
                        .get_obj(dep_id)
                        .map(|obj| {
                            obj.own_keys(&self.heap.shapes, true)
                                .into_iter()
                                .filter(|&k| k != def_k)
                                .filter_map(|k| {
                                    obj.get_own_entry(k, &self.heap.shapes)
                                        .map(|(slot, flags)| (k, slot, flags))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for (k, slot, flags) in entries {
                        let already_defined = self
                            .heap
                            .get_obj(exp_id)
                            .and_then(|o| o.get_own_entry(k, &self.heap.shapes))
                            .is_some();
                        if !already_defined {
                            self.heap.set_obj_property(exp_id, k, slot, flags, true);
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    // -----------------------------------------------------------------------
    // Flat-Stack Iterative Call Dispatch & Inline Cache Fast Paths
    // -----------------------------------------------------------------------

    #[inline]
    fn dispatch_call_in_vm(
        &mut self,
        callee: JsValue,
        this_val: JsValue,
        args: &[JsValue],
        is_construct: bool,
    ) -> Result<(), JsError> {
        if self.frames.len() >= self.limits.max_call_depth {
            return Err(JsError::LimitExceeded(
                "Maximum call stack size exceeded".into(),
            ));
        }

        if let Some(callee_id) = callee.as_obj_id() {
            if let Some(ObjectKind::Closure {
                proto_idx,
                lexical_this,
                is_constructor,
                is_async: false,
                ..
            }) = self.heap.get_obj(callee_id).map(|o| o.kind.clone())
            {
                if is_construct && !is_constructor {
                    return Err(JsError::TypeError("Value is not a constructor".into()));
                }
                let eff_this = if is_construct {
                    let proto_k = self.interner.well_known.prototype;
                    let proto_val = self.get_property_on_obj(callee_id, callee, proto_k)?;
                    let inst_proto = proto_val.as_obj_id().or(Some(self.object_proto));
                    let instance =
                        self.alloc_object(JsObject::new(inst_proto, ObjectKind::Ordinary))?;
                    JsValue::from_obj_id(instance)
                } else if let Some(lt) = lexical_this {
                    lt
                } else if this_val.is_nullish() {
                    JsValue::from_obj_id(self.global)
                } else {
                    this_val
                };

                let (local_count, param_count) = {
                    let p = self
                        .heap
                        .protos
                        .get(proto_idx as usize)
                        .ok_or_else(|| JsError::RuntimeError("Invalid FunctionProto index".into()))?;
                    (p.local_count as usize, p.param_count as usize)
                };
                let base = self.stack.len();
                if base + local_count + 16 > self.limits.max_stack_size {
                    return Err(JsError::LimitExceeded("VM operand stack overflow".into()));
                }
                self.stack.resize(base + local_count, JsValue::UNDEFINED);
                let copy_len = param_count.min(args.len()).min(local_count);
                self.stack[base..base + copy_len].copy_from_slice(&args[..copy_len]);

                self.frames.push(CallFrame {
                    proto_idx,
                    pc: 0,
                    base,
                    local_count,
                    this_val: eff_this,
                    closure_obj: Some(callee_id),
                    args: args.to_vec(),
                    is_construct,
                    pending_exception: None,
                });
                return Ok(());
            }
        }

        let res = if is_construct {
            self.construct_value(callee, args)?
        } else {
            self.call_value(callee, this_val, args)?
        };
        self.push(res)
    }

    #[inline]
    fn get_prop_ic(
        &mut self,
        recv: JsValue,
        key: KeyId,
        proto_idx: u32,
        ic_idx: usize,
    ) -> Result<JsValue, JsError> {
        if let Some(oid) = recv.as_obj_id() {
            // Inline fast path for hot `arr.length` / `typedArr.length` reads.
            if key == self.interner.well_known.length {
                if let Some(obj) = self.heap.get_obj(oid) {
                    match &obj.kind {
                        ObjectKind::Array(elems) => {
                            self.ic_hits += 1;
                            return Ok(JsValue::from_usize(elems.len()));
                        }
                        ObjectKind::TypedArray { length, .. } => {
                            self.ic_hits += 1;
                            return Ok(JsValue::from_usize(*length));
                        }
                        _ => {}
                    }
                }
            }
            if let Some(ic) = self.heap.protos[proto_idx as usize].ic_slots.get(ic_idx).copied() {
                if ic.shape_id != ShapeId::DICTIONARY {
                    if let Some(obj) = self.heap.get_obj(oid) {
                        if obj.shape == ic.shape_id && !matches!(obj.kind, ObjectKind::Proxy { .. }) {
                            if let Some(holder_id) = ic.proto_holder {
                                if obj.prototype == Some(holder_id)
                                    && self.heap.proto_epoch == ic.proto_epoch
                                {
                                    self.ic_hits += 1;
                                    return Ok(ic.proto_value);
                                }
                            } else if let Some(slot) = obj.get_slot_unchecked_shape(ic.offset) {
                                self.ic_hits += 1;
                                return match slot {
                                    SlotValue::Data(v) => Ok(v),
                                    SlotValue::Accessor { get, .. } => {
                                        if let Some(getter) = get {
                                            self.call_value(JsValue::from_obj_id(getter), recv, &[])
                                        } else {
                                            Ok(JsValue::UNDEFINED)
                                        }
                                    }
                                };
                            }
                        }
                    }
                }
            }
            self.ic_misses += 1;
            // Populate monomorphic IC: either own Shape-backed property OR 1-hop direct prototype data property.
            enum IcFill {
                Own { shape_id: ShapeId, offset: u16, is_accessor: bool },
                Proto { shape_id: ShapeId, holder: ObjId, val: JsValue },
            }
            let cache_update = self.heap.get_obj(oid).and_then(|obj| {
                if obj.shape == ShapeId::DICTIONARY
                    || matches!(obj.kind, ObjectKind::Proxy { .. })
                    || (matches!(obj.kind, ObjectKind::Array(_))
                        && key == self.interner.well_known.length)
                {
                    return None;
                }
                if let Some(prop) = self.heap.shapes.lookup(obj.shape, key) {
                    return Some(IcFill::Own {
                        shape_id: obj.shape,
                        offset: prop.offset,
                        is_accessor: prop.flags.is_accessor(),
                    });
                }
                // Check 1-hop direct prototype own data property (e.g. `Array.prototype.push`, class methods).
                if let Some(pid) = obj.prototype {
                    if let Some(pobj) = self.heap.get_obj(pid) {
                        if !matches!(pobj.kind, ObjectKind::Proxy { .. }) {
                            if let Some((SlotValue::Data(v), _)) =
                                pobj.get_own_entry(key, &self.heap.shapes)
                            {
                                return Some(IcFill::Proto {
                                    shape_id: obj.shape,
                                    holder: pid,
                                    val: v,
                                });
                            }
                        }
                    }
                }
                None
            });
            if let Some(fill) = cache_update {
                match fill {
                    IcFill::Own {
                        shape_id,
                        offset,
                        is_accessor,
                    } => {
                        if let Some(slot) = self.heap.protos[proto_idx as usize]
                            .ic_slots
                            .get_mut(ic_idx)
                        {
                            slot.shape_id = shape_id;
                            slot.offset = offset;
                            slot.is_accessor = is_accessor;
                            slot.proto_holder = None;
                            slot.proto_epoch = 0;
                            slot.proto_value = JsValue::UNDEFINED;
                        }
                    }
                    IcFill::Proto {
                        shape_id,
                        holder,
                        val,
                    } => {
                        if let Some(pobj) = self.heap.get_obj_mut(holder) {
                            pobj.is_prototype = true;
                        }
                        let epoch = self.heap.proto_epoch;
                        if let Some(slot) = self.heap.protos[proto_idx as usize]
                            .ic_slots
                            .get_mut(ic_idx)
                        {
                            slot.shape_id = shape_id;
                            slot.offset = 0;
                            slot.is_accessor = false;
                            slot.proto_holder = Some(holder);
                            slot.proto_epoch = epoch;
                            slot.proto_value = val;
                        }
                    }
                }
            }
        }
        self.get_property(recv, key)
    }

    #[inline]
    fn set_prop_ic(
        &mut self,
        recv: JsValue,
        key: KeyId,
        val: JsValue,
        proto_idx: u32,
        ic_idx: usize,
    ) -> Result<(), JsError> {
        if let Some(oid) = recv.as_obj_id() {
            if let Some(ic) = self.heap.protos[proto_idx as usize].ic_slots.get(ic_idx).copied() {
                if ic.shape_id != ShapeId::DICTIONARY && !ic.is_accessor && ic.proto_holder.is_none()
                {
                    if let Some(obj) = self.heap.get_obj_mut(oid) {
                        if obj.shape == ic.shape_id && !matches!(obj.kind, ObjectKind::Proxy { .. })
                        {
                            let is_proto = obj.is_prototype;
                            if let Some(slot) = obj.slots.get_mut(ic.offset as usize) {
                                *slot = SlotValue::Data(val);
                                if is_proto {
                                    self.heap.bump_proto_epoch();
                                }
                                self.ic_hits += 1;
                                return Ok(());
                            }
                        }
                    }
                }
            }
            self.ic_misses += 1;
            self.set_property(recv, key, val)?;
            let cache_update = self.heap.get_obj(oid).and_then(|obj| {
                if obj.shape != ShapeId::DICTIONARY
                    && !matches!(obj.kind, ObjectKind::Proxy { .. })
                {
                    let prop = self.heap.shapes.lookup(obj.shape, key)?;
                    if prop.flags.writable() && !prop.flags.is_accessor() {
                        return Some((obj.shape, prop.offset));
                    }
                }
                None
            });
            if let Some((shape_id, offset)) = cache_update {
                if let Some(slot) = self.heap.protos[proto_idx as usize]
                    .ic_slots
                    .get_mut(ic_idx)
                {
                    slot.shape_id = shape_id;
                    slot.offset = offset;
                    slot.is_accessor = false;
                    slot.proto_holder = None;
                    slot.proto_epoch = 0;
                    slot.proto_value = JsValue::UNDEFINED;
                }
            }
            return Ok(());
        }
        self.set_property(recv, key, val)
    }

    /// Read element `idx` from any JS array, TypedArray, string, or object.
    #[inline]
    pub fn get_index(&mut self, recv: JsValue, idx: usize) -> Result<JsValue, JsError> {
        self.get_elem_fast(recv, JsValue::from_usize(idx))
    }

    #[inline]
    fn get_elem_fast(&mut self, recv: JsValue, idx_val: JsValue) -> Result<JsValue, JsError> {
        // O(1) direct integer indexing on Arrays and TypedArrays without string allocation!
        if let (Some(oid), Some(idx)) = (recv.as_obj_id(), idx_val.as_i32()) {
            if idx >= 0 {
                if let Some(obj) = self.heap.get_obj(oid) {
                    match &obj.kind {
                        ObjectKind::Array(elems) => {
                            return Ok(elems.get(idx as usize).copied().unwrap_or(JsValue::UNDEFINED));
                        }
                        ObjectKind::TypedArray {
                            kind,
                            buffer,
                            byte_offset,
                            length,
                        } => {
                            let u = idx as usize;
                            if u >= *length {
                                return Ok(JsValue::UNDEFINED);
                            }
                            let pos = *byte_offset + u * kind.elem_size();
                            if let Some(ObjectKind::ArrayBuffer { data }) =
                                self.heap.get_obj(*buffer).map(|o| &o.kind)
                            {
                                return Ok(kind.read_elem(data, pos).unwrap_or(JsValue::UNDEFINED));
                            }
                            return Ok(JsValue::UNDEFINED);
                        }
                        _ => {}
                    }
                }
            }
        }
        // O(1) direct character indexing on Strings!
        if recv.is_string() {
            if let Some(idx) = idx_val.as_i32() {
                if idx >= 0 {
                    if let Some(ch) = self.resolve_str(recv).chars().nth(idx as usize) {
                        return self.alloc_string_val(ch.to_string());
                    }
                    return Ok(JsValue::UNDEFINED);
                }
            }
        }
        let key = self.value_to_key(idx_val);
        self.get_property(recv, key)
    }

    #[inline]
    fn set_elem_fast(
        &mut self,
        recv: JsValue,
        idx_val: JsValue,
        val: JsValue,
    ) -> Result<(), JsError> {
        if let (Some(oid), Some(idx)) = (recv.as_obj_id(), idx_val.as_i32()) {
            if idx >= 0 && (idx as usize) < 1_000_000 {
                let ta_target = self.heap.get_obj(oid).and_then(|o| match o.kind {
                    ObjectKind::TypedArray {
                        kind,
                        buffer,
                        byte_offset,
                        length,
                    } => Some((kind, buffer, byte_offset, length)),
                    _ => None,
                });
                if let Some((kind, buffer, byte_offset, length)) = ta_target {
                    let u = idx as usize;
                    if u < length {
                        let n = self.to_number(val);
                        let pos = byte_offset + u * kind.elem_size();
                        if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
                            self.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
                        {
                            kind.write_elem(data, pos, n);
                        }
                    }
                    return Ok(());
                }
                if let Some(obj) = self.heap.get_obj_mut(oid) {
                    if let ObjectKind::Array(ref mut elems) = obj.kind {
                        let u = idx as usize;
                        if u >= elems.len() {
                            elems.resize(u + 1, JsValue::UNDEFINED);
                        }
                        elems[u] = val;
                        return Ok(());
                    }
                }
            }
        }
        let key = self.value_to_key(idx_val);
        self.set_property(recv, key, val)
    }

    fn current_upvalue_id(&self, uv_idx: u16) -> Result<UpvalueId, JsError> {
        let closure_id = self
            .frames
            .last()
            .and_then(|f| f.closure_obj)
            .ok_or_else(|| JsError::RuntimeError("Upvalue access outside closure".into()))?;
        let obj = self
            .heap
            .get_obj(closure_id)
            .ok_or_else(|| JsError::RuntimeError("Invalid closure object".into()))?;
        if let ObjectKind::Closure { ref upvalues, .. } = obj.kind {
            upvalues
                .get(uv_idx as usize)
                .copied()
                .ok_or_else(|| JsError::RuntimeError("Upvalue index out of bounds".into()))
        } else {
            Err(JsError::RuntimeError("Expected closure".into()))
        }
    }

    pub fn alloc_regexp(&mut self, pattern: String, flags: String) -> Result<ObjId, JsError> {
        // Validate regex syntax eagerly per ES2024
        CompiledRegex::compile(&pattern, &flags).map_err(JsError::SyntaxError)?;
        let global = flags.contains('g');
        let ignore_case = flags.contains('i');
        let multiline = flags.contains('m');
        let dot_all = flags.contains('s');
        let oid = self.alloc_object(JsObject::new(
            Some(self.regexp_proto),
            ObjectKind::RegExp {
                pattern,
                flags,
                global,
                ignore_case,
                multiline,
                dot_all,
            },
        ))?;
        let li_k = self.interner.well_known.last_index;
        self.define_own_data(oid, li_k, JsValue::from_i32(0), PropFlags::DATA_NON_ENUM);
        Ok(oid)
    }

    fn instance_of(&mut self, lhs: JsValue, ctor: JsValue) -> Result<bool, JsError> {
        let Some(ctor_id) = ctor.as_obj_id() else {
            return Err(JsError::TypeError(
                "Right-hand side of 'instanceof' is not an object".into(),
            ));
        };
        let Some(lhs_id) = lhs.as_obj_id() else {
            return Ok(false);
        };
        let pk = self.interner.well_known.prototype;
        let target_proto = self.get_property_on_obj(ctor_id, ctor, pk)?;
        let Some(target_proto_id) = target_proto.as_obj_id() else {
            return Ok(false);
        };
        let mut cur = self.heap.get_obj(lhs_id).and_then(|o| o.prototype);
        let mut depth = 0usize;
        while let Some(p) = cur {
            if depth > 64 {
                break;
            }
            depth += 1;
            if p == target_proto_id {
                return Ok(true);
            }
            cur = self.heap.get_obj(p).and_then(|o| o.prototype);
        }
        Ok(false)
    }

    /// Construct a real ES2024 Iterator inheriting from `%IteratorPrototype%` (with `.next()` and
    /// `[Symbol.iterator]() { return this; }`), incurring zero per-iterator closure allocation.
    pub fn make_builtin_iterator(&mut self, items: Vec<JsValue>) -> Result<JsValue, JsError> {
        let items_arr = self.alloc_array(items)?;
        let iter_obj = self.alloc_object(JsObject::new(
            Some(self.iterator_proto),
            ObjectKind::Ordinary,
        ))?;
        let items_k = self.interner.intern("__iter_items");
        let idx_k = self.interner.intern("__iter_idx");
        self.define_own_data(iter_obj, items_k, items_arr, PropFlags::DATA_NON_ENUM);
        self.define_own_data(
            iter_obj,
            idx_k,
            JsValue::from_i32(0),
            PropFlags::DATA_NON_ENUM,
        );
        Ok(JsValue::from_obj_id(iter_obj))
    }

    /// Advance an internal `%IteratorPrototype%`-backed iterator by one step.
    pub fn advance_builtin_iterator(&mut self, iter: JsValue) -> Result<(JsValue, bool), JsError> {
        let Some(oid) = iter.as_obj_id() else {
            return Err(JsError::TypeError("Invalid iterator".into()));
        };
        let items_k = self.interner.intern("__iter_items");
        let idx_k = self.interner.intern("__iter_idx");
        let fast = self.heap.get_obj(oid).and_then(|o| {
            let items = o.get_own_entry(items_k, &self.heap.shapes)?.0.as_data();
            let idx = o.get_own_entry(idx_k, &self.heap.shapes)?.0.as_data().as_i32()?;
            Some((items, idx))
        });
        let Some((items_val, idx)) = fast else {
            return Err(JsError::TypeError(
                "Iterator.prototype.next called on incompatible receiver".into(),
            ));
        };
        let elem = items_val
            .as_obj_id()
            .and_then(|aid| self.heap.get_obj(aid))
            .and_then(|o| match &o.kind {
                ObjectKind::Array(v) => v.get(idx as usize).copied(),
                _ => None,
            });
        if let Some(v) = elem {
            self.define_own_data(
                oid,
                idx_k,
                JsValue::from_i32(idx + 1),
                PropFlags::DATA_NON_ENUM,
            );
            Ok((v, false))
        } else {
            Ok((JsValue::UNDEFINED, true))
        }
    }

    pub fn create_iterator(&mut self, iterable: JsValue) -> Result<JsValue, JsError> {
        if iterable.is_nullish() {
            return Err(JsError::TypeError("Value is not iterable".into()));
        }
        // Check `[Symbol.iterator]()` protocol on objects and boxed strings
        let sym_k = self.interner.well_known.symbol_iterator;
        if let Some(oid) = iterable.as_obj_id() {
            let iter_fn = self.get_property_on_obj(oid, iterable, sym_k)?;
            if self.is_callable(iter_fn) {
                return self.call_value(iter_fn, iterable, &[]);
            }
        } else if iterable.is_string() {
            let iter_fn = self.get_property_on_obj(self.string_proto, iterable, sym_k)?;
            if self.is_callable(iter_fn) {
                return self.call_value(iter_fn, iterable, &[]);
            }
        }

        // Fallback built-in iterators if `[Symbol.iterator]` was deleted
        let items = if iterable.is_string() {
            let chars: Vec<char> = self.resolve_str(iterable).chars().collect();
            let mut out = Vec::with_capacity(chars.len());
            for ch in chars {
                out.push(self.alloc_string_val(ch.to_string())?);
            }
            out
        } else if let Some(oid) = iterable.as_obj_id() {
            match self.heap.get_obj(oid).map(|o| o.kind.clone()) {
                Some(ObjectKind::Array(elems)) => elems,
                Some(ObjectKind::TypedArray {
                    kind,
                    buffer,
                    byte_offset,
                    length,
                }) => crate::builtins::typed_array::read_all_ta_elements(
                    self,
                    kind,
                    buffer,
                    byte_offset,
                    length,
                ),
                Some(ObjectKind::Set { entries }) => entries,
                Some(ObjectKind::Map { entries }) => {
                    let mut pairs = Vec::with_capacity(entries.len());
                    for (k, v) in entries {
                        pairs.push(self.alloc_array(vec![k, v])?);
                    }
                    pairs
                }
                _ => return Err(JsError::TypeError("Object is not iterable".into())),
            }
        } else {
            return Err(JsError::TypeError("Value is not iterable".into()));
        };

        self.make_builtin_iterator(items)
    }

    pub fn advance_iterator(&mut self, iter: JsValue) -> Result<(JsValue, bool), JsError> {
        let Some(oid) = iter.as_obj_id() else {
            return Err(JsError::TypeError("Invalid iterator".into()));
        };
        // Fast path for internal `%IteratorPrototype%` iterator (skip allocating `{value, done}` object)
        let items_k = self.interner.intern("__iter_items");
        let idx_k = self.interner.intern("__iter_idx");
        let is_fast = self.heap.get_obj(oid).is_some_and(|o| {
            o.get_own_entry(items_k, &self.heap.shapes).is_some()
                && o.get_own_entry(idx_k, &self.heap.shapes).is_some()
        });
        if is_fast {
            return self.advance_builtin_iterator(iter);
        }

        // Generic JS iterator protocol `{ next() { return { value, done }; } }`
        let next_k = self.interner.well_known.next;
        let next_fn = self.get_property_on_obj(oid, iter, next_k)?;
        let res = self.call_value(next_fn, iter, &[])?;
        let done_k = self.interner.well_known.done;
        let val_k = self.interner.well_known.value;
        let done_v = self.get_property(res, done_k)?;
        let done = self.is_truthy(done_v);
        let val = if done {
            JsValue::UNDEFINED
        } else {
            self.get_property(res, val_k)?
        };
        Ok((val, done))
    }

    pub fn collect_iterable(&mut self, iterable: JsValue) -> Result<Vec<JsValue>, JsError> {
        if let Some(oid) = iterable.as_obj_id() {
            if let Some(obj) = self.heap.get_obj(oid) {
                match &obj.kind {
                    ObjectKind::Array(elems) => return Ok(elems.clone()),
                    ObjectKind::TypedArray {
                        kind,
                        buffer,
                        byte_offset,
                        length,
                    } => {
                        return Ok(crate::builtins::typed_array::read_all_ta_elements(
                            self,
                            *kind,
                            *buffer,
                            *byte_offset,
                            *length,
                        ));
                    }
                    _ => {}
                }
            }
        }
        let iter = self.create_iterator(iterable)?;
        let mut out = Vec::new();
        loop {
            let (v, done) = self.advance_iterator(iter)?;
            if done {
                break;
            }
            out.push(v);
            if out.len() > 200_000 {
                return Err(JsError::LimitExceeded("Iterable spread limit exceeded".into()));
            }
        }
        Ok(out)
    }

    pub fn extract_array_elements(&self, val: JsValue) -> Vec<JsValue> {
        val.as_obj_id()
            .and_then(|id| self.heap.get_obj(id))
            .and_then(|o| match &o.kind {
                ObjectKind::Array(v) => Some(v.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }
}

impl Default for JsEngine {
    fn default() -> Self {
        Self::new()
    }
}
