//! Hidden Classes (Shapes) transition tree for compact, cache-friendly JS objects.
//!
//! Objects sharing the same property insertion order share a single `ShapeId`, storing only a
//! dense `Vec<SlotValue>` (4x-8x less RAM than a per-object `HashMap` and O(1) inline-cached
//! property access!). Objects with deletions or >64 properties fall back seamlessly to
//! dictionary mode.

use ahash::AHashMap;

use crate::value::KeyId;

/// 32-bit identifier for a Hidden Class (Shape) in `ShapeTable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShapeId(pub u32);

impl ShapeId {
    /// Root empty shape (0 properties).
    pub const ROOT: Self = Self(0);
    /// Sentinel indicating the object is in dynamic dictionary mode (uncacheable by shape IC).
    pub const DICTIONARY: Self = Self(u32::MAX);
}

/// Property descriptor flags packed into 1 byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PropFlags(u8);

impl PropFlags {
    pub const WRITABLE: u8 = 1 << 0;
    pub const ENUMERABLE: u8 = 1 << 1;
    pub const CONFIGURABLE: u8 = 1 << 2;
    pub const ACCESSOR: u8 = 1 << 3;

    pub const DATA_DEFAULT: Self = Self(Self::WRITABLE | Self::ENUMERABLE | Self::CONFIGURABLE);
    pub const DATA_NON_ENUM: Self = Self(Self::WRITABLE | Self::CONFIGURABLE);
    pub const DATA_READONLY: Self = Self(0);
    pub const BUILTIN_METHOD: Self = Self(Self::WRITABLE | Self::CONFIGURABLE);
    pub const READONLY_HIDDEN: Self = Self(0);
    pub const ACCESSOR_DEFAULT: Self = Self(Self::ENUMERABLE | Self::CONFIGURABLE | Self::ACCESSOR);

    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[inline]
    pub const fn new(writable: bool, enumerable: bool, configurable: bool, accessor: bool) -> Self {
        let mut bits = 0u8;
        if writable {
            bits |= Self::WRITABLE;
        }
        if enumerable {
            bits |= Self::ENUMERABLE;
        }
        if configurable {
            bits |= Self::CONFIGURABLE;
        }
        if accessor {
            bits |= Self::ACCESSOR;
        }
        Self(bits)
    }

    #[inline]
    pub const fn writable(self) -> bool {
        (self.0 & Self::WRITABLE) != 0
    }

    #[inline]
    pub const fn enumerable(self) -> bool {
        (self.0 & Self::ENUMERABLE) != 0
    }

    #[inline]
    pub const fn configurable(self) -> bool {
        (self.0 & Self::CONFIGURABLE) != 0
    }

    #[inline]
    pub const fn is_accessor(self) -> bool {
        (self.0 & Self::ACCESSOR) != 0
    }
}

/// Descriptor for a single property inside a Shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeProperty {
    pub key: KeyId,
    pub offset: u16,
    pub flags: PropFlags,
}

/// Maximum number of properties before automatically switching an object to dictionary mode.
pub const MAX_SHAPE_PROPERTIES: usize = 64;

/// A single immutable Hidden Class node in the transition tree.
#[derive(Debug, Clone)]
pub struct Shape {
    pub properties: Vec<ShapeProperty>,
    /// Fast key -> property index map (only allocated once property count >= 8).
    index: Option<AHashMap<KeyId, u16>>,
    /// Transition edges: `(added_key, flags) -> child_shape_id`.
    transitions: Vec<(KeyId, PropFlags, ShapeId)>,
}

impl Shape {
    fn root() -> Self {
        Self {
            properties: Vec::new(),
            index: None,
            transitions: Vec::new(),
        }
    }

    #[inline]
    pub fn lookup(&self, key: KeyId) -> Option<ShapeProperty> {
        if let Some(ref map) = self.index {
            let idx = *map.get(&key)? as usize;
            return self.properties.get(idx).copied();
        }
        // Linear scan over <= 7 compact 8-byte entries stays entirely inside L1 cache!
        for prop in &self.properties {
            if prop.key == key {
                return Some(*prop);
            }
        }
        None
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.properties.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }
}

/// Arena storing all Hidden Classes for a JS Engine instance.
#[derive(Debug, Clone)]
pub struct ShapeTable {
    shapes: Vec<Shape>,
}

impl ShapeTable {
    pub fn new() -> Self {
        Self {
            shapes: vec![Shape::root()],
        }
    }

    #[inline]
    pub fn get(&self, id: ShapeId) -> Option<&Shape> {
        self.shapes.get(id.0 as usize)
    }

    #[inline]
    pub fn lookup(&self, id: ShapeId, key: KeyId) -> Option<ShapeProperty> {
        self.shapes.get(id.0 as usize)?.lookup(key)
    }

    /// Transition `from` by appending a new property `(key, flags)`.
    /// Returns `None` if `from` has reached `MAX_SHAPE_PROPERTIES` (caller switches to dictionary mode).
    pub fn transition(&mut self, from: ShapeId, key: KeyId, flags: PropFlags) -> Option<(ShapeId, u16)> {
        let from_idx = from.0 as usize;
        if from_idx >= self.shapes.len() {
            return None;
        }
        if self.shapes[from_idx].properties.len() >= MAX_SHAPE_PROPERTIES {
            return None;
        }
        // Check existing transition edge first.
        for &(k, fl, child) in &self.shapes[from_idx].transitions {
            if k == key && fl == flags {
                let offset = (self.shapes[child.0 as usize].properties.len() - 1) as u16;
                return Some((child, offset));
            }
        }
        let mut properties = self.shapes[from_idx].properties.clone();
        let offset = properties.len() as u16;
        properties.push(ShapeProperty { key, offset, flags });
        let index = if properties.len() >= 8 {
            let mut m = AHashMap::with_capacity(properties.len());
            for (i, p) in properties.iter().enumerate() {
                m.insert(p.key, i as u16);
            }
            Some(m)
        } else {
            None
        };
        let new_id = ShapeId(self.shapes.len() as u32);
        self.shapes.push(Shape {
            properties,
            index,
            transitions: Vec::new(),
        });
        self.shapes[from_idx].transitions.push((key, flags, new_id));
        Some((new_id, offset))
    }

    pub fn shape_count(&self) -> usize {
        self.shapes.len()
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        self.shapes
            .iter()
            .map(|s| {
                std::mem::size_of::<Shape>()
                    + s.properties.capacity() * std::mem::size_of::<ShapeProperty>()
                    + s.transitions.capacity() * std::mem::size_of::<(KeyId, PropFlags, ShapeId)>()
                    + s.index.as_ref().map_or(0, |m| m.capacity() * 12)
            })
            .sum()
    }
}

impl Default for ShapeTable {
    fn default() -> Self {
        Self::new()
    }
}
