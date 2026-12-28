//! `Array` constructor and complete `Array.prototype` ES2024 methods.

use crate::heap::ObjectKind;
use crate::shape::PropFlags;
use crate::value::JsValue;
use crate::vm::{JsEngine, JsError};

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    let ap = engine.array_proto;
    engine.define_method(ap, "push", 1, arr_push)?;
    engine.define_method(ap, "pop", 0, arr_pop)?;
    engine.define_method(ap, "shift", 0, arr_shift)?;
    engine.define_method(ap, "unshift", 1, arr_unshift)?;
    engine.define_method(ap, "slice", 2, arr_slice)?;
    engine.define_method(ap, "splice", 2, arr_splice)?;
    engine.define_method(ap, "concat", 1, arr_concat)?;
    engine.define_method(ap, "join", 1, arr_join)?;
    engine.define_method(ap, "indexOf", 1, arr_index_of)?;
    engine.define_method(ap, "lastIndexOf", 1, arr_last_index_of)?;
    engine.define_method(ap, "includes", 1, arr_includes)?;
    engine.define_method(ap, "reverse", 0, arr_reverse)?;
    engine.define_method(ap, "sort", 1, arr_sort)?;
    engine.define_method(ap, "map", 1, arr_map)?;
    engine.define_method(ap, "filter", 1, arr_filter)?;
    engine.define_method(ap, "reduce", 1, arr_reduce)?;
    engine.define_method(ap, "reduceRight", 1, arr_reduce_right)?;
    engine.define_method(ap, "forEach", 1, arr_for_each)?;
    engine.define_method(ap, "find", 1, arr_find)?;
    engine.define_method(ap, "findIndex", 1, arr_find_index)?;
    engine.define_method(ap, "some", 1, arr_some)?;
    engine.define_method(ap, "every", 1, arr_every)?;
    engine.define_method(ap, "flat", 1, arr_flat)?;
    engine.define_method(ap, "flatMap", 1, arr_flat_map)?;
    engine.define_method(ap, "fill", 1, arr_fill)?;
    engine.define_method(ap, "at", 1, arr_at)?;
    engine.define_method(ap, "keys", 0, arr_keys)?;
    engine.define_method(ap, "entries", 0, arr_entries)?;
    let values_fn = engine.register_static_method("values", 0, 0, arr_values)?;
    let values_k = engine.interner.intern("values");
    let sym_iter_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        ap,
        values_k,
        JsValue::from_obj_id(values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_own_data(
        ap,
        sym_iter_k,
        JsValue::from_obj_id(values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_method(ap, "toString", 0, |eng, this, _, _| {
        arr_join(eng, this, &[], 0)
    })?;

    let arr_ctor = engine.register_static_ctor("Array", 1, 0, array_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        arr_ctor,
        proto_k,
        JsValue::from_obj_id(ap),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        ap,
        ctor_k,
        JsValue::from_obj_id(arr_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(arr_ctor, "isArray", 1, arr_is_array)?;
    engine.define_method(arr_ctor, "from", 1, arr_from)?;
    engine.define_method(arr_ctor, "of", 0, arr_of)?;
    engine.set_global("Array", JsValue::from_obj_id(arr_ctor));
    Ok(())
}

fn arr_keys(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Array.prototype.keys called on null or undefined".into(),
        ));
    }
    let len_k = engine.interner.well_known.length;
    let len_v = engine.get_property(this, len_k)?;
    let len = (engine.to_number(len_v).max(0.0) as usize).min(1_000_000);
    let keys: Vec<JsValue> = (0..len).map(JsValue::from_usize).collect();
    engine.make_builtin_iterator(keys)
}

fn arr_values(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Array.prototype.values called on null or undefined".into(),
        ));
    }
    if let Some(oid) = this.as_obj_id() {
        if let Some(ObjectKind::Array(elems)) = engine.heap.get_obj(oid).map(|o| &o.kind) {
            let items = elems.clone();
            return engine.make_builtin_iterator(items);
        }
    }
    let len_k = engine.interner.well_known.length;
    let len_v = engine.get_property(this, len_k)?;
    let len = (engine.to_number(len_v).max(0.0) as usize).min(1_000_000);
    let mut items = Vec::with_capacity(len);
    for i in 0..len {
        items.push(engine.get_index(this, i)?);
    }
    engine.make_builtin_iterator(items)
}

fn arr_entries(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Array.prototype.entries called on null or undefined".into(),
        ));
    }
    let len_k = engine.interner.well_known.length;
    let len_v = engine.get_property(this, len_k)?;
    let len = (engine.to_number(len_v).max(0.0) as usize).min(1_000_000);
    let mut pairs = Vec::with_capacity(len);
    for i in 0..len {
        let v = engine.get_index(this, i)?;
        pairs.push(engine.alloc_array(vec![JsValue::from_usize(i), v])?);
    }
    engine.make_builtin_iterator(pairs)
}

fn array_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if args.len() == 1 && args[0].is_number() {
        let n = args[0].as_f64().unwrap_or(-1.0);
        if n.fract() != 0.0 || n < 0.0 || !n.is_finite() || n > 1_000_000.0 {
            return Err(JsError::RangeError("Invalid array length".into()));
        }
        return engine.alloc_array(vec![JsValue::UNDEFINED; n as usize]);
    }
    engine.alloc_array(args.to_vec())
}

fn arr_is_array(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let is_arr = args
        .first()
        .and_then(|v| v.as_obj_id())
        .and_then(|id| engine.heap.get_obj(id))
        .is_some_and(|o| matches!(o.kind, ObjectKind::Array(_)));
    Ok(JsValue::from_bool(is_arr))
}

fn arr_from(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let src = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let map_fn = args.get(1).copied().filter(|v| engine.is_callable(*v));
    let mut items = match engine.collect_iterable(src) {
        Ok(v) => v,
        Err(_) => {
            // Array-like `{ length: n }`
            let lk = engine.interner.well_known.length;
            let len_v = engine.get_property(src, lk)?;
            let len = (engine.to_number(len_v).max(0.0) as usize).min(100_000);
            let mut v = Vec::with_capacity(len);
            for i in 0..len {
                let k = engine.interner.intern(&i.to_string());
                v.push(engine.get_property(src, k)?);
            }
            v
        }
    };
    if let Some(cb) = map_fn {
        for (i, item) in items.iter_mut().enumerate() {
            *item = engine.call_value(cb, JsValue::UNDEFINED, &[*item, JsValue::from_usize(i)])?;
        }
    }
    engine.alloc_array(items)
}

fn arr_of(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    engine.alloc_array(args.to_vec())
}

fn norm_idx(idx: i64, len: usize) -> usize {
    let l = len as i64;
    if idx < 0 {
        (l + idx).max(0) as usize
    } else {
        idx.min(l) as usize
    }
}

fn arr_push(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                elems.extend_from_slice(args);
                return Ok(JsValue::from_usize(elems.len()));
            }
        }
    }
    Ok(JsValue::from_i32(0))
}

fn arr_pop(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                return Ok(elems.pop().unwrap_or(JsValue::UNDEFINED));
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn arr_shift(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                if !elems.is_empty() {
                    return Ok(elems.remove(0));
                }
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn arr_unshift(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                let mut next = Vec::with_capacity(args.len() + elems.len());
                next.extend_from_slice(args);
                next.extend_from_slice(elems);
                *elems = next;
                return Ok(JsValue::from_usize(elems.len()));
            }
        }
    }
    Ok(JsValue::from_i32(0))
}

fn arr_slice(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let elems = engine.extract_array_elements(this);
    let len = elems.len();
    let start = match args.first().copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, len),
        _ => 0,
    };
    let end = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, len),
        _ => len,
    };
    let sliced = if start < end {
        elems[start..end].to_vec()
    } else {
        Vec::new()
    };
    engine.alloc_array(sliced)
}

fn arr_splice(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return engine.alloc_array(Vec::new());
    };
    let len = engine.extract_array_elements(this).len();
    if args.is_empty() {
        return engine.alloc_array(Vec::new());
    }
    let start = norm_idx(engine.to_number(args[0]) as i64, len);
    let del_count = if args.len() == 1 {
        len.saturating_sub(start)
    } else {
        let dc = engine.to_number(args[1]);
        if dc.is_nan() || dc <= 0.0 {
            0
        } else {
            (dc as usize).min(len.saturating_sub(start))
        }
    };
    let insert = if args.len() > 2 { &args[2..] } else { &[] };
    let mut removed = Vec::new();
    if let Some(obj) = engine.heap.get_obj_mut(oid) {
        if let ObjectKind::Array(ref mut elems) = obj.kind {
            removed = elems.splice(start..start + del_count, insert.iter().copied()).collect();
        }
    }
    engine.alloc_array(removed)
}

fn arr_concat(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let mut out = engine.extract_array_elements(this);
    for &arg in args {
        let is_arr = arg
            .as_obj_id()
            .and_then(|id| engine.heap.get_obj(id))
            .is_some_and(|o| matches!(o.kind, ObjectKind::Array(_)));
        if is_arr {
            out.extend(engine.extract_array_elements(arg));
        } else {
            out.push(arg);
        }
    }
    engine.alloc_array(out)
}

fn arr_join(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let sep = match args.first().copied() {
        Some(v) if !v.is_undefined() => engine.value_to_string(v),
        _ => ",".to_owned(),
    };
    let elems = engine.extract_array_elements(this);
    let mut out = String::new();
    for (i, &el) in elems.iter().enumerate() {
        if i > 0 {
            out.push_str(&sep);
        }
        if !el.is_nullish() {
            out.push_str(&engine.value_to_string(el));
        }
    }
    engine.alloc_string_val(out)
}

fn arr_index_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let needle = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let from = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, elems.len()),
        _ => 0,
    };
    for (i, &el) in elems.iter().enumerate().skip(from) {
        if engine.strict_eq(el, needle) {
            return Ok(JsValue::from_usize(i));
        }
    }
    Ok(JsValue::from_i32(-1))
}

fn arr_last_index_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let needle = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    if elems.is_empty() {
        return Ok(JsValue::from_i32(-1));
    }
    let from = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => {
            let n = engine.to_number(v) as i64;
            if n < 0 {
                let adj = elems.len() as i64 + n;
                if adj < 0 {
                    return Ok(JsValue::from_i32(-1));
                }
                adj as usize
            } else {
                (n as usize).min(elems.len() - 1)
            }
        }
        _ => elems.len() - 1,
    };
    for i in (0..=from).rev() {
        if engine.strict_eq(elems[i], needle) {
            return Ok(JsValue::from_usize(i));
        }
    }
    Ok(JsValue::from_i32(-1))
}

fn arr_includes(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let needle = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let from = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, elems.len()),
        _ => 0,
    };
    for &el in elems.iter().skip(from) {
        if engine.same_value_zero(el, needle) {
            return Ok(JsValue::TRUE);
        }
    }
    Ok(JsValue::FALSE)
}

fn arr_reverse(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                elems.reverse();
            }
        }
    }
    Ok(this)
}

fn arr_sort(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cmp = args.first().copied().filter(|v| !v.is_undefined());
    let mut elems = engine.extract_array_elements(this);
    if elems.len() <= 1 {
        return Ok(this);
    }
    if let Some(cmp_fn) = cmp {
        if !engine.is_callable(cmp_fn) {
            return Err(JsError::TypeError("Sort comparator must be a function".into()));
        }
        // Stable merge sort calling JS comparator cleanly without panicking on Result.
        elems = merge_sort_js(engine, elems, cmp_fn)?;
    } else {
        let mut keyed: Vec<(bool, String, JsValue)> = elems
            .into_iter()
            .map(|v| (v.is_undefined(), engine.value_to_string(v), v))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        elems = keyed.into_iter().map(|(_, _, v)| v).collect();
    }
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut slot) = obj.kind {
                *slot = elems;
            }
        }
    }
    Ok(this)
}

fn merge_sort_js(
    engine: &mut JsEngine,
    mut list: Vec<JsValue>,
    cmp_fn: JsValue,
) -> Result<Vec<JsValue>, JsError> {
    if list.len() <= 1 {
        return Ok(list);
    }
    let mid = list.len() / 2;
    let right = merge_sort_js(engine, list.split_off(mid), cmp_fn)?;
    let left = merge_sort_js(engine, list, cmp_fn)?;
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        let ord_v = engine.call_value(cmp_fn, JsValue::UNDEFINED, &[left[i], right[j]])?;
        let ord = engine.to_number(ord_v);
        if ord <= 0.0 || ord.is_nan() {
            out.push(left[i]);
            i += 1;
        } else {
            out.push(right[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&left[i..]);
    out.extend_from_slice(&right[j..]);
    Ok(out)
}

fn arr_map(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let mut out = Vec::with_capacity(elems.len());
    for (i, el) in elems.into_iter().enumerate() {
        let v = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        out.push(v);
    }
    engine.alloc_array(out)
}

fn arr_filter(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let mut out = Vec::new();
    for (i, el) in elems.into_iter().enumerate() {
        let keep = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        if engine.is_truthy(keep) {
            out.push(el);
        }
    }
    engine.alloc_array(out)
}

fn arr_reduce(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let (mut acc, start) = if args.len() >= 2 {
        (args[1], 0)
    } else if !elems.is_empty() {
        (elems[0], 1)
    } else {
        return Err(JsError::TypeError(
            "Reduce of empty array with no initial value".into(),
        ));
    };
    for (i, &el) in elems.iter().enumerate().skip(start) {
        acc = engine.call_value(cb, JsValue::UNDEFINED, &[acc, el, JsValue::from_usize(i), this])?;
    }
    Ok(acc)
}

fn arr_reduce_right(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    let (mut acc, end) = if args.len() >= 2 {
        (args[1], elems.len())
    } else if !elems.is_empty() {
        (elems[elems.len() - 1], elems.len() - 1)
    } else {
        return Err(JsError::TypeError(
            "Reduce of empty array with no initial value".into(),
        ));
    };
    for i in (0..end).rev() {
        acc = engine.call_value(
            cb,
            JsValue::UNDEFINED,
            &[acc, elems[i], JsValue::from_usize(i), this],
        )?;
    }
    Ok(acc)
}

fn arr_for_each(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    for (i, el) in elems.into_iter().enumerate() {
        engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
    }
    Ok(JsValue::UNDEFINED)
}

fn arr_find(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    for (i, el) in elems.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(el);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn arr_find_index(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    for (i, el) in elems.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(JsValue::from_usize(i));
        }
    }
    Ok(JsValue::from_i32(-1))
}

fn arr_some(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    for (i, el) in elems.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(JsValue::TRUE);
        }
    }
    Ok(JsValue::FALSE)
}

fn arr_every(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let elems = engine.extract_array_elements(this);
    for (i, el) in elems.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[el, JsValue::from_usize(i), this])?;
        if !engine.is_truthy(hit) {
            return Ok(JsValue::FALSE);
        }
    }
    Ok(JsValue::TRUE)
}

fn flatten_into(engine: &JsEngine, elems: &[JsValue], depth: usize, out: &mut Vec<JsValue>) {
    for &el in elems {
        if depth > 0 {
            if let Some(oid) = el.as_obj_id() {
                if let Some(obj) = engine.heap.get_obj(oid) {
                    if let ObjectKind::Array(ref inner) = obj.kind {
                        flatten_into(engine, inner, depth - 1, out);
                        continue;
                    }
                }
            }
        }
        out.push(el);
    }
}

fn arr_flat(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let depth = match args.first().copied() {
        Some(v) if !v.is_undefined() => {
            let n = engine.to_number(v);
            if n.is_infinite() && n.is_sign_positive() {
                64
            } else if n > 0.0 {
                (n as usize).min(64)
            } else {
                0
            }
        }
        _ => 1,
    };
    let elems = engine.extract_array_elements(this);
    let mut out = Vec::new();
    flatten_into(engine, &elems, depth, &mut out);
    engine.alloc_array(out)
}

fn arr_flat_map(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let mapped = arr_map(engine, this, args, 0)?;
    arr_flat(engine, mapped, &[JsValue::from_i32(1)], 0)
}

fn arr_fill(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let fill_v = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let len = engine.extract_array_elements(this).len();
    let start = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, len),
        _ => 0,
    };
    let end = match args.get(2).copied() {
        Some(v) if !v.is_undefined() => norm_idx(engine.to_number(v) as i64, len),
        _ => len,
    };
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Array(ref mut elems) = obj.kind {
                for item in elems.iter_mut().take(end).skip(start) {
                    *item = fill_v;
                }
            }
        }
    }
    Ok(this)
}

fn arr_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let elems = engine.extract_array_elements(this);
    let idx = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as i64;
    let resolved = if idx < 0 {
        elems.len() as i64 + idx
    } else {
        idx
    };
    if resolved < 0 || (resolved as usize) >= elems.len() {
        return Ok(JsValue::UNDEFINED);
    }
    Ok(elems[resolved as usize])
}
