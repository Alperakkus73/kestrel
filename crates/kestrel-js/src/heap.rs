//! Homogeneous Data-Oriented Arena Heap & Tri-Color Mark-Sweep GC (`100% safe Rust`, `Send`).
//!
//! All JS heap entities live in flat typed arenas addressed by 32-bit handles (`ObjId`, `StrId`,
//! `SymId`). Zero `Rc`, zero `RefCell`, zero `unsafe`, deterministic mobile `max_heap_bytes` cap,
//! and full cyclic garbage collection!

use ahash::AHashMap;

use crate::bytecode::FunctionProto;
use crate::shape::{PropFlags, ShapeId, ShapeTable};
use crate::value::{JsValue, KeyId, ObjId, StrId, SymId};

/// Native Rust callback signature exposed to JS scripts (used by built-ins and DOM host bindings).
pub type NativeFnId = u32;

/// Value stored in an object property slot (either a direct `JsValue` or a getter/setter pair).
#[derive(Debug, Clone, Copy)]
pub enum SlotValue {
    Data(JsValue),
    Accessor {
        get: Option<ObjId>,
        set: Option<ObjId>,
    },
}

impl SlotValue {
    #[inline]
    pub fn as_data(self) -> JsValue {
        match self {
            SlotValue::Data(v) => v,
            SlotValue::Accessor { .. } => JsValue::UNDEFINED,
        }
    }
}

/// Dictionary entry when an object leaves Shape mode (after `delete` or >64 properties).
#[derive(Debug, Clone, Copy)]
pub struct DictEntry {
    pub value: SlotValue,
    pub flags: PropFlags,
}

/// Upvalue cell enabling true lexical closures (shared mutable capture across calls).
#[derive(Debug, Clone)]
pub struct UpvalueCell {
    pub value: JsValue,
    /// If still open on a live stack frame: `Some(absolute_stack_slot)`.
    pub open_stack_slot: Option<usize>,
}

/// Handle to an upvalue cell in `Heap::upvalues`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UpvalueId(pub u32);

/// Promise state machine.
#[derive(Debug, Clone)]
pub enum PromiseState {
    Pending {
        on_fulfilled: Vec<(Option<ObjId>, ObjId)>,
        on_rejected: Vec<(Option<ObjId>, ObjId)>,
    },
    Fulfilled(JsValue),
    Rejected(JsValue),
}

/// Specialized internal payload for JS objects (`Ordinary`, `Array`, `Closure`, `Promise`, etc.).
#[derive(Debug, Clone)]
pub enum ObjectKind {
    Ordinary,
    Array(Vec<JsValue>),
    Closure {
        proto_idx: u32,
        upvalues: Vec<UpvalueId>,
        /// Bound `this` for arrow functions (`None` for regular functions).
        lexical_this: Option<JsValue>,
        /// `super` prototype for class methods.
        home_object: Option<ObjId>,
        is_constructor: bool,
        is_async: bool,
    },
    NativeFunction {
        fn_id: NativeFnId,
        name: KeyId,
        arity: u16,
        /// Optional opaque tag (e.g. DOM `NodeId(u32)` or host handle) attached to closures.
        tag: u64,
    },
    BoundFunction {
        target: ObjId,
        bound_this: JsValue,
        bound_args: Vec<JsValue>,
    },
    Promise(PromiseState),
    Map {
        entries: Vec<(JsValue, JsValue)>,
    },
    Set {
        entries: Vec<JsValue>,
    },
    RegExp {
        pattern: String,
        flags: String,
        global: bool,
        ignore_case: bool,
        multiline: bool,
        dot_all: bool,
    },
    Date {
        timestamp_ms: f64,
    },
    Error {
        name: String,
        message: String,
    },
    Proxy {
        target: ObjId,
        handler: ObjId,
    },
    /// Lightweight DOM / Host object wrapper carrying a 64-bit host tag (e.g., `NodeId(u32)`).
    HostObject {
        host_tag: u64,
        host_kind: u32,
    },
}

/// A heap-allocated JavaScript object using Hidden Classes (`ShapeId`) with dictionary fallback.
#[derive(Debug, Clone)]
pub struct JsObject {
    pub prototype: Option<ObjId>,
    pub shape: ShapeId,
    /// Dense property slots indexed by `ShapeProperty.offset` when `shape != ShapeId::DICTIONARY`.
    pub slots: Vec<SlotValue>,
    /// Preserves insertion order + fast lookup when in dictionary mode.
    pub dict: Option<Vec<(KeyId, DictEntry)>>,
    pub dict_index: Option<AHashMap<KeyId, usize>>,
    pub kind: ObjectKind,
    pub extensible: bool,
    pub is_prototype: bool,
}

impl JsObject {
    pub fn new(prototype: Option<ObjId>, kind: ObjectKind) -> Self {
        Self {
            prototype,
            shape: ShapeId::ROOT,
            slots: Vec::new(),
            dict: None,
            dict_index: None,
            kind,
            extensible: true,
            is_prototype: false,
        }
    }

    /// Construct a dictionary-mode object directly (ideal for singleton prototypes & namespaces
    /// so installing 150 built-in methods creates zero wasted intermediate Hidden Class shapes).
    pub fn new_dict(prototype: Option<ObjId>, kind: ObjectKind) -> Self {
        Self {
            prototype,
            shape: ShapeId::DICTIONARY,
            slots: Vec::new(),
            dict: Some(Vec::new()),
            dict_index: Some(AHashMap::new()),
            kind,
            extensible: true,
            is_prototype: false,
        }
    }

    pub fn is_callable(&self) -> bool {
        matches!(
            self.kind,
            ObjectKind::Closure { .. }
                | ObjectKind::NativeFunction { .. }
                | ObjectKind::BoundFunction { .. }
        )
    }

    /// Look up an own property (does not walk prototype chain).
    #[inline]
    pub fn get_own_entry(&self, key: KeyId, shapes: &ShapeTable) -> Option<(SlotValue, PropFlags)> {
        if self.shape != ShapeId::DICTIONARY {
            let prop = shapes.lookup(self.shape, key)?;
            let slot = *self.slots.get(prop.offset as usize)?;
            return Some((slot, prop.flags));
        }
        let idx = *self.dict_index.as_ref()?.get(&key)?;
        let (_, entry) = self.dict.as_ref()?.get(idx)?;
        Some((entry.value, entry.flags))
    }

    /// Fast inline-cached slot read when caller already verified `obj.shape == cached_shape`.
    #[inline]
    pub fn get_slot_unchecked_shape(&self, offset: u16) -> Option<SlotValue> {
        self.slots.get(offset as usize).copied()
    }

    /// Convert a Shape-backed object into Dictionary mode (on `delete` or >64 properties).
    pub fn convert_to_dictionary(&mut self, shapes: &ShapeTable) {
        if self.shape == ShapeId::DICTIONARY {
            return;
        }
        let mut dict = Vec::with_capacity(self.slots.len() + 4);
        let mut idx_map = AHashMap::with_capacity(self.slots.len() + 4);
        if let Some(shape) = shapes.get(self.shape) {
            for prop in &shape.properties {
                if let Some(&slot) = self.slots.get(prop.offset as usize) {
                    let i = dict.len();
                    dict.push((
                        prop.key,
                        DictEntry {
                            value: slot,
                            flags: prop.flags,
                        },
                    ));
                    idx_map.insert(prop.key, i);
                }
            }
        }
        self.shape = ShapeId::DICTIONARY;
        self.slots.clear();
        self.slots.shrink_to_fit();
        self.dict = Some(dict);
        self.dict_index = Some(idx_map);
    }

    /// Set or define an own property using Hidden Class transition when possible.
    pub fn set_own_property(
        &mut self,
        key: KeyId,
        value: SlotValue,
        flags: PropFlags,
        shapes: &mut ShapeTable,
        force_define: bool,
    ) -> bool {
        if self.shape != ShapeId::DICTIONARY {
            if let Some(prop) = shapes.lookup(self.shape, key) {
                if !force_define && !prop.flags.writable() && !prop.flags.is_accessor() {
                    return false;
                }
                if force_define && prop.flags != flags {
                    // Descriptor flag change -> switch cleanly to dictionary mode.
                    self.convert_to_dictionary(shapes);
                } else {
                    if let Some(slot) = self.slots.get_mut(prop.offset as usize) {
                        *slot = value;
                    }
                    return true;
                }
            } else {
                if !self.extensible {
                    return false;
                }
                if let Some((new_shape, offset)) = shapes.transition(self.shape, key, flags) {
                    debug_assert_eq!(offset as usize, self.slots.len());
                    self.shape = new_shape;
                    self.slots.push(value);
                    return true;
                }
                self.convert_to_dictionary(shapes);
            }
        }

        // Dictionary mode path
        if let Some(ref mut idx_map) = self.dict_index {
            if let Some(&idx) = idx_map.get(&key) {
                if let Some(ref mut dict) = self.dict {
                    if !force_define && !dict[idx].1.flags.writable() && !dict[idx].1.flags.is_accessor() {
                        return false;
                    }
                    dict[idx].1.value = value;
                    if force_define {
                        dict[idx].1.flags = flags;
                    }
                    return true;
                }
            }
        }
        if !self.extensible {
            return false;
        }
        let dict = self.dict.get_or_insert_with(Vec::new);
        let idx_map = self.dict_index.get_or_insert_with(AHashMap::new);
        let idx = dict.len();
        dict.push((key, DictEntry { value, flags }));
        idx_map.insert(key, idx);
        true
    }

    /// Delete an own property. Returns `true` if deleted or absent, `false` if non-configurable.
    pub fn delete_own_property(&mut self, key: KeyId, shapes: &ShapeTable) -> bool {
        if let Some((_, flags)) = self.get_own_entry(key, shapes) {
            if !flags.configurable() {
                return false;
            }
        } else {
            return true;
        }
        self.convert_to_dictionary(shapes);
        if let (Some(dict), Some(idx_map)) = (self.dict.as_mut(), self.dict_index.as_mut()) {
            if let Some(idx) = idx_map.remove(&key) {
                dict.remove(idx);
                // Re-index shifted entries cleanly (deletes are rare).
                idx_map.clear();
                for (i, (k, _)) in dict.iter().enumerate() {
                    idx_map.insert(*k, i);
                }
            }
        }
        true
    }

    /// Enumerable own property keys in insertion order (ES2024 `OwnPropertyKeys`).
    pub fn own_keys(&self, shapes: &ShapeTable, only_enumerable: bool) -> Vec<KeyId> {
        let mut keys = Vec::new();
        if self.shape != ShapeId::DICTIONARY {
            if let Some(shape) = shapes.get(self.shape) {
                for prop in &shape.properties {
                    if !only_enumerable || prop.flags.enumerable() {
                        keys.push(prop.key);
                    }
                }
            }
        } else if let Some(ref dict) = self.dict {
            for (k, entry) in dict {
                if !only_enumerable || entry.flags.enumerable() {
                    keys.push(*k);
                }
            }
        }
        keys
    }

    pub fn estimated_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.slots.capacity() * std::mem::size_of::<SlotValue>();
        if let Some(ref d) = self.dict {
            bytes += d.capacity() * std::mem::size_of::<(KeyId, DictEntry)>();
        }
        if let Some(ref m) = self.dict_index {
            bytes += m.capacity() * 16;
        }
        bytes += match &self.kind {
            ObjectKind::Array(v) => v.capacity() * 8,
            ObjectKind::Closure { upvalues, .. } => upvalues.capacity() * 4,
            ObjectKind::BoundFunction { bound_args, .. } => bound_args.capacity() * 8,
            ObjectKind::Map { entries } => entries.capacity() * 16,
            ObjectKind::Set { entries } => entries.capacity() * 8,
            ObjectKind::RegExp { pattern, flags, .. } => pattern.capacity() + flags.capacity(),
            ObjectKind::Error { name, message } => name.capacity() + message.capacity(),
            _ => 0,
        };
        bytes
    }
}

/// Live memory and GC telemetry returned by `JsEngine::heap_stats()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeapStats {
    pub live_objects: usize,
    pub live_strings: usize,
    pub live_upvalues: usize,
    pub shape_count: usize,
    pub gc_collections: u64,
    pub estimated_bytes: usize,
    pub max_heap_bytes: usize,
}

/// Homogeneous typed arena heap with Tri-Color Mark-Sweep GC.
#[derive(Debug)]
pub struct Heap {
    objects: Vec<Option<JsObject>>,
    obj_free: Vec<u32>,
    strings: Vec<Option<String>>,
    str_free: Vec<u32>,
    upvalues: Vec<Option<UpvalueCell>>,
    upv_free: Vec<u32>,
    symbols: Vec<Option<String>>,
    pub protos: Vec<FunctionProto>,
    pub shapes: ShapeTable,

    pub live_objects: usize,
    pub live_strings: usize,
    pub live_upvalues: usize,
    pub allocated_bytes_est: usize,
    pub next_gc_threshold: usize,
    pub max_heap_bytes: usize,
    pub gc_collections: u64,
    /// Monotonic epoch bumped whenever any prototype object's properties mutate or GC sweeps.
    pub proto_epoch: u32,
}

impl Heap {
    pub fn new(max_heap_bytes: usize) -> Self {
        Self {
            objects: Vec::with_capacity(64),
            obj_free: Vec::new(),
            strings: Vec::with_capacity(32),
            str_free: Vec::new(),
            upvalues: Vec::new(),
            upv_free: Vec::new(),
            symbols: Vec::new(),
            protos: Vec::new(),
            shapes: ShapeTable::new(),
            live_objects: 0,
            live_strings: 0,
            live_upvalues: 0,
            allocated_bytes_est: 0,
            next_gc_threshold: (256 * 1024).min(max_heap_bytes / 2).max(64 * 1024),
            max_heap_bytes,
            gc_collections: 0,
            proto_epoch: 1,
        }
    }

    #[inline]
    pub fn bump_proto_epoch(&mut self) {
        self.proto_epoch = self.proto_epoch.wrapping_add(1);
        if self.proto_epoch == 0 {
            self.proto_epoch = 1;
        }
    }

    #[inline]
    pub fn should_gc(&self) -> bool {
        self.allocated_bytes_est >= self.next_gc_threshold
    }

    pub fn alloc_object(&mut self, obj: JsObject) -> Result<ObjId, &'static str> {
        let sz = obj.estimated_bytes();
        if self.allocated_bytes_est.saturating_add(sz) > self.max_heap_bytes {
            return Err("RangeError: JS heap memory limit exceeded");
        }
        self.allocated_bytes_est = self.allocated_bytes_est.saturating_add(sz);
        self.live_objects += 1;
        if let Some(slot) = self.obj_free.pop() {
            self.objects[slot as usize] = Some(obj);
            Ok(ObjId(slot))
        } else {
            let id = self.objects.len() as u32;
            self.objects.push(Some(obj));
            Ok(ObjId(id))
        }
    }

    pub fn alloc_string(&mut self, s: String) -> Result<StrId, &'static str> {
        let sz = s.len() + 24;
        if self.allocated_bytes_est.saturating_add(sz) > self.max_heap_bytes {
            return Err("RangeError: JS heap memory limit exceeded");
        }
        self.allocated_bytes_est = self.allocated_bytes_est.saturating_add(sz);
        self.live_strings += 1;
        if let Some(slot) = self.str_free.pop() {
            self.strings[slot as usize] = Some(s);
            Ok(StrId(slot))
        } else {
            let id = self.strings.len() as u32;
            self.strings.push(Some(s));
            Ok(StrId(id))
        }
    }

    pub fn alloc_upvalue(&mut self, cell: UpvalueCell) -> UpvalueId {
        self.live_upvalues += 1;
        self.allocated_bytes_est = self.allocated_bytes_est.saturating_add(24);
        if let Some(slot) = self.upv_free.pop() {
            self.upvalues[slot as usize] = Some(cell);
            UpvalueId(slot)
        } else {
            let id = self.upvalues.len() as u32;
            self.upvalues.push(Some(cell));
            UpvalueId(id)
        }
    }

    pub fn alloc_symbol(&mut self, desc: Option<String>) -> SymId {
        let id = self.symbols.len() as u32;
        self.symbols.push(desc);
        SymId(id)
    }

    #[inline]
    pub fn get_symbol_desc(&self, id: SymId) -> Option<&str> {
        self.symbols.get(id.0 as usize).and_then(|s| s.as_deref())
    }

    #[inline]
    pub fn add_proto(&mut self, proto: FunctionProto) -> u32 {
        let id = self.protos.len() as u32;
        self.protos.push(proto);
        id
    }

    #[inline]
    pub fn get_obj(&self, id: ObjId) -> Option<&JsObject> {
        self.objects.get(id.0 as usize).and_then(|o| o.as_ref())
    }

    #[inline]
    pub fn get_obj_mut(&mut self, id: ObjId) -> Option<&mut JsObject> {
        self.objects.get_mut(id.0 as usize).and_then(|o| o.as_mut())
    }

    #[inline]
    pub fn get_str(&self, id: StrId) -> Option<&str> {
        self.strings.get(id.0 as usize).and_then(|s| s.as_deref())
    }

    #[inline]
    pub fn get_upvalue(&self, id: UpvalueId) -> Option<&UpvalueCell> {
        self.upvalues.get(id.0 as usize).and_then(|u| u.as_ref())
    }

    #[inline]
    pub fn get_upvalue_mut(&mut self, id: UpvalueId) -> Option<&mut UpvalueCell> {
        self.upvalues.get_mut(id.0 as usize).and_then(|u| u.as_mut())
    }

    /// Set or define an own property on `id` splitting borrows between `objects` and `shapes`.
    #[inline]
    pub fn set_obj_property(
        &mut self,
        id: ObjId,
        key: KeyId,
        value: SlotValue,
        flags: PropFlags,
        force_define: bool,
    ) -> bool {
        let mut mutated_proto = false;
        let ok = if let Some(Some(obj)) = self.objects.get_mut(id.0 as usize) {
            mutated_proto = obj.is_prototype;
            obj.set_own_property(key, value, flags, &mut self.shapes, force_define)
        } else {
            false
        };
        if ok && mutated_proto {
            self.bump_proto_epoch();
        }
        ok
    }

    /// Delete an own property on `id` splitting borrows between `objects` and `shapes`.
    #[inline]
    pub fn delete_obj_property(&mut self, id: ObjId, key: KeyId) -> bool {
        let mut mutated_proto = false;
        let ok = if let Some(Some(obj)) = self.objects.get_mut(id.0 as usize) {
            mutated_proto = obj.is_prototype;
            obj.delete_own_property(key, &self.shapes)
        } else {
            true
        };
        if ok && mutated_proto {
            self.bump_proto_epoch();
        }
        ok
    }

    /// Freeze an object (`Object.freeze`) splitting borrows between `objects` and `shapes`.
    pub fn freeze_obj(&mut self, id: ObjId) {
        let mut mutated_proto = false;
        if let Some(Some(obj)) = self.objects.get_mut(id.0 as usize) {
            mutated_proto = obj.is_prototype;
            obj.convert_to_dictionary(&self.shapes);
            obj.extensible = false;
            if let Some(ref mut dict) = obj.dict {
                for (_, entry) in dict.iter_mut() {
                    entry.flags = PropFlags::from_bits(
                        entry.flags.bits() & !PropFlags::WRITABLE & !PropFlags::CONFIGURABLE,
                    );
                }
            }
        }
        if mutated_proto {
            self.bump_proto_epoch();
        }
    }

    /// Run a full Tri-Color Mark-Sweep GC cycle from all live VM roots.
    pub fn collect_garbage(&mut self, root_values: &[JsValue], root_objects: &[ObjId], root_upvalues: &[UpvalueId]) {
        let mut obj_marked = vec![false; self.objects.len()];
        let mut str_marked = vec![false; self.strings.len()];
        let mut upv_marked = vec![false; self.upvalues.len()];
        let mut gray_objs: Vec<ObjId> = Vec::with_capacity(64);
        let mut gray_upvs: Vec<UpvalueId> = Vec::with_capacity(16);

        let mark_val = |v: JsValue,
                        obj_m: &mut [bool],
                        str_m: &mut [bool],
                        gray_o: &mut Vec<ObjId>| {
            if let Some(oid) = v.as_obj_id() {
                let idx = oid.0 as usize;
                if idx < obj_m.len() && !obj_m[idx] {
                    obj_m[idx] = true;
                    gray_o.push(oid);
                }
            } else if let Some(sid) = v.as_str_id() {
                let idx = sid.0 as usize;
                if idx < str_m.len() {
                    str_m[idx] = true;
                }
            }
        };

        for &v in root_values {
            mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
        }
        for &oid in root_objects {
            let idx = oid.0 as usize;
            if idx < obj_marked.len() && !obj_marked[idx] {
                obj_marked[idx] = true;
                gray_objs.push(oid);
            }
        }
        for &uid in root_upvalues {
            let idx = uid.0 as usize;
            if idx < upv_marked.len() && !upv_marked[idx] {
                upv_marked[idx] = true;
                gray_upvs.push(uid);
            }
        }

        // Also mark string/object constants embedded in live FunctionProtos.
        for proto in &self.protos {
            for &c in &proto.constants {
                mark_val(c, &mut obj_marked, &mut str_marked, &mut gray_objs);
            }
        }

        // Iterative tri-color drain (zero recursion -> zero stack overflow on deep object graphs!).
        while !gray_objs.is_empty() || !gray_upvs.is_empty() {
            while let Some(uid) = gray_upvs.pop() {
                if let Some(cell) = self.upvalues.get(uid.0 as usize).and_then(|u| u.as_ref()) {
                    mark_val(cell.value, &mut obj_marked, &mut str_marked, &mut gray_objs);
                }
            }
            while let Some(oid) = gray_objs.pop() {
                let Some(obj) = self.objects.get(oid.0 as usize).and_then(|o| o.as_ref()) else {
                    continue;
                };
                if let Some(proto_id) = obj.prototype {
                    let idx = proto_id.0 as usize;
                    if idx < obj_marked.len() && !obj_marked[idx] {
                        obj_marked[idx] = true;
                        gray_objs.push(proto_id);
                    }
                }
                let mut trace_slot = |slot: SlotValue| match slot {
                    SlotValue::Data(v) => {
                        mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                    }
                    SlotValue::Accessor { get, set } => {
                        for acc in [get, set].into_iter().flatten() {
                            let idx = acc.0 as usize;
                            if idx < obj_marked.len() && !obj_marked[idx] {
                                obj_marked[idx] = true;
                                gray_objs.push(acc);
                            }
                        }
                    }
                };
                for &slot in &obj.slots {
                    trace_slot(slot);
                }
                if let Some(ref dict) = obj.dict {
                    for (_, entry) in dict {
                        trace_slot(entry.value);
                    }
                }
                match &obj.kind {
                    ObjectKind::Array(elems) => {
                        for &v in elems {
                            mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                    }
                    ObjectKind::Closure {
                        upvalues,
                        lexical_this,
                        home_object,
                        ..
                    } => {
                        for &uid in upvalues {
                            let idx = uid.0 as usize;
                            if idx < upv_marked.len() && !upv_marked[idx] {
                                upv_marked[idx] = true;
                                gray_upvs.push(uid);
                            }
                        }
                        if let Some(t) = *lexical_this {
                            mark_val(t, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                        if let Some(ho) = *home_object {
                            let idx = ho.0 as usize;
                            if idx < obj_marked.len() && !obj_marked[idx] {
                                obj_marked[idx] = true;
                                gray_objs.push(ho);
                            }
                        }
                    }
                    ObjectKind::BoundFunction {
                        target,
                        bound_this,
                        bound_args,
                    } => {
                        let idx = target.0 as usize;
                        if idx < obj_marked.len() && !obj_marked[idx] {
                            obj_marked[idx] = true;
                            gray_objs.push(*target);
                        }
                        mark_val(*bound_this, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        for &a in bound_args {
                            mark_val(a, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                    }
                    ObjectKind::Promise(state) => match state {
                        PromiseState::Pending {
                            on_fulfilled,
                            on_rejected,
                        } => {
                            for &(cb, child) in on_fulfilled.iter().chain(on_rejected.iter()) {
                                for o in cb.into_iter().chain(std::iter::once(child)) {
                                    let idx = o.0 as usize;
                                    if idx < obj_marked.len() && !obj_marked[idx] {
                                        obj_marked[idx] = true;
                                        gray_objs.push(o);
                                    }
                                }
                            }
                        }
                        PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => {
                            mark_val(*v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                    },
                    ObjectKind::Map { entries } => {
                        for &(k, v) in entries {
                            mark_val(k, &mut obj_marked, &mut str_marked, &mut gray_objs);
                            mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                    }
                    ObjectKind::Set { entries } => {
                        for &v in entries {
                            mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                        }
                    }
                    ObjectKind::Proxy { target, handler } => {
                        for o in [*target, *handler] {
                            let idx = o.0 as usize;
                            if idx < obj_marked.len() && !obj_marked[idx] {
                                obj_marked[idx] = true;
                                gray_objs.push(o);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Sweep unreachable slots and recalculate live estimated bytes accurately.
        let mut new_bytes = 0usize;
        let mut live_obj = 0usize;
        for (i, slot) in self.objects.iter_mut().enumerate() {
            if let Some(ref obj) = slot {
                if !obj_marked[i] {
                    *slot = None;
                    self.obj_free.push(i as u32);
                } else {
                    live_obj += 1;
                    new_bytes += obj.estimated_bytes();
                }
            }
        }
        let mut live_str = 0usize;
        for (i, slot) in self.strings.iter_mut().enumerate() {
            if let Some(ref s) = slot {
                if !str_marked[i] {
                    *slot = None;
                    self.str_free.push(i as u32);
                } else {
                    live_str += 1;
                    new_bytes += s.len() + 24;
                }
            }
        }
        let mut live_upv = 0usize;
        for (i, slot) in self.upvalues.iter_mut().enumerate() {
            if slot.is_some() {
                if !upv_marked[i] {
                    *slot = None;
                    self.upv_free.push(i as u32);
                } else {
                    live_upv += 1;
                    new_bytes += 24;
                }
            }
        }

        self.live_objects = live_obj;
        self.live_strings = live_str;
        self.live_upvalues = live_upv;
        self.allocated_bytes_est = new_bytes;
        self.gc_collections += 1;
        // Clear cached prototype values so GC never retains swept ObjIds inside IC slots.
        self.bump_proto_epoch();
        for proto in &mut self.protos {
            for ic in &mut proto.ic_slots {
                if ic.proto_holder.is_some() {
                    ic.proto_holder = None;
                    ic.proto_epoch = 0;
                    ic.proto_value = JsValue::UNDEFINED;
                }
            }
        }
        // Grow next GC trigger cleanly with a floor of 128 KiB.
        self.next_gc_threshold = (new_bytes.saturating_mul(2))
            .max(128 * 1024)
            .min(self.max_heap_bytes);
    }

    pub fn stats(&self) -> HeapStats {
        HeapStats {
            live_objects: self.live_objects,
            live_strings: self.live_strings,
            live_upvalues: self.live_upvalues,
            shape_count: self.shapes.shape_count(),
            gc_collections: self.gc_collections,
            estimated_bytes: self.allocated_bytes_est + self.shapes.estimated_memory_bytes(),
            max_heap_bytes: self.max_heap_bytes,
        }
    }
}
