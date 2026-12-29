//! `Object`, `Object.prototype`, `Function`, `Function.prototype`, `eval`, `Proxy`, and `Reflect`.

use crate::heap::{JsObject, ObjectKind, SlotValue};
use crate::shape::PropFlags;
use crate::value::{JsValue, KeyId, SymId};
use crate::vm::{JsEngine, JsError};

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    // Object.prototype methods
    let op = engine.object_proto;
    engine.define_method(op, "hasOwnProperty", 1, obj_proto_has_own)?;
    engine.define_method(op, "propertyIsEnumerable", 1, obj_proto_prop_is_enum)?;
    engine.define_method(op, "isPrototypeOf", 1, obj_proto_is_proto_of)?;
    engine.define_method(op, "toString", 0, obj_proto_to_string)?;
    engine.define_method(op, "toLocaleString", 0, |eng, this, _, _| {
        let ts_k = eng.interner.well_known.to_string;
        let ts = eng.get_property(this, ts_k)?;
        eng.call_value(ts, this, &[])
    })?;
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
        PropFlags::DATA_READONLY,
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
    engine.define_method(obj_ctor, "seal", 1, object_seal)?;
    engine.define_method(obj_ctor, "isSealed", 1, object_is_sealed)?;
    engine.define_method(obj_ctor, "preventExtensions", 1, object_prevent_extensions)?;
    engine.define_method(obj_ctor, "isExtensible", 1, object_is_extensible)?;
    engine.define_method(obj_ctor, "defineProperty", 3, object_define_property)?;
    engine.define_method(obj_ctor, "defineProperties", 2, object_define_properties)?;
    engine.define_method(
        obj_ctor,
        "getOwnPropertyDescriptor",
        2,
        object_get_own_prop_desc,
    )?;
    engine.define_method(
        obj_ctor,
        "getOwnPropertyDescriptors",
        1,
        object_get_own_prop_descs,
    )?;
    engine.define_method(obj_ctor, "getOwnPropertyNames", 1, object_own_prop_names)?;
    engine.define_method(
        obj_ctor,
        "getOwnPropertySymbols",
        1,
        object_own_prop_symbols,
    )?;
    engine.define_method(obj_ctor, "getPrototypeOf", 1, object_get_proto)?;
    engine.define_method(obj_ctor, "setPrototypeOf", 2, object_set_proto)?;
    engine.define_method(obj_ctor, "hasOwn", 2, object_has_own)?;
    engine.define_method(obj_ctor, "fromEntries", 1, object_from_entries)?;
    engine.define_method(obj_ctor, "is", 2, object_is)?;
    engine.set_global("Object", JsValue::from_obj_id(obj_ctor));

    // Real ES2024 `Function` constructor
    let fn_ctor = engine.register_static_ctor("Function", 1, 0, function_ctor)?;
    engine.define_own_data(
        fn_ctor,
        proto_k,
        JsValue::from_obj_id(fp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        fp,
        ctor_k,
        JsValue::from_obj_id(fn_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("Function", JsValue::from_obj_id(fn_ctor));

    // Global `eval`
    let eval_fn = engine.register_static_method("eval", 1, 0, global_eval)?;
    engine.set_global("eval", JsValue::from_obj_id(eval_fn));

    // Proxy constructor
    let proxy_ctor = engine.register_static_fn("Proxy", 2, 0, proxy_ctor)?;
    engine.set_global("Proxy", JsValue::from_obj_id(proxy_ctor));

    // Reflect namespace
    let reflect_obj = engine.alloc_dict_object()?;
    engine.define_method(reflect_obj, "get", 3, reflect_get)?;
    engine.define_method(reflect_obj, "set", 4, reflect_set)?;
    engine.define_method(reflect_obj, "has", 2, reflect_has)?;
    engine.define_method(reflect_obj, "deleteProperty", 2, reflect_delete)?;
    engine.define_method(reflect_obj, "ownKeys", 1, reflect_own_keys)?;
    engine.define_method(reflect_obj, "apply", 3, reflect_apply)?;
    engine.define_method(reflect_obj, "construct", 2, reflect_construct)?;
    engine.define_method(
        reflect_obj,
        "getOwnPropertyDescriptor",
        2,
        reflect_get_own_prop_desc,
    )?;
    engine.define_method(reflect_obj, "defineProperty", 3, reflect_define_property)?;
    engine.define_method(reflect_obj, "getPrototypeOf", 1, reflect_get_proto)?;
    engine.define_method(reflect_obj, "setPrototypeOf", 2, reflect_set_proto)?;
    engine.define_method(reflect_obj, "isExtensible", 1, reflect_is_extensible)?;
    engine.define_method(
        reflect_obj,
        "preventExtensions",
        1,
        reflect_prevent_extensions,
    )?;
    engine.set_global("Reflect", JsValue::from_obj_id(reflect_obj));

    Ok(())
}

fn global_eval(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let first = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !first.is_string() {
        return Ok(first);
    }
    let src = engine.resolve_str(first).to_owned();
    engine.eval(&src)
}

fn function_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let (params, body) = if args.is_empty() {
        (String::new(), String::new())
    } else if args.len() == 1 {
        (String::new(), engine.value_to_string(args[0]))
    } else {
        let mut ps = Vec::with_capacity(args.len() - 1);
        for &p in &args[..args.len() - 1] {
            ps.push(engine.value_to_string(p));
        }
        (ps.join(","), engine.value_to_string(*args.last().unwrap()))
    };
    let src = format!("(function anonymous({params}\n) {{\n{body}\n}})");
    engine.eval(&src)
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

#[derive(Debug, Clone, Copy)]
enum OwnPropDesc {
    Data {
        value: JsValue,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    },
    Accessor {
        get: Option<crate::value::ObjId>,
        set: Option<crate::value::ObjId>,
        enumerable: bool,
        configurable: bool,
    },
}

/// Resolve own property descriptor (including virtual Function/Array/TypedArray/String properties).
fn lookup_own_descriptor(
    engine: &mut JsEngine,
    target: JsValue,
    key: KeyId,
) -> Result<Option<OwnPropDesc>, JsError> {
    if target.is_string() {
        let s = engine.resolve_str(target).to_owned();
        if key == engine.interner.well_known.length {
            return Ok(Some(OwnPropDesc::Data {
                value: JsValue::from_usize(s.encode_utf16().count()),
                writable: false,
                enumerable: false,
                configurable: false,
            }));
        }
        if let Ok(idx) = engine.interner.resolve(key).parse::<usize>() {
            if let Some(ch) = s.chars().nth(idx) {
                let ch_val = engine.alloc_string_val(ch.to_string())?;
                return Ok(Some(OwnPropDesc::Data {
                    value: ch_val,
                    writable: false,
                    enumerable: true,
                    configurable: false,
                }));
            }
        }
        return Ok(None);
    }

    let Some(oid) = target.as_obj_id() else {
        return Ok(None);
    };

    // Real stored own property takes precedence over virtual defaults (e.g. overridden `fn.name`).
    if let Some((slot, flags)) = engine
        .heap
        .get_obj(oid)
        .and_then(|o| o.get_own_entry(key, &engine.heap.shapes))
    {
        return Ok(Some(match slot {
            SlotValue::Data(value) => OwnPropDesc::Data {
                value,
                writable: flags.writable(),
                enumerable: flags.enumerable(),
                configurable: flags.configurable(),
            },
            SlotValue::Accessor { get, set } => OwnPropDesc::Accessor {
                get,
                set,
                enumerable: flags.enumerable(),
                configurable: flags.configurable(),
            },
        }));
    }

    let Some(obj) = engine.heap.get_obj(oid) else {
        return Ok(None);
    };
    let fn_del = obj.fn_deleted_mask;
    match &obj.kind {
        ObjectKind::Array(elems) => {
            if key == engine.interner.well_known.length {
                return Ok(Some(OwnPropDesc::Data {
                    value: JsValue::from_usize(elems.len()),
                    writable: true,
                    enumerable: false,
                    configurable: false,
                }));
            }
            if let Ok(idx) = engine.interner.resolve(key).parse::<usize>() {
                if let Some(&val) = elems.get(idx) {
                    return Ok(Some(OwnPropDesc::Data {
                        value: val,
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    }));
                }
            }
        }
        ObjectKind::TypedArray {
            kind,
            buffer,
            byte_offset,
            length,
        } => {
            let (kind, buffer, byte_offset, length) = (*kind, *buffer, *byte_offset, *length);
            if let Ok(idx) = engine.interner.resolve(key).parse::<usize>() {
                if idx < length {
                    let pos = byte_offset + idx * kind.elem_size();
                    let val = engine
                        .heap
                        .get_obj(buffer)
                        .and_then(|o| match &o.kind {
                            ObjectKind::ArrayBuffer { data } => kind.read_elem(data, pos),
                            _ => None,
                        })
                        .unwrap_or(JsValue::UNDEFINED);
                    return Ok(Some(OwnPropDesc::Data {
                        value: val,
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    }));
                }
            }
        }
        ObjectKind::NativeFunction { name, arity, .. } => {
            if key == engine.interner.well_known.name && (fn_del & JsObject::FN_DEL_NAME) == 0 {
                return Ok(Some(OwnPropDesc::Data {
                    value: JsValue::from_key_id(*name),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                }));
            }
            if key == engine.interner.well_known.length && (fn_del & JsObject::FN_DEL_LENGTH) == 0 {
                return Ok(Some(OwnPropDesc::Data {
                    value: JsValue::from_i32(*arity as i32),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                }));
            }
        }
        ObjectKind::Closure { proto_idx, .. } => {
            let p_idx = *proto_idx as usize;
            if key == engine.interner.well_known.name && (fn_del & JsObject::FN_DEL_NAME) == 0 {
                let fn_name = engine.heap.protos[p_idx].name;
                return Ok(Some(OwnPropDesc::Data {
                    value: JsValue::from_key_id(fn_name),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                }));
            }
            if key == engine.interner.well_known.length && (fn_del & JsObject::FN_DEL_LENGTH) == 0 {
                let pc = engine.heap.protos[p_idx].param_count;
                return Ok(Some(OwnPropDesc::Data {
                    value: JsValue::from_i32(pc as i32),
                    writable: false,
                    enumerable: false,
                    configurable: true,
                }));
            }
        }
        _ => {}
    }

    Ok(None)
}

fn desc_to_js_object(engine: &mut JsEngine, desc: OwnPropDesc) -> Result<JsValue, JsError> {
    let out = engine.alloc_ordinary_object()?;
    let val_k = engine.interner.well_known.value;
    let writ_k = engine.interner.well_known.writable;
    let get_k = engine.interner.well_known.get;
    let set_k = engine.interner.well_known.set;
    let enum_k = engine.interner.well_known.enumerable;
    let conf_k = engine.interner.well_known.configurable;
    match desc {
        OwnPropDesc::Data {
            value,
            writable,
            enumerable,
            configurable,
        } => {
            engine.define_own_data(out, val_k, value, PropFlags::DATA_DEFAULT);
            engine.define_own_data(
                out,
                writ_k,
                JsValue::from_bool(writable),
                PropFlags::DATA_DEFAULT,
            );
            engine.define_own_data(
                out,
                enum_k,
                JsValue::from_bool(enumerable),
                PropFlags::DATA_DEFAULT,
            );
            engine.define_own_data(
                out,
                conf_k,
                JsValue::from_bool(configurable),
                PropFlags::DATA_DEFAULT,
            );
        }
        OwnPropDesc::Accessor {
            get,
            set,
            enumerable,
            configurable,
        } => {
            engine.define_own_data(
                out,
                get_k,
                get.map(JsValue::from_obj_id).unwrap_or(JsValue::UNDEFINED),
                PropFlags::DATA_DEFAULT,
            );
            engine.define_own_data(
                out,
                set_k,
                set.map(JsValue::from_obj_id).unwrap_or(JsValue::UNDEFINED),
                PropFlags::DATA_DEFAULT,
            );
            engine.define_own_data(
                out,
                enum_k,
                JsValue::from_bool(enumerable),
                PropFlags::DATA_DEFAULT,
            );
            engine.define_own_data(
                out,
                conf_k,
                JsValue::from_bool(configurable),
                PropFlags::DATA_DEFAULT,
            );
        }
    }
    Ok(JsValue::from_obj_id(out))
}

fn obj_proto_has_own(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let key = engine.value_to_key(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let has = lookup_own_descriptor(engine, this, key)?.is_some();
    Ok(JsValue::from_bool(has))
}

fn obj_proto_prop_is_enum(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let key = engine.value_to_key(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let is_enum = match lookup_own_descriptor(engine, this, key)? {
        Some(OwnPropDesc::Data { enumerable, .. })
        | Some(OwnPropDesc::Accessor { enumerable, .. }) => enumerable,
        None => false,
    };
    Ok(JsValue::from_bool(is_enum))
}

fn obj_proto_is_proto_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let Some(mut cur_oid) = target.as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let Some(this_oid) = this.as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    let mut depth = 0usize;
    while let Some(proto) = engine.heap.get_obj(cur_oid).and_then(|o| o.prototype) {
        if proto == this_oid {
            return Ok(JsValue::TRUE);
        }
        cur_oid = proto;
        depth += 1;
        if depth > 64 {
            break;
        }
    }
    Ok(JsValue::FALSE)
}

fn obj_proto_to_string(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_undefined() {
        return engine.alloc_string_val("[object Undefined]".to_owned());
    }
    if this.is_null() {
        return engine.alloc_string_val("[object Null]".to_owned());
    }
    if this.is_object() {
        let tag_k = engine.interner.well_known.symbol_to_string_tag;
        let tag_val = engine.get_property(this, tag_k)?;
        if tag_val.is_string() {
            let custom = engine.resolve_str(tag_val).to_owned();
            return engine.alloc_string_val(format!("[object {custom}]"));
        }
    }
    let tag = if this.is_bool() {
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
            Some(ObjectKind::WeakMap { .. }) => "WeakMap",
            Some(ObjectKind::WeakSet { .. }) => "WeakSet",
            Some(ObjectKind::RegExp { .. }) => "RegExp",
            Some(ObjectKind::Date { .. }) => "Date",
            Some(ObjectKind::Error { .. }) => "Error",
            Some(ObjectKind::Promise(_)) => "Promise",
            Some(ObjectKind::ArrayBuffer { .. }) => "ArrayBuffer",
            Some(ObjectKind::DataView { .. }) => "DataView",
            Some(ObjectKind::TypedArray { kind, .. }) => kind.ctor_name(),
            _ => "Object",
        }
    } else {
        "Object"
    };
    engine.alloc_string_val(format!("[object {tag}]"))
}

fn key_to_symbol(engine: &JsEngine, key: KeyId) -> Option<SymId> {
    if key == engine.interner.well_known.symbol_iterator {
        return Some(engine.symbol_iterator);
    }
    if key == engine.interner.well_known.symbol_to_string_tag {
        return Some(engine.symbol_to_string_tag);
    }
    let s = engine.interner.resolve(key);
    let id_str = s.strip_prefix("@@sym_")?;
    let id = id_str.parse::<u32>().ok()?;
    Some(SymId(id))
}

fn is_symbol_key(engine: &JsEngine, key: KeyId) -> bool {
    engine.interner.resolve(key).starts_with("@@")
}

fn collect_own_string_keys(engine: &mut JsEngine, val: JsValue, only_enum: bool) -> Vec<JsValue> {
    let mut out = Vec::new();
    let Some(oid) = val.as_obj_id() else {
        if val.is_string() {
            let len = engine.resolve_str(val).chars().count();
            for i in 0..len {
                let k = engine.interner.intern(&i.to_string());
                out.push(JsValue::from_key_id(k));
            }
            if !only_enum {
                out.push(JsValue::from_key_id(engine.interner.well_known.length));
            }
        }
        return out;
    };
    let (elem_len, is_array, is_fn, fn_del, prop_keys) = match engine.heap.get_obj(oid) {
        Some(o) => {
            let (el, arr, func) = match &o.kind {
                ObjectKind::Array(v) => (v.len(), true, false),
                ObjectKind::TypedArray { length, .. } => (*length, false, false),
                ObjectKind::Closure { .. } | ObjectKind::NativeFunction { .. } => (0, false, true),
                _ => (0, false, false),
            };
            (
                el,
                arr,
                func,
                o.fn_deleted_mask,
                o.own_keys(&engine.heap.shapes, only_enum),
            )
        }
        None => return out,
    };
    for i in 0..elem_len {
        let k = engine.interner.intern(&i.to_string());
        out.push(JsValue::from_key_id(k));
    }
    let mut has_len = false;
    let mut has_name = false;
    let len_k = engine.interner.well_known.length;
    let name_k = engine.interner.well_known.name;
    for k in prop_keys {
        if is_symbol_key(engine, k) {
            continue;
        }
        if k == len_k {
            has_len = true;
        } else if k == name_k {
            has_name = true;
        }
        out.push(JsValue::from_key_id(k));
    }
    if !only_enum {
        if is_array && !has_len {
            out.push(JsValue::from_key_id(len_k));
        }
        if is_fn {
            if !has_len && (fn_del & JsObject::FN_DEL_LENGTH) == 0 {
                out.push(JsValue::from_key_id(len_k));
            }
            if !has_name && (fn_del & JsObject::FN_DEL_NAME) == 0 {
                out.push(JsValue::from_key_id(name_k));
            }
        }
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
    let keys = collect_own_string_keys(engine, target, true);
    engine.alloc_array(keys)
}

fn object_own_prop_names(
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
    let keys = collect_own_string_keys(engine, target, false);
    engine.alloc_array(keys)
}

fn object_own_prop_symbols(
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
    let mut syms = Vec::new();
    if let Some(oid) = target.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj(oid) {
            let keys = obj.own_keys(&engine.heap.shapes, false);
            for k in keys {
                if let Some(sym) = key_to_symbol(engine, k) {
                    syms.push(JsValue::from_sym_id(sym));
                }
            }
        }
    }
    engine.alloc_array(syms)
}

fn object_values(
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
    let keys = collect_own_string_keys(engine, target, true);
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
    if target.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let keys = collect_own_string_keys(engine, target, true);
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
        let keys = collect_own_string_keys(engine, src, true);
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
    let proto_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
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
    let obj_val = JsValue::from_obj_id(id);
    if let Some(&props) = args.get(1) {
        if !props.is_undefined() {
            return object_define_properties(engine, JsValue::UNDEFINED, &[obj_val, props], 0);
        }
    }
    Ok(obj_val)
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
    let frozen = match target.as_obj_id() {
        Some(oid) => engine.heap.is_frozen_obj(oid),
        None => true,
    };
    Ok(JsValue::from_bool(frozen))
}

fn object_seal(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if let Some(oid) = target.as_obj_id() {
        engine.heap.seal_obj(oid);
    }
    Ok(target)
}

fn object_is_sealed(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let sealed = match target.as_obj_id() {
        Some(oid) => engine.heap.is_sealed_obj(oid),
        None => true,
    };
    Ok(JsValue::from_bool(sealed))
}

fn object_prevent_extensions(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if let Some(oid) = target.as_obj_id() {
        engine.heap.prevent_extensions(oid);
    }
    Ok(target)
}

fn object_is_extensible(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let ext = target
        .as_obj_id()
        .and_then(|oid| engine.heap.get_obj(oid))
        .is_some_and(|o| o.extensible);
    Ok(JsValue::from_bool(ext))
}

fn object_get_own_prop_desc(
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
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    match lookup_own_descriptor(engine, target, key)? {
        Some(desc) => desc_to_js_object(engine, desc),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn object_get_own_prop_descs(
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
    let out = engine.alloc_ordinary_object()?;
    let keys = collect_own_string_keys(engine, target, false);
    for kv in keys {
        let k = engine.value_to_key(kv);
        if let Some(desc) = lookup_own_descriptor(engine, target, k)? {
            let desc_obj = desc_to_js_object(engine, desc)?;
            engine.define_own_data(out, k, desc_obj, PropFlags::DATA_DEFAULT);
        }
    }
    Ok(JsValue::from_obj_id(out))
}

fn same_value_js(engine: &JsEngine, a: JsValue, b: JsValue) -> bool {
    if a.is_string() && b.is_string() {
        engine.resolve_str(a) == engine.resolve_str(b)
    } else {
        a.same_value_primitive(b)
    }
}

fn define_property_inner(
    engine: &mut JsEngine,
    target: JsValue,
    key: KeyId,
    desc: JsValue,
) -> Result<bool, JsError> {
    let Some(tid) = target.as_obj_id() else {
        return Err(JsError::TypeError(
            "Object.defineProperty called on non-object".into(),
        ));
    };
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
    let has_val = engine.has_property(desc, val_k)?;
    let has_writ = engine.has_property(desc, writ_k)?;
    let has_enum = engine.has_property(desc, enum_k)?;
    let has_conf = engine.has_property(desc, conf_k)?;

    if (has_get || has_set) && (has_val || has_writ) {
        return Err(JsError::TypeError(
            "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute".into(),
        ));
    }

    let get_fn = if has_get {
        let gv = engine.get_property(desc, get_k)?;
        if gv.is_undefined() {
            Some(None)
        } else if engine.is_callable(gv) {
            Some(gv.as_obj_id())
        } else {
            return Err(JsError::TypeError("Getter must be a function".into()));
        }
    } else {
        None
    };

    let set_fn = if has_set {
        let sv = engine.get_property(desc, set_k)?;
        if sv.is_undefined() {
            Some(None)
        } else if engine.is_callable(sv) {
            Some(sv.as_obj_id())
        } else {
            return Err(JsError::TypeError("Setter must be a function".into()));
        }
    } else {
        None
    };

    let req_enum = if has_enum {
        let v = engine.get_property(desc, enum_k)?;
        Some(engine.is_truthy(v))
    } else {
        None
    };
    let req_conf = if has_conf {
        let v = engine.get_property(desc, conf_k)?;
        Some(engine.is_truthy(v))
    } else {
        None
    };
    let req_writ = if has_writ {
        let v = engine.get_property(desc, writ_k)?;
        Some(engine.is_truthy(v))
    } else {
        None
    };
    let req_val = if has_val {
        Some(engine.get_property(desc, val_k)?)
    } else {
        None
    };

    let is_accessor_desc = has_get || has_set;
    let is_data_desc = has_val || has_writ;
    let existing = lookup_own_descriptor(engine, target, key)?;

    if let Some(cur) = existing {
        // Validate & merge against existing descriptor (ES2024 ValidateAndApplyPropertyDescriptor)
        let (cur_enum, cur_conf) = match cur {
            OwnPropDesc::Data {
                enumerable,
                configurable,
                ..
            }
            | OwnPropDesc::Accessor {
                enumerable,
                configurable,
                ..
            } => (enumerable, configurable),
        };

        if !cur_conf {
            if req_conf == Some(true) {
                return Ok(false);
            }
            if let Some(e) = req_enum {
                if e != cur_enum {
                    return Ok(false);
                }
            }
        }

        let new_enum = req_enum.unwrap_or(cur_enum);
        let new_conf = req_conf.unwrap_or(cur_conf);

        let (slot, flags) = match cur {
            OwnPropDesc::Data {
                value: cur_val,
                writable: cur_writ,
                ..
            } => {
                if is_accessor_desc {
                    if !cur_conf {
                        return Ok(false);
                    }
                    let bits = PropFlags::ACCESSOR
                        | if new_enum { PropFlags::ENUMERABLE } else { 0 }
                        | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
                    (
                        SlotValue::Accessor {
                            get: get_fn.flatten(),
                            set: set_fn.flatten(),
                        },
                        PropFlags::from_bits(bits),
                    )
                } else {
                    if !cur_conf && !cur_writ {
                        if req_writ == Some(true) {
                            return Ok(false);
                        }
                        if let Some(v) = req_val {
                            if !same_value_js(engine, v, cur_val) {
                                return Ok(false);
                            }
                        }
                    }
                    let new_writ = req_writ.unwrap_or(cur_writ);
                    let new_val = req_val.unwrap_or(cur_val);
                    let bits = if new_writ { PropFlags::WRITABLE } else { 0 }
                        | if new_enum { PropFlags::ENUMERABLE } else { 0 }
                        | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
                    (SlotValue::Data(new_val), PropFlags::from_bits(bits))
                }
            }
            OwnPropDesc::Accessor {
                get: cur_get,
                set: cur_set,
                ..
            } => {
                if is_data_desc {
                    if !cur_conf {
                        return Ok(false);
                    }
                    let new_writ = req_writ.unwrap_or(false);
                    let new_val = req_val.unwrap_or(JsValue::UNDEFINED);
                    let bits = if new_writ { PropFlags::WRITABLE } else { 0 }
                        | if new_enum { PropFlags::ENUMERABLE } else { 0 }
                        | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
                    (SlotValue::Data(new_val), PropFlags::from_bits(bits))
                } else {
                    if !cur_conf {
                        if let Some(g) = get_fn {
                            if g != cur_get {
                                return Ok(false);
                            }
                        }
                        if let Some(s) = set_fn {
                            if s != cur_set {
                                return Ok(false);
                            }
                        }
                    }
                    let new_get = get_fn.unwrap_or(cur_get);
                    let new_set = set_fn.unwrap_or(cur_set);
                    let bits = PropFlags::ACCESSOR
                        | if new_enum { PropFlags::ENUMERABLE } else { 0 }
                        | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
                    (
                        SlotValue::Accessor {
                            get: new_get,
                            set: new_set,
                        },
                        PropFlags::from_bits(bits),
                    )
                }
            }
        };

        // Sync virtual array element / length writes
        if let SlotValue::Data(v) = slot {
            if let Some(obj) = engine.heap.get_obj_mut(tid) {
                if let ObjectKind::Array(ref mut elems) = obj.kind {
                    if key == engine.interner.well_known.length {
                        let n = engine.to_number(v);
                        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
                            return Err(JsError::RangeError("Invalid array length".into()));
                        }
                        let new_len = (n as usize).min(1_000_000);
                        if let Some(ObjectKind::Array(ref mut elems)) =
                            engine.heap.get_obj_mut(tid).map(|o| &mut o.kind)
                        {
                            elems.resize(new_len, JsValue::UNDEFINED);
                        }
                        return Ok(true);
                    }
                    if let Ok(idx) = engine.interner.resolve(key).parse::<usize>() {
                        if idx < elems.len() && flags == PropFlags::DATA_DEFAULT {
                            elems[idx] = v;
                            return Ok(true);
                        }
                    }
                }
            }
        }

        engine.heap.set_obj_property(tid, key, slot, flags, true);
        return Ok(true);
    }

    // Creating a brand-new own property: check extensibility!
    let extensible = engine.heap.get_obj(tid).is_some_and(|o| o.extensible);
    if !extensible {
        return Ok(false);
    }

    let new_enum = req_enum.unwrap_or(false);
    let new_conf = req_conf.unwrap_or(false);
    let (slot, flags) = if is_accessor_desc {
        let bits = PropFlags::ACCESSOR
            | if new_enum { PropFlags::ENUMERABLE } else { 0 }
            | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
        (
            SlotValue::Accessor {
                get: get_fn.flatten(),
                set: set_fn.flatten(),
            },
            PropFlags::from_bits(bits),
        )
    } else {
        let new_writ = req_writ.unwrap_or(false);
        let bits = if new_writ { PropFlags::WRITABLE } else { 0 }
            | if new_enum { PropFlags::ENUMERABLE } else { 0 }
            | if new_conf { PropFlags::CONFIGURABLE } else { 0 };
        (
            SlotValue::Data(req_val.unwrap_or(JsValue::UNDEFINED)),
            PropFlags::from_bits(bits),
        )
    };

    // Clear deleted virtual bit if redefining `name`/`length` on a Function
    if let Some(obj) = engine.heap.get_obj_mut(tid) {
        if key == engine.interner.well_known.name {
            obj.fn_deleted_mask &= !JsObject::FN_DEL_NAME;
        } else if key == engine.interner.well_known.length {
            obj.fn_deleted_mask &= !JsObject::FN_DEL_LENGTH;
        }
    }

    engine.heap.set_obj_property(tid, key, slot, flags, true);
    Ok(true)
}

fn object_define_property(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let desc = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    if !define_property_inner(engine, target, key, desc)? {
        let kname = engine.interner.resolve(key).to_owned();
        return Err(JsError::TypeError(format!(
            "Cannot redefine property: {kname}"
        )));
    }
    Ok(target)
}

fn object_define_properties(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !target.is_object() {
        return Err(JsError::TypeError(
            "Object.defineProperties called on non-object".into(),
        ));
    }
    let props = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    if props.is_nullish() {
        return Err(JsError::TypeError(
            "Cannot convert undefined or null to object".into(),
        ));
    }
    let keys = collect_own_string_keys(engine, props, true);
    for kv in keys {
        let k = engine.value_to_key(kv);
        let desc = engine.get_property(props, k)?;
        if !define_property_inner(engine, target, k, desc)? {
            let kname = engine.interner.resolve(k).to_owned();
            return Err(JsError::TypeError(format!(
                "Cannot redefine property: {kname}"
            )));
        }
    }
    Ok(target)
}

fn object_get_proto(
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
    if target.is_string() {
        return Ok(JsValue::from_obj_id(engine.string_proto));
    }
    if target.is_number() {
        return Ok(JsValue::from_obj_id(engine.number_proto));
    }
    if target.is_bool() {
        return Ok(JsValue::from_obj_id(engine.boolean_proto));
    }
    if target.is_symbol() {
        return Ok(JsValue::from_obj_id(engine.object_proto));
    }
    let proto = target
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| o.prototype);
    Ok(proto.map(JsValue::from_obj_id).unwrap_or(JsValue::NULL))
}

fn set_proto_inner(
    engine: &mut JsEngine,
    target: JsValue,
    proto: JsValue,
) -> Result<bool, JsError> {
    if !proto.is_null() && !proto.is_object() {
        return Err(JsError::TypeError(
            "Object prototype may only be an Object or null".into(),
        ));
    }
    let Some(tid) = target.as_obj_id() else {
        return Ok(true);
    };
    let new_proto = proto.as_obj_id();
    let current = engine.heap.get_obj(tid).and_then(|o| o.prototype);
    if current == new_proto {
        return Ok(true);
    }
    let extensible = engine.heap.get_obj(tid).is_some_and(|o| o.extensible);
    if !extensible {
        return Ok(false);
    }
    // Check for prototype cycles
    let mut walk = new_proto;
    let mut depth = 0usize;
    while let Some(pid) = walk {
        if pid == tid {
            return Ok(false);
        }
        walk = engine.heap.get_obj(pid).and_then(|o| o.prototype);
        depth += 1;
        if depth > 64 {
            break;
        }
    }
    if let Some(obj) = engine.heap.get_obj_mut(tid) {
        obj.prototype = new_proto;
    }
    engine.heap.bump_proto_epoch();
    Ok(true)
}

fn object_set_proto(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if target.is_nullish() {
        return Err(JsError::TypeError(
            "Object.setPrototypeOf called on null or undefined".into(),
        ));
    }
    let proto = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    if !set_proto_inner(engine, target, proto)? {
        return Err(JsError::TypeError(
            "Could not set prototype (cyclic or non-extensible)".into(),
        ));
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
    Ok(JsValue::from_bool(same_value_js(engine, a, b)))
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
    } else if arg_array
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .is_some_and(|o| matches!(o.kind, ObjectKind::Array(_)))
    {
        engine.extract_array_elements(arg_array)
    } else if arg_array.is_object() {
        let len_k = engine.interner.well_known.length;
        let len_v = engine.get_property(arg_array, len_k)?;
        let len = (engine.to_number(len_v).max(0.0) as usize).min(65_536);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(engine.get_index(arg_array, i)?);
        }
        out
    } else {
        return Err(JsError::TypeError(
            "CreateListFromArrayLike called on non-object".into(),
        ));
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
    if !engine.is_callable(this) {
        return Err(JsError::TypeError(
            "Function.prototype.bind called on non-function".into(),
        ));
    }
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

fn require_reflect_target(args: &[JsValue], name: &str) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !target.is_object() {
        return Err(JsError::TypeError(format!(
            "Reflect.{name} called on non-object"
        )));
    }
    Ok(target)
}

fn reflect_get(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "get")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    engine.get_property(target, key)
}

fn reflect_set(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "set")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let val = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    Ok(JsValue::from_bool(
        engine.set_property_checked(target, key, val)?,
    ))
}

fn reflect_has(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "has")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    Ok(JsValue::from_bool(engine.has_property(target, key)?))
}

fn reflect_delete(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "deleteProperty")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    Ok(JsValue::from_bool(engine.delete_property(target, key)?))
}

fn reflect_own_keys(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "ownKeys")?;
    let mut keys = collect_own_string_keys(engine, target, false);
    if let Some(oid) = target.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj(oid) {
            for k in obj.own_keys(&engine.heap.shapes, false) {
                if let Some(sym) = key_to_symbol(engine, k) {
                    keys.push(JsValue::from_sym_id(sym));
                }
            }
        }
    }
    engine.alloc_array(keys)
}

fn reflect_apply(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !engine.is_callable(target) {
        return Err(JsError::TypeError(
            "Reflect.apply target is not callable".into(),
        ));
    }
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let arg_list = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    fn_proto_apply(engine, target, &[this_arg, arg_list], 0)
}

fn reflect_construct(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !engine.is_constructor(target) {
        return Err(JsError::TypeError(
            "Reflect.construct target is not a constructor".into(),
        ));
    }
    let new_target = if args.len() >= 3 {
        let nt = args[2];
        if !engine.is_constructor(nt) {
            return Err(JsError::TypeError(
                "Reflect.construct newTarget is not a constructor".into(),
            ));
        }
        Some(nt)
    } else {
        None
    };
    let arg_list = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let call_args = if arg_list.is_object() {
        let len_k = engine.interner.well_known.length;
        let len_v = engine.get_property(arg_list, len_k)?;
        let len = (engine.to_number(len_v).max(0.0) as usize).min(65_536);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(engine.get_index(arg_list, i)?);
        }
        out
    } else {
        return Err(JsError::TypeError(
            "CreateListFromArrayLike called on non-object".into(),
        ));
    };
    let res = engine.construct_value(target, &call_args)?;
    if let Some(nt) = new_target {
        if nt != target {
            if let (Some(res_oid), Some(nt_oid)) = (res.as_obj_id(), nt.as_obj_id()) {
                let proto_k = engine.interner.well_known.prototype;
                let proto_v = engine.get_property_on_obj(nt_oid, nt, proto_k)?;
                if let Some(pid) = proto_v.as_obj_id() {
                    if let Some(obj) = engine.heap.get_obj_mut(res_oid) {
                        obj.prototype = Some(pid);
                    }
                }
            }
        }
    }
    Ok(res)
}

fn reflect_get_own_prop_desc(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "getOwnPropertyDescriptor")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    match lookup_own_descriptor(engine, target, key)? {
        Some(desc) => desc_to_js_object(engine, desc),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn reflect_define_property(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "defineProperty")?;
    let key = engine.value_to_key(args.get(1).copied().unwrap_or(JsValue::UNDEFINED));
    let desc = args.get(2).copied().unwrap_or(JsValue::UNDEFINED);
    Ok(JsValue::from_bool(define_property_inner(
        engine, target, key, desc,
    )?))
}

fn reflect_get_proto(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "getPrototypeOf")?;
    object_get_proto(engine, JsValue::UNDEFINED, &[target], 0)
}

fn reflect_set_proto(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "setPrototypeOf")?;
    let proto = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    Ok(JsValue::from_bool(set_proto_inner(engine, target, proto)?))
}

fn reflect_is_extensible(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "isExtensible")?;
    object_is_extensible(engine, JsValue::UNDEFINED, &[target], 0)
}

fn reflect_prevent_extensions(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let target = require_reflect_target(args, "preventExtensions")?;
    if let Some(oid) = target.as_obj_id() {
        engine.heap.prevent_extensions(oid);
    }
    Ok(JsValue::TRUE)
}
