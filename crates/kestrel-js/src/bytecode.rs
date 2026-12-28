//! Compact Bytecode IR, Inline Cache slots, and Exception Handler tables for `kestrel-js`.

use crate::shape::ShapeId;
use crate::value::{JsValue, KeyId, ObjId};

/// Monomorphic Property Inline Cache slot embedded per `GetProp` / `SetProp` instruction.
///
/// Supports both:
/// - **Own-property hits** (`proto_holder == None`): direct `slots[offset]` load/store when `obj.shape == shape_id`.
/// - **Prototype-holder hits** (`proto_holder == Some(pid)`): direct method/value load when
///   `obj.shape == shape_id && obj.prototype == Some(pid) && heap.proto_epoch == proto_epoch`.
#[derive(Debug, Clone, Copy)]
pub struct InlineCache {
    pub shape_id: ShapeId,
    pub offset: u16,
    pub is_accessor: bool,
    pub proto_holder: Option<ObjId>,
    pub proto_epoch: u32,
    pub proto_value: JsValue,
}

impl Default for InlineCache {
    fn default() -> Self {
        Self {
            shape_id: ShapeId::DICTIONARY,
            offset: 0,
            is_accessor: false,
            proto_holder: None,
            proto_epoch: 0,
            proto_value: JsValue::UNDEFINED,
        }
    }
}

/// Upvalue capture descriptor recorded at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpvalueDesc {
    pub is_local: bool,
    pub index: u16,
}

/// Try/catch/finally handler range in a `FunctionProto` bytecode stream.
#[derive(Debug, Clone, Copy)]
pub struct ExceptionHandler {
    pub try_start: u32,
    pub try_end: u32,
    pub catch_pc: Option<u32>,
    pub finally_pc: Option<u32>,
    pub stack_depth: u16,
}

/// Compact stack/hybrid VM opcodes with embedded inline-cache indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    // Constants & literals
    Const(u32),
    Undefined,
    Null,
    True,
    False,
    Empty,
    Int(i32),

    // Stack manipulation
    Pop,
    Dup,
    Dup2,
    Swap,
    /// Copy value `depth` below top (`0` = top) onto top.
    Peek(u8),

    // Local & Upvalue & Global variables
    GetLocal(u16),
    SetLocal(u16),
    /// Check TDZ (`Empty`) before returning local.
    GetLocalTdz(u16),
    GetUpvalue(u16),
    SetUpvalue(u16),
    CloseUpvalue(u16),
    GetGlobal(KeyId),
    /// `typeof ident` never throws `ReferenceError` on undeclared globals.
    GetGlobalTypeof(KeyId),
    SetGlobal(KeyId),
    DefGlobalVar(KeyId),
    GetThis,
    /// Push `arguments` array-like object for current frame.
    GetArguments,

    // Objects & Arrays & Properties
    NewObject,
    NewArray(u16),
    ArrayPush,
    ArraySpread,
    ObjectSpread,
    /// Read property using key + inline cache slot `ic_idx`.
    GetProp { key: KeyId, ic: u32 },
    /// Write property using key + inline cache slot `ic_idx` (stack: `[obj, val]` -> `[val]`).
    SetProp { key: KeyId, ic: u32 },
    /// Define own data property in object literal (stack: `[obj, val]` -> `[obj]`).
    DefineDataProp(KeyId),
    /// Define non-enumerable class method property (stack: `[obj, val]` -> `[obj]`).
    DefineMethodProp(KeyId),
    /// Define getter (`is_getter=true`) or setter on object/class (stack: `[obj, fn]` -> `[obj]`).
    DefineAccessorProp {
        key: KeyId,
        is_getter: bool,
        enumerable: bool,
    },
    /// Computed property read: `[obj, key]` -> `[val]`.
    GetElem,
    /// Computed property write: `[obj, key, val]` -> `[val]`.
    SetElem,
    /// Define computed own data property on literal: `[obj, key, val]` -> `[obj]`.
    DefineComputedProp,
    /// Define computed non-enumerable class method: `[obj, key, val]` -> `[obj]`.
    DefineComputedMethodProp,
    /// Define computed getter or setter on literal/class: `[obj, key, fn]` -> `[obj]`.
    DefineComputedAccessor {
        is_getter: bool,
        enumerable: bool,
    },
    /// Delete named property: `[obj]` -> `[bool]`.
    DeleteProp(KeyId),
    /// Delete computed property: `[obj, key]` -> `[bool]`.
    DeleteElem,
    /// `super.prop` lookup on current closure's home object prototype.
    GetSuperProp(KeyId),
    /// `Object.keys` / enumerable keys array for `for..in`: `[obj]` -> `[keys_array]`.
    ForInKeys,
    /// Create iterator (supports Array, String, Set, Map, custom `[Symbol.iterator]`): `[iterable]` -> `[iter_obj]`.
    GetIterator,
    /// Advance iterator: `[iter_obj]` -> `[iter_obj, value, done_bool]`.
    IteratorNext,
    /// Collect remaining elements of iterator into Array (for array destructuring `...rest`): `[iter_obj]` -> `[array]`.
    IteratorRest,
    /// Copy own properties excluding `exclude_count` keys on stack (for object destructuring `...rest`).
    ObjectRest(u16),

    // Arithmetic & Bitwise & Logical
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Neg,
    Pos,
    BitNot,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Ushr,
    Not,
    Typeof,
    Void,
    In,
    InstanceOf,

    // Comparisons
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Lte,
    Gt,
    Gte,

    // Control flow
    Jump(u32),
    JumpIfFalse(u32),
    JumpIfTrue(u32),
    /// Jump if top is null or undefined (leaves top on stack).
    JumpIfNullish(u32),
    /// Jump if top is NOT undefined (used for default values).
    JumpIfNotUndefined(u32),
    /// Increment loop counter for infinite-loop protection!
    LoopCheck,

    // Functions, Classes, Calls & Async
    MakeClosure {
        proto_idx: u32,
        capture_this: bool,
        is_constructor: bool,
        is_async: bool,
    },
    /// Attach `home_object` prototype & optionally wire `extends` subclass prototype chain.
    SetupClass {
        has_super: bool,
    },
    /// Call function: stack `[callee, arg0..argN-1]` -> `[result]` (`this = undefined`).
    Call(u16),
    /// Method call: stack `[this_val, callee, arg0..argN-1]` -> `[result]`.
    CallMethod(u16),
    /// Spread call: stack `[this_val, callee, args_array]` -> `[result]`.
    CallSpread,
    /// Constructor `new`: stack `[callee, arg0..argN-1]` -> `[instance]`.
    Construct(u16),
    /// Constructor `new` with spread: stack `[callee, args_array]` -> `[instance]`.
    ConstructSpread,
    Return,
    /// Await a value (unwraps resolved Promise or suspends/drains microtasks).
    Await,
    /// Create a RegExp object from `(pattern_const_idx, flags_const_idx)`.
    NewRegExp(u32, u32),

    // Exceptions
    Throw,
    /// Enter `finally` block preserving pending exception if any.
    EndFinally,

    // ES Modules
    /// Dynamic `import(specifier)`: pops specifier, pushes `Promise<ModuleNamespace>`.
    DynamicImport,
    /// Push `{ url }` metadata object for the active ES module.
    ImportMeta,
    /// Define enumerable live getter on exports object: pops `[exports_obj, getter_fn]`.
    ExportLiveBinding(KeyId),
    /// Copy/forward all non-`"default"` keys from dep namespace onto exports object: pops `[exports_obj, dep_ns]`.
    ExportStar,
}

/// Compiled bytecode chunk for a script or JS function.
#[derive(Debug, Clone)]
pub struct FunctionProto {
    pub name: KeyId,
    pub param_count: u16,
    pub local_count: u16,
    pub strict: bool,
    pub is_arrow: bool,
    pub is_async: bool,
    pub ops: Vec<Op>,
    pub constants: Vec<JsValue>,
    pub upvalues: Vec<UpvalueDesc>,
    pub handlers: Vec<ExceptionHandler>,
    pub ic_slots: Vec<InlineCache>,
}

impl FunctionProto {
    pub fn new(name: KeyId) -> Self {
        Self {
            name,
            param_count: 0,
            local_count: 0,
            strict: false,
            is_arrow: false,
            is_async: false,
            ops: Vec::new(),
            constants: Vec::new(),
            upvalues: Vec::new(),
            handlers: Vec::new(),
            ic_slots: Vec::new(),
        }
    }

    #[inline]
    pub fn emit(&mut self, op: Op) -> u32 {
        let idx = self.ops.len() as u32;
        self.ops.push(op);
        idx
    }

    #[inline]
    pub fn add_const(&mut self, val: JsValue) -> u32 {
        for (i, &existing) in self.constants.iter().enumerate() {
            if existing == val {
                return i as u32;
            }
        }
        let idx = self.constants.len() as u32;
        self.constants.push(val);
        idx
    }

    #[inline]
    pub fn alloc_ic(&mut self) -> u32 {
        let idx = self.ic_slots.len() as u32;
        self.ic_slots.push(InlineCache::default());
        idx
    }
}
