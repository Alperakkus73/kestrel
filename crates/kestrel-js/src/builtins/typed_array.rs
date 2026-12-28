//! ES2024 Binary Data Built-ins: `ArrayBuffer`, `TypedArray` (all 9 numeric views), `DataView`,
//! `TextEncoder`, and `TextDecoder` (`100% safe Rust`, zero `unsafe`, shared `%TypedArray%.prototype`).

use crate::heap::{JsObject, ObjectKind, TypedArrayKind};
use crate::shape::PropFlags;
use crate::value::{to_int32, to_uint32, JsValue, ObjId};
use crate::vm::{JsEngine, JsError};

const MAX_BUFFER_BYTES: usize = 64 * 1024 * 1024; // 64 MiB hard mobile safety ceiling

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    install_array_buffer(engine)?;
    install_typed_arrays(engine)?;
    install_data_view(engine)?;
    install_text_codec(engine)?;
    Ok(())
}

// ============================================================================
// ArrayBuffer
// ============================================================================

fn install_array_buffer(engine: &mut JsEngine) -> Result<(), JsError> {
    let abp = engine.array_buffer_proto;
    engine.define_method(abp, "slice", 2, ab_slice)?;
    engine.define_non_enum_getter(abp, "byteLength", 0, ab_byte_length_getter)?;
    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    let ab_tag = engine.alloc_string_val("ArrayBuffer".to_owned())?;
    engine.define_own_data(
        abp,
        tag_k,
        ab_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );

    let ab_ctor = engine.register_static_fn("ArrayBuffer", 1, 0, ab_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        ab_ctor,
        proto_k,
        JsValue::from_obj_id(abp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        abp,
        ctor_k,
        JsValue::from_obj_id(ab_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(ab_ctor, "isView", 1, ab_is_view)?;
    engine.set_global("ArrayBuffer", JsValue::from_obj_id(ab_ctor));
    Ok(())
}

fn ab_byte_length_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Err(JsError::TypeError(
            "Method get ArrayBuffer.prototype.byteLength called on incompatible receiver".into(),
        ));
    };
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::ArrayBuffer { data }) => Ok(JsValue::from_usize(data.len())),
        _ => Err(JsError::TypeError(
            "Method get ArrayBuffer.prototype.byteLength called on incompatible receiver".into(),
        )),
    }
}

fn ab_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let len_f = args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0);
    let byte_len = to_index(len_f, "Invalid ArrayBuffer length")?;
    if byte_len > MAX_BUFFER_BYTES || byte_len > engine.limits.max_heap_bytes {
        return Err(JsError::RangeError(
            "ArrayBuffer allocation exceeds mobile heap limit".into(),
        ));
    }
    let id = engine.alloc_array_buffer(vec![0u8; byte_len])?;
    Ok(JsValue::from_obj_id(id))
}

fn ab_is_view(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let is_v = args
        .first()
        .and_then(|v| v.as_obj_id())
        .and_then(|id| engine.heap.get_obj(id))
        .is_some_and(|o| {
            matches!(
                o.kind,
                ObjectKind::TypedArray { .. } | ObjectKind::DataView { .. }
            )
        });
    Ok(JsValue::from_bool(is_v))
}

fn ab_slice(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Err(JsError::TypeError(
            "ArrayBuffer.prototype.slice called on non-ArrayBuffer".into(),
        ));
    };
    let len = match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::ArrayBuffer { data }) => data.len(),
        _ => {
            return Err(JsError::TypeError(
                "ArrayBuffer.prototype.slice called on non-ArrayBuffer".into(),
            ))
        }
    };
    let start = clamp_slice_index(
        args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0),
        len,
    );
    let end = match args.get(1).filter(|v| !v.is_undefined()) {
        None => len,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let new_data = match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::ArrayBuffer { data }) => {
            if end > start {
                data[start..end].to_vec()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    let new_id = engine.alloc_array_buffer(new_data)?;
    Ok(JsValue::from_obj_id(new_id))
}

// ============================================================================
// %TypedArray%.prototype & All 9 TypedArray Constructors
// ============================================================================

fn ta_buffer_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, _, buffer, _, _) = extract_ta(engine, this)?;
    Ok(JsValue::from_obj_id(buffer))
}

fn ta_byte_length_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, _, _, len) = extract_ta(engine, this)?;
    Ok(JsValue::from_usize(len.saturating_mul(kind.elem_size())))
}

fn ta_byte_offset_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, _, _, byte_offset, _) = extract_ta(engine, this)?;
    Ok(JsValue::from_usize(byte_offset))
}

fn ta_length_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, _, _, _, len) = extract_ta(engine, this)?;
    Ok(JsValue::from_usize(len))
}

fn ta_to_string_tag_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::TypedArray { kind, .. }) => {
            engine.alloc_string_val(kind.ctor_name().to_owned())
        }
        _ => Ok(JsValue::UNDEFINED),
    }
}

fn install_typed_arrays(engine: &mut JsEngine) -> Result<(), JsError> {
    let tap = engine.typed_array_proto;
    engine.define_non_enum_getter(tap, "buffer", 0, ta_buffer_getter)?;
    engine.define_non_enum_getter(tap, "byteLength", 0, ta_byte_length_getter)?;
    engine.define_non_enum_getter(tap, "byteOffset", 0, ta_byte_offset_getter)?;
    engine.define_non_enum_getter(tap, "length", 0, ta_length_getter)?;
    let tag_getter =
        engine.register_static_method("get [Symbol.toStringTag]", 0, 0, ta_to_string_tag_getter)?;
    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    engine.heap.set_obj_property(
        tap,
        tag_k,
        crate::heap::SlotValue::Accessor {
            get: Some(tag_getter),
            set: None,
        },
        PropFlags::from_bits(PropFlags::CONFIGURABLE | PropFlags::ACCESSOR),
        true,
    );

    engine.define_method(tap, "subarray", 2, ta_subarray)?;
    engine.define_method(tap, "slice", 2, ta_slice)?;
    engine.define_method(tap, "set", 2, ta_set)?;
    engine.define_method(tap, "fill", 3, ta_fill)?;
    engine.define_method(tap, "copyWithin", 3, ta_copy_within)?;
    engine.define_method(tap, "map", 1, ta_map)?;
    engine.define_method(tap, "filter", 1, ta_filter)?;
    engine.define_method(tap, "reduce", 1, ta_reduce)?;
    engine.define_method(tap, "reduceRight", 1, ta_reduce_right)?;
    engine.define_method(tap, "forEach", 1, ta_for_each)?;
    engine.define_method(tap, "find", 1, ta_find)?;
    engine.define_method(tap, "findIndex", 1, ta_find_index)?;
    engine.define_method(tap, "some", 1, ta_some)?;
    engine.define_method(tap, "every", 1, ta_every)?;
    engine.define_method(tap, "indexOf", 1, ta_index_of)?;
    engine.define_method(tap, "includes", 1, ta_includes)?;
    engine.define_method(tap, "join", 1, ta_join)?;
    engine.define_method(tap, "reverse", 0, ta_reverse)?;
    engine.define_method(tap, "sort", 1, ta_sort)?;
    engine.define_method(tap, "at", 1, ta_at)?;
    engine.define_method(tap, "keys", 0, ta_keys)?;
    engine.define_method(tap, "entries", 0, ta_entries)?;
    engine.define_method(tap, "toString", 0, ta_join)?;

    let ta_values_fn = engine.register_static_method("values", 0, 0, ta_values)?;
    let values_k = engine.interner.intern("values");
    let sym_iter_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        tap,
        values_k,
        JsValue::from_obj_id(ta_values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_own_data(
        tap,
        sym_iter_k,
        JsValue::from_obj_id(ta_values_fn),
        PropFlags::BUILTIN_METHOD,
    );

    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    let bpe_k = engine.interner.well_known.bytes_per_element;
    let from_k = engine.interner.intern("from");
    let of_k = engine.interner.intern("of");

    // Intrinsic %TypedArray% abstract super-constructor (not exposed as a global, reachable via
    // `Object.getPrototypeOf(Int8Array)` per ES2024 §23.2.1).
    let typed_array_ctor = engine.register_static_fn("TypedArray", 0, 0, |_, _, _, _| {
        Err(JsError::TypeError(
            "Abstract class TypedArray not directly constructable".into(),
        ))
    })?;
    engine.define_own_data(
        typed_array_ctor,
        proto_k,
        JsValue::from_obj_id(tap),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        tap,
        ctor_k,
        JsValue::from_obj_id(typed_array_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(typed_array_ctor, "from", 1, ta_static_from)?;
    engine.define_method(typed_array_ctor, "of", 0, ta_static_of)?;

    for kind in TypedArrayKind::ALL {
        let tag = kind as u64;
        let sub_proto = engine.typed_array_protos[kind as usize];
        let ctor = engine.register_static_fn(kind.ctor_name(), 3, tag, ta_ctor)?;
        if let Some(obj) = engine.heap.get_obj_mut(ctor) {
            obj.prototype = Some(typed_array_ctor);
        }
        let from_fn = engine.register_static_method("from", 1, tag, ta_from)?;
        let of_fn = engine.register_static_method("of", 0, tag, ta_of)?;

        let bpe_val = JsValue::from_i32(kind.elem_size() as i32);
        engine.define_own_data(
            ctor,
            proto_k,
            JsValue::from_obj_id(sub_proto),
            PropFlags::DATA_READONLY,
        );
        engine.define_own_data(ctor, bpe_k, bpe_val, PropFlags::DATA_READONLY);
        engine.define_own_data(
            ctor,
            from_k,
            JsValue::from_obj_id(from_fn),
            PropFlags::DATA_NON_ENUM,
        );
        engine.define_own_data(
            ctor,
            of_k,
            JsValue::from_obj_id(of_fn),
            PropFlags::DATA_NON_ENUM,
        );
        engine.define_own_data(
            sub_proto,
            ctor_k,
            JsValue::from_obj_id(ctor),
            PropFlags::DATA_NON_ENUM,
        );
        engine.define_own_data(sub_proto, bpe_k, bpe_val, PropFlags::DATA_READONLY);

        engine.set_global(kind.ctor_name(), JsValue::from_obj_id(ctor));
    }
    Ok(())
}

fn ta_static_from(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if !engine.is_callable(this) {
        return Err(JsError::TypeError(
            "%TypedArray%.from requires a constructor `this`".into(),
        ));
    }
    if let Some(oid) = this.as_obj_id() {
        if let Some(ObjectKind::NativeFunction { tag, .. }) =
            engine.heap.get_obj(oid).map(|o| &o.kind)
        {
            let t = *tag;
            if TypedArrayKind::from_tag(t).is_some() {
                return ta_from(engine, this, args, t);
            }
        }
    }
    let src = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let items = engine.collect_iterable(src)?;
    let arr = engine.alloc_array(items)?;
    engine.construct_value(this, &[arr])
}

fn ta_static_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if !engine.is_callable(this) {
        return Err(JsError::TypeError(
            "%TypedArray%.of requires a constructor `this`".into(),
        ));
    }
    if let Some(oid) = this.as_obj_id() {
        if let Some(ObjectKind::NativeFunction { tag, .. }) =
            engine.heap.get_obj(oid).map(|o| &o.kind)
        {
            let t = *tag;
            if TypedArrayKind::from_tag(t).is_some() {
                return ta_of(engine, this, args, t);
            }
        }
    }
    let arr = engine.alloc_array(args.to_vec())?;
    engine.construct_value(this, &[arr])
}

fn ta_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let kind = TypedArrayKind::from_tag(tag)
        .ok_or_else(|| JsError::TypeError("Unknown TypedArray constructor".into()))?;
    let elem_size = kind.elem_size();

    let Some(&first) = args.first() else {
        let buf = engine.alloc_array_buffer(Vec::new())?;
        let ta = engine.alloc_typed_array(kind, buf, 0, 0)?;
        return Ok(JsValue::from_obj_id(ta));
    };

    if let Some(arg_oid) = first.as_obj_id() {
        let obj_kind = engine.heap.get_obj(arg_oid).map(|o| match &o.kind {
            ObjectKind::ArrayBuffer { data } => (1u8, data.len(), None),
            ObjectKind::TypedArray {
                kind: src_k,
                buffer,
                byte_offset,
                length,
            } => (2u8, *length, Some((*src_k, *buffer, *byte_offset))),
            _ => (0u8, 0, None),
        });
        match obj_kind {
            // 1. `new TypedArray(arrayBuffer, byteOffset?, length?)`
            Some((1, buf_byte_len, _)) => {
                let offset = match args.get(1).filter(|v| !v.is_undefined()) {
                    None => 0usize,
                    Some(&v) => to_index(engine.to_number(v), "Invalid TypedArray byteOffset")?,
                };
                if offset % elem_size != 0 {
                    return Err(JsError::RangeError(format!(
                        "Start offset of {} should be a multiple of {}",
                        kind.ctor_name(),
                        elem_size
                    )));
                }
                if offset > buf_byte_len {
                    return Err(JsError::RangeError(
                        "Start offset is outside the bounds of the buffer".into(),
                    ));
                }
                let length = match args.get(2).filter(|v| !v.is_undefined()) {
                    None => {
                        let rem = buf_byte_len - offset;
                        if rem % elem_size != 0 {
                            return Err(JsError::RangeError(format!(
                                "Byte length of {} should be a multiple of {}",
                                kind.ctor_name(),
                                elem_size
                            )));
                        }
                        rem / elem_size
                    }
                    Some(&v) => {
                        let req = to_index(engine.to_number(v), "Invalid TypedArray length")?;
                        let need = req.checked_mul(elem_size).ok_or_else(|| {
                            JsError::RangeError("TypedArray byte length overflow".into())
                        })?;
                        if offset.checked_add(need).is_none_or(|e| e > buf_byte_len) {
                            return Err(JsError::RangeError(
                                "Invalid typed array length for buffer".into(),
                            ));
                        }
                        req
                    }
                };
                let ta = engine.alloc_typed_array(kind, arg_oid, offset, length)?;
                return Ok(JsValue::from_obj_id(ta));
            }
            // 2. `new TypedArray(otherTypedArray)` -> copy values with element conversion
            Some((2, src_len, Some((src_kind, src_buf, src_off)))) => {
                let byte_len = src_len
                    .checked_mul(elem_size)
                    .ok_or_else(|| JsError::RangeError("TypedArray size overflow".into()))?;
                if byte_len > MAX_BUFFER_BYTES || byte_len > engine.limits.max_heap_bytes {
                    return Err(JsError::RangeError(
                        "TypedArray allocation exceeds mobile heap limit".into(),
                    ));
                }
                let mut dst = vec![0u8; byte_len];
                if src_kind == kind {
                    if let Some(ObjectKind::ArrayBuffer { data }) =
                        engine.heap.get_obj(src_buf).map(|o| &o.kind)
                    {
                        if let Some(slice) = data.get(src_off..src_off + byte_len) {
                            dst.copy_from_slice(slice);
                        }
                    }
                } else {
                    let src_vals = read_all_ta_elements(engine, src_kind, src_buf, src_off, src_len);
                    for (i, v) in src_vals.into_iter().enumerate() {
                        let n = engine.to_number(v);
                        kind.write_elem(&mut dst, i * elem_size, n);
                    }
                }
                let buf = engine.alloc_array_buffer(dst)?;
                let ta = engine.alloc_typed_array(kind, buf, 0, src_len)?;
                return Ok(JsValue::from_obj_id(ta));
            }
            // 3. `new TypedArray(iterableOrArrayLike)`
            _ => {
                let items = collect_array_or_iterable(engine, first)?;
                return build_ta_from_values(engine, kind, &items);
            }
        }
    }

    // 4. `new TypedArray(length)`
    let len = to_index(engine.to_number(first), "Invalid TypedArray length")?;
    let byte_len = len
        .checked_mul(elem_size)
        .ok_or_else(|| JsError::RangeError("TypedArray byte length overflow".into()))?;
    if byte_len > MAX_BUFFER_BYTES || byte_len > engine.limits.max_heap_bytes {
        return Err(JsError::RangeError(
            "TypedArray allocation exceeds mobile heap limit".into(),
        ));
    }
    let buf = engine.alloc_array_buffer(vec![0u8; byte_len])?;
    let ta = engine.alloc_typed_array(kind, buf, 0, len)?;
    Ok(JsValue::from_obj_id(ta))
}

fn ta_from(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let kind = TypedArrayKind::from_tag(tag)
        .ok_or_else(|| JsError::TypeError("Invalid TypedArray.from".into()))?;
    let src = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let map_fn = args.get(1).copied().filter(|v| !v.is_undefined());
    let this_arg = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    let mut items = collect_array_or_iterable(engine, src)?;
    if let Some(cb) = map_fn {
        if !engine.is_callable(cb) {
            return Err(JsError::TypeError(
                "TypedArray.from mapFn is not callable".into(),
            ));
        }
        for (i, item) in items.iter_mut().enumerate() {
            *item = engine.call_value(cb, this_arg, &[*item, JsValue::from_usize(i)])?;
        }
    }
    build_ta_from_values(engine, kind, &items)
}

fn ta_of(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    tag: u64,
) -> Result<JsValue, JsError> {
    let kind = TypedArrayKind::from_tag(tag)
        .ok_or_else(|| JsError::TypeError("Invalid TypedArray.of".into()))?;
    build_ta_from_values(engine, kind, args)
}

fn build_ta_from_values(
    engine: &mut JsEngine,
    kind: TypedArrayKind,
    items: &[JsValue],
) -> Result<JsValue, JsError> {
    let elem_size = kind.elem_size();
    let byte_len = items
        .len()
        .checked_mul(elem_size)
        .ok_or_else(|| JsError::RangeError("TypedArray byte length overflow".into()))?;
    if byte_len > MAX_BUFFER_BYTES || byte_len > engine.limits.max_heap_bytes {
        return Err(JsError::RangeError(
            "TypedArray allocation exceeds mobile heap limit".into(),
        ));
    }
    let mut bytes = vec![0u8; byte_len];
    for (i, &v) in items.iter().enumerate() {
        let n = engine.to_number(v);
        kind.write_elem(&mut bytes, i * elem_size, n);
    }
    let buf = engine.alloc_array_buffer(bytes)?;
    let ta = engine.alloc_typed_array(kind, buf, 0, items.len())?;
    Ok(JsValue::from_obj_id(ta))
}

fn extract_ta(
    engine: &JsEngine,
    this: JsValue,
) -> Result<(ObjId, TypedArrayKind, ObjId, usize, usize), JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("Method requires a TypedArray receiver".into()))?;
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::TypedArray {
            kind,
            buffer,
            byte_offset,
            length,
        }) => Ok((oid, *kind, *buffer, *byte_offset, *length)),
        _ => Err(JsError::TypeError(
            "Method requires a TypedArray receiver".into(),
        )),
    }
}

pub fn read_all_ta_elements(
    engine: &JsEngine,
    kind: TypedArrayKind,
    buffer: ObjId,
    byte_offset: usize,
    length: usize,
) -> Vec<JsValue> {
    let mut out = Vec::with_capacity(length);
    let elem_size = kind.elem_size();
    if let Some(ObjectKind::ArrayBuffer { data }) = engine.heap.get_obj(buffer).map(|o| &o.kind) {
        for i in 0..length {
            let v = kind
                .read_elem(data, byte_offset + i * elem_size)
                .unwrap_or(JsValue::from_i32(0));
            out.push(v);
        }
    }
    out
}

fn ta_subarray(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let start = clamp_slice_index(
        args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0),
        len,
    );
    let end = match args.get(1).filter(|v| !v.is_undefined()) {
        None => len,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let new_len = end.saturating_sub(start);
    let new_off = byte_offset + start * kind.elem_size();
    let ta = engine.alloc_typed_array(kind, buffer, new_off, new_len)?;
    Ok(JsValue::from_obj_id(ta))
}

fn ta_slice(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let start = clamp_slice_index(
        args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0),
        len,
    );
    let end = match args.get(1).filter(|v| !v.is_undefined()) {
        None => len,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let new_len = end.saturating_sub(start);
    let elem_size = kind.elem_size();
    let byte_start = byte_offset + start * elem_size;
    let byte_end = byte_start + new_len * elem_size;
    let copied = match engine.heap.get_obj(buffer).map(|o| &o.kind) {
        Some(ObjectKind::ArrayBuffer { data }) => {
            data.get(byte_start..byte_end).unwrap_or(&[]).to_vec()
        }
        _ => Vec::new(),
    };
    let new_buf = engine.alloc_array_buffer(copied)?;
    let ta = engine.alloc_typed_array(kind, new_buf, 0, new_len)?;
    Ok(JsValue::from_obj_id(ta))
}

fn ta_set(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, dst_len) = extract_ta(engine, this)?;
    let src = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let target_offset = match args.get(1).filter(|v| !v.is_undefined()) {
        None => 0usize,
        Some(&v) => to_index(engine.to_number(v), "Invalid TypedArray.prototype.set offset")?,
    };
    let src_vals = collect_array_or_iterable(engine, src)?;
    if target_offset
        .checked_add(src_vals.len())
        .is_none_or(|e| e > dst_len)
    {
        return Err(JsError::RangeError("offset is out of bounds".into()));
    }
    let elem_size = kind.elem_size();
    let nums: Vec<f64> = src_vals.into_iter().map(|v| engine.to_number(v)).collect();
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        for (i, n) in nums.into_iter().enumerate() {
            kind.write_elem(data, byte_offset + (target_offset + i) * elem_size, n);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn ta_fill(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let val = engine.to_number(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let start = match args.get(1).filter(|v| !v.is_undefined()) {
        None => 0,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let end = match args.get(2).filter(|v| !v.is_undefined()) {
        None => len,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let elem_size = kind.elem_size();
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        for i in start..end {
            kind.write_elem(data, byte_offset + i * elem_size, val);
        }
    }
    Ok(this)
}

fn ta_copy_within(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let to = clamp_slice_index(
        args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0),
        len,
    );
    let from = clamp_slice_index(
        args.get(1).map(|&v| engine.to_number(v)).unwrap_or(0.0),
        len,
    );
    let end = match args.get(2).filter(|v| !v.is_undefined()) {
        None => len,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let count = end.saturating_sub(from).min(len.saturating_sub(to));
    let elem_size = kind.elem_size();
    if count > 0 {
        if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
            engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
        {
            let src_start = byte_offset + from * elem_size;
            let src_end = src_start + count * elem_size;
            let dst_start = byte_offset + to * elem_size;
            if src_end <= data.len() && dst_start + count * elem_size <= data.len() {
                data.copy_within(src_start..src_end, dst_start);
            }
        }
    }
    Ok(this)
}

fn ta_map(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    let mut out = Vec::with_capacity(len);
    for (i, v) in vals.into_iter().enumerate() {
        let r = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        out.push(r);
    }
    build_ta_from_values(engine, kind, &out)
}

fn ta_filter(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    let mut out = Vec::new();
    for (i, v) in vals.into_iter().enumerate() {
        let keep = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        if engine.is_truthy(keep) {
            out.push(v);
        }
    }
    build_ta_from_values(engine, kind, &out)
}

fn ta_reduce(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    let (mut acc, start) = if args.len() >= 2 {
        (args[1], 0usize)
    } else if !vals.is_empty() {
        (vals[0], 1usize)
    } else {
        return Err(JsError::TypeError(
            "Reduce of empty TypedArray with no initial value".into(),
        ));
    };
    for (i, &v) in vals.iter().enumerate().skip(start) {
        acc = engine.call_value(
            cb,
            JsValue::UNDEFINED,
            &[acc, v, JsValue::from_usize(i), this],
        )?;
    }
    Ok(acc)
}

fn ta_reduce_right(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    if vals.is_empty() && args.len() < 2 {
        return Err(JsError::TypeError(
            "Reduce of empty TypedArray with no initial value".into(),
        ));
    }
    let (mut acc, end) = if args.len() >= 2 {
        (args[1], vals.len())
    } else {
        (vals[vals.len() - 1], vals.len() - 1)
    };
    for i in (0..end).rev() {
        acc = engine.call_value(
            cb,
            JsValue::UNDEFINED,
            &[acc, vals[i], JsValue::from_usize(i), this],
        )?;
    }
    Ok(acc)
}

fn ta_for_each(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, v) in vals.into_iter().enumerate() {
        engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
    }
    Ok(JsValue::UNDEFINED)
}

fn ta_find(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, v) in vals.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(v);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn ta_find_index(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, v) in vals.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(JsValue::from_usize(i));
        }
    }
    Ok(JsValue::from_i32(-1))
}

fn ta_some(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, v) in vals.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        if engine.is_truthy(hit) {
            return Ok(JsValue::TRUE);
        }
    }
    Ok(JsValue::FALSE)
}

fn ta_every(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, v) in vals.into_iter().enumerate() {
        let hit = engine.call_value(cb, this_arg, &[v, JsValue::from_usize(i), this])?;
        if !engine.is_truthy(hit) {
            return Ok(JsValue::FALSE);
        }
    }
    Ok(JsValue::TRUE)
}

fn ta_index_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let needle = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let start = match args.get(1).filter(|v| !v.is_undefined()) {
        None => 0usize,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for (i, &v) in vals.iter().enumerate().skip(start) {
        if engine.strict_eq(v, needle) {
            return Ok(JsValue::from_usize(i));
        }
    }
    Ok(JsValue::from_i32(-1))
}

fn ta_includes(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let needle = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let start = match args.get(1).filter(|v| !v.is_undefined()) {
        None => 0usize,
        Some(&v) => clamp_slice_index(engine.to_number(v), len),
    };
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    for &v in vals.iter().skip(start) {
        if crate::value::same_value_zero(v, needle) {
            return Ok(JsValue::TRUE);
        }
    }
    Ok(JsValue::FALSE)
}

fn ta_join(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let sep = match args.first().filter(|v| !v.is_undefined()) {
        None => ",".to_owned(),
        Some(&v) => engine.value_to_string(v),
    };
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    let parts: Vec<String> = vals.into_iter().map(|v| engine.value_to_string(v)).collect();
    engine.alloc_string_val(parts.join(&sep))
}

fn ta_reverse(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let mut vals: Vec<f64> = read_all_ta_elements(engine, kind, buffer, byte_offset, len)
        .into_iter()
        .map(|v| engine.to_number(v))
        .collect();
    vals.reverse();
    let elem_size = kind.elem_size();
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        for (i, n) in vals.into_iter().enumerate() {
            kind.write_elem(data, byte_offset + i * elem_size, n);
        }
    }
    Ok(this)
}

fn ta_sort(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let cmp = args.first().copied().filter(|v| !v.is_undefined());
    let mut vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    if let Some(cb) = cmp {
        // Stable insertion/merge sort via JS comparator
        for i in 1..vals.len() {
            let mut j = i;
            while j > 0 {
                let r = engine.call_value(cb, JsValue::UNDEFINED, &[vals[j - 1], vals[j]])?;
                if engine.to_number(r) > 0.0 {
                    vals.swap(j - 1, j);
                    j -= 1;
                } else {
                    break;
                }
            }
        }
    } else {
        // ES2024 TypedArray.prototype.sort default is NUMERIC ascending (unlike Array.prototype.sort!)
        vals.sort_by(|&a, &b| {
            let na = engine.to_number(a);
            let nb = engine.to_number(b);
            if na.is_nan() && nb.is_nan() {
                std::cmp::Ordering::Equal
            } else if na.is_nan() {
                std::cmp::Ordering::Greater
            } else if nb.is_nan() {
                std::cmp::Ordering::Less
            } else if na == 0.0 && nb == 0.0 {
                let sa = na.is_sign_negative();
                let sb = nb.is_sign_negative();
                sb.cmp(&sa)
            } else {
                na.partial_cmp(&nb).unwrap_or(std::cmp::Ordering::Equal)
            }
        });
    }
    let nums: Vec<f64> = vals.into_iter().map(|v| engine.to_number(v)).collect();
    let elem_size = kind.elem_size();
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        for (i, n) in nums.into_iter().enumerate() {
            kind.write_elem(data, byte_offset + i * elem_size, n);
        }
    }
    Ok(this)
}

fn ta_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let raw = args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0);
    let idx = if raw.is_nan() { 0isize } else { raw.trunc() as isize };
    let actual = if idx < 0 {
        len as isize + idx
    } else {
        idx
    };
    if actual < 0 || (actual as usize) >= len {
        return Ok(JsValue::UNDEFINED);
    }
    let elem_size = kind.elem_size();
    if let Some(ObjectKind::ArrayBuffer { data }) = engine.heap.get_obj(buffer).map(|o| &o.kind) {
        if let Some(v) = kind.read_elem(data, byte_offset + (actual as usize) * elem_size) {
            return Ok(v);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn ta_keys(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, _, _, _, len) = extract_ta(engine, this)?;
    let keys: Vec<JsValue> = (0..len).map(JsValue::from_usize).collect();
    engine.make_builtin_iterator(keys)
}

fn ta_values(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    engine.make_builtin_iterator(vals)
}

fn ta_entries(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (_, kind, buffer, byte_offset, len) = extract_ta(engine, this)?;
    let vals = read_all_ta_elements(engine, kind, buffer, byte_offset, len);
    let mut pairs = Vec::with_capacity(len);
    for (i, v) in vals.into_iter().enumerate() {
        pairs.push(engine.alloc_array(vec![JsValue::from_usize(i), v])?);
    }
    engine.make_builtin_iterator(pairs)
}

// ============================================================================
// DataView (Full Big-Endian / Little-Endian Support)
// ============================================================================

fn dv_buffer_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("DataView getter requires DataView receiver".into()))?;
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::DataView { buffer, .. }) => Ok(JsValue::from_obj_id(*buffer)),
        _ => Err(JsError::TypeError(
            "DataView getter requires DataView receiver".into(),
        )),
    }
}

fn dv_byte_length_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("DataView getter requires DataView receiver".into()))?;
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::DataView { byte_length, .. }) => Ok(JsValue::from_usize(*byte_length)),
        _ => Err(JsError::TypeError(
            "DataView getter requires DataView receiver".into(),
        )),
    }
}

fn dv_byte_offset_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("DataView getter requires DataView receiver".into()))?;
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::DataView { byte_offset, .. }) => Ok(JsValue::from_usize(*byte_offset)),
        _ => Err(JsError::TypeError(
            "DataView getter requires DataView receiver".into(),
        )),
    }
}

fn install_data_view(engine: &mut JsEngine) -> Result<(), JsError> {
    let dvp = engine.data_view_proto;
    engine.define_non_enum_getter(dvp, "buffer", 0, dv_buffer_getter)?;
    engine.define_non_enum_getter(dvp, "byteLength", 0, dv_byte_length_getter)?;
    engine.define_non_enum_getter(dvp, "byteOffset", 0, dv_byte_offset_getter)?;
    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    let dv_tag = engine.alloc_string_val("DataView".to_owned())?;
    engine.define_own_data(
        dvp,
        tag_k,
        dv_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );
    engine.define_method(dvp, "getInt8", 1, dv_get_i8)?;
    engine.define_method(dvp, "setInt8", 2, dv_set_i8)?;
    engine.define_method(dvp, "getUint8", 1, dv_get_u8)?;
    engine.define_method(dvp, "setUint8", 2, dv_set_u8)?;
    engine.define_method(dvp, "getInt16", 2, dv_get_i16)?;
    engine.define_method(dvp, "setInt16", 3, dv_set_i16)?;
    engine.define_method(dvp, "getUint16", 2, dv_get_u16)?;
    engine.define_method(dvp, "setUint16", 3, dv_set_u16)?;
    engine.define_method(dvp, "getInt32", 2, dv_get_i32)?;
    engine.define_method(dvp, "setInt32", 3, dv_set_i32)?;
    engine.define_method(dvp, "getUint32", 2, dv_get_u32)?;
    engine.define_method(dvp, "setUint32", 3, dv_set_u32)?;
    engine.define_method(dvp, "getFloat32", 2, dv_get_f32)?;
    engine.define_method(dvp, "setFloat32", 3, dv_set_f32)?;
    engine.define_method(dvp, "getFloat64", 2, dv_get_f64)?;
    engine.define_method(dvp, "setFloat64", 3, dv_set_f64)?;

    let dv_ctor = engine.register_static_fn("DataView", 1, 0, dv_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        dv_ctor,
        proto_k,
        JsValue::from_obj_id(dvp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        dvp,
        ctor_k,
        JsValue::from_obj_id(dv_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("DataView", JsValue::from_obj_id(dv_ctor));
    Ok(())
}

fn dv_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(buf_id) = args.first().and_then(|v| v.as_obj_id()) else {
        return Err(JsError::TypeError(
            "First argument to DataView constructor must be an ArrayBuffer".into(),
        ));
    };
    let buf_len = match engine.heap.get_obj(buf_id).map(|o| &o.kind) {
        Some(ObjectKind::ArrayBuffer { data }) => data.len(),
        _ => {
            return Err(JsError::TypeError(
                "First argument to DataView constructor must be an ArrayBuffer".into(),
            ))
        }
    };
    let byte_offset = match args.get(1).filter(|v| !v.is_undefined()) {
        None => 0usize,
        Some(&v) => to_index(engine.to_number(v), "Invalid DataView byteOffset")?,
    };
    if byte_offset > buf_len {
        return Err(JsError::RangeError(
            "Start offset is outside the bounds of the buffer".into(),
        ));
    }
    let byte_length = match args.get(2).filter(|v| !v.is_undefined()) {
        None => buf_len - byte_offset,
        Some(&v) => {
            let l = to_index(engine.to_number(v), "Invalid DataView byteLength")?;
            if byte_offset.checked_add(l).is_none_or(|e| e > buf_len) {
                return Err(JsError::RangeError("Invalid DataView length".into()));
            }
            l
        }
    };
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.data_view_proto),
        ObjectKind::DataView {
            buffer: buf_id,
            byte_offset,
            byte_length,
        },
    ))?;
    Ok(JsValue::from_obj_id(oid))
}

fn dv_bounds(
    engine: &JsEngine,
    this: JsValue,
    args: &[JsValue],
    width: usize,
) -> Result<(ObjId, usize), JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("DataView method requires DataView receiver".into()))?;
    let (buffer, base, view_len) = match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::DataView {
            buffer,
            byte_offset,
            byte_length,
        }) => (*buffer, *byte_offset, *byte_length),
        _ => {
            return Err(JsError::TypeError(
                "DataView method requires DataView receiver".into(),
            ))
        }
    };
    let rel = to_index(
        args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0),
        "Invalid DataView offset",
    )?;
    if rel.checked_add(width).is_none_or(|e| e > view_len) {
        return Err(JsError::RangeError("Offset is outside the bounds of the DataView".into()));
    }
    Ok((buffer, base + rel))
}

fn dv_get_bytes<const N: usize>(
    engine: &JsEngine,
    this: JsValue,
    args: &[JsValue],
) -> Result<[u8; N], JsError> {
    let (buffer, pos) = dv_bounds(engine, this, args, N)?;
    let Some(ObjectKind::ArrayBuffer { data }) = engine.heap.get_obj(buffer).map(|o| &o.kind)
    else {
        return Err(JsError::TypeError("Invalid DataView buffer".into()));
    };
    let end = pos
        .checked_add(N)
        .ok_or_else(|| JsError::RangeError("DataView offset overflow".into()))?;
    let slice = data.get(pos..end).ok_or_else(|| {
        JsError::TypeError("Cannot perform DataView operation on a detached ArrayBuffer".into())
    })?;
    let mut arr = [0u8; N];
    arr.copy_from_slice(slice);
    Ok(arr)
}

fn dv_set_bytes<const N: usize>(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    bytes: [u8; N],
) -> Result<JsValue, JsError> {
    let (buffer, pos) = dv_bounds(engine, this, args, N)?;
    let end = pos
        .checked_add(N)
        .ok_or_else(|| JsError::RangeError("DataView offset overflow".into()))?;
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        let slice = data.get_mut(pos..end).ok_or_else(|| {
            JsError::TypeError("Cannot perform DataView operation on a detached ArrayBuffer".into())
        })?;
        slice.copy_from_slice(&bytes);
    }
    Ok(JsValue::UNDEFINED)
}

fn dv_get_i8(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let [b] = dv_get_bytes::<1>(e, this, args)?;
    Ok(JsValue::from_i32(b as i8 as i32))
}
fn dv_set_i8(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_int32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED))) as i8 as u8;
    dv_set_bytes(e, this, args, [v])
}
fn dv_get_u8(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let [b] = dv_get_bytes::<1>(e, this, args)?;
    Ok(JsValue::from_i32(b as i32))
}
fn dv_set_u8(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_uint32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED))) as u8;
    dv_set_bytes(e, this, args, [v])
}
fn dv_get_i16(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<2>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { i16::from_le_bytes(b) } else { i16::from_be_bytes(b) };
    Ok(JsValue::from_i32(n as i32))
}
fn dv_set_i16(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_int32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED))) as i16;
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}
fn dv_get_u16(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<2>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) };
    Ok(JsValue::from_i32(n as i32))
}
fn dv_set_u16(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_uint32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED))) as u16;
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}
fn dv_get_i32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<4>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { i32::from_le_bytes(b) } else { i32::from_be_bytes(b) };
    Ok(JsValue::from_i32(n))
}
fn dv_set_i32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_int32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED)));
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}
fn dv_get_u32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<4>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) };
    Ok(if n <= i32::MAX as u32 {
        JsValue::from_i32(n as i32)
    } else {
        JsValue::from_f64(n as f64)
    })
}
fn dv_set_u32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = to_uint32(e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED)));
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}
fn dv_get_f32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<4>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { f32::from_le_bytes(b) } else { f32::from_be_bytes(b) };
    Ok(JsValue::from_f64(n as f64))
}
fn dv_set_f32(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED)) as f32;
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}
fn dv_get_f64(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let b = dv_get_bytes::<8>(e, this, args)?;
    let le = args.get(1).is_some_and(|&v| e.is_truthy(v));
    let n = if le { f64::from_le_bytes(b) } else { f64::from_be_bytes(b) };
    Ok(JsValue::from_f64(n))
}
fn dv_set_f64(e: &mut JsEngine, this: JsValue, args: &[JsValue], _: u64) -> Result<JsValue, JsError> {
    let v = e.to_number(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let le = args.get(2).is_some_and(|&a| e.is_truthy(a));
    dv_set_bytes(e, this, args, if le { v.to_le_bytes() } else { v.to_be_bytes() })
}

// ============================================================================
// TextEncoder & TextDecoder (UTF-8)
// ============================================================================

fn install_text_codec(engine: &mut JsEngine) -> Result<(), JsError> {
    let enc_proto = engine.alloc_object(JsObject::new_dict(
        Some(engine.object_proto),
        ObjectKind::Ordinary,
    ))?;
    engine.add_gc_root(enc_proto);
    let enc_k = engine.interner.intern("encoding");
    let utf8_k = engine.interner.intern("utf-8");
    engine.define_own_data(
        enc_proto,
        enc_k,
        JsValue::from_key_id(utf8_k),
        PropFlags::DATA_READONLY,
    );
    engine.define_method(enc_proto, "encode", 1, text_encoder_encode)?;
    engine.define_method(enc_proto, "encodeInto", 2, text_encoder_encode_into)?;
    let enc_ctor = engine.register_static_fn("TextEncoder", 0, enc_proto.0 as u64, |e, _, _, tag| {
        let oid = e.alloc_object(JsObject::new(Some(ObjId(tag as u32)), ObjectKind::Ordinary))?;
        Ok(JsValue::from_obj_id(oid))
    })?;
    let proto_k = engine.interner.well_known.prototype;
    engine.define_own_data(
        enc_ctor,
        proto_k,
        JsValue::from_obj_id(enc_proto),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("TextEncoder", JsValue::from_obj_id(enc_ctor));

    let dec_proto = engine.alloc_object(JsObject::new_dict(
        Some(engine.object_proto),
        ObjectKind::Ordinary,
    ))?;
    engine.add_gc_root(dec_proto);
    engine.define_own_data(
        dec_proto,
        enc_k,
        JsValue::from_key_id(utf8_k),
        PropFlags::DATA_READONLY,
    );
    engine.define_method(dec_proto, "decode", 1, text_decoder_decode)?;
    let dec_ctor = engine.register_static_fn("TextDecoder", 0, dec_proto.0 as u64, |e, _, _, tag| {
        let oid = e.alloc_object(JsObject::new(Some(ObjId(tag as u32)), ObjectKind::Ordinary))?;
        Ok(JsValue::from_obj_id(oid))
    })?;
    engine.define_own_data(
        dec_ctor,
        proto_k,
        JsValue::from_obj_id(dec_proto),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("TextDecoder", JsValue::from_obj_id(dec_ctor));
    Ok(())
}

fn text_encoder_encode(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = match args.first().filter(|v| !v.is_undefined()) {
        None => String::new(),
        Some(&v) => engine.value_to_string(v),
    };
    let oid = engine.alloc_uint8_array_from_bytes(s.into_bytes())?;
    Ok(JsValue::from_obj_id(oid))
}

fn text_encoder_encode_into(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = match args.first().filter(|v| !v.is_undefined()) {
        None => String::new(),
        Some(&v) => engine.value_to_string(v),
    };
    let dest = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let (_, kind, buffer, byte_offset, dest_len) = extract_ta(engine, dest)?;
    if kind != TypedArrayKind::Uint8 {
        return Err(JsError::TypeError(
            "TextEncoder.encodeInto destination must be a Uint8Array".into(),
        ));
    }
    let mut read_units = 0usize;
    let mut written = 0usize;
    let mut buf_bytes = Vec::new();
    for ch in s.chars() {
        let len_utf8 = ch.len_utf8();
        if written + len_utf8 > dest_len {
            break;
        }
        let mut tmp = [0u8; 4];
        buf_bytes.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        written += len_utf8;
        read_units += ch.len_utf16();
    }
    if let Some(ObjectKind::ArrayBuffer { ref mut data }) =
        engine.heap.get_obj_mut(buffer).map(|o| &mut o.kind)
    {
        if byte_offset + written <= data.len() {
            data[byte_offset..byte_offset + written].copy_from_slice(&buf_bytes);
        }
    }
    let res = engine.alloc_ordinary_object()?;
    let read_k = engine.interner.intern("read");
    let written_k = engine.interner.intern("written");
    engine.define_own_data(
        res,
        read_k,
        JsValue::from_usize(read_units),
        PropFlags::DATA_DEFAULT,
    );
    engine.define_own_data(
        res,
        written_k,
        JsValue::from_usize(written),
        PropFlags::DATA_DEFAULT,
    );
    Ok(JsValue::from_obj_id(res))
}

fn text_decoder_decode(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(&input) = args.first() else {
        return engine.alloc_string_val(String::new());
    };
    if input.is_undefined() {
        return engine.alloc_string_val(String::new());
    }
    let bytes = engine.read_bytes_from_view(input).ok_or_else(|| {
        JsError::TypeError("TextDecoder.decode expects an ArrayBuffer or TypedArray/DataView".into())
    })?;
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    engine.alloc_string_val(decoded)
}

// ============================================================================
// Shared Numeric / Slice / Iterable Helpers
// ============================================================================

fn to_index(n: f64, msg: &str) -> Result<usize, JsError> {
    if n.is_nan() || n == 0.0 {
        return Ok(0);
    }
    if n < 0.0 || !n.is_finite() || n > (usize::MAX as f64) {
        return Err(JsError::RangeError(msg.to_owned()));
    }
    Ok(n.trunc() as usize)
}

fn clamp_slice_index(n: f64, len: usize) -> usize {
    if n.is_nan() {
        return 0;
    }
    if n.is_infinite() {
        return if n.is_sign_negative() { 0 } else { len };
    }
    let idx = n.trunc() as isize;
    if idx < 0 {
        (len as isize + idx).max(0) as usize
    } else {
        (idx as usize).min(len)
    }
}

fn collect_array_or_iterable(engine: &mut JsEngine, val: JsValue) -> Result<Vec<JsValue>, JsError> {
    if let Some(oid) = val.as_obj_id() {
        match engine.heap.get_obj(oid).map(|o| &o.kind) {
            Some(ObjectKind::Array(elems)) => return Ok(elems.clone()),
            Some(ObjectKind::TypedArray {
                kind,
                buffer,
                byte_offset,
                length,
            }) => {
                return Ok(read_all_ta_elements(
                    engine,
                    *kind,
                    *buffer,
                    *byte_offset,
                    *length,
                ));
            }
            _ => {}
        }
    }
    if let Ok(items) = engine.collect_iterable(val) {
        return Ok(items);
    }
    // Array-like fallback (`{ length: N, 0: ..., 1: ... }`)
    let len_k = engine.interner.well_known.length;
    let len_v = engine.get_property(val, len_k)?;
    let len = to_index(engine.to_number(len_v), "Invalid array-like length")?;
    let mut out = Vec::with_capacity(len.min(1024));
    for i in 0..len {
        let k = engine.interner.intern(&i.to_string());
        out.push(engine.get_property(val, k)?);
    }
    Ok(out)
}
