//! `Map`, `Set`, `Promise`, `Date`, `RegExp`, `Error` hierarchy, `Symbol`, `JSON`, `console`,
//! and `queueMicrotask` built-ins.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::builtins::json::{json_parse, json_stringify};
use crate::builtins::regexp::CompiledRegex;
use crate::heap::{JsObject, ObjectKind};
use crate::shape::PropFlags;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsEngine, JsError};

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    install_map_set(engine)?;
    install_promise(engine)?;
    install_date(engine)?;
    install_errors(engine)?;
    install_regexp(engine)?;
    install_symbol(engine)?;
    install_json(engine)?;
    install_console_and_microtasks(engine)?;
    Ok(())
}

fn install_map_set(engine: &mut JsEngine) -> Result<(), JsError> {
    let mp = engine.map_proto;
    engine.define_method(mp, "set", 2, map_set)?;
    engine.define_method(mp, "get", 1, map_get)?;
    engine.define_method(mp, "has", 1, map_has)?;
    engine.define_method(mp, "delete", 1, map_delete)?;
    engine.define_method(mp, "clear", 0, map_clear)?;
    engine.define_method(mp, "forEach", 1, map_for_each)?;
    engine.define_method(mp, "keys", 0, map_keys)?;
    engine.define_method(mp, "values", 0, map_values)?;
    let map_entries_fn = engine.register_static_method("entries", 0, 0, map_entries)?;
    let entries_k = engine.interner.intern("entries");
    let sym_iter_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        mp,
        entries_k,
        JsValue::from_obj_id(map_entries_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_own_data(
        mp,
        sym_iter_k,
        JsValue::from_obj_id(map_entries_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_non_enum_getter(mp, "size", 0, map_size_getter)?;
    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    let map_tag = engine.alloc_string_val("Map".to_owned())?;
    engine.define_own_data(
        mp,
        tag_k,
        map_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );

    let map_ctor = engine.register_static_fn("Map", 0, 0, map_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        map_ctor,
        proto_k,
        JsValue::from_obj_id(mp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        mp,
        ctor_k,
        JsValue::from_obj_id(map_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("Map", JsValue::from_obj_id(map_ctor));

    let sp = engine.set_proto;
    engine.define_method(sp, "add", 1, set_add)?;
    engine.define_method(sp, "has", 1, set_has)?;
    engine.define_method(sp, "delete", 1, set_delete)?;
    engine.define_method(sp, "clear", 0, set_clear)?;
    engine.define_method(sp, "forEach", 1, set_for_each)?;
    engine.define_method(sp, "entries", 0, set_entries)?;
    let set_values_fn = engine.register_static_method("values", 0, 0, set_values)?;
    let values_k = engine.interner.intern("values");
    let keys_k = engine.interner.intern("keys");
    engine.define_own_data(
        sp,
        values_k,
        JsValue::from_obj_id(set_values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_own_data(
        sp,
        keys_k,
        JsValue::from_obj_id(set_values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_own_data(
        sp,
        sym_iter_k,
        JsValue::from_obj_id(set_values_fn),
        PropFlags::BUILTIN_METHOD,
    );
    engine.define_non_enum_getter(sp, "size", 0, set_size_getter)?;
    let set_tag = engine.alloc_string_val("Set".to_owned())?;
    engine.define_own_data(
        sp,
        tag_k,
        set_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );

    let set_ctor = engine.register_static_fn("Set", 0, 0, set_ctor)?;
    engine.define_own_data(
        set_ctor,
        proto_k,
        JsValue::from_obj_id(sp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        sp,
        ctor_k,
        JsValue::from_obj_id(set_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("Set", JsValue::from_obj_id(set_ctor));

    // WeakMap
    let wmp = engine.weak_map_proto;
    engine.define_method(wmp, "get", 1, weak_map_get)?;
    engine.define_method(wmp, "set", 2, weak_map_set)?;
    engine.define_method(wmp, "has", 1, weak_map_has)?;
    engine.define_method(wmp, "delete", 1, weak_map_delete)?;
    let wm_tag = engine.alloc_string_val("WeakMap".to_owned())?;
    engine.define_own_data(
        wmp,
        tag_k,
        wm_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );
    let wm_ctor = engine.register_static_ctor("WeakMap", 0, 0, weak_map_ctor)?;
    engine.define_own_data(
        wm_ctor,
        proto_k,
        JsValue::from_obj_id(wmp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        wmp,
        ctor_k,
        JsValue::from_obj_id(wm_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("WeakMap", JsValue::from_obj_id(wm_ctor));

    // WeakSet
    let wsp = engine.weak_set_proto;
    engine.define_method(wsp, "add", 1, weak_set_add)?;
    engine.define_method(wsp, "has", 1, weak_set_has)?;
    engine.define_method(wsp, "delete", 1, weak_set_delete)?;
    let ws_tag = engine.alloc_string_val("WeakSet".to_owned())?;
    engine.define_own_data(
        wsp,
        tag_k,
        ws_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );
    let ws_ctor = engine.register_static_ctor("WeakSet", 0, 0, weak_set_ctor)?;
    engine.define_own_data(
        ws_ctor,
        proto_k,
        JsValue::from_obj_id(wsp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        wsp,
        ctor_k,
        JsValue::from_obj_id(ws_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("WeakSet", JsValue::from_obj_id(ws_ctor));
    Ok(())
}

fn map_size_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Err(JsError::TypeError(
            "Method get Map.prototype.size called on incompatible receiver".into(),
        ));
    };
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::Map { entries }) => Ok(JsValue::from_usize(entries.len())),
        _ => Err(JsError::TypeError(
            "Method get Map.prototype.size called on incompatible receiver".into(),
        )),
    }
}

fn set_size_getter(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Err(JsError::TypeError(
            "Method get Set.prototype.size called on incompatible receiver".into(),
        ));
    };
    match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::Set { entries }) => Ok(JsValue::from_usize(entries.len())),
        _ => Err(JsError::TypeError(
            "Method get Set.prototype.size called on incompatible receiver".into(),
        )),
    }
}

fn map_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.map_proto),
        ObjectKind::Map {
            entries: Vec::new(),
        },
    ))?;
    let map_val = JsValue::from_obj_id(oid);
    if let Some(&init) = args.first() {
        if !init.is_nullish() {
            let items = engine.collect_iterable(init)?;
            let k0 = engine.interner.intern("0");
            let k1 = engine.interner.intern("1");
            for item in items {
                let k = engine.get_property(item, k0)?;
                let v = engine.get_property(item, k1)?;
                map_set(engine, map_val, &[k, v], 0)?;
            }
        }
    }
    Ok(map_val)
}

fn map_set(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let key = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let val = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let Some(oid) = this.as_obj_id() else {
        return Ok(this);
    };
    let existing = engine
        .heap
        .get_obj(oid)
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => entries
                .iter()
                .position(|(k, _)| engine.same_value_zero(*k, key)),
            _ => None,
        });
    if let Some(obj) = engine.heap.get_obj_mut(oid) {
        if let ObjectKind::Map { ref mut entries } = obj.kind {
            if let Some(idx) = existing {
                entries[idx].1 = val;
            } else {
                entries.push((key, val));
            }
        }
    }
    Ok(this)
}

fn map_get(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let key = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let found = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => entries
                .iter()
                .find(|(k, _)| engine.same_value_zero(*k, key))
                .map(|(_, v)| *v),
            _ => None,
        });
    Ok(found.unwrap_or(JsValue::UNDEFINED))
}

fn map_has(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let key = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let hit = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .is_some_and(|o| match &o.kind {
            ObjectKind::Map { entries } => entries
                .iter()
                .any(|(k, _)| engine.same_value_zero(*k, key)),
            _ => false,
        });
    Ok(JsValue::from_bool(hit))
}

fn map_delete(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let key = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let Some(oid) = this.as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    let pos = engine
        .heap
        .get_obj(oid)
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => entries
                .iter()
                .position(|(k, _)| engine.same_value_zero(*k, key)),
            _ => None,
        });
    if let Some(idx) = pos {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Map { ref mut entries } = obj.kind {
                entries.remove(idx);
                return Ok(JsValue::TRUE);
            }
        }
    }
    Ok(JsValue::FALSE)
}

fn map_clear(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Map { ref mut entries } = obj.kind {
                entries.clear();
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn map_for_each(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let entries = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();
    for (k, v) in entries {
        engine.call_value(cb, this_arg, &[v, k, this])?;
    }
    Ok(JsValue::UNDEFINED)
}

fn map_keys(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let ks: Vec<JsValue> = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => Some(entries.iter().map(|(k, _)| *k).collect()),
            _ => None,
        })
        .ok_or_else(|| JsError::TypeError("Map.prototype.keys called on non-Map".into()))?;
    engine.make_builtin_iterator(ks)
}

fn map_values(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let vs: Vec<JsValue> = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => Some(entries.iter().map(|(_, v)| *v).collect()),
            _ => None,
        })
        .ok_or_else(|| JsError::TypeError("Map.prototype.values called on non-Map".into()))?;
    engine.make_builtin_iterator(vs)
}

fn map_entries(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let raw: Vec<(JsValue, JsValue)> = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Map { entries } => Some(entries.clone()),
            _ => None,
        })
        .ok_or_else(|| JsError::TypeError("Map.prototype.entries called on non-Map".into()))?;
    let mut out = Vec::with_capacity(raw.len());
    for (k, v) in raw {
        out.push(engine.alloc_array(vec![k, v])?);
    }
    engine.make_builtin_iterator(out)
}

fn set_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.set_proto),
        ObjectKind::Set {
            entries: Vec::new(),
        },
    ))?;
    let set_val = JsValue::from_obj_id(oid);
    if let Some(&init) = args.first() {
        if !init.is_nullish() {
            let items = engine.collect_iterable(init)?;
            for item in items {
                set_add(engine, set_val, &[item], 0)?;
            }
        }
    }
    Ok(set_val)
}

fn set_add(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let Some(oid) = this.as_obj_id() else {
        return Ok(this);
    };
    let exists = engine.heap.get_obj(oid).is_some_and(|o| match &o.kind {
        ObjectKind::Set { entries } => entries.iter().any(|v| engine.same_value_zero(*v, val)),
        _ => false,
    });
    if !exists {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Set { ref mut entries } = obj.kind {
                entries.push(val);
            }
        }
    }
    Ok(this)
}

fn set_has(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let hit = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .is_some_and(|o| match &o.kind {
            ObjectKind::Set { entries } => entries.iter().any(|v| engine.same_value_zero(*v, val)),
            _ => false,
        });
    Ok(JsValue::from_bool(hit))
}

fn set_delete(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let Some(oid) = this.as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    let pos = engine.heap.get_obj(oid).and_then(|o| match &o.kind {
        ObjectKind::Set { entries } => entries.iter().position(|v| engine.same_value_zero(*v, val)),
        _ => None,
    });
    if let Some(idx) = pos {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Set { ref mut entries } = obj.kind {
                entries.remove(idx);
                return Ok(JsValue::TRUE);
            }
        }
    }
    Ok(JsValue::FALSE)
}

fn set_clear(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if let Some(oid) = this.as_obj_id() {
        if let Some(obj) = engine.heap.get_obj_mut(oid) {
            if let ObjectKind::Set { ref mut entries } = obj.kind {
                entries.clear();
            }
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn set_for_each(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let this_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let entries = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Set { entries } => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();
    for v in entries {
        engine.call_value(cb, this_arg, &[v, v, this])?;
    }
    Ok(JsValue::UNDEFINED)
}

fn set_values(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let entries = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Set { entries } => Some(entries.clone()),
            _ => None,
        })
        .ok_or_else(|| JsError::TypeError("Set.prototype.values called on non-Set".into()))?;
    engine.make_builtin_iterator(entries)
}

fn set_entries(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let entries = this
        .as_obj_id()
        .and_then(|id| engine.heap.get_obj(id))
        .and_then(|o| match &o.kind {
            ObjectKind::Set { entries } => Some(entries.clone()),
            _ => None,
        })
        .ok_or_else(|| JsError::TypeError("Set.prototype.entries called on non-Set".into()))?;
    let mut pairs = Vec::with_capacity(entries.len());
    for v in entries {
        pairs.push(engine.alloc_array(vec![v, v])?);
    }
    engine.make_builtin_iterator(pairs)
}

// ---------------------------------------------------------------------------
// WeakMap & WeakSet (ES2024 object-keyed weak collections with ephemeron GC)
// ---------------------------------------------------------------------------

fn weak_map_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.weak_map_proto),
        ObjectKind::WeakMap {
            entries: Vec::new(),
        },
    ))?;
    let obj_val = JsValue::from_obj_id(oid);
    if let Some(&init) = args.first() {
        if !init.is_undefined() && !init.is_null() {
            let items = engine.collect_iterable(init)?;
            for item in items {
                if item.as_obj_id().is_none() {
                    return Err(JsError::TypeError(
                        "Iterator value is not an entry object".into(),
                    ));
                }
                let k0 = engine.interner.intern("0");
                let k1 = engine.interner.intern("1");
                let key = engine.get_property(item, k0)?;
                let val = engine.get_property(item, k1)?;
                weak_map_set(engine, obj_val, &[key, val], 0)?;
            }
        }
    }
    Ok(obj_val)
}

fn weak_map_set(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("WeakMap.prototype.set called on non-WeakMap".into()))?;
    let key = args
        .first()
        .copied()
        .unwrap_or(JsValue::UNDEFINED)
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("Invalid value used as weak map key".into()))?;
    let val = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    let Some(obj) = engine.heap.get_obj_mut(oid) else {
        return Err(JsError::TypeError("Invalid WeakMap receiver".into()));
    };
    let ObjectKind::WeakMap { ref mut entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakMap.prototype.set called on non-WeakMap".into(),
        ));
    };
    if let Some((_, existing_val)) = entries.iter_mut().find(|(k, _)| *k == key) {
        *existing_val = val;
    } else {
        entries.push((key, val));
    }
    Ok(this)
}

fn weak_map_get(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("WeakMap.prototype.get called on non-WeakMap".into()))?;
    let Some(obj) = engine.heap.get_obj(oid) else {
        return Err(JsError::TypeError("Invalid WeakMap receiver".into()));
    };
    let ObjectKind::WeakMap { ref entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakMap.prototype.get called on non-WeakMap".into(),
        ));
    };
    let Some(key) = args.first().copied().unwrap_or(JsValue::UNDEFINED).as_obj_id() else {
        return Ok(JsValue::UNDEFINED);
    };
    Ok(entries
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
        .unwrap_or(JsValue::UNDEFINED))
}

fn weak_map_has(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("WeakMap.prototype.has called on non-WeakMap".into()))?;
    let Some(obj) = engine.heap.get_obj(oid) else {
        return Err(JsError::TypeError("Invalid WeakMap receiver".into()));
    };
    let ObjectKind::WeakMap { ref entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakMap.prototype.has called on non-WeakMap".into(),
        ));
    };
    let Some(key) = args.first().copied().unwrap_or(JsValue::UNDEFINED).as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    Ok(JsValue::from_bool(entries.iter().any(|(k, _)| *k == key)))
}

fn weak_map_delete(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this.as_obj_id().ok_or_else(|| {
        JsError::TypeError("WeakMap.prototype.delete called on non-WeakMap".into())
    })?;
    let Some(obj) = engine.heap.get_obj_mut(oid) else {
        return Err(JsError::TypeError("Invalid WeakMap receiver".into()));
    };
    let ObjectKind::WeakMap { ref mut entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakMap.prototype.delete called on non-WeakMap".into(),
        ));
    };
    let Some(key) = args.first().copied().unwrap_or(JsValue::UNDEFINED).as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    if let Some(pos) = entries.iter().position(|(k, _)| *k == key) {
        entries.remove(pos);
        Ok(JsValue::TRUE)
    } else {
        Ok(JsValue::FALSE)
    }
}

fn weak_set_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = engine.alloc_object(JsObject::new(
        Some(engine.weak_set_proto),
        ObjectKind::WeakSet {
            entries: Vec::new(),
        },
    ))?;
    let obj_val = JsValue::from_obj_id(oid);
    if let Some(&init) = args.first() {
        if !init.is_undefined() && !init.is_null() {
            let items = engine.collect_iterable(init)?;
            for item in items {
                weak_set_add(engine, obj_val, &[item], 0)?;
            }
        }
    }
    Ok(obj_val)
}

fn weak_set_add(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("WeakSet.prototype.add called on non-WeakSet".into()))?;
    let val = args
        .first()
        .copied()
        .unwrap_or(JsValue::UNDEFINED)
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("Invalid value used in weak set".into()))?;
    let Some(obj) = engine.heap.get_obj_mut(oid) else {
        return Err(JsError::TypeError("Invalid WeakSet receiver".into()));
    };
    let ObjectKind::WeakSet { ref mut entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakSet.prototype.add called on non-WeakSet".into(),
        ));
    };
    if !entries.contains(&val) {
        entries.push(val);
    }
    Ok(this)
}

fn weak_set_has(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this
        .as_obj_id()
        .ok_or_else(|| JsError::TypeError("WeakSet.prototype.has called on non-WeakSet".into()))?;
    let Some(obj) = engine.heap.get_obj(oid) else {
        return Err(JsError::TypeError("Invalid WeakSet receiver".into()));
    };
    let ObjectKind::WeakSet { ref entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakSet.prototype.has called on non-WeakSet".into(),
        ));
    };
    let Some(val) = args.first().copied().unwrap_or(JsValue::UNDEFINED).as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    Ok(JsValue::from_bool(entries.contains(&val)))
}

fn weak_set_delete(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let oid = this.as_obj_id().ok_or_else(|| {
        JsError::TypeError("WeakSet.prototype.delete called on non-WeakSet".into())
    })?;
    let Some(obj) = engine.heap.get_obj_mut(oid) else {
        return Err(JsError::TypeError("Invalid WeakSet receiver".into()));
    };
    let ObjectKind::WeakSet { ref mut entries } = obj.kind else {
        return Err(JsError::TypeError(
            "WeakSet.prototype.delete called on non-WeakSet".into(),
        ));
    };
    let Some(val) = args.first().copied().unwrap_or(JsValue::UNDEFINED).as_obj_id() else {
        return Ok(JsValue::FALSE);
    };
    if let Some(pos) = entries.iter().position(|&v| v == val) {
        entries.remove(pos);
        Ok(JsValue::TRUE)
    } else {
        Ok(JsValue::FALSE)
    }
}

// ---------------------------------------------------------------------------
// Promise
// ---------------------------------------------------------------------------

fn install_promise(engine: &mut JsEngine) -> Result<(), JsError> {
    let pp = engine.promise_proto;
    engine.define_method(pp, "then", 2, promise_proto_then)?;
    engine.define_method(pp, "catch", 1, promise_proto_catch)?;
    engine.define_method(pp, "finally", 1, promise_proto_finally)?;

    let prom_ctor = engine.register_static_ctor("Promise", 1, 0, promise_ctor)?;
    let proto_k = engine.interner.well_known.prototype;
    engine.define_own_data(
        prom_ctor,
        proto_k,
        JsValue::from_obj_id(pp),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(prom_ctor, "resolve", 1, promise_static_resolve)?;
    engine.define_method(prom_ctor, "reject", 1, promise_static_reject)?;
    engine.define_method(prom_ctor, "all", 1, promise_static_all)?;
    engine.define_method(prom_ctor, "race", 1, promise_static_race)?;
    engine.define_method(prom_ctor, "allSettled", 1, promise_static_all_settled)?;
    engine.set_global("Promise", JsValue::from_obj_id(prom_ctor));
    Ok(())
}

fn promise_ctor(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let executor = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !engine.is_callable(executor) {
        return Err(JsError::TypeError("Promise resolver is not a function".into()));
    }
    let pid = engine.alloc_promise()?;
    let resolve_fn = engine.register_static_fn("resolve", 1, pid.0 as u64, |eng, _, a, tag| {
        let val = a.first().copied().unwrap_or(JsValue::UNDEFINED);
        eng.settle_promise(ObjId(tag as u32), false, val)?;
        Ok(JsValue::UNDEFINED)
    })?;
    let reject_fn = engine.register_static_fn("reject", 1, pid.0 as u64, |eng, _, a, tag| {
        let reason = a.first().copied().unwrap_or(JsValue::UNDEFINED);
        eng.settle_promise(ObjId(tag as u32), true, reason)?;
        Ok(JsValue::UNDEFINED)
    })?;

    if let Err(err) = engine.call_value(
        executor,
        JsValue::UNDEFINED,
        &[
            JsValue::from_obj_id(resolve_fn),
            JsValue::from_obj_id(reject_fn),
        ],
    ) {
        if let JsError::LimitExceeded(m) = err {
            return Err(JsError::LimitExceeded(m));
        }
        let msg = engine.format_error(&err);
        let e_obj = engine.alloc_error("Error", &msg)?;
        engine.settle_promise(pid, true, JsValue::from_obj_id(e_obj))?;
    }
    Ok(JsValue::from_obj_id(pid))
}

fn promise_proto_then(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(pid) = this.as_obj_id() else {
        return Err(JsError::TypeError("Promise.prototype.then called on non-Promise".into()));
    };
    let on_ful = args
        .first()
        .copied()
        .filter(|v| engine.is_callable(*v))
        .and_then(|v| v.as_obj_id());
    let on_rej = args
        .get(1)
        .copied()
        .filter(|v| engine.is_callable(*v))
        .and_then(|v| v.as_obj_id());
    let child = engine.promise_then(pid, on_ful, on_rej)?;
    Ok(JsValue::from_obj_id(child))
}

fn promise_proto_catch(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let on_rej = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    promise_proto_then(engine, this, &[JsValue::UNDEFINED, on_rej], 0)
}

fn promise_proto_finally(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let cb = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if !engine.is_callable(cb) {
        return promise_proto_then(engine, this, &[], 0);
    }
    let Some(cb_id) = cb.as_obj_id() else {
        return promise_proto_then(engine, this, &[], 0);
    };
    let on_ful = engine.register_static_fn("finallyFul", 1, cb_id.0 as u64, |eng, _, a, tag| {
        let v = a.first().copied().unwrap_or(JsValue::UNDEFINED);
        eng.call_value(JsValue::from_obj_id(ObjId(tag as u32)), JsValue::UNDEFINED, &[])?;
        Ok(v)
    })?;
    let on_rej = engine.register_static_fn("finallyRej", 1, cb_id.0 as u64, |eng, _, a, tag| {
        let r = a.first().copied().unwrap_or(JsValue::UNDEFINED);
        eng.call_value(JsValue::from_obj_id(ObjId(tag as u32)), JsValue::UNDEFINED, &[])?;
        Err(JsError::Thrown(r))
    })?;
    promise_proto_then(
        engine,
        this,
        &[JsValue::from_obj_id(on_ful), JsValue::from_obj_id(on_rej)],
        0,
    )
}

fn promise_static_resolve(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    if let Some(oid) = val.as_obj_id() {
        if engine
            .heap
            .get_obj(oid)
            .is_some_and(|o| matches!(o.kind, ObjectKind::Promise(_)))
        {
            return Ok(val);
        }
    }
    let pid = engine.alloc_promise()?;
    engine.settle_promise(pid, false, val)?;
    Ok(JsValue::from_obj_id(pid))
}

fn promise_static_reject(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let reason = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let pid = engine.alloc_promise()?;
    engine.settle_promise(pid, true, reason)?;
    Ok(JsValue::from_obj_id(pid))
}

fn promise_static_all(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let items = engine.collect_iterable(args.first().copied().unwrap_or(JsValue::UNDEFINED))?;
    engine.drain_microtasks()?;
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        if let Some(oid) = item.as_obj_id() {
            if let Some(ObjectKind::Promise(st)) =
                engine.heap.get_obj(oid).map(|o| o.kind.clone())
            {
                match st {
                    crate::heap::PromiseState::Fulfilled(v) => {
                        results.push(v);
                        continue;
                    }
                    crate::heap::PromiseState::Rejected(r) => {
                        let out = engine.alloc_promise()?;
                        engine.settle_promise(out, true, r)?;
                        return Ok(JsValue::from_obj_id(out));
                    }
                    _ => {}
                }
            }
        }
        results.push(item);
    }
    let arr = engine.alloc_array(results)?;
    let out = engine.alloc_promise()?;
    engine.settle_promise(out, false, arr)?;
    Ok(JsValue::from_obj_id(out))
}

fn promise_static_race(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let items = engine.collect_iterable(args.first().copied().unwrap_or(JsValue::UNDEFINED))?;
    engine.drain_microtasks()?;
    let out = engine.alloc_promise()?;
    for item in items {
        if let Some(oid) = item.as_obj_id() {
            if let Some(ObjectKind::Promise(st)) =
                engine.heap.get_obj(oid).map(|o| o.kind.clone())
            {
                match st {
                    crate::heap::PromiseState::Fulfilled(v) => {
                        engine.settle_promise(out, false, v)?;
                        return Ok(JsValue::from_obj_id(out));
                    }
                    crate::heap::PromiseState::Rejected(r) => {
                        engine.settle_promise(out, true, r)?;
                        return Ok(JsValue::from_obj_id(out));
                    }
                    _ => continue,
                }
            }
        }
        engine.settle_promise(out, false, item)?;
        return Ok(JsValue::from_obj_id(out));
    }
    Ok(JsValue::from_obj_id(out))
}

fn promise_static_all_settled(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let items = engine.collect_iterable(args.first().copied().unwrap_or(JsValue::UNDEFINED))?;
    engine.drain_microtasks()?;
    let status_k = engine.interner.intern("status");
    let value_k = engine.interner.well_known.value;
    let reason_k = engine.interner.intern("reason");
    let fulfilled_v = JsValue::from_key_id(engine.interner.intern("fulfilled"));
    let rejected_v = JsValue::from_key_id(engine.interner.intern("rejected"));

    let mut settled = Vec::with_capacity(items.len());
    for item in items {
        let entry = engine.alloc_ordinary_object()?;
        let mut rejected = None;
        let mut val = item;
        if let Some(oid) = item.as_obj_id() {
            if let Some(ObjectKind::Promise(st)) =
                engine.heap.get_obj(oid).map(|o| o.kind.clone())
            {
                match st {
                    crate::heap::PromiseState::Fulfilled(v) => val = v,
                    crate::heap::PromiseState::Rejected(r) => rejected = Some(r),
                    _ => {}
                }
            }
        }
        if let Some(r) = rejected {
            engine.define_own_data(entry, status_k, rejected_v, PropFlags::DATA_DEFAULT);
            engine.define_own_data(entry, reason_k, r, PropFlags::DATA_DEFAULT);
        } else {
            engine.define_own_data(entry, status_k, fulfilled_v, PropFlags::DATA_DEFAULT);
            engine.define_own_data(entry, value_k, val, PropFlags::DATA_DEFAULT);
        }
        settled.push(JsValue::from_obj_id(entry));
    }
    let arr = engine.alloc_array(settled)?;
    let out = engine.alloc_promise()?;
    engine.settle_promise(out, false, arr)?;
    Ok(JsValue::from_obj_id(out))
}

// ---------------------------------------------------------------------------
// Date, Error, RegExp, Symbol, JSON, console, queueMicrotask
// ---------------------------------------------------------------------------

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn install_date(engine: &mut JsEngine) -> Result<(), JsError> {
    let dp = engine.date_proto;
    engine.define_method(dp, "getTime", 0, |eng, this, _, _| {
        let ms = this
            .as_obj_id()
            .and_then(|id| eng.heap.get_obj(id))
            .and_then(|o| match o.kind {
                ObjectKind::Date { timestamp_ms } => Some(timestamp_ms),
                _ => None,
            })
            .unwrap_or(f64::NAN);
        Ok(JsValue::from_f64(ms))
    })?;
    engine.define_method(dp, "valueOf", 0, |eng, this, _, _| {
        let ms = this
            .as_obj_id()
            .and_then(|id| eng.heap.get_obj(id))
            .and_then(|o| match o.kind {
                ObjectKind::Date { timestamp_ms } => Some(timestamp_ms),
                _ => None,
            })
            .unwrap_or(f64::NAN);
        Ok(JsValue::from_f64(ms))
    })?;
    engine.define_method(dp, "toISOString", 0, |eng, this, _, _| {
        let ms = this
            .as_obj_id()
            .and_then(|id| eng.heap.get_obj(id))
            .and_then(|o| match o.kind {
                ObjectKind::Date { timestamp_ms } => Some(timestamp_ms),
                _ => None,
            })
            .unwrap_or(0.0);
        eng.alloc_string_val(format_iso_utc(ms as i64))
    })?;

    let date_ctor = engine.register_static_fn("Date", 1, 0, |eng, _, args, _| {
        let ms = if args.is_empty() {
            now_ms()
        } else {
            eng.to_number(args[0])
        };
        let oid = eng.alloc_object(JsObject::new(
            Some(eng.date_proto),
            ObjectKind::Date { timestamp_ms: ms },
        ))?;
        Ok(JsValue::from_obj_id(oid))
    })?;
    let proto_k = engine.interner.well_known.prototype;
    engine.define_own_data(
        date_ctor,
        proto_k,
        JsValue::from_obj_id(dp),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(date_ctor, "now", 0, |_, _, _, _| Ok(JsValue::from_f64(now_ms())))?;
    engine.set_global("Date", JsValue::from_obj_id(date_ctor));
    Ok(())
}

fn format_iso_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem_ms = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem_s = secs.rem_euclid(86_400);
    let h = rem_s / 3600;
    let m = (rem_s % 3600) / 60;
    let s = rem_s % 60;
    // Howard Hinnant civil_from_days algorithm (exact Gregorian UTC)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{rem_ms:03}Z")
}

fn install_errors(engine: &mut JsEngine) -> Result<(), JsError> {
    let ep = engine.error_proto;
    engine.define_method(ep, "toString", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this);
        eng.alloc_string_val(s)
    })?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    let name_k = engine.interner.well_known.name;
    let msg_k = engine.interner.well_known.message;

    let specs = [
        ("Error", 0u64, engine.error_proto),
        ("TypeError", 1, engine.type_error_proto),
        ("ReferenceError", 2, engine.reference_error_proto),
        ("RangeError", 3, engine.range_error_proto),
        ("SyntaxError", 4, engine.syntax_error_proto),
        ("URIError", 5, engine.uri_error_proto),
        ("EvalError", 6, engine.eval_error_proto),
    ];
    for &(name, tag, proto_id) in &specs {
        let ctor = engine.register_static_fn(name, 1, tag, |eng, _, args, t| {
            let err_name = match t {
                1 => "TypeError",
                2 => "ReferenceError",
                3 => "RangeError",
                4 => "SyntaxError",
                5 => "URIError",
                6 => "EvalError",
                _ => "Error",
            };
            let msg = args
                .first()
                .filter(|v| !v.is_undefined())
                .map(|&v| eng.value_to_string(v))
                .unwrap_or_default();
            let oid = eng.alloc_error(err_name, &msg)?;
            Ok(JsValue::from_obj_id(oid))
        })?;
        let name_val = engine.alloc_string_val(name.to_owned())?;
        let empty_val = JsValue::from_key_id(engine.interner.well_known.empty);
        engine.define_own_data(
            ctor,
            proto_k,
            JsValue::from_obj_id(proto_id),
            PropFlags::DATA_READONLY,
        );
        engine.define_own_data(
            proto_id,
            ctor_k,
            JsValue::from_obj_id(ctor),
            PropFlags::DATA_NON_ENUM,
        );
        engine.define_own_data(proto_id, name_k, name_val, PropFlags::DATA_NON_ENUM);
        engine.define_own_data(proto_id, msg_k, empty_val, PropFlags::DATA_NON_ENUM);
        engine.set_global(name, JsValue::from_obj_id(ctor));
    }

    // Install shared `%IteratorPrototype%` methods (`next` and `[Symbol.iterator]() { return this; }`)
    let ip = engine.iterator_proto;
    engine.define_method(ip, "next", 0, |eng, this, _, _| {
        let (val, done) = eng.advance_builtin_iterator(this)?;
        let res = eng.alloc_ordinary_object()?;
        let val_k = eng.interner.well_known.value;
        let done_k = eng.interner.well_known.done;
        eng.define_own_data(res, val_k, val, PropFlags::DATA_DEFAULT);
        eng.define_own_data(res, done_k, JsValue::from_bool(done), PropFlags::DATA_DEFAULT);
        Ok(JsValue::from_obj_id(res))
    })?;
    let iter_self_fn =
        engine.register_static_method("[Symbol.iterator]", 0, 0, |_, this, _, _| Ok(this))?;
    let sym_iter_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        ip,
        sym_iter_k,
        JsValue::from_obj_id(iter_self_fn),
        PropFlags::BUILTIN_METHOD,
    );
    Ok(())
}

fn install_regexp(engine: &mut JsEngine) -> Result<(), JsError> {
    let rp = engine.regexp_proto;
    engine.define_method(rp, "test", 1, regexp_test)?;
    engine.define_method(rp, "exec", 1, regexp_exec)?;
    engine.define_method(rp, "toString", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this);
        eng.alloc_string_val(s)
    })?;

    let re_ctor = engine.register_static_fn("RegExp", 2, 0, |eng, _, args, _| {
        let pat = args
            .first()
            .filter(|v| !v.is_undefined())
            .map(|&v| eng.value_to_string(v))
            .unwrap_or_default();
        let flags = args
            .get(1)
            .filter(|v| !v.is_undefined())
            .map(|&v| eng.value_to_string(v))
            .unwrap_or_default();
        let oid = eng.alloc_regexp(pat, flags)?;
        Ok(JsValue::from_obj_id(oid))
    })?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        re_ctor,
        proto_k,
        JsValue::from_obj_id(rp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        rp,
        ctor_k,
        JsValue::from_obj_id(re_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.set_global("RegExp", JsValue::from_obj_id(re_ctor));
    Ok(())
}

fn regexp_exec(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let Some(oid) = this.as_obj_id() else {
        return Err(JsError::TypeError("RegExp.prototype.exec called on non-RegExp".into()));
    };
    let (pattern, flags, global) = match engine.heap.get_obj(oid).map(|o| &o.kind) {
        Some(ObjectKind::RegExp {
            pattern,
            flags,
            global,
            ..
        }) => (pattern.clone(), flags.clone(), *global),
        _ => return Err(JsError::TypeError("Not a RegExp".into())),
    };
    let input = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let li_k = engine.interner.well_known.last_index;
    let start_char = if global {
        let li = engine.get_property_on_obj(oid, this, li_k)?;
        engine.to_number(li).max(0.0) as usize
    } else {
        0
    };
    let start_byte = input
        .char_indices()
        .nth(start_char)
        .map(|(b, _)| b)
        .unwrap_or(input.len());

    let re = CompiledRegex::compile(&pattern, &flags).map_err(JsError::SyntaxError)?;
    let Some(m) = re.find_from(&input, start_byte) else {
        if global {
            engine.define_own_data(oid, li_k, JsValue::from_i32(0), PropFlags::DATA_NON_ENUM);
        }
        return Ok(JsValue::NULL);
    };

    if global {
        let next_char = input[..m.end].chars().count();
        engine.define_own_data(
            oid,
            li_k,
            JsValue::from_usize(next_char),
            PropFlags::DATA_NON_ENUM,
        );
    }

    let mut groups = Vec::with_capacity(m.groups.len());
    for g in m.groups {
        if let Some((gs, ge)) = g {
            groups.push(engine.alloc_string_val(input[gs..ge].to_owned())?);
        } else {
            groups.push(JsValue::UNDEFINED);
        }
    }
    let arr = engine.alloc_array(groups)?;
    if let Some(aid) = arr.as_obj_id() {
        let idx_k = engine.interner.intern("index");
        let char_idx = input[..m.start].chars().count();
        engine.define_own_data(aid, idx_k, JsValue::from_usize(char_idx), PropFlags::DATA_DEFAULT);
    }
    Ok(arr)
}

fn regexp_test(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let res = regexp_exec(engine, this, args, 0)?;
    Ok(JsValue::from_bool(!res.is_null()))
}

fn install_symbol(engine: &mut JsEngine) -> Result<(), JsError> {
    let sym_fn = engine.register_static_method("Symbol", 0, 0, |eng, _, args, _| {
        let desc = args
            .first()
            .filter(|v| !v.is_undefined())
            .map(|&v| eng.value_to_string(v));
        let sym = eng.heap.alloc_symbol(desc);
        Ok(JsValue::from_sym_id(sym))
    })?;
    let iter_k = engine.interner.intern("iterator");
    let sym_iter = JsValue::from_sym_id(engine.symbol_iterator);
    engine.define_own_data(sym_fn, iter_k, sym_iter, PropFlags::DATA_READONLY);
    let tag_k = engine.interner.intern("toStringTag");
    let sym_tag = JsValue::from_sym_id(engine.symbol_to_string_tag);
    engine.define_own_data(sym_fn, tag_k, sym_tag, PropFlags::DATA_READONLY);
    engine.set_global("Symbol", JsValue::from_obj_id(sym_fn));
    Ok(())
}

fn install_json(engine: &mut JsEngine) -> Result<(), JsError> {
    let json_obj = engine.alloc_dict_object()?;
    let tag_k = engine.interner.well_known.symbol_to_string_tag;
    let json_tag = engine.alloc_string_val("JSON".to_owned())?;
    engine.define_own_data(
        json_obj,
        tag_k,
        json_tag,
        PropFlags::from_bits(PropFlags::CONFIGURABLE),
    );
    engine.define_method(json_obj, "parse", 2, |eng, _, args, _| {
        let s = eng.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
        json_parse(eng, &s)
    })?;
    engine.define_method(json_obj, "stringify", 3, |eng, _, args, _| {
        let val = args.first().copied().unwrap_or(JsValue::UNDEFINED);
        let indent_str = args.get(2).copied().and_then(|space| {
            if let Some(n) = space.as_f64() {
                let count = (n.clamp(0.0, 10.0)) as usize;
                if count > 0 {
                    Some(" ".repeat(count))
                } else {
                    None
                }
            } else if space.is_string() {
                let s = eng.resolve_str(space);
                if s.is_empty() {
                    None
                } else {
                    Some(s.chars().take(10).collect())
                }
            } else {
                None
            }
        });
        match json_stringify(eng, val, indent_str.as_deref())? {
            Some(s) => eng.alloc_string_val(s),
            None => Ok(JsValue::UNDEFINED),
        }
    })?;
    engine.set_global("JSON", JsValue::from_obj_id(json_obj));
    Ok(())
}

fn install_console_and_microtasks(engine: &mut JsEngine) -> Result<(), JsError> {
    let console = engine.alloc_dict_object()?;
    for &(method, tag) in &[("log", 0u64), ("info", 1), ("warn", 2), ("error", 3)] {
        engine.define_tagged_method(console, method, 1, tag, |eng, _, args, t| {
            let level = match t {
                1 => "info",
                2 => "warn",
                3 => "error",
                _ => "log",
            };
            let parts: Vec<String> = args.iter().map(|&v| eng.value_to_string(v)).collect();
            eng.console_output.push((level.to_owned(), parts.join(" ")));
            Ok(JsValue::UNDEFINED)
        })?;
    }
    engine.set_global("console", JsValue::from_obj_id(console));

    let qm = engine.register_static_method("queueMicrotask", 1, 0, |eng, _, args, _| {
        let Some(cb) = args.first().and_then(|v| v.as_obj_id()) else {
            return Err(JsError::TypeError("queueMicrotask callback must be a function".into()));
        };
        eng.enqueue_microtask_cb(cb);
        Ok(JsValue::UNDEFINED)
    })?;
    engine.set_global("queueMicrotask", JsValue::from_obj_id(qm));
    Ok(())
}
