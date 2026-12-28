//! `String` constructor and ES2024 `String.prototype` methods (including RegExp integration).

use crate::builtins::regexp::CompiledRegex;
use crate::heap::ObjectKind;
use crate::shape::PropFlags;
use crate::value::JsValue;
use crate::vm::{JsEngine, JsError};

pub fn install(engine: &mut JsEngine) -> Result<(), JsError> {
    let sp = engine.string_proto;
    engine.define_method(sp, "slice", 2, str_slice)?;
    engine.define_method(sp, "substring", 2, str_substring)?;
    engine.define_method(sp, "substr", 2, str_substr)?;
    engine.define_method(sp, "split", 2, str_split)?;
    engine.define_method(sp, "trim", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this).trim().to_owned();
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "trimStart", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this).trim_start().to_owned();
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "trimEnd", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this).trim_end().to_owned();
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "toLowerCase", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this).to_lowercase();
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "toUpperCase", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this).to_uppercase();
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "includes", 1, str_includes)?;
    engine.define_method(sp, "startsWith", 1, str_starts_with)?;
    engine.define_method(sp, "endsWith", 1, str_ends_with)?;
    engine.define_method(sp, "indexOf", 1, str_index_of)?;
    engine.define_method(sp, "lastIndexOf", 1, str_last_index_of)?;
    engine.define_method(sp, "replace", 2, str_replace)?;
    engine.define_method(sp, "replaceAll", 2, str_replace_all)?;
    engine.define_method(sp, "match", 1, str_match)?;
    engine.define_method(sp, "search", 1, str_search)?;
    engine.define_method(sp, "padStart", 2, str_pad_start)?;
    engine.define_method(sp, "padEnd", 2, str_pad_end)?;
    engine.define_method(sp, "repeat", 1, str_repeat)?;
    engine.define_method(sp, "charAt", 1, str_char_at)?;
    engine.define_method(sp, "charCodeAt", 1, str_char_code_at)?;
    engine.define_method(sp, "codePointAt", 1, str_code_point_at)?;
    engine.define_method(sp, "at", 1, str_at)?;
    engine.define_method(sp, "concat", 1, str_concat)?;
    engine.define_method(sp, "toString", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this);
        eng.alloc_string_val(s)
    })?;
    engine.define_method(sp, "valueOf", 0, |eng, this, _, _| {
        let s = eng.value_to_string(this);
        eng.alloc_string_val(s)
    })?;
    let iter_fn = engine.register_static_method("[Symbol.iterator]", 0, 0, str_iterator)?;
    let sym_iter_k = engine.interner.well_known.symbol_iterator;
    engine.define_own_data(
        sp,
        sym_iter_k,
        JsValue::from_obj_id(iter_fn),
        PropFlags::BUILTIN_METHOD,
    );

    let str_ctor = engine.register_static_ctor("String", 1, 0, |eng, _, args, _| {
        let s = match args.first() {
            Some(&v) => eng.value_to_string(v),
            None => String::new(),
        };
        eng.alloc_string_val(s)
    })?;
    let proto_k = engine.interner.well_known.prototype;
    let ctor_k = engine.interner.well_known.constructor;
    engine.define_own_data(
        str_ctor,
        proto_k,
        JsValue::from_obj_id(sp),
        PropFlags::DATA_READONLY,
    );
    engine.define_own_data(
        sp,
        ctor_k,
        JsValue::from_obj_id(str_ctor),
        PropFlags::DATA_NON_ENUM,
    );
    engine.define_method(str_ctor, "fromCharCode", 1, str_from_char_code)?;
    engine.define_method(str_ctor, "fromCodePoint", 1, str_from_char_code)?;
    engine.set_global("String", JsValue::from_obj_id(str_ctor));
    Ok(())
}

fn str_iterator(
    engine: &mut JsEngine,
    this: JsValue,
    _args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "String.prototype[Symbol.iterator] called on null or undefined".into(),
        ));
    }
    let chars: Vec<char> = engine.value_to_string(this).chars().collect();
    let mut items = Vec::with_capacity(chars.len());
    for ch in chars {
        items.push(engine.alloc_string_val(ch.to_string())?);
    }
    engine.make_builtin_iterator(items)
}

fn str_code_point_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    if this.is_nullish() {
        return Err(JsError::TypeError(
            "String.prototype.codePointAt called on null or undefined".into(),
        ));
    }
    let s = engine.value_to_string(this);
    let pos_f = args.first().map(|&v| engine.to_number(v)).unwrap_or(0.0);
    if pos_f.is_nan() || pos_f < 0.0 || !pos_f.is_finite() {
        return Ok(JsValue::UNDEFINED);
    }
    let pos = pos_f as usize;
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let Some(&first) = utf16.get(pos) else {
        return Ok(JsValue::UNDEFINED);
    };
    if (0xD800..=0xDBFF).contains(&first) {
        if let Some(&second) = utf16.get(pos + 1) {
            if (0xDC00..=0xDFFF).contains(&second) {
                let cp = 0x10000 + (((first as u32 - 0xD800) << 10) | (second as u32 - 0xDC00));
                return Ok(JsValue::from_i32(cp as i32));
            }
        }
    }
    Ok(JsValue::from_i32(first as i32))
}

fn str_from_char_code(
    engine: &mut JsEngine,
    _this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let mut out = String::with_capacity(args.len());
    for &a in args {
        let code = engine.to_number(a) as u32;
        if let Some(ch) = char::from_u32(code) {
            out.push(ch);
        }
    }
    engine.alloc_string_val(out)
}

fn norm_char_idx(idx: i64, len: usize) -> usize {
    let l = len as i64;
    if idx < 0 {
        (l + idx).max(0) as usize
    } else {
        idx.min(l) as usize
    }
}

fn str_slice(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let chars: Vec<char> = engine.value_to_string(this).chars().collect();
    let len = chars.len();
    let start = match args.first().copied() {
        Some(v) if !v.is_undefined() => norm_char_idx(engine.to_number(v) as i64, len),
        _ => 0,
    };
    let end = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => norm_char_idx(engine.to_number(v) as i64, len),
        _ => len,
    };
    let res: String = if start < end {
        chars[start..end].iter().collect()
    } else {
        String::new()
    };
    engine.alloc_string_val(res)
}

fn str_substring(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let chars: Vec<char> = engine.value_to_string(this).chars().collect();
    let len = chars.len();
    let mut start = match args.first().copied() {
        Some(v) if !v.is_undefined() => (engine.to_number(v).max(0.0) as usize).min(len),
        _ => 0,
    };
    let mut end = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => (engine.to_number(v).max(0.0) as usize).min(len),
        _ => len,
    };
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    let res: String = chars[start..end].iter().collect();
    engine.alloc_string_val(res)
}

fn str_substr(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let chars: Vec<char> = engine.value_to_string(this).chars().collect();
    let len = chars.len();
    let start = match args.first().copied() {
        Some(v) if !v.is_undefined() => norm_char_idx(engine.to_number(v) as i64, len),
        _ => 0,
    };
    let count = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => engine.to_number(v).max(0.0) as usize,
        _ => len.saturating_sub(start),
    };
    let end = start.saturating_add(count).min(len);
    let res: String = chars[start..end].iter().collect();
    engine.alloc_string_val(res)
}

fn extract_regexp(engine: &JsEngine, val: JsValue) -> Option<(String, String, bool)> {
    let oid = val.as_obj_id()?;
    let obj = engine.heap.get_obj(oid)?;
    if let ObjectKind::RegExp {
        pattern,
        flags,
        global,
        ..
    } = &obj.kind
    {
        Some((pattern.clone(), flags.clone(), *global))
    } else {
        None
    }
}

fn str_split(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let sep_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let limit = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => (engine.to_number(v).max(0.0) as usize).min(100_000),
        _ => usize::MAX,
    };
    if limit == 0 {
        return engine.alloc_array(Vec::new());
    }
    if sep_arg.is_undefined() {
        let v = engine.alloc_string_val(s)?;
        return engine.alloc_array(vec![v]);
    }
    let parts: Vec<String> = if let Some((pat, flags, _)) = extract_regexp(engine, sep_arg) {
        let re = CompiledRegex::compile(&pat, &flags).map_err(JsError::SyntaxError)?;
        let mut out = Vec::new();
        let mut pos = 0usize;
        while out.len() < limit {
            let Some(m) = re.find_from(&s, pos) else {
                out.push(s[pos..].to_owned());
                break;
            };
            out.push(s[pos..m.start].to_owned());
            if m.end == pos {
                if pos >= s.len() {
                    break;
                }
                let next_ch_len = s[pos..].chars().next().map_or(1, char::len_utf8);
                pos += next_ch_len;
            } else {
                pos = m.end;
            }
        }
        out
    } else {
        let sep = engine.value_to_string(sep_arg);
        if sep.is_empty() {
            s.chars().take(limit).map(|c| c.to_string()).collect()
        } else {
            s.split(&sep).take(limit).map(str::to_owned).collect()
        }
    };

    let mut vals = Vec::with_capacity(parts.len());
    for p in parts {
        vals.push(engine.alloc_string_val(p)?);
    }
    engine.alloc_array(vals)
}

fn str_includes(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let needle = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let pos = args
        .get(1)
        .map(|&v| engine.to_number(v).max(0.0) as usize)
        .unwrap_or(0);
    let sub: String = s.chars().skip(pos).collect();
    Ok(JsValue::from_bool(sub.contains(&needle)))
}

fn str_starts_with(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let needle = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let pos = args
        .get(1)
        .map(|&v| engine.to_number(v).max(0.0) as usize)
        .unwrap_or(0);
    let sub: String = s.chars().skip(pos).collect();
    Ok(JsValue::from_bool(sub.starts_with(&needle)))
}

fn str_ends_with(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let needle = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let chars: Vec<char> = s.chars().collect();
    let end = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => (engine.to_number(v).max(0.0) as usize).min(chars.len()),
        _ => chars.len(),
    };
    let sub: String = chars[..end].iter().collect();
    Ok(JsValue::from_bool(sub.ends_with(&needle)))
}

fn str_index_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let needle = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    let pos = args
        .get(1)
        .map(|&v| engine.to_number(v).max(0.0) as usize)
        .unwrap_or(0);
    let byte_start = s.char_indices().nth(pos).map(|(b, _)| b).unwrap_or(s.len());
    if let Some(rel) = s[byte_start..].find(&needle) {
        let char_idx = s[..byte_start + rel].chars().count();
        Ok(JsValue::from_usize(char_idx))
    } else {
        Ok(JsValue::from_i32(-1))
    }
}

fn str_last_index_of(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let needle = engine.value_to_string(args.first().copied().unwrap_or(JsValue::UNDEFINED));
    if let Some(byte_pos) = s.rfind(&needle) {
        let char_idx = s[..byte_pos].chars().count();
        Ok(JsValue::from_usize(char_idx))
    } else {
        Ok(JsValue::from_i32(-1))
    }
}

fn apply_replacement(
    engine: &mut JsEngine,
    full_str: &str,
    match_start: usize,
    match_end: usize,
    groups: &[Option<(usize, usize)>],
    repl_arg: JsValue,
) -> Result<String, JsError> {
    let matched = &full_str[match_start..match_end];
    if engine.is_callable(repl_arg) {
        let mut cb_args = Vec::with_capacity(groups.len() + 2);
        cb_args.push(engine.alloc_string_val(matched.to_owned())?);
        for g in groups.iter().skip(1) {
            if let Some((gs, ge)) = *g {
                cb_args.push(engine.alloc_string_val(full_str[gs..ge].to_owned())?);
            } else {
                cb_args.push(JsValue::UNDEFINED);
            }
        }
        let char_off = full_str[..match_start].chars().count();
        cb_args.push(JsValue::from_usize(char_off));
        cb_args.push(engine.alloc_string_val(full_str.to_owned())?);
        let res = engine.call_value(repl_arg, JsValue::UNDEFINED, &cb_args)?;
        return Ok(engine.value_to_string(res));
    }

    let template = engine.value_to_string(repl_arg);
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'$' => {
                    out.push('$');
                    i += 2;
                    continue;
                }
                b'&' => {
                    out.push_str(matched);
                    i += 2;
                    continue;
                }
                b'1'..=b'9' => {
                    let gidx = (bytes[i + 1] - b'0') as usize;
                    if let Some(Some((gs, ge))) = groups.get(gidx) {
                        out.push_str(&full_str[*gs..*ge]);
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

fn str_replace(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let search_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let repl_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);

    if let Some((pat, flags, global)) = extract_regexp(engine, search_arg) {
        let re = CompiledRegex::compile(&pat, &flags).map_err(JsError::SyntaxError)?;
        let mut out = String::with_capacity(s.len());
        let mut pos = 0usize;
        loop {
            let Some(m) = re.find_from(&s, pos) else {
                out.push_str(&s[pos..]);
                break;
            };
            out.push_str(&s[pos..m.start]);
            let piece = apply_replacement(engine, &s, m.start, m.end, &m.groups, repl_arg)?;
            out.push_str(&piece);
            pos = m.end;
            if !global {
                out.push_str(&s[pos..]);
                break;
            }
            if m.start == m.end {
                if pos >= s.len() {
                    break;
                }
                let ch = s[pos..].chars().next().unwrap();
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
        return engine.alloc_string_val(out);
    }

    let needle = engine.value_to_string(search_arg);
    if let Some(start) = s.find(&needle) {
        let end = start + needle.len();
        let piece = apply_replacement(engine, &s, start, end, &[Some((start, end))], repl_arg)?;
        let mut out = String::with_capacity(s.len());
        out.push_str(&s[..start]);
        out.push_str(&piece);
        out.push_str(&s[end..]);
        engine.alloc_string_val(out)
    } else {
        engine.alloc_string_val(s)
    }
}

fn str_replace_all(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let search_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let repl_arg = args.get(1).copied().unwrap_or(JsValue::UNDEFINED);
    if extract_regexp(engine, search_arg).is_some() {
        return str_replace(engine, this, args, 0);
    }
    let needle = engine.value_to_string(search_arg);
    if needle.is_empty() {
        return engine.alloc_string_val(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut pos = 0usize;
    while let Some(rel) = s[pos..].find(&needle) {
        let start = pos + rel;
        let end = start + needle.len();
        out.push_str(&s[pos..start]);
        let piece = apply_replacement(engine, &s, start, end, &[Some((start, end))], repl_arg)?;
        out.push_str(&piece);
        pos = end;
    }
    out.push_str(&s[pos..]);
    engine.alloc_string_val(out)
}

fn str_match(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let pat_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let (pat, flags, global) = if let Some(re_info) = extract_regexp(engine, pat_arg) {
        re_info
    } else {
        (engine.value_to_string(pat_arg), String::new(), false)
    };
    let re = CompiledRegex::compile(&pat, &flags).map_err(JsError::SyntaxError)?;
    if global {
        let mut matches = Vec::new();
        let mut pos = 0usize;
        while let Some(m) = re.find_from(&s, pos) {
            matches.push(engine.alloc_string_val(s[m.start..m.end].to_owned())?);
            if m.end == pos {
                if pos >= s.len() {
                    break;
                }
                pos += s[pos..].chars().next().map_or(1, char::len_utf8);
            } else {
                pos = m.end;
            }
        }
        if matches.is_empty() {
            Ok(JsValue::NULL)
        } else {
            engine.alloc_array(matches)
        }
    } else if let Some(m) = re.find_from(&s, 0) {
        let mut groups = Vec::with_capacity(m.groups.len());
        for g in m.groups {
            if let Some((gs, ge)) = g {
                groups.push(engine.alloc_string_val(s[gs..ge].to_owned())?);
            } else {
                groups.push(JsValue::UNDEFINED);
            }
        }
        let arr = engine.alloc_array(groups)?;
        if let Some(oid) = arr.as_obj_id() {
            let idx_k = engine.interner.intern("index");
            let char_idx = s[..m.start].chars().count();
            engine.define_own_data(oid, idx_k, JsValue::from_usize(char_idx), PropFlags::DATA_DEFAULT);
        }
        Ok(arr)
    } else {
        Ok(JsValue::NULL)
    }
}

fn str_search(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let pat_arg = args.first().copied().unwrap_or(JsValue::UNDEFINED);
    let (pat, flags, _) = if let Some(re_info) = extract_regexp(engine, pat_arg) {
        re_info
    } else {
        (engine.value_to_string(pat_arg), String::new(), false)
    };
    let re = CompiledRegex::compile(&pat, &flags).map_err(JsError::SyntaxError)?;
    if let Some(m) = re.find_from(&s, 0) {
        Ok(JsValue::from_usize(s[..m.start].chars().count()))
    } else {
        Ok(JsValue::from_i32(-1))
    }
}

fn str_pad_start(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let target_len = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)).max(0.0) as usize;
    let cur_len = s.chars().count();
    if cur_len >= target_len {
        return engine.alloc_string_val(s);
    }
    let fill = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => engine.value_to_string(v),
        _ => " ".to_owned(),
    };
    if fill.is_empty() {
        return engine.alloc_string_val(s);
    }
    let need = target_len - cur_len;
    let pad: String = fill.chars().cycle().take(need).collect();
    engine.alloc_string_val(format!("{pad}{s}"))
}

fn str_pad_end(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let target_len = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)).max(0.0) as usize;
    let cur_len = s.chars().count();
    if cur_len >= target_len {
        return engine.alloc_string_val(s);
    }
    let fill = match args.get(1).copied() {
        Some(v) if !v.is_undefined() => engine.value_to_string(v),
        _ => " ".to_owned(),
    };
    if fill.is_empty() {
        return engine.alloc_string_val(s);
    }
    let need = target_len - cur_len;
    let pad: String = fill.chars().cycle().take(need).collect();
    engine.alloc_string_val(format!("{s}{pad}"))
}

fn str_repeat(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let count = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO));
    if count < 0.0 || !count.is_finite() || count > 100_000.0 {
        return Err(JsError::RangeError("Invalid repeat count".into()));
    }
    engine.alloc_string_val(s.repeat(count as usize))
}

fn str_char_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let idx = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as i64;
    if idx < 0 {
        return engine.alloc_string_val(String::new());
    }
    let out = s
        .chars()
        .nth(idx as usize)
        .map(|c| c.to_string())
        .unwrap_or_default();
    engine.alloc_string_val(out)
}

fn str_char_code_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let s = engine.value_to_string(this);
    let idx = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as i64;
    if idx < 0 {
        return Ok(JsValue::NAN);
    }
    match s.encode_utf16().nth(idx as usize) {
        Some(u) => Ok(JsValue::from_i32(u as i32)),
        None => Ok(JsValue::NAN),
    }
}

fn str_at(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let chars: Vec<char> = engine.value_to_string(this).chars().collect();
    let idx = engine.to_number(args.first().copied().unwrap_or(JsValue::ZERO)) as i64;
    let resolved = if idx < 0 {
        chars.len() as i64 + idx
    } else {
        idx
    };
    if resolved < 0 || (resolved as usize) >= chars.len() {
        return Ok(JsValue::UNDEFINED);
    }
    engine.alloc_string_val(chars[resolved as usize].to_string())
}

fn str_concat(
    engine: &mut JsEngine,
    this: JsValue,
    args: &[JsValue],
    _tag: u64,
) -> Result<JsValue, JsError> {
    let mut out = engine.value_to_string(this);
    for &a in args {
        out.push_str(&engine.value_to_string(a));
    }
    engine.alloc_string_val(out)
}
