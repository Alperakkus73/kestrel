//! # `kestrel-js` — Ultra-Lightweight Pure-Rust ECMAScript Engine for Kestrel Browser
//!
//! Designed from first principles for mobile RAM efficiency and real-world modern web scripts:
//! - **8-byte NaN-boxed `JsValue`** (`100% safe Rust`, `Copy`, `Send + Sync`)
//! - **Homogeneous Arena Heap + Tri-Color Mark-Sweep GC** (`Send`, zero `Rc`, zero `unsafe`)
//! - **Hidden Classes (`ShapeTable`) + Monomorphic Inline Caches (`InlineCache`)**
//! - **ES2024 Lexer, Pratt/Recursive-Descent Parser, Lexical-Scope Bytecode Compiler, Stack/Hybrid VM**
//! - **Zero C/C++ dependencies** — compiles cleanly to Android `arm64-v8a` & `x86_64`

pub mod ast;
pub mod builtins;
pub mod bytecode;
pub mod compiler;
pub mod heap;
pub mod interner;
pub mod lexer;
pub mod module;
pub mod parser;
pub mod shape;
pub mod test262;
pub mod value;
pub mod vm;

pub use heap::{HeapStats, JsObject, ObjectKind, SlotValue, TypedArrayKind};
pub use module::{InMemoryModuleLoader, ModuleLoader};
pub use shape::{PropFlags, ShapeId};
pub use value::{JsValue, KeyId, ObjId, StrId, SymId};
pub use vm::{BoxedHostFn, IcStats, JsEngine, JsError, JsLimits, StaticNativeFn};

// Compile-time invariant: `JsEngine` MUST be `Send` so `kestrel-engine` needs ZERO dedicated OS worker threads!
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<JsEngine>();
};
