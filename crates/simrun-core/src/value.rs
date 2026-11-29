//! The data of a workflow as python holds it after `yaml.safe_load` or `json.loads`.
//!
//! A workflow is read from YAML or JSON into a [`Value`], validated against a
//! schema and only then turned into typed structs. The value keeps what the
//! validation of the python implementation distinguishes: integers and floats,
//! the timestamps of YAML and mapping keys which are no strings.

use std::fmt;

use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

use crate::pyfmt;

/// A value of python's data model, as far as YAML and JSON produce it.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `None`.
    Null,
    /// `bool`.
    Bool(bool),
    /// `int`, as far as 128 bits hold it.
    Int(i128),
    /// `float`.
    Float(f64),
    /// `str`.
    Str(String),
    /// A `datetime` or `date` of a YAML timestamp, its text as written.
    Timestamp(String),
    /// `list`.
    List(Vec<Value>),
    /// `dict`.
    Map(Map),
}

/// A python `dict`: insertion ordered, keys compared as python compares them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Map(Vec<(Value, Value)>);

impl Map {
    /// An empty mapping.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// The value of a key which is a string.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(k, _)| matches!(k, Value::Str(s) if s == key))
            .map(|(_, v)| v)
    }

    /// Set a key as a python `dict` does: an equal key keeps its place and its
    /// first spelling and takes the new value.
    pub fn insert(&mut self, key: Value, value: Value) {
        if let Some(entry) = self.0.iter_mut().find(|(k, _)| key_eq(k, &key)) {
            entry.1 = value;
        } else {
            self.0.push((key, value));
        }
    }

    /// Set a key which is a string.
    pub fn insert_str(&mut self, key: &str, value: Value) {
        self.insert(Value::Str(key.to_owned()), value);
    }

    /// Whether a key which is a string is present.
    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// The entries in order.
    pub fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.0.iter().map(|(k, v)| (k, v))
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the mapping is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<(Value, Value)> for Map {
    fn from_iter<I: IntoIterator<Item = (Value, Value)>>(iter: I) -> Self {
        let mut map = Self::new();
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

/// Whether two keys are the same key of a python `dict`: `1`, `1.0` and `True`
/// are one key.
fn key_eq(a: &Value, b: &Value) -> bool {
    match (a.as_number(), b.as_number()) {
        (Some(x), Some(y)) => x == y,
        (None, None) => a == b,
        _ => false,
    }
}

impl Value {
    /// The value of a number (`bool`, `int`, `float`) as a float, for the
    /// comparison of keys.
    fn as_number(&self) -> Option<f64> {
        match self {
            Self::Bool(b) => Some(f64::from(u8::from(*b))),
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// The string, if the value is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The mapping, if the value is one.
    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    /// The name of the python type, as `type(value).__name__`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "NoneType",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "str",
            Self::Timestamp(_) => "datetime",
            Self::List(_) => "list",
            Self::Map(_) => "dict",
        }
    }

    /// The value as python's `str()` writes it, for the location of an error.
    pub fn py_str(&self) -> String {
        match self {
            Self::Str(s) | Self::Timestamp(s) => s.clone(),
            other => pyfmt::repr(other),
        }
    }

    /// The value as JSON, as python's `json.dumps` writes it: keys which are no
    /// strings become strings, a float which is not finite becomes `null`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::Int(i) => i64::try_from(*i).map_or_else(
                |_| {
                    u64::try_from(*i).map_or_else(
                        |_| serde_json::Value::from(*i as f64),
                        serde_json::Value::from,
                    )
                },
                serde_json::Value::from,
            ),
            Self::Float(f) => serde_json::Number::from_f64(*f)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            Self::Str(s) | Self::Timestamp(s) => serde_json::Value::String(s.clone()),
            Self::List(items) => items.iter().map(Self::to_json).collect(),
            Self::Map(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| (json_key(k), v.to_json()))
                    .collect(),
            ),
        }
    }

    /// The value of a JSON document; a number with a fraction or an exponent is a
    /// float, any other an integer.
    pub fn from_json(json: &serde_json::Value) -> Self {
        match json {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i128::from(i))
                } else if let Some(u) = n.as_u64() {
                    Self::Int(i128::from(u))
                } else {
                    Self::Float(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            serde_json::Value::String(s) => Self::Str(s.clone()),
            serde_json::Value::Array(items) => {
                Self::List(items.iter().map(Self::from_json).collect())
            }
            serde_json::Value::Object(map) => Self::Map(
                map.iter()
                    .map(|(k, v)| (Self::Str(k.clone()), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// The value in the typed encoding of the parity tests, which keeps what JSON
    /// loses: `{"int": "<digits>"}`, `{"float": "<repr>"}`, `{"timestamp": null}`
    /// and `{"map": [[key, value], ...]}`.
    pub fn typed(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(b) => json!(b),
            Self::Int(i) => json!({ "int": i.to_string() }),
            Self::Float(f) => json!({ "float": pyfmt::repr_float(*f) }),
            Self::Str(s) => json!(s),
            Self::Timestamp(_) => json!({ "timestamp": null }),
            Self::List(items) => items.iter().map(Self::typed).collect(),
            Self::Map(map) => json!({
                "map": map
                    .iter()
                    .map(|(k, v)| json!([k.typed(), v.typed()]))
                    .collect::<Vec<_>>()
            }),
        }
    }
}

/// A key of a mapping as `json.dumps` writes it.
fn json_key(key: &Value) -> String {
    match key {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Float(f) if f.is_infinite() => {
            if *f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
        }
        Value::Float(f) if f.is_nan() => "NaN".to_owned(),
        other => other.py_str(),
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}

impl Serialize for Value {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Int(i) => match i64::try_from(*i) {
                Ok(i) => serializer.serialize_i64(i),
                Err(_) => serializer.serialize_f64(*i as f64),
            },
            Self::Float(f) if f.is_finite() => serializer.serialize_f64(*f),
            Self::Null | Self::Float(_) => serializer.serialize_unit(),
            Self::Str(s) | Self::Timestamp(s) => serializer.serialize_str(s),
            Self::List(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Map(map) => {
                let mut out = serializer.serialize_map(Some(map.len()))?;
                for (k, v) in map.iter() {
                    out.serialize_entry(&json_key(k), v)?;
                }
                out.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        Value::deserialize(d)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Int(i128::from(v)))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Int(i128::from(v)))
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Value, E> {
        Ok(Value::Int(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Ok(Value::Float(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::Str(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::Str(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::List(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        while let Some((k, v)) = access.next_entry::<String, Value>()? {
            map.insert(Value::Str(k), v);
        }
        Ok(Value::Map(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_keys_are_one_key() {
        let mut map = Map::new();
        map.insert(Value::Int(1), "a".into());
        map.insert(Value::Bool(true), "b".into());
        map.insert(Value::Float(1.0), "c".into());
        assert_eq!(map.len(), 1);
        assert_eq!(map.iter().next(), Some((&Value::Int(1), &Value::from("c"))));
    }

    #[test]
    fn json_keeps_integers_and_floats_apart() {
        let value = Value::from_json(&serde_json::json!({"a": 1, "b": 1.0}));
        let map = value.as_map().unwrap();
        assert_eq!(map.get("a"), Some(&Value::Int(1)));
        assert_eq!(map.get("b"), Some(&Value::Float(1.0)));
        assert_eq!(serde_json::to_string(&value).unwrap(), r#"{"a":1,"b":1.0}"#);
    }
}
