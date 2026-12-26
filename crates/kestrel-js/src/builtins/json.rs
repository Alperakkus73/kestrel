//! Pure-Rust RFC 8259 `JSON.parse` and `JSON.stringify` (with indentation and cycle detection).

use ahash::AHashSet;

use crate::heap::{JsObject, ObjectKind, SlotValue};
use crate::shape::PropFlags;
use crate::value::{format_js_number, JsValue, ObjId};
use crate::vm::{JsEngine, JsError};

pub fn json_parse(engine: &mut JsEngine, input: &str) -> Result<JsValue, JsError> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(engine, 0)?;
    parser.skip_ws();
    if parser.pos < parser.bytes.len() {
        return Err(JsError::SyntaxError(format!(
            "Unexpected trailing JSON token at byte {}",
            parser.pos
        )));
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, engine: &mut JsEngine, depth: usize) -> Result<JsValue, JsError> {
        if depth > 128 {
            return Err(JsError::RangeError("JSON nesting depth exceeded".into()));
        }
        self.skip_ws();
        let &b = self
            .bytes
            .get(self.pos)
            .ok_or_else(|| JsError::SyntaxError("Unexpected end of JSON input".into()))?;
        match b {
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(JsValue::NULL)
                } else {
                    Err(JsError::SyntaxError("Invalid JSON literal".into()))
                }
            }
            b't' => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Ok(JsValue::TRUE)
                } else {
                    Err(JsError::SyntaxError("Invalid JSON literal".into()))
                }
            }
            b'f' => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Ok(JsValue::FALSE)
                } else {
                    Err(JsError::SyntaxError("Invalid JSON literal".into()))
                }
            }
            b'"' => {
                let s = self.parse_string()?;
                engine.alloc_string_val(s)
            }
            b'[' => self.parse_array(engine, depth + 1),
            b'{' => self.parse_object(engine, depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(JsError::SyntaxError(format!(
                "Unexpected JSON character '{}'",
                b as char
            ))),
        }
    }

    fn parse_string(&mut self) -> Result<String, JsError> {
        self.pos += 1; // '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| JsError::SyntaxError("Unterminated JSON escape".into()))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(
                            self.bytes
                                .get(self.pos..self.pos + 4)
                                .ok_or_else(|| JsError::SyntaxError("Short \\u escape".into()))?,
                        )
                        .map_err(|_| JsError::SyntaxError("Invalid UTF-8 in \\u".into()))?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| JsError::SyntaxError("Invalid hex in \\u".into()))?;
                        self.pos += 4;
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                    }
                    _ => return Err(JsError::SyntaxError("Invalid JSON escape".into())),
                }
                continue;
            }
            let rest = std::str::from_utf8(&self.bytes[self.pos..])
                .map_err(|_| JsError::SyntaxError("Invalid UTF-8 in JSON string".into()))?;
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err(JsError::SyntaxError("Unterminated JSON string".into()))
    }

    fn parse_number(&mut self) -> Result<JsValue, JsError> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.bytes.get(self.pos).is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| JsError::SyntaxError("Invalid JSON number".into()))?;
        let n = s
            .parse::<f64>()
            .map_err(|_| JsError::SyntaxError(format!("Invalid JSON number '{s}'")))?;
        Ok(JsValue::from_f64(n))
    }

    fn parse_array(&mut self, engine: &mut JsEngine, depth: usize) -> Result<JsValue, JsError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return engine.alloc_array(items);
        }
        loop {
            items.push(self.parse_value(engine, depth)?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(JsError::SyntaxError("Expected ',' or ']' in JSON array".into())),
            }
        }
        engine.alloc_array(items)
    }

    fn parse_object(&mut self, engine: &mut JsEngine, depth: usize) -> Result<JsValue, JsError> {
        self.pos += 1; // '{'
        let obj_id = engine.alloc_ordinary_object()?;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsValue::from_obj_id(obj_id));
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(JsError::SyntaxError("Expected JSON string key".into()));
            }
            let key_str = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(JsError::SyntaxError("Expected ':' in JSON object".into()));
            }
            self.pos += 1;
            let val = self.parse_value(engine, depth)?;
            let key = engine.interner.intern(&key_str);
            engine.heap.set_obj_property(
                obj_id,
                key,
                SlotValue::Data(val),
                PropFlags::DATA_DEFAULT,
                true,
            );
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    return Err(JsError::SyntaxError(
                        "Expected ',' or '}' in JSON object".into(),
                    ))
                }
            }
        }
        Ok(JsValue::from_obj_id(obj_id))
    }
}

pub fn json_stringify(
    engine: &JsEngine,
    value: JsValue,
    indent: Option<&str>,
) -> Result<Option<String>, JsError> {
    let mut visited = AHashSet::new();
    stringify_inner(engine, value, indent, 0, &mut visited)
}

fn stringify_inner(
    engine: &JsEngine,
    val: JsValue,
    indent: Option<&str>,
    level: usize,
    visited: &mut AHashSet<ObjId>,
) -> Result<Option<String>, JsError> {
    if val.is_undefined() || val.is_symbol() {
        return Ok(None);
    }
    if val.is_null() {
        return Ok(Some("null".into()));
    }
    if let Some(b) = val.as_bool() {
        return Ok(Some(if b { "true" } else { "false" }.into()));
    }
    if let Some(n) = val.as_f64() {
        if !n.is_finite() {
            return Ok(Some("null".into()));
        }
        return Ok(Some(format_js_number(n)));
    }
    if val.is_string() {
        return Ok(Some(escape_json_string(engine.resolve_str(val))));
    }
    let Some(oid) = val.as_obj_id() else {
        return Ok(None);
    };
    let Some(obj) = engine.heap.get_obj(oid) else {
        return Ok(Some("null".into()));
    };
    if obj.is_callable() {
        return Ok(None);
    }
    if !visited.insert(oid) {
        return Err(JsError::TypeError(
            "Converting circular structure to JSON".into(),
        ));
    }

    let result = match &obj.kind {
        ObjectKind::Array(elems) => {
            if elems.is_empty() {
                "[]".into()
            } else {
                let mut out = String::from("[");
                for (i, &el) in elems.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(ind) = indent {
                        out.push('\n');
                        for _ in 0..=level {
                            out.push_str(ind);
                        }
                    }
                    let piece = stringify_inner(engine, el, indent, level + 1, visited)?
                        .unwrap_or_else(|| "null".into());
                    out.push_str(&piece);
                }
                if let Some(ind) = indent {
                    out.push('\n');
                    for _ in 0..level {
                        out.push_str(ind);
                    }
                }
                out.push(']');
                out
            }
        }
        _ => stringify_object(engine, obj, indent, level, visited)?,
    };

    visited.remove(&oid);
    Ok(Some(result))
}

fn stringify_object(
    engine: &JsEngine,
    obj: &JsObject,
    indent: Option<&str>,
    level: usize,
    visited: &mut AHashSet<ObjId>,
) -> Result<String, JsError> {
    let keys = obj.own_keys(&engine.heap.shapes, true);
    let mut parts: Vec<(String, String)> = Vec::new();
    for k in keys {
        if let Some((slot, _)) = obj.get_own_entry(k, &engine.heap.shapes) {
            let v = slot.as_data();
            if let Some(s) = stringify_inner(engine, v, indent, level + 1, visited)? {
                parts.push((escape_json_string(engine.interner.resolve(k)), s));
            }
        }
    }
    if parts.is_empty() {
        return Ok("{}".into());
    }
    let mut out = String::from("{");
    for (i, (k, v)) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if let Some(ind) = indent {
            out.push('\n');
            for _ in 0..=level {
                out.push_str(ind);
            }
            out.push_str(&k);
            out.push_str(": ");
            out.push_str(&v);
        } else {
            out.push_str(&k);
            out.push(':');
            out.push_str(&v);
        }
    }
    if let Some(ind) = indent {
        out.push('\n');
        for _ in 0..level {
            out.push_str(ind);
        }
    }
    out.push('}');
    Ok(out)
}

pub fn escape_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
