//! `Object`, `Object.prototype`, `Function.prototype`, `Proxy`, and `Reflect` built-ins.

use crate::heap::{JsObject, ObjectKind, SlotValue};
use crate::shape::PropFlags;
use crate::value::JsValue;
use crate::vm::{JsEngine, JsError};

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    // Object.prototype methods
    let op = engine.object_proto;
    engine.define_method(op, "hasOwnProperty", 1, obj_proto_has_own)?;
    engine.define_method(op, "toString", 0, obj_proto_to_string)?;
    engine.define_method(op, "valueOf", 0, |_, this, _, _| Ok(this))?;

    // Function.prototype methods
    let fp = engine.function_proto;
    engine.define_method(fp, "call", 1, fn_proto_call)?;
    engine.define_method(fp, "apply", 2, fn_proto_apply)?;
    engine.define_method(fp, "bind", 1, fn_proto_bind)?;
    engine.define_method(fp, "toString", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this);
        eng.alloc_string_val(s)
    })?;

    // Object constructor + static methods
    let obj_ctor = engine.register_static_ctor("Object", 1, 0, object_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        obj_ctor,
        proto_k,
        JsValue::from_obj_id(op),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_own_data(
        op,
        ctor_k,
        JsValue::from_obj_id(obj_ctor),
        PropFlags::DATA_NON_ENUM,
    );

    engine.define_method(obj_ctor, "keys", 1, object_keys)?;
    engine.define_method(obj_ctor, "values", 1, object_values)?;
    engine.define_method(obj_ctor, "entries", 1, object_entries)?;
    engine.define_method(obj_ctor, "assign", 2, object_assign)?;
    engine.define_method(obj_ctor, "create", 2, object_create)?;
    engine.define_method(obj_ctor, "freeze", 1, object_freeze)?;
    engine.define_method(obj_ctor, "isFrozen", 1, object_is_frozen)?;
    engine.define_method(obj_ctor, "defineProperty", 3, object_define_property)?;
    engine.define_method(obj_ctor, "getOwnPropertyNames", 1, object_own_prop_names)?;
    engine.define_method(obj_ctor, "getPrototypeOf", 1, object_get_proto)?;
    engine.define_method(obj_ctor, "setPrototypeOf", 2, object_set_proto)?;
    engine.define_method(obj_ctor, "hasOwn", 2, object_has_own)?;
    engine.define_method(obj_ctor, "fromEntries", 1, object_from_entries)?;
    engine.define_method(obj_ctor, "is", 2, object_is)?;
    engine.set_global("Object", JsValue::from_obj_id(obj_ctor));

    // Function constructor stub
    let fn_ctor = engine.register_static_ctor("Function", 1, 0, |eng, _, _, _| {
        let oid = eng.alloc_ordinary_object()?;
        Ok(JsValue::from_obj_id(oid))
    })?;
    engine.define_own_data(
        fn_ctor,
        proto_k,
        JsValue::from_obj_id(fp),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("Function", JsValue::from_obj_id(fn_ctor));

    // Proxy constructor
    let proxy_ctor = engine.register_static_fn("Proxy", 2, 0, proxy_ctor)?;
    engine.set_global("Proxy", JsValue::from_obj_id(proxy_ctor));

    // Reflect namespace
    let reflect_obj = engine.alloc_dict_object()?;
    engine.define_method(reflect_obj, "get", 3, reflect_get)?;
    engine.define_method(reflect_obj, "set", 4, reflect_set)?;
    engine.define_method(reflect_obj, "has", 2, reflect_has)?;
    engine.define_method(reflect_obj, "deleteProperty", 2, reflect_delete)?;
    engine.define_method(reflect_obj, "ownKeys", 1, object_own_prop_names)?;
    engine.define_method(reflect_obj, "apply", 3, reflect_apply)?;
    engine.set_global("Reflect", JsValue::from_obj_id(reflect_obj));

    Ok(())
}

fn object_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(&arg) = args.first() {
        if arg.is_object() {
            return Ok(arg);
        }
    }
    let id = engine.alloc_ordinary_object()?;
    Ok(JsValue::from_obj_id(id))
}

fn obj_proto_has_own(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let key = engine.value_to_key(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let has = match this.as_obj_id().and_then(|id| engine.heap.get_obj(id)) {
        Some(obj) => {
            if let ObjectKind::Array(elems) = &obj.kind {
                if let Ok(idx) = engine.interner.resolve(key).parse::<usize>() {
                    if idx < elems.len() {
                        return Ok(JsValue::TRUE);
                    }
                }
            }
            obj.get_own_entry(key, &engine.heap.shapes).is_some()
        }
        None => false,
    };
    Ok(JsValue::from_bool(has))
}

fn obj_proto_to_string(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let tag = if this.is_undefined() {
        "Undefined"
    } else if this.is_null() {
        "Null"
    } else if this.is_bool() {
        "Boolean"
    } else if this.is_number() {
        "Number"
    } else if this.is_string() {
        "String"
    } else if this.is_symbol() {
        "Symbol"
    } else if let Some(oid) = this.as_obj_id() {
        match engine.heap.get_obj(oid).map(|o| &o.kind) {
            Some(ObjectKind::Array(_)) => "Array",
            Some(
                ObjectKind::Closure { .. }
                | ObjectKind::NativeFunction { .. }
                | ObjectKind::BoundFunction { .. },
            ) => "Function",
            Some(ObjectKind::Map { .. }) => "Map",
            Some(ObjectKind::Set { .. }) => "Set",
            Some(ObjectKind::RegExp { .. }) => "RegExp",
            Some(ObjectKind::Date { .. }) => "Date",
            Some(ObjectKind::Error { .. }) => "Error",
            Some(ObjectKind::Promise(_)) => "Promise",
            _ => "Object",
        }
    } else {
        "Object"
    };
    engine.alloc_string_val(format!("[object {tag}]"))
}

fn collect_own_enum_keys(engine: &mut JsEngine, val: JsValue, only_enum: bool) -> Vec<JsValue> {
    let mut out = Vec::new();
    let Some(oid) = val.as_obj_id() else {
        if val.is_string() {
            let len = engine.resolve_str(val).chars().count();
            for i in 0..len {
                let k = engine.interner.intern(&i.to_string());
                out.push(JsValue::from_key_id(k));
            }
        }
        return out;
    };
    let (arr_len, prop_keys) = match engine.heap.get_obj(oid) {
        Some(o) => {
            let al = match &o.kind {
                ObjectKind::Array(v) => v.len(),
                _ => 0,
            };
            (al, o.own_keys(&engine.heap.shapes, only_enum))
        }
        None => return out,
    };
    for i in 0..arr_len {
        let k = engine.interner.intern(&i.to_string());
        out.push(JsValue::from_key_id(k));
    }
    for k in prop_keys {
        out.push(JsValue::from_key_id(k));
    }
    out
}

fn object_keys(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if target.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let keys = collect_own_enum_keys(engine, target, true);
    engine.alloc_array(keys)
}

fn object_own_prop_names(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let keys = collect_own_enum_keys(engine, target, false);
    engine.alloc_array(keys)
}

fn object_values(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let keys = collect_own_enum_keys(engine, target, true);
    let mut vals = Vec::with_capacity(keys.len());
    for kv in keys {
        let k = engine.value_to_key(kv);
        vals.push(engine.get_property(target, k)?);
    }
    engine.alloc_array(vals)
}

fn object_entries(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let keys = collect_own_enum_keys(engine, target, true);
    let mut entries = Vec::with_capacity(keys.len());
    for kv in keys {
        let k = engine.value_to_key(kv);
        let v = engine.get_property(target, k)?;
        entries.push(engine.alloc_array(vec![kv, v])?);
    }
    engine.alloc_array(entries)
}

fn object_assign(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if target.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    for &src in args.iter().skip(1) {
        if src.is_nullish() {
            continue;
        }
        let keys = collect_own_enum_keys(engine, src, true);
        for kv in keys {
            let k = engine.value_to_key(kv);
            let v = engine.get_property(src, k)?;
            engine.set_property(target, k, v)?;
        }
    }
    Ok(target)
}

fn object_create(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let proto_arg = args.first().copied().unwrap_or(JsValue::NULL);
    let proto = if proto_arg.is_null() {
        None
    } else if let Some(oid) = proto_arg.as_obj_id() {
        Some(oid)
    } else {
        return Err(JsError::TypeError(
            "Object prototype may only be an Object or null".into(),
        ));
    };
    let id = engine.alloc_object(JsObject::new(proto, ObjectKind::Ordinary))?;
    Ok(JsValue::from_obj_id(id))
}

fn object_freeze(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if let Some(oid) = target.as_obj_id() {
        engine.heap.freeze_obj(oid);
    }
    Ok(target)
}

fn object_is_frozen(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let frozen = match target.as_obj_id().and_then(|id| engine.heap.get_obj(id)) {
        Some(obj) => !obj.extensible,
        None => true,
    };
    Ok(JsValue::from_bool(frozen))
}

fn object_define_property(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let Some(tid) = target.as_obj_id() else {
        return Err(JsError::TypeError(
            "Object.defineProperty called on non-object".into(),
        ));
    };
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let desc = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    if !desc.is_object() {
        return Err(JsError::TypeError(
            "Property description must be an object".into(),
        ));
    }

    let get_k = engine.interner.well_known.get;
    let set_k = engine.interner.well_known.set;
    let val_k = engine.interner.well_known.value;
    let enum_k = engine.interner.well_known.enumerable;
    let conf_k = engine.interner.well_known.configurable;
    let writ_k = engine.interner.well_known.writable;

    let has_get = engine.has_property(desc, get_k)?;
    let has_set = engine.has_property(desc, set_k)?;

    let mut bits = 0u8;
    let enum_v = engine.get_property(desc, enum_k)?;
    if engine.is_truthy(enum_v) {
        bits |= PropFlags::ENUMERABLE;
    }
    let conf_v = engine.get_property(desc, conf_k)?;
    if engine.is_truthy(conf_v) {
        bits |= PropFlags::CONFIGURABLE;
    }

    let slot = if has_get || has_set {
        bits |= PropFlags::ACCESSOR;
        let g = engine.get_property(desc, get_k)?.as_obj_id();
        let s = engine.get_property(desc, set_k)?.as_obj_id();
        SlotValue::Accessor { get: g, set: s }
    } else {
        let writ_v = engine.get_property(desc, writ_k)?;
        if engine.is_truthy(writ_v) {
            bits |= PropFlags::WRITABLE;
        }
        let v = engine.get_property(desc, val_k)?;
        SlotValue::Data(v)
    };

    engine
        .heap
        .set_obj_property(tid, key, slot, PropFlags::from_bits(bits), true);
    Ok(target)
}

fn object_get_proto(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let proto = target
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| o.prototype);
    Ok(proto.map(JsValue::from_obj_id).unwrap_or(JsValue::NULL))
}

fn object_set_proto(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let proto = args.get(1).copied().unwrap_or(JsValue::NULL);
    if let Some(tid) = target.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(tid) {
            obj.prototype = proto.as_obj_id();
        }
    }
    Ok(target)
}

fn object_has_own(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    obj_proto_has_own(engine, target, &[key], 0)
}

fn object_from_entries(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let iterable = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let items = engine.collect_iterable(iterable)?;
    let out = engine.alloc_ordinary_object()?;
    let k0 = engine.interner.intern("0");
    let k1 = engine.interner.intern("1");
    for item in items {
        let key_v = engine.get_property(item, k0)?;
        let val_v = engine.get_property(item, k1)?;
        let key = engine.value_to_key(key_v);
        engine.define_own_data(out, key, val_v, PropFlags::DATA_DEFAULT);
    }
    Ok(JsValue::from_obj_id(out))
}

fn object_is(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let a = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let b = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let same = if a.is_string() && b.is_string() {
        engine.resolve_str(a) == engine.resolve_str(b)
    } else {
        a.same_value_primitive(b)
    };
    Ok(JsValue::from_bool(same))
}

fn fn_proto_call(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let bound_this = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let call_args = if args.len() > 1 { &args[1..] } else { &[] };
    engine.call_value(this, bound_this, call_args)
}

fn fn_proto_apply(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let bound_this = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let arg_array = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let call_args = if arg_array.is_nullish() {
        Vec::new()
    } else {
        engine.extract_array_elements(arg_array)
    };
    engine.call_value(this, bound_this, &call_args)
}

fn fn_proto_bind(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(target) = this.as_obj_id() else {
        return Err(JsError::TypeError(
            "Function.prototype.bind called on non-function".into(),
        ));
    };
    let bound_this = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let bound_args = if args.len() > 1 {
        args[1..].to_vec()
    } else {
        Vec::new()
    };
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.function_proto),
        ObjectKind::BoundFunction {
            target,
            bound_this,
            bound_args,
        },
    ))?;
    Ok(JsValue::from_obj_id(oid))
}

fn proxy_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(target) = args.first().and_then(|v| v.as_obj_id()) else {
        return Err(JsError::TypeError(
            "Cannot create proxy with a non-object as target".into(),
        ));
    };
    let Some(handler) = args.get(1).and_then(|v| v.as_obj_id()) else {
        return Err(JsError::TypeError(
            "Cannot create proxy with a non-object as handler".into(),
        ));
    };
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.object_proto),
        ObjectKind::Proxy { target, handler },
    ))?;
    Ok(JsValue::from_obj_id(oid))
}

fn reflect_get(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    engine.get_property(target, key)
}

fn reflect_set(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let val = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    engine.set_property(target, key, val)?;
    Ok(JsValue::TRUE)
}

fn reflect_has(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    Ok(JsValue::from_bool(engine.has_property(target, key)?))
}

fn reflect_delete(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    Ok(JsValue::from_bool(engine.delete_property(target, key)?))
}

fn reflect_apply(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let arg_list = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    let call_args = engine.extract_array_elements(arg_list);
    engine.call_value(target, this_arg, &call_args)
}
