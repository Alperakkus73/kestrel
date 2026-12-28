//! Compact string interner (`KeyId(u32)`) for O(1) property lookup and zero duplicate identifiers.

use ahash::AHashMap;

use crate::value::KeyId;

/// Pre-interned well-known ECMAScript & Web property keys for zero-cost compile-time lookup.
#[derive(Debug, Clone, Copy)]
pub struct WellKnownKeys {
    pub empty: KeyId,
    pub length: KeyId,
    pub prototype: KeyId,
    pub proto: KeyId,
    pub constructor: KeyId,
    pub to_string: KeyId,
    pub value_of: KeyId,
    pub name: KeyId,
    pub message: KeyId,
    pub stack: KeyId,
    pub then: KeyId,
    pub catch: KeyId,
    pub finally: KeyId,
    pub next: KeyId,
    pub done: KeyId,
    pub value: KeyId,
    pub get: KeyId,
    pub set: KeyId,
    pub has: KeyId,
    pub delete_property: KeyId,
    pub enumerable: KeyId,
    pub configurable: KeyId,
    pub writable: KeyId,
    pub call: KeyId,
    pub apply: KeyId,
    pub bind: KeyId,
    pub arguments: KeyId,
    pub this: KeyId,
    pub size: KeyId,
    pub source: KeyId,
    pub flags: KeyId,
    pub last_index: KeyId,
    pub global_this: KeyId,
    pub undefined: KeyId,
    pub nan: KeyId,
    pub infinity: KeyId,
    pub default: KeyId,
    pub symbol_iterator: KeyId,
    pub symbol_to_string_tag: KeyId,
    pub byte_length: KeyId,
    pub byte_offset: KeyId,
    pub buffer: KeyId,
    pub bytes_per_element: KeyId,
}

/// Arena-backed string interner mapping `&str` <-> `KeyId(u32)`.
#[derive(Debug, Clone)]
pub struct StringInterner {
    strings: Vec<Box<str>>,
    index: AHashMap<Box<str>, KeyId>,
    pub well_known: WellKnownKeys,
}

impl StringInterner {
    pub fn new() -> Self {
        let mut strings = Vec::with_capacity(64);
        let mut index = AHashMap::with_capacity(64);
        let mut intern_init = |s: &str| -> KeyId {
            if let Some(&id) = index.get(s) {
                return id;
            }
            let id = KeyId(strings.len() as u32);
            let boxed: Box<str> = s.into();
            strings.push(boxed.clone());
            index.insert(boxed, id);
            id
        };

        let well_known = WellKnownKeys {
            empty: intern_init(""),
            length: intern_init("length"),
            prototype: intern_init("prototype"),
            proto: intern_init("__proto__"),
            constructor: intern_init("constructor"),
            to_string: intern_init("toString"),
            value_of: intern_init("valueOf"),
            name: intern_init("name"),
            message: intern_init("message"),
            stack: intern_init("stack"),
            then: intern_init("then"),
            catch: intern_init("catch"),
            finally: intern_init("finally"),
            next: intern_init("next"),
            done: intern_init("done"),
            value: intern_init("value"),
            get: intern_init("get"),
            set: intern_init("set"),
            has: intern_init("has"),
            delete_property: intern_init("deleteProperty"),
            enumerable: intern_init("enumerable"),
            configurable: intern_init("configurable"),
            writable: intern_init("writable"),
            call: intern_init("call"),
            apply: intern_init("apply"),
            bind: intern_init("bind"),
            arguments: intern_init("arguments"),
            this: intern_init("this"),
            size: intern_init("size"),
            source: intern_init("source"),
            flags: intern_init("flags"),
            last_index: intern_init("lastIndex"),
            global_this: intern_init("globalThis"),
            undefined: intern_init("undefined"),
            nan: intern_init("NaN"),
            infinity: intern_init("Infinity"),
            default: intern_init("default"),
            symbol_iterator: intern_init("@@iterator"),
            symbol_to_string_tag: intern_init("@@toStringTag"),
            byte_length: intern_init("byteLength"),
            byte_offset: intern_init("byteOffset"),
            buffer: intern_init("buffer"),
            bytes_per_element: intern_init("BYTES_PER_ELEMENT"),
        };

        Self {
            strings,
            index,
            well_known,
        }
    }

    #[inline]
    pub fn intern(&mut self, s: &str) -> KeyId {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = KeyId(self.strings.len() as u32);
        let boxed: Box<str> = s.into();
        self.strings.push(boxed.clone());
        self.index.insert(boxed, id);
        id
    }

    #[inline]
    pub fn lookup(&self, s: &str) -> Option<KeyId> {
        self.index.get(s).copied()
    }

    #[inline]
    pub fn resolve(&self, id: KeyId) -> &str {
        self.strings
            .get(id.0 as usize)
            .map(|s| s.as_ref())
            .unwrap_or("")
    }

    pub fn len(&self) -> usize {
        self.strings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        let str_bytes: usize = self.strings.iter().map(|s| s.len() + 16).sum();
        str_bytes
            + self.strings.capacity() * std::mem::size_of::<Box<str>>()
            + self.index.capacity() * (std::mem::size_of::<Box<str>>() + 8)
    }
}

impl Default for StringInterner {
    fn default() -> Self {
        Self::new()
    }
}
