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

/// Numeric element format for ES2024 `TypedArray` views (`100% safe Rust`, zero `unsafe`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TypedArrayKind {
    Int8 = 0,
    Uint8 = 1,
    Uint8Clamped = 2,
    Int16 = 3,
    Uint16 = 4,
    Int32 = 5,
    Uint32 = 6,
    Float32 = 7,
    Float64 = 8,
}

impl TypedArrayKind {
    pub const ALL: [TypedArrayKind; 9] = [
        Self::Int8,
        Self::Uint8,
        Self::Uint8Clamped,
        Self::Int16,
        Self::Uint16,
        Self::Int32,
        Self::Uint32,
        Self::Float32,
        Self::Float64,
    ];

    #[inline]
    pub const fn from_tag(tag: u64) -> Option<Self> {
        match tag {
            0 => Some(Self::Int8),
            1 => Some(Self::Uint8),
            2 => Some(Self::Uint8Clamped),
            3 => Some(Self::Int16),
            4 => Some(Self::Uint16),
            5 => Some(Self::Int32),
            6 => Some(Self::Uint32),
            7 => Some(Self::Float32),
            8 => Some(Self::Float64),
            _ => None,
        }
    }

    #[inline]
    pub const fn elem_size(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 => 8,
        }
    }

    #[inline]
    pub const fn ctor_name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
        }
    }

    /// Read element at `byte_pos` (little-endian host byte order) into a NaN-boxed `JsValue`.
    #[inline]
    pub fn read_elem(self, buf: &[u8], byte_pos: usize) -> Option<JsValue> {
        let end = byte_pos.checked_add(self.elem_size())?;
        let slice = buf.get(byte_pos..end)?;
        Some(match self {
            Self::Int8 => JsValue::from_i32(slice[0] as i8 as i32),
            Self::Uint8 | Self::Uint8Clamped => JsValue::from_i32(slice[0] as i32),
            Self::Int16 => JsValue::from_i32(i16::from_le_bytes([slice[0], slice[1]]) as i32),
            Self::Uint16 => JsValue::from_i32(u16::from_le_bytes([slice[0], slice[1]]) as i32),
            Self::Int32 => {
                JsValue::from_i32(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
            }
            Self::Uint32 => {
                let v = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                if v <= i32::MAX as u32 {
                    JsValue::from_i32(v as i32)
                } else {
                    JsValue::from_f64(v as f64)
                }
            }
            Self::Float32 => {
                let v = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as f64;
                JsValue::from_f64(v)
            }
            Self::Float64 => {
                let v = f64::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ]);
                JsValue::from_f64(v)
            }
        })
    }

    /// Write ECMAScript numeric value `n` at `byte_pos` following ES2024 coercion semantics.
    #[inline]
    pub fn write_elem(self, buf: &mut [u8], byte_pos: usize, n: f64) {
        let Some(end) = byte_pos.checked_add(self.elem_size()) else {
            return;
        };
        let Some(slice) = buf.get_mut(byte_pos..end) else {
            return;
        };
        match self {
            Self::Int8 => {
                let i = crate::value::to_int32(n) as i8;
                slice[0] = i as u8;
            }
            Self::Uint8 => {
                let u = crate::value::to_uint32(n) as u8;
                slice[0] = u;
            }
            Self::Uint8Clamped => {
                let u = if n.is_nan() || n <= 0.0 {
                    0u8
                } else if n >= 255.0 {
                    255u8
                } else {
                    // ES2024 ToUint8Clamp: round half to even
                    let f = n.floor();
                    let diff = n - f;
                    if diff < 0.5 {
                        f as u8
                    } else if diff > 0.5 || (f as u64) % 2 == 1 {
                        (f + 1.0) as u8
                    } else {
                        f as u8
                    }
                };
                slice[0] = u;
            }
            Self::Int16 => {
                let i = crate::value::to_int32(n) as i16;
                slice.copy_from_slice(&i.to_le_bytes());
            }
            Self::Uint16 => {
                let u = crate::value::to_uint32(n) as u16;
                slice.copy_from_slice(&u.to_le_bytes());
            }
            Self::Int32 => {
                let i = crate::value::to_int32(n);
                slice.copy_from_slice(&i.to_le_bytes());
            }
            Self::Uint32 => {
                let u = crate::value::to_uint32(n);
                slice.copy_from_slice(&u.to_le_bytes());
            }
            Self::Float32 => {
                let f = n as f32;
                slice.copy_from_slice(&f.to_le_bytes());
            }
            Self::Float64 => {
                slice.copy_from_slice(&n.to_le_bytes());
            }
        }
    }
}

/// Specialized internal payload for JS objects (`Ordinary`, `Array`, `Closure`, `Promise`, etc.).
#[derive(Debug, Clone)]
pub enum ObjectKind {
    Ordinary,
    Array(Vec<JsValue>),
    ArrayBuffer {
        data: Vec<u8>,
    },
    TypedArray {
        kind: TypedArrayKind,
        buffer: ObjId,
        byte_offset: usize,
        length: usize,
    },
    DataView {
        buffer: ObjId,
        byte_offset: usize,
        byte_length: usize,
    },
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
        /// Whether `new` / `Reflect.construct` is permitted (`false` for built-in methods/getters).
        is_constructor: bool,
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
    WeakMap {
        entries: Vec<(ObjId, JsValue)>,
    },
    WeakSet {
        entries: Vec<ObjId>,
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
    /// Bitmask tracking deletion of virtual Function `name` (`1`) / `length` (`2`) properties.
    pub fn_deleted_mask: u8,
}

impl JsObject {
    pub const FN_DEL_NAME: u8 = 1 << 0;
    pub const FN_DEL_LENGTH: u8 = 1 << 1;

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
            fn_deleted_mask: 0,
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
            fn_deleted_mask: 0,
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
            ObjectKind::ArrayBuffer { data } => data.capacity(),
            ObjectKind::Closure { upvalues, .. } => upvalues.capacity() * 4,
            ObjectKind::BoundFunction { bound_args, .. } => bound_args.capacity() * 8,
            ObjectKind::Map { entries } => entries.capacity() * 16,
            ObjectKind::Set { entries } => entries.capacity() * 8,
            ObjectKind::WeakMap { entries } => entries.capacity() * 16,
            ObjectKind::WeakSet { entries } => entries.capacity() * 4,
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

    /// Seal an object (`Object.seal`): non-extensible and all own properties non-configurable.
    pub fn seal_obj(&mut self, id: ObjId) {
        let mut mutated_proto = false;
        if let Some(Some(obj)) = self.objects.get_mut(id.0 as usize) {
            mutated_proto = obj.is_prototype;
            obj.convert_to_dictionary(&self.shapes);
            obj.extensible = false;
            if let Some(ref mut dict) = obj.dict {
                for (_, entry) in dict.iter_mut() {
                    entry.flags =
                        PropFlags::from_bits(entry.flags.bits() & !PropFlags::CONFIGURABLE);
                }
            }
        }
        if mutated_proto {
            self.bump_proto_epoch();
        }
    }

    /// Mark an object non-extensible (`Object.preventExtensions`).
    pub fn prevent_extensions(&mut self, id: ObjId) {
        if let Some(Some(obj)) = self.objects.get_mut(id.0 as usize) {
            obj.extensible = false;
        }
    }

    /// Check `Object.isSealed`: non-extensible and every own property is non-configurable.
    pub fn is_sealed_obj(&self, id: ObjId) -> bool {
        let Some(obj) = self.get_obj(id) else {
            return true;
        };
        if obj.extensible {
            return false;
        }
        if let ObjectKind::Array(elems) = &obj.kind {
            if !elems.is_empty() {
                return false;
            }
        }
        for k in obj.own_keys(&self.shapes, false) {
            if let Some((_, flags)) = obj.get_own_entry(k, &self.shapes) {
                if flags.configurable() {
                    return false;
                }
            }
        }
        true
    }

    /// Check `Object.isFrozen`: non-extensible, non-configurable, and all own data props non-writable.
    pub fn is_frozen_obj(&self, id: ObjId) -> bool {
        let Some(obj) = self.get_obj(id) else {
            return true;
        };
        if obj.extensible {
            return false;
        }
        if let ObjectKind::Array(elems) = &obj.kind {
            if !elems.is_empty() {
                return false;
            }
        }
        for k in obj.own_keys(&self.shapes, false) {
            if let Some((_, flags)) = obj.get_own_entry(k, &self.shapes) {
                if flags.configurable() || (!flags.is_accessor() && flags.writable()) {
                    return false;
                }
            }
        }
        true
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
                    ObjectKind::TypedArray { buffer, .. } | ObjectKind::DataView { buffer, .. } => {
                        let idx = buffer.0 as usize;
                        if idx < obj_marked.len() && !obj_marked[idx] {
                            obj_marked[idx] = true;
                            gray_objs.push(*buffer);
                        }
                    }
                    _ => {}
                }
            }

            // Ephemeron fixpoint pass for live WeakMaps: if a live WeakMap has an entry
            // whose key object is marked reachable, its associated value becomes reachable too.
            if gray_objs.is_empty() && gray_upvs.is_empty() {
                for (i, slot) in self.objects.iter().enumerate() {
                    if !obj_marked[i] {
                        continue;
                    }
                    if let Some(obj) = slot {
                        if let ObjectKind::WeakMap { entries } = &obj.kind {
                            for &(k, v) in entries {
                                let kidx = k.0 as usize;
                                if kidx < obj_marked.len() && obj_marked[kidx] {
                                    mark_val(v, &mut obj_marked, &mut str_marked, &mut gray_objs);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Sweep unreachable slots and prune dead WeakMap/WeakSet keys before recalculating bytes.
        let mut new_bytes = 0usize;
        let mut live_obj = 0usize;
        for (i, slot) in self.objects.iter_mut().enumerate() {
            if let Some(ref mut obj) = slot {
                if !obj_marked[i] {
                    *slot = None;
                    self.obj_free.push(i as u32);
                } else {
                    match &mut obj.kind {
                        ObjectKind::WeakMap { entries } => {
                            entries.retain(|(k, _)| {
                                let kidx = k.0 as usize;
                                kidx < obj_marked.len() && obj_marked[kidx]
                            });
                        }
                        ObjectKind::WeakSet { entries } => {
                            entries.retain(|k| {
                                let kidx = k.0 as usize;
                                kidx < obj_marked.len() && obj_marked[kidx]
                            });
                        }
                        _ => {}
                    }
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
