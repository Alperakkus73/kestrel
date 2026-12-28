//! `Math`, `Number`, `Boolean`, global parsing (`parseInt`, `parseFloat`, `isNaN`, `isFinite`),
//! and URI encoding/decoding (`encodeURIComponent`, `decodeURIComponent`, `encodeURI`, `decodeURI`).

use std::sync::atomic::{AtomicU64, Ordering};

use crate::shape::PropFlags;
use crate::value::{format_js_number, JsValue};
use crate::vm::{JsEngine, JsError};

static RNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    // Math object
    let math = engine.alloc_dict_object()?;
    let defs: &[(&str, f64)] = &[
        ("PI", std::f64::consts::PI),
        ("E", std::f64::consts::E),
        ("LN2", std::f64::consts::LN_2),
        ("LN10", std::f64::consts::LN_10),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("SQRT2", std::f64::consts::SQRT_2),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
    ];
    for &(name, val) in defs {
        let k = engine.interner.intern(name);
        engine.define_own_data(math, k, JsValue::from_f64(val), PropFlags::DATA_READONLY);
    }

    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    let math_tag = engine.alloc_string_val("Math".to_owned())?;
    engine.define_own_data(
        math,
        tag_k,
        math_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );

    engine.define_method(math, "abs", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).abs()))
    })?;
    engine.define_method(math, "floor", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).floor()))
    })?;
    engine.define_method(math, "ceil", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).ceil()))
    })?;
    engine.define_method(math, "round", 1, |e, _, a, _| {
        let n = e.to_number(arg0(a));
        let r = if n.is_nan() || n.is_infinite() || n == 0.0 {
            n
        } else if (-0.5..0.0).contains(&n) {
            -0.0
        } else {
            (n + 0.5).floor()
        };
        Ok(JsValue::from_f64(r))
    })?;
    engine.define_method(math, "trunc", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).trunc()))
    })?;
    engine.define_method(math, "sign", 1, |e, _, a, _| {
        let n = e.to_number(arg0(a));
        let r = if n.is_nan() || n == 0.0 {
            n
        } else if n > 0.0 {
            1.0
        } else {
            -1.0
        };
        Ok(JsValue::from_f64(r))
    })?;
    engine.define_method(math, "sqrt", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).sqrt()))
    })?;
    engine.define_method(math, "cbrt", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).cbrt()))
    })?;
    engine.define_method(math, "pow", 2, |e, _, a, _| {
        let base = e.to_number(arg0(a));
        let exp = e.to_number(arg_at(a, 1));
        let r = if exp.is_nan() {
            f64::NAN
        } else if exp == 0.0 {
            1.0
        } else if base.abs() == 1.0 && exp.is_infinite() {
            f64::NAN
        } else {
            base.powf(exp)
        };
        Ok(JsValue::from_f64(r))
    })?;
    engine.define_method(math, "sin", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).sin()))
    })?;
    engine.define_method(math, "cos", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).cos()))
    })?;
    engine.define_method(math, "tan", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).tan()))
    })?;
    engine.define_method(math, "asin", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).asin()))
    })?;
    engine.define_method(math, "acos", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).acos()))
    })?;
    engine.define_method(math, "atan", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).atan()))
    })?;
    engine.define_method(math, "atan2", 2, |e, _, a, _| {
        Ok(JsValue::from_f64(
            e.to_number(arg0(a)).atan2(e.to_number(arg_at(a, 1))),
        ))
    })?;
    engine.define_method(math, "sinh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).sinh()))
    })?;
    engine.define_method(math, "cosh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).cosh()))
    })?;
    engine.define_method(math, "tanh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).tanh()))
    })?;
    engine.define_method(math, "asinh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).asinh()))
    })?;
    engine.define_method(math, "acosh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).acosh()))
    })?;
    engine.define_method(math, "atanh", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).atanh()))
    })?;
    engine.define_method(math, "log", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).ln()))
    })?;
    engine.define_method(math, "log1p", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).ln_1p()))
    })?;
    engine.define_method(math, "log2", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).log2()))
    })?;
    engine.define_method(math, "log10", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).log10()))
    })?;
    engine.define_method(math, "exp", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).exp()))
    })?;
    engine.define_method(math, "expm1", 1, |e, _, a, _| {
        Ok(JsValue::from_f64(e.to_number(arg0(a)).exp_m1()))
    })?;
    engine.define_method(math, "fround", 1, |e, _, a, _| {
        Ok(JsValue::from_f64((e.to_number(arg0(a)) as f32) as f64))
    })?;
    engine.define_method(math, "min", 2, |e, _, a, _| {
        let mut best = f64::INFINITY;
        for &v in a {
            let n = e.to_number(v);
            if n.is_nan() {
                return Ok(JsValue::NAN);
            }
            if n < best || (n == 0.0 && best == 0.0 && n.is_sign_negative()) {
                best = n;
            }
        }
        Ok(JsValue::from_f64(best))
    })?;
    engine.define_method(math, "max", 2, |e, _, a, _| {
        let mut best = f64::NEG_INFINITY;
        for &v in a {
            let n = e.to_number(v);
            if n.is_nan() {
                return Ok(JsValue::NAN);
            }
            if n > best || (n == 0.0 && best == 0.0 && best.is_sign_negative()) {
                best = n;
            }
        }
        Ok(JsValue::from_f64(best))
    })?;
    engine.define_method(math, "hypot", 2, |e, _, a, _| {
        let mut sum = 0.0f64;
        for &v in a {
            let n = e.to_number(v);
            if n.is_infinite() {
                return Ok(JsValue::from_f64(f64::INFINITY));
            }
            sum += n * n;
        }
        Ok(JsValue::from_f64(sum.sqrt()))
    })?;
    engine.define_method(math, "imul", 2, |e, _, a, _| {
        let x = crate::value::to_int32(e.to_number(arg0(a)));
        let y = crate::value::to_int32(e.to_number(arg_at(a, 1)));
        Ok(JsValue::from_i32(x.wrapping_mul(y)))
    })?;
    engine.define_method(math, "clz32", 1, |e, _, a, _| {
        let x = crate::value::to_uint32(e.to_number(arg0(a)));
        Ok(JsValue::from_i32(x.leading_zeros() as i32))
    })?;
    engine.define_method(math, "random", 0, |_, _, _, _| {
        // Fast xorshift64* PRNG
        let mut x = RNG_STATE.load(Ordering::Relaxed);
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        RNG_STATE.store(x, Ordering::Relaxed);
        let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let unit = ((r >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        Ok(JsValue::from_f64(unit))
    })?;
    engine.set_global("Math", JsValue::from_obj_id(math));

    // Number.prototype & Number constructor
    let np = engine.number_proto;
    engine.define_method(np, "toFixed", 1, num_to_fixed)?;
    engine.define_method(np, "toString", 1, num_to_string)?;
    engine.define_method(np, "toPrecision", 1, num_to_precision)?;
    engine.define_method(np, "valueOf", 0, |_, this, _, _| Ok(this))?;

    let num_ctor = engine.register_static_ctor("Number", 1, 0, |e, _, a, _| {
        if a.is_empty() {
            Ok(JsValue::ZERO)
        } else {
            Ok(JsValue::from_f64(e.to_number(a[0])))
        }
    })?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        num_ctor,
        proto_k,
        JsValue::from_obj_id(np),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_own_data(
        np,
        ctor_k,
        JsValue::from_obj_id(num_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    let num_consts: &[(&str, f64)] = &[
        ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
        ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", f64::from_bits(1)),
        ("EPSILON", f64::EPSILON),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
        ("NaN", f64::NAN),
    ];
    for &(name, val) in num_consts {
        let k = engine.interner.intern(name);
        engine.define_own_data(num_ctor, k, JsValue::from_f64(val), PropFlags::DATA_READONLY);
    }
    engine.define_method(num_ctor, "isNaN", 1, |_, _, a, _| {
        let is_nan = arg0(a).as_f64().is_some_and(f64::is_nan);
        Ok(JsValue::from_bool(is_nan))
    })?;
    engine.define_method(num_ctor, "isFinite", 1, |_, _, a, _| {
        let is_fin = arg0(a).as_f64().is_some_and(f64::is_finite);
        Ok(JsValue::from_bool(is_fin))
    })?;
    engine.define_method(num_ctor, "isInteger", 1, |_, _, a, _| {
        let ok = arg0(a)
            .as_f64()
            .is_some_and(|n| n.is_finite() && n.fract() == 0.0);
        Ok(JsValue::from_bool(ok))
    })?;
    engine.define_method(num_ctor, "isSafeInteger", 1, |_, _, a, _| {
        let ok = arg0(a)
            .as_f64()
            .is_some_and(|n| n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0);
        Ok(JsValue::from_bool(ok))
    })?;
    let pi_fn = engine.register_static_method("parseInt", 2, 0, global_parse_int)?;
    let pf_fn = engine.register_static_method("parseFloat", 1, 0, global_parse_float)?;
    let pi_k = engine.interner.intern("parseInt");
    let pf_k = engine.interner.intern("parseFloat");
    engine.define_own_data(
        num_ctor,
        pi_k,
        JsValue::from_obj_id(pi_fn),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_own_data(
        num_ctor,
        pf_k,
        JsValue::from_obj_id(pf_fn),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(np, "toLocaleString", 0, |e, this, _, _| {
        let n = if this.as_obj_id() == Some(e.number_proto) {
            0.0
        } else {
            e.to_number(this)
        };
        e.alloc_string_val(format_js_number(n))
    })?;
    engine.set_global("Number", JsValue::from_obj_id(num_ctor));

    // Boolean.prototype & Boolean
    let bp = engine.boolean_proto;
    engine.define_method(bp, "toString", 0, |e, this, _, _| {
        let s = e.value_to_string(this);
        e.alloc_string_val(s)
    })?;
    let bool_ctor = engine.register_static_fn("Boolean", 1, 0, |e, _, a, _| {
        Ok(JsValue::from_bool(e.is_truthy(arg0(a))))
    })?;
    engine.define_own_data(
        bool_ctor,
        proto_k,
        JsValue::from_obj_id(bp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        bp,
        ctor_k,
        JsValue::from_obj_id(bool_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("Boolean", JsValue::from_obj_id(bool_ctor));

    // Global functions & constants (NaN/Infinity/undefined are non-writable, non-enumerable, non-configurable)
    let g = engine.global;
    let nan_k = engine.interner.well_known.nan;
    let inf_k = engine.interner.well_known.infinity;
    let undef_k = engine.interner.well_known.undefined;
    engine.define_own_data(g, nan_k, JsValue::NAN, PropFlags::DATA_READONLY);
    engine.define_own_data(
        g,
        inf_k,
        JsValue::from_f64(f64::INFINITY),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(g, undef_k, JsValue::UNDEFINED, PropFlags::DATA_READONLY);
    engine.set_global("globalThis", JsValue::from_obj_id(g));

    engine.set_global("parseInt", JsValue::from_obj_id(pi_fn));
    engine.set_global("parseFloat", JsValue::from_obj_id(pf_fn));
    let isnan_fn = engine.register_static_method("isNaN", 1, 0, |e, _, a, _| {
        Ok(JsValue::from_bool(e.to_number(arg0(a)).is_nan()))
    })?;
    engine.set_global("isNaN", JsValue::from_obj_id(isnan_fn));
    let isfin_fn = engine.register_static_method("isFinite", 1, 0, |e, _, a, _| {
        Ok(JsValue::from_bool(e.to_number(arg0(a)).is_finite()))
    })?;
    engine.set_global("isFinite", JsValue::from_obj_id(isfin_fn));
    let enc_comp =
        engine.register_static_method("encodeURIComponent", 1, 0, encode_uri_component)?;
    engine.set_global("encodeURIComponent", JsValue::from_obj_id(enc_comp));
    let dec_comp =
        engine.register_static_method("decodeURIComponent", 1, 0, decode_uri_component)?;
    engine.set_global("decodeURIComponent", JsValue::from_obj_id(dec_comp));
    let enc_uri = engine.register_static_method("encodeURI", 1, 0, encode_uri)?;
    engine.set_global("encodeURI", JsValue::from_obj_id(enc_uri));
    let dec_uri = engine.register_static_method("decodeURI", 1, 0, decode_uri_component)?;
    engine.set_global("decodeURI", JsValue::from_obj_id(dec_uri));

    Ok(())
}

#[inline]
fn arg0(args: &[JsValue]) -> JsValue {
    args.first().copied().unwrap_or(JsValue::UNDEFINED)
}

#[inline]
fn arg_at(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

fn num_to_fixed(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let n = engine.to_number(this);
    let digits = match args.first().copied() {
        Some(v) if !v.is_undefined() => {
            let d = engine.to_number(v) as i32;
            if !(0..=100).contains(&d) {
                return Err(JsError::RangeError(
                    "toFixed() digits argument must be between 0 and 100".into(),
                ));
            }
            d as usize
        }
        _ => 0,
    };
    let s = if !n.is_finite() {
        format_js_number(n)
    } else {
        format!("{n:.digits$}")
    };
    engine.alloc_string_val(s)
}

fn num_to_string(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let n = engine.to_number(this);
    let radix = match args.first().copied() {
        Some(v) if !v.is_undefined() => engine.to_number(v) as i32,
        _ => 10,
    };
    if !(2..=36).contains(&radix) {
        return Err(JsError::RangeError("toString() radix must be between 2 and 36".into()));
    }
    if radix == 10 || !n.is_finite() {
        return engine.alloc_string_val(format_js_number(n));
    }
    let neg = n < 0.0;
    let mut int = n.abs().trunc() as u64;
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    if int == 0 {
        buf.push(b'0');
    } else {
        let r = radix as u64;
        while int > 0 {
            buf.push(digits[(int % r) as usize]);
            int /= r;
        }
        buf.reverse();
    }
    let mut s = String::from_utf8(buf).unwrap_or_default();
    if neg {
        s.insert(0, '-');
    }
    engine.alloc_string_val(s)
}

fn num_to_precision(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let n = engine.to_number(this);
    if args.is_empty() || args[0].is_undefined() || !n.is_finite() {
        return engine.alloc_string_val(format_js_number(n));
    }
    let p = engine.to_number(args[0]) as i32;
    if !(1..=100).contains(&p) {
        return Err(JsError::RangeError("toPrecision() argument out of range".into()));
    }
    let s = format!("{n:.prec$}", prec = (p as usize).saturating_sub(1));
    engine.alloc_string_val(s)
}

fn global_parse_int(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let raw = engine.value_to_string(arg0(args));
    let mut s = raw.trim_start();
    let mut neg = false;
    if let Some(rest) = s.strip_prefix('-') {
        neg = true;
        s = rest;
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest;
    }
    let mut radix = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => crate::value::to_int32(engine.to_number(v)),
        _ => 0,
    };
    if radix == 0 {
        if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            radix = 16;
            s = rest;
        } else {
            radix = 10;
        }
    } else if radix == 16 {
        if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            s = rest;
        }
    }
    if !(2..=36).contains(&radix) {
        return Ok(JsValue::NAN);
    }
    let r = radix as u32;
    let mut acc = 0.0f64;
    let mut any = false;
    for ch in s.chars() {
        if let Some(d) = ch.to_digit(r) {
            acc = acc * (r as f64) + (d as f64);
            any = true;
        } else {
            break;
        }
    }
    if !any {
        return Ok(JsValue::NAN);
    }
    Ok(JsValue::from_f64(if neg { -acc } else { acc }))
}

fn global_parse_float(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let raw = engine.value_to_string(arg0(args));
    let s = raw.trim_start();
    if s.starts_with("Infinity") || s.starts_with("+Infinity") {
        return Ok(JsValue::from_f64(f64::INFINITY));
    }
    if s.starts_with("-Infinity") {
        return Ok(JsValue::from_f64(f64::NEG_INFINITY));
    }
    let bytes = s.as_bytes();
    let mut end = 0usize;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end += 1;
    }
    let mut has_digit = false;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        has_digit = true;
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        end += 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            has_digit = true;
            end += 1;
        }
    }
    if has_digit && end < bytes.len() && matches!(bytes[end], b'e' | b'E') {
        let exp_start = end;
        end += 1;
        if end < bytes.len() && matches!(bytes[end], b'+' | b'-') {
            end += 1;
        }
        let digit_start = end;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == digit_start {
            end = exp_start;
        }
    }
    if !has_digit {
        return Ok(JsValue::NAN);
    }
    let n = s[..end].parse::<f64>().unwrap_or(f64::NAN);
    Ok(JsValue::from_f64(n))
}

fn percent_encode(input: &str, keep_uri_reserved: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unescaped = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
            || (keep_uri_reserved
                && matches!(
                    b,
                    b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'#'
                ));
        if unescaped {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_uri_component(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(arg0(args));
    engine.alloc_string_val(percent_encode(&s, false))
}

fn encode_uri(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(arg0(args));
    engine.alloc_string_val(percent_encode(&s, true))
}

fn decode_uri_component(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(arg0(args));
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            return Err(JsError::SyntaxError("URI malformed".into()));
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded =
        String::from_utf8(out).map_err(|_| JsError::SyntaxError("URI malformed UTF-8".into()))?;
    engine.alloc_string_val(decoded)
}
