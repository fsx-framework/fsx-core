// SPDX-License-Identifier: GPL-3.0-only
//! Strict JSON for the FSX wire.
//!
//! One object per frame. Duplicate keys, depth beyond the limit, oversized
//! collections and every number other than an integer in 0..=2^31-1 are
//! rejected while parsing, before the offending value is materialized.

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use std::fmt;

/// Largest integer accepted anywhere on the wire.
pub const MAX_INT: u64 = fsx_types::MAX_WIRE_INT as u64;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The top-level object is depth 1. Each nested object or array adds one.
    pub max_depth: usize,
    /// Entries per object or items per array.
    pub max_entries: usize,
}

pub const WIRE: Limits = Limits {
    max_depth: 8,
    max_entries: 128,
};

/// How deep a frame of the core may nest: a stored value is two levels
/// deeper in an answer than in the request that wrote it.
pub const ANSWER_DEPTH: usize = WIRE.max_depth + 2;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(u32),
    Str(String),
    Arr(Vec<Value>),
    Obj(Object),
}

/// Object with unique keys in arrival order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Object(Vec<(String, Value)>);

impl Object {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonError {
    Syntax,
    DuplicateKey,
    Depth,
    Entries,
    Number,
    NotObject,
}

impl JsonError {
    fn tag(self) -> &'static str {
        match self {
            JsonError::Syntax => "fsx:syntax",
            JsonError::DuplicateKey => "fsx:duplicate_key",
            JsonError::Depth => "fsx:depth",
            JsonError::Entries => "fsx:entries",
            JsonError::Number => "fsx:number",
            JsonError::NotObject => "fsx:not_object",
        }
    }

    fn from_serde(err: &serde_json::Error) -> Self {
        let text = err.to_string();
        [
            JsonError::DuplicateKey,
            JsonError::Depth,
            JsonError::Entries,
            JsonError::Number,
        ]
        .into_iter()
        .find(|kind| text.starts_with(kind.tag()))
        .unwrap_or(JsonError::Syntax)
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.tag()[4..])
    }
}

/// Parse exactly one JSON object from UTF-8 bytes.
pub fn parse_object(bytes: &[u8], limits: Limits) -> Result<Object, JsonError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let value = Seed { depth: 0, limits }
        .deserialize(&mut de)
        .map_err(|e| JsonError::from_serde(&e))?;
    de.end().map_err(|_| JsonError::Syntax)?;
    match value {
        Value::Obj(object) => Ok(object),
        _ => Err(JsonError::NotObject),
    }
}

struct Seed {
    depth: usize,
    limits: Limits,
}

fn fail<E: de::Error>(kind: JsonError) -> E {
    E::custom(kind.tag())
}

impl<'de> DeserializeSeed<'de> for Seed {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl Seed {
    /// Admit a container at this position. The top-level object has counter
    /// depth 0 and wire depth 1, so a container's wire depth is `depth + 1`.
    fn enter<E: de::Error>(&self) -> Result<(), E> {
        if self.depth + 1 > self.limits.max_depth {
            return Err(fail(JsonError::Depth));
        }
        Ok(())
    }

    fn child(&self) -> Seed {
        Seed {
            depth: self.depth + 1,
            limits: self.limits,
        }
    }
}

impl<'de> Visitor<'de> for Seed {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a strict FSX JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        if v > MAX_INT {
            return Err(fail(JsonError::Number));
        }
        Ok(Value::Int(v as u32))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Value, E> {
        // serde_json reports non-negative integers through visit_u64.
        Err(fail(JsonError::Number))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Value, E> {
        // Fractions, exponents, -0 and integers beyond u64 all arrive here.
        Err(fail(JsonError::Number))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::Str(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::Str(v))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        self.enter()?;
        let mut items = Vec::new();
        loop {
            match seq.next_element_seed(self.child())? {
                Some(item) => {
                    if items.len() == self.limits.max_entries {
                        return Err(fail(JsonError::Entries));
                    }
                    items.push(item);
                }
                None => return Ok(Value::Arr(items)),
            }
        }
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        self.enter()?;
        let mut entries: Vec<(String, Value)> = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if entries.len() == self.limits.max_entries {
                return Err(fail(JsonError::Entries));
            }
            if entries.iter().any(|(k, _)| *k == key) {
                return Err(fail(JsonError::DuplicateKey));
            }
            let value = map.next_value_seed(self.child())?;
            entries.push((key, value));
        }
        Ok(Value::Obj(Object(entries)))
    }
}
