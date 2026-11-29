//! JSON as python reads it: the truth of a value, `d.get(k) or {}` and the
//! texts and integers of `str` and `int`.

use std::sync::LazyLock;

use serde_json::{Map, Value as Json};
use simrun_core::pyfmt::repr_float;

static EMPTY: LazyLock<Map<String, Json>> = LazyLock::new(Map::new);

/// `bool(value)`.
pub(crate) fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(b) => *b,
        Json::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Json::String(s) => !s.is_empty(),
        Json::Array(a) => !a.is_empty(),
        Json::Object(o) => !o.is_empty(),
    }
}

/// `value.get(key)` of an object, None for another value.
pub(crate) fn get<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    value.as_object()?.get(key)
}

/// `value.get(key)` of an object which is not None.
pub(crate) fn get_some<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    get(value, key).filter(|v| !v.is_null())
}

/// `value.get(key) or {}`: the object, empty for a missing or false one.
pub(crate) fn object<'a>(value: &'a Json, key: &str) -> &'a Map<String, Json> {
    match get(value, key) {
        Some(Json::Object(map)) => map,
        _ => &EMPTY,
    }
}

/// `value.get(key) or []`: the list, empty for a missing or false one.
pub(crate) fn list<'a>(value: &'a Json, key: &str) -> &'a [Json] {
    match get(value, key) {
        Some(Json::Array(items)) => items,
        _ => &[],
    }
}

/// `map.get(key)` as a text, None for a missing value or another type.
pub(crate) fn text<'a>(map: &'a Map<String, Json>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Json::as_str)
}

/// `str(value)` of a value of JSON.
pub(crate) fn str_of(value: &Json) -> String {
    match value {
        Json::Null => "None".to_owned(),
        Json::Bool(true) => "True".to_owned(),
        Json::Bool(false) => "False".to_owned(),
        Json::String(s) => s.clone(),
        Json::Number(n) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => repr_float(f),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// `int(text)`: whitespace around, a sign and digits grouped by single
/// underscores; None where python raises `ValueError`.
pub(crate) fn int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let value: i64 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -value } else { value })
}

/// `max(a, b)` of python: `b` only when it is larger.
pub(crate) fn max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ints_as_python_reads_them() {
        assert_eq!(int(" 3 "), Some(3));
        assert_eq!(int("+4"), Some(4));
        assert_eq!(int("-1"), Some(-1));
        assert_eq!(int("1_0"), Some(10));
        for bad in ["", "1__0", "_1", "1_", "1.0", "{{retries}}", "-"] {
            assert_eq!(int(bad), None, "{bad}");
        }
    }

    #[test]
    fn texts_as_python_writes_them() {
        assert_eq!(str_of(&json!(137)), "137");
        assert_eq!(str_of(&json!(3.0)), "3.0");
        assert_eq!(str_of(&json!(true)), "True");
        assert_eq!(str_of(&json!(null)), "None");
        assert!(!truthy(&json!(0.0)) && truthy(&json!("0")));
    }
}
