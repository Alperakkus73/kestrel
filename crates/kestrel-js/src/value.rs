//! 8-byte NaN-boxed ECMAScript `JsValue` (100% safe Rust, `Copy`, `Send + Sync`).
//!
//! Bit layout:
//! - Standard IEEE-754 `f64` values (with all NaNs canonicalized to positive quiet NaN
//!   `0x7FF8_0000_0000_0000`, so NO float ever sets `0xFFF8_0000_0000_0000`!).
//! - Negative quiet-NaN space (`0xFFF8_...` .. `0xFFFF_...`) encodes 3-bit tags + 48-bit payloads:
//!   - `0xFFF8`: Special sentinels (`undefined`, `null`, `false`, `true`, `empty` TDZ/hole)
//!   - `0xFFF9`: Inline signed 32-bit integer (`i32`) fast-path (excluding `-0.0`, which stays `f64`)
//!   - `0xFFFA`: Heap-allocated string handle (`StrId(u32)`)
//!   - `0xFFFB`: Heap-allocated object handle (`ObjId(u32)`)
//!   - `0xFFFC`: Symbol handle (`SymId(u32)`)
//!   - `0xFFFD`: Interned key handle (`KeyId(u32)`) — zero-allocation identifier/property strings

use std::fmt;

/// Positive canonical quiet NaN (sign bit = 0) so it never collides with our negative NaN tags.
pub const CANONICAL_NAN_BITS: u64 = 0x7FF8_0000_0000_0000;

/// Mask checking whether the value is in the negative quiet-NaN tagged space.
const TAG_PREFIX_MASK: u64 = 0xFFF8_0000_0000_0000;
/// Mask extracting the 16-bit tag header (bits 48..63).
const TAG_HEADER_MASK: u64 = 0xFFFF_0000_0000_0000;
/// Mask extracting the 48-bit payload (bits 0..47).
const PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

const TAG_SPECIAL: u64 = 0xFFF8_0000_0000_0000;
const TAG_INT32: u64 = 0xFFF9_0000_0000_0000;
const TAG_STRING: u64 = 0xFFFA_0000_0000_0000;
const TAG_OBJECT: u64 = 0xFFFB_0000_0000_0000;
const TAG_SYMBOL: u64 = 0xFFFC_0000_0000_0000;
const TAG_KEY: u64 = 0xFFFD_0000_0000_0000;

const SPECIAL_UNDEFINED: u64 = 0;
const SPECIAL_NULL: u64 = 1;
const SPECIAL_FALSE: u64 = 2;
const SPECIAL_TRUE: u64 = 3;
const SPECIAL_EMPTY: u64 = 4;

/// 32-bit handle to an arena-allocated heap string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StrId(pub u32);

/// 32-bit handle to an arena-allocated heap object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjId(pub u32);

/// 32-bit handle to a JS `Symbol`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymId(pub u32);

/// 32-bit handle to an interned identifier / property key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyId(pub u32);

/// Compact 8-byte NaN-boxed ECMAScript value.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct JsValue(u64);

const _: () = assert!(std::mem::size_of::<JsValue>() == 8);

impl JsValue {
    pub const UNDEFINED: Self = Self(TAG_SPECIAL | SPECIAL_UNDEFINED);
    pub const NULL: Self = Self(TAG_SPECIAL | SPECIAL_NULL);
    pub const FALSE: Self = Self(TAG_SPECIAL | SPECIAL_FALSE);
    pub const TRUE: Self = Self(TAG_SPECIAL | SPECIAL_TRUE);
    /// Internal sentinel for uninitialized `let`/`const` (TDZ) and sparse array holes.
    pub const EMPTY: Self = Self(TAG_SPECIAL | SPECIAL_EMPTY);
    pub const NAN: Self = Self(CANONICAL_NAN_BITS);
    pub const ZERO: Self = Self(TAG_INT32);

    #[inline]
    pub const fn from_bool(b: bool) -> Self {
        if b {
            Self::TRUE
        } else {
            Self::FALSE
        }
    }

    #[inline]
    pub const fn from_i32(n: i32) -> Self {
        Self(TAG_INT32 | ((n as u32) as u64))
    }

    #[inline]
    pub fn from_f64(n: f64) -> Self {
        if n.is_nan() {
            return Self::NAN;
        }
        // Pack exact integer values into i32 fast-path while keeping -0.0 as f64.
        if n.fract() == 0.0 && n >= (i32::MIN as f64) && n <= (i32::MAX as f64) {
            if n == 0.0 && n.is_sign_negative() {
                return Self(n.to_bits());
            }
            return Self::from_i32(n as i32);
        }
        let bits = n.to_bits();
        debug_assert!((bits & TAG_PREFIX_MASK) != TAG_PREFIX_MASK);
        Self(bits)
    }

    #[inline]
    pub fn from_usize(n: usize) -> Self {
        if n <= i32::MAX as usize {
            Self::from_i32(n as i32)
        } else {
            Self::from_f64(n as f64)
        }
    }

    #[inline]
    pub const fn from_str_id(id: StrId) -> Self {
        Self(TAG_STRING | (id.0 as u64))
    }

    #[inline]
    pub const fn from_key_id(id: KeyId) -> Self {
        Self(TAG_KEY | (id.0 as u64))
    }

    #[inline]
    pub const fn from_obj_id(id: ObjId) -> Self {
        Self(TAG_OBJECT | (id.0 as u64))
    }

    #[inline]
    pub const fn from_sym_id(id: SymId) -> Self {
        Self(TAG_SYMBOL | (id.0 as u64))
    }

    #[inline]
    pub const fn raw_bits(self) -> u64 {
        self.0
    }

    #[inline]
    pub const fn is_tagged(self) -> bool {
        (self.0 & TAG_PREFIX_MASK) == TAG_PREFIX_MASK
    }

    #[inline]
    pub const fn is_f64(self) -> bool {
        !self.is_tagged()
    }

    #[inline]
    pub const fn is_i32(self) -> bool {
        (self.0 & TAG_HEADER_MASK) == TAG_INT32
    }

    #[inline]
    pub const fn is_number(self) -> bool {
        self.is_f64() || self.is_i32()
    }

    #[inline]
    pub const fn is_undefined(self) -> bool {
        self.0 == Self::UNDEFINED.0
    }

    #[inline]
    pub const fn is_null(self) -> bool {
        self.0 == Self::NULL.0
    }

    #[inline]
    pub const fn is_nullish(self) -> bool {
        self.is_undefined() || self.is_null()
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == Self::EMPTY.0
    }

    #[inline]
    pub const fn is_bool(self) -> bool {
        self.0 == Self::FALSE.0 || self.0 == Self::TRUE.0
    }

    #[inline]
    pub const fn is_heap_string(self) -> bool {
        (self.0 & TAG_HEADER_MASK) == TAG_STRING
    }

    #[inline]
    pub const fn is_key_string(self) -> bool {
        (self.0 & TAG_HEADER_MASK) == TAG_KEY
    }

    #[inline]
    pub const fn is_string(self) -> bool {
        self.is_heap_string() || self.is_key_string()
    }

    #[inline]
    pub const fn is_object(self) -> bool {
        (self.0 & TAG_HEADER_MASK) == TAG_OBJECT
    }

    #[inline]
    pub const fn is_symbol(self) -> bool {
        (self.0 & TAG_HEADER_MASK) == TAG_SYMBOL
    }

    #[inline]
    pub const fn as_bool(self) -> Option<bool> {
        match self.0 {
            x if x == Self::TRUE.0 => Some(true),
            x if x == Self::FALSE.0 => Some(false),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_i32(self) -> Option<i32> {
        if self.is_i32() {
            Some((self.0 & 0xFFFF_FFFF) as u32 as i32)
        } else {
            None
        }
    }

    #[inline]
    pub fn as_f64(self) -> Option<f64> {
        if self.is_f64() {
            Some(f64::from_bits(self.0))
        } else if self.is_i32() {
            Some(((self.0 & 0xFFFF_FFFF) as u32 as i32) as f64)
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_str_id(self) -> Option<StrId> {
        if self.is_heap_string() {
            Some(StrId((self.0 & PAYLOAD_MASK) as u32))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_key_id(self) -> Option<KeyId> {
        if self.is_key_string() {
            Some(KeyId((self.0 & PAYLOAD_MASK) as u32))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_obj_id(self) -> Option<ObjId> {
        if self.is_object() {
            Some(ObjId((self.0 & PAYLOAD_MASK) as u32))
        } else {
            None
        }
    }

    #[inline]
    pub const fn as_sym_id(self) -> Option<SymId> {
        if self.is_symbol() {
            Some(SymId((self.0 & PAYLOAD_MASK) as u32))
        } else {
            None
        }
    }

    /// ECMAScript `SameValue` (used by `Object.is`, `Map`, `Set` — distinguishes `-0` and `+0`, `NaN == NaN`).
    #[inline]
    pub fn same_value_primitive(self, other: Self) -> bool {
        if self.is_number() && other.is_number() {
            let a = self.as_f64().unwrap_or(f64::NAN);
            let b = other.as_f64().unwrap_or(f64::NAN);
            if a.is_nan() && b.is_nan() {
                return true;
            }
            if a == 0.0 && b == 0.0 {
                return a.is_sign_negative() == b.is_sign_negative();
            }
            return a == b;
        }
        self.0 == other.0
    }
}

/// ECMAScript `SameValueZero` (`NaN == NaN`, `-0 == +0`).
#[inline]
pub fn same_value_zero(a: JsValue, b: JsValue) -> bool {
    if a.is_number() && b.is_number() {
        let na = a.as_f64().unwrap_or(f64::NAN);
        let nb = b.as_f64().unwrap_or(f64::NAN);
        if na.is_nan() && nb.is_nan() {
            return true;
        }
        return na == nb;
    }
    a.0 == b.0
}

/// Convert an ECMAScript number to a canonical string per ES2024 `Number::toString(x, 10)`.
pub fn format_js_number(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_owned();
    }
    if n == 0.0 {
        return "0".to_owned();
    }
    if n.is_infinite() {
        return if n.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    if n.fract() == 0.0
        && n.abs() < 1e21
        && n >= (i64::MIN as f64)
        && n <= (i64::MAX as f64)
    {
        return (n as i64).to_string();
    }
    let abs = n.abs();
    if !(1e-6..1e21).contains(&abs) {
        let s = format!("{n:e}");
        // Normalize Rust's `1e-7` / `1e21` to JS's `1e-7` / `1e+21`.
        if let Some((mantissa, exp)) = s.split_once('e') {
            if exp.starts_with('-') {
                return format!("{mantissa}e{exp}");
            }
            return format!("{mantissa}e+{exp}");
        }
        return s;
    }
    n.to_string()
}

/// Parse a JS string into `f64` per ES2024 `StringToNumber`.
pub fn parse_js_number(s: &str) -> f64 {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if trimmed == "Infinity" || trimmed == "+Infinity" {
        return f64::INFINITY;
    }
    if trimmed == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(bin) = trimmed.strip_prefix("0b").or_else(|| trimmed.strip_prefix("0B")) {
        return u64::from_str_radix(bin, 2)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(oct) = trimmed.strip_prefix("0o").or_else(|| trimmed.strip_prefix("0O")) {
        return u64::from_str_radix(oct, 8)
            .map(|v| v as f64)
            .unwrap_or(f64::NAN);
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// ECMAScript `ToInt32` conversion (used by bitwise operators `|`, `&`, `^`, `<<`, `>>`).
#[inline]
pub fn to_int32(n: f64) -> i32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let int = n.trunc().rem_euclid(4_294_967_296.0);
    if int >= 2_147_483_648.0 {
        (int - 4_294_967_296.0) as i32
    } else {
        int as i32
    }
}

/// ECMAScript `ToUint32` conversion (used by `>>>` and array indices).
#[inline]
pub fn to_uint32(n: f64) -> u32 {
    to_int32(n) as u32
}

impl fmt::Debug for JsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_undefined() {
            write!(f, "JsValue(undefined)")
        } else if self.is_null() {
            write!(f, "JsValue(null)")
        } else if let Some(b) = self.as_bool() {
            write!(f, "JsValue({b})")
        } else if self.is_empty() {
            write!(f, "JsValue(<empty>)")
        } else if let Some(i) = self.as_i32() {
            write!(f, "JsValue(i32:{i})")
        } else if self.is_f64() {
            write!(f, "JsValue(f64:{})", f64::from_bits(self.0))
        } else if let Some(s) = self.as_str_id() {
            write!(f, "JsValue(Str({}))", s.0)
        } else if let Some(k) = self.as_key_id() {
            write!(f, "JsValue(Key({}))", k.0)
        } else if let Some(o) = self.as_obj_id() {
            write!(f, "JsValue(Obj({}))", o.0)
        } else if let Some(sym) = self.as_sym_id() {
            write!(f, "JsValue(Sym({}))", sym.0)
        } else {
            write!(f, "JsValue(0x{:016x})", self.0)
        }
    }
}

impl PartialEq for JsValue {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for JsValue {}
