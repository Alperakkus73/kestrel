//! Built-in ECMAScript standard library installation for `kestrel-js`.

pub mod array;
pub mod collections;
pub mod json;
pub mod math_number;
pub mod object;
pub mod regexp;
pub mod string;
pub mod typed_array;

use crate::vm::JsEngine;

/// Install the lean ES2024 standard library onto a freshly constructed `JsEngine`.
pub fn install_builtins(engine: &mut JsEngine) {
    object::install(engine).expect("install Object/Function/Proxy/Reflect");
    array::install(engine).expect("install Array");
    string::install(engine).expect("install String");
    math_number::install(engine).expect("install Math/Number/Boolean/globals");
    collections::install(engine).expect("install Map/Set/Promise/Date/RegExp/Error/JSON/console");
    typed_array::install(engine).expect("install ArrayBuffer/TypedArray/DataView/TextEncoder");
}
