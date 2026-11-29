//! YAML read as python's `yaml.safe_load` reads it.
//!
//! The workflows are YAML 1.1 as `PyYAML` reads them, not YAML 1.2: `yes`, `on`
//! and `off` are booleans, `017` is octal, `1:30` is sexagesimal, `1e3` is a
//! string (a float needs a point), `2026-01-02` is a timestamp, `<<` merges a
//! mapping. The syntax is parsed by `saphyr-parser`, the plain scalars are
//! resolved with the implicit resolvers of `PyYAML` and constructed with the
//! constructors of its `SafeLoader`.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use saphyr_parser::{Event, Parser, ScalarStyle, Tag};

use crate::value::{Map, Value};

mod emit;

pub use emit::dump;

/// A document which is no YAML `safe_load` reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct YamlError(pub String);

const CORE: &str = "tag:yaml.org,2002:";

static BOOL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$")
        .expect("the pattern of a bool")
});
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?",
        r"|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?",
        r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*",
        r"|[-+]?\.(?:inf|Inf|INF)",
        r"|\.(?:nan|NaN|NAN))$"
    ))
    .expect("the pattern of a float")
});
static INT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[-+]?0b[0-1_]+",
        r"|[-+]?0[0-7_]+",
        r"|[-+]?(?:0|[1-9][0-9_]*)",
        r"|[-+]?0x[0-9a-fA-F_]+",
        r"|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$"
    ))
    .expect("the pattern of an int")
});
static NULL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:~|null|Null|NULL|)$").expect("the pattern of null"));
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]",
        r"|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?",
        r"(?:[Tt]|[ \t]+)[0-9][0-9]?",
        r":[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?",
        r"(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$"
    ))
    .expect("the pattern of a timestamp")
});

/// A node of the document before its construction.
#[derive(Debug, Clone)]
enum Node {
    Scalar {
        text: String,
        plain: bool,
        tag: Option<String>,
    },
    Seq {
        items: Vec<Node>,
        tag: Option<String>,
    },
    Map {
        pairs: Vec<(Node, Node)>,
        tag: Option<String>,
    },
}

fn tag_text(tag: Option<&Tag>) -> Option<String> {
    tag.map(|t| format!("{}{}", t.handle, t.suffix))
}

/// Read one document as `yaml.safe_load`, `None` for an empty stream.
///
/// # Errors
///
/// The text is no YAML, has more than one document or a value `safe_load`
/// cannot construct.
pub fn safe_load(text: &str) -> Result<Value, YamlError> {
    let mut documents = compose(text)?;
    match documents.len() {
        0 => Ok(Value::Null),
        1 => construct(documents.remove(0)),
        _ => Err(YamlError(
            "expected a single document in the stream".to_owned(),
        )),
    }
}

/// The nodes of the documents of a stream, aliases replaced by their anchors.
fn compose(text: &str) -> Result<Vec<Node>, YamlError> {
    enum Open {
        Seq(Vec<Node>, Option<String>, usize),
        Map(Vec<Node>, Option<String>, usize),
    }
    let mut anchors: HashMap<usize, Node> = HashMap::new();
    let mut stack: Vec<Open> = Vec::new();
    let mut documents = Vec::new();
    let mut parser = Parser::new_from_str(text);
    let error = |e: saphyr_parser::ScanError| {
        YamlError(format!(
            "{} at line {} column {}",
            e.info(),
            e.marker().line(),
            e.marker().col() + 1
        ))
    };
    while let Some(event) = parser.next_event() {
        let (event, _) = event.map_err(error)?;
        let (node, anchor) = match event {
            Event::Scalar(text, style, anchor, tag) => (
                Node::Scalar {
                    text: text.into_owned(),
                    plain: style == ScalarStyle::Plain,
                    tag: tag_text(tag.as_deref()),
                },
                anchor,
            ),
            Event::Alias(id) => (
                anchors
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| YamlError("found undefined alias".to_owned()))?,
                0,
            ),
            Event::SequenceStart(anchor, tag) => {
                stack.push(Open::Seq(Vec::new(), tag_text(tag.as_deref()), anchor));
                continue;
            }
            Event::MappingStart(anchor, tag) => {
                stack.push(Open::Map(Vec::new(), tag_text(tag.as_deref()), anchor));
                continue;
            }
            Event::SequenceEnd => match stack.pop() {
                Some(Open::Seq(items, tag, anchor)) => (Node::Seq { items, tag }, anchor),
                _ => return Err(YamlError("unbalanced sequence".to_owned())),
            },
            Event::MappingEnd => match stack.pop() {
                Some(Open::Map(items, tag, anchor)) => {
                    let mut pairs = Vec::with_capacity(items.len() / 2);
                    let mut items = items.into_iter();
                    while let (Some(k), Some(v)) = (items.next(), items.next()) {
                        pairs.push((k, v));
                    }
                    (Node::Map { pairs, tag }, anchor)
                }
                _ => return Err(YamlError("unbalanced mapping".to_owned())),
            },
            _ => continue,
        };
        if anchor != 0 {
            anchors.insert(anchor, node.clone());
        }
        match stack.last_mut() {
            Some(Open::Seq(items, ..) | Open::Map(items, ..)) => items.push(node),
            None => documents.push(node),
        }
    }
    Ok(documents)
}

/// The tag of a scalar: its explicit tag, the one its plain text resolves to,
/// `str` for a quoted one.
fn resolve(text: &str, plain: bool, tag: Option<&str>) -> String {
    // PyYAML resolves a scalar with the non-specific tag `!` as a plain one, also
    // a quoted one
    let plain = plain || tag == Some("!");
    if let Some(tag) = tag.filter(|t| *t != "!") {
        return tag.to_owned();
    }
    if !plain {
        return format!("{CORE}str");
    }
    let resolved = if BOOL.is_match(text) {
        "bool"
    } else if FLOAT.is_match(text) {
        "float"
    } else if INT.is_match(text) {
        "int"
    } else if text == "<<" {
        "merge"
    } else if NULL.is_match(text) {
        "null"
    } else if TIMESTAMP.is_match(text) {
        "timestamp"
    } else if text == "=" {
        "value"
    } else {
        "str"
    };
    format!("{CORE}{resolved}")
}

fn no_constructor(tag: &str) -> YamlError {
    YamlError(format!(
        "could not determine a constructor for the tag {}",
        crate::pyfmt::repr_str(tag)
    ))
}

fn construct(node: Node) -> Result<Value, YamlError> {
    match node {
        Node::Scalar { text, plain, tag } => {
            let tag = resolve(&text, plain, tag.as_deref());
            match tag.strip_prefix(CORE) {
                Some("str") => Ok(Value::Str(text)),
                Some("null") => Ok(Value::Null),
                Some("bool") => construct_bool(&text),
                Some("int") => construct_int(&text),
                Some("float") => construct_float(&text),
                Some("timestamp") => Ok(Value::Timestamp(text)),
                _ => Err(no_constructor(&tag)),
            }
        }
        Node::Seq { items, tag } => {
            check_collection_tag(tag.as_deref(), "seq")?;
            Ok(Value::List(
                items.into_iter().map(construct).collect::<Result<_, _>>()?,
            ))
        }
        Node::Map { pairs, tag } => {
            check_collection_tag(tag.as_deref(), "map")?;
            let mut map = Map::new();
            for (key, value) in flatten(pairs)? {
                let key = construct(key)?;
                if matches!(key, Value::List(_) | Value::Map(_)) {
                    return Err(YamlError(
                        "while constructing a mapping found unhashable key".to_owned(),
                    ));
                }
                map.insert(key, construct(value)?);
            }
            Ok(Value::Map(map))
        }
    }
}

fn check_collection_tag(tag: Option<&str>, kind: &str) -> Result<(), YamlError> {
    match tag {
        None | Some("!") => Ok(()),
        Some(t) if t.strip_prefix(CORE) == Some(kind) => Ok(()),
        Some(t) => Err(no_constructor(t)),
    }
}

fn is_merge(node: &Node) -> bool {
    matches!(node, Node::Scalar { text, plain, tag } if resolve(text, *plain, tag.as_deref()) == format!("{CORE}merge"))
}

/// The pairs of a mapping with its merge keys flattened as `PyYAML`'s
/// `flatten_mapping` does: the merged pairs first, of a sequence of mappings the
/// last mapping first, then the pairs of the mapping itself.
fn flatten(pairs: Vec<(Node, Node)>) -> Result<Vec<(Node, Node)>, YamlError> {
    let mut merged = Vec::new();
    let mut own = Vec::new();
    for (key, value) in pairs {
        if !is_merge(&key) {
            own.push((key, value));
            continue;
        }
        match value {
            Node::Map { pairs, .. } => merged.extend(flatten(pairs)?),
            Node::Seq { items, .. } => {
                let mut parts = Vec::new();
                for item in items {
                    match item {
                        Node::Map { pairs, .. } => parts.push(flatten(pairs)?),
                        _ => {
                            return Err(YamlError(
                                "while constructing a mapping expected a mapping for merging"
                                    .to_owned(),
                            ));
                        }
                    }
                }
                for part in parts.into_iter().rev() {
                    merged.extend(part);
                }
            }
            Node::Scalar { .. } => {
                return Err(YamlError(
                    "while constructing a mapping expected a mapping or list of mappings for merging"
                        .to_owned(),
                ));
            }
        }
    }
    merged.extend(own);
    Ok(merged)
}

fn construct_bool(text: &str) -> Result<Value, YamlError> {
    match text.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(Value::Bool(true)),
        "no" | "false" | "off" => Ok(Value::Bool(false)),
        _ => Err(YamlError(format!(
            "invalid bool {}",
            crate::pyfmt::repr_str(text)
        ))),
    }
}

fn split_sign(text: &str) -> (i8, &str) {
    match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    }
}

fn construct_int(text: &str) -> Result<Value, YamlError> {
    let cleaned = text.replace('_', "");
    let (sign, digits) = split_sign(&cleaned);
    let invalid = || YamlError(format!("invalid int {}", crate::pyfmt::repr_str(text)));
    let magnitude: i128 = if digits == "0" {
        0
    } else if let Some(bits) = digits.strip_prefix("0b") {
        i128::from_str_radix(bits, 2).map_err(|_| invalid())?
    } else if let Some(hex) = digits.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).map_err(|_| invalid())?
    } else if digits.starts_with('0') {
        i128::from_str_radix(digits, 8).map_err(|_| invalid())?
    } else if digits.contains(':') {
        let mut value: i128 = 0;
        for part in digits.split(':') {
            value = value * 60 + part.parse::<i128>().map_err(|_| invalid())?;
        }
        value
    } else {
        digits.parse().map_err(|_| invalid())?
    };
    Ok(Value::Int(i128::from(sign) * magnitude))
}

fn construct_float(text: &str) -> Result<Value, YamlError> {
    let cleaned = text.replace('_', "").to_ascii_lowercase();
    let (sign, digits) = split_sign(&cleaned);
    let sign = f64::from(sign);
    let invalid = || YamlError(format!("invalid float {}", crate::pyfmt::repr_str(text)));
    let value = if digits == ".inf" {
        f64::INFINITY
    } else if digits == ".nan" {
        return Ok(Value::Float(f64::NAN));
    } else if digits.contains(':') {
        let mut value = 0.0;
        for part in digits.split(':') {
            value = value * 60.0 + part.parse::<f64>().map_err(|_| invalid())?;
        }
        value
    } else {
        digits.parse::<f64>().map_err(|_| invalid())?
    };
    Ok(Value::Float(sign * value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Value {
        safe_load(&format!("a: {text}"))
            .unwrap()
            .as_map()
            .unwrap()
            .get("a")
            .unwrap()
            .clone()
    }

    #[test]
    fn scalars_resolve_as_yaml_one_one() {
        assert_eq!(one("1e3"), Value::from("1e3"));
        assert_eq!(one(".5"), Value::Float(0.5));
        assert_eq!(one("+.5"), Value::from("+.5"));
        assert_eq!(one("017"), Value::Int(15));
        assert_eq!(one("09"), Value::from("09"));
        assert_eq!(one("1_000"), Value::Int(1000));
        assert_eq!(one("1:30"), Value::Int(90));
        assert_eq!(one("0x_1F"), Value::Int(31));
        assert_eq!(one("yes"), Value::Bool(true));
        assert_eq!(one("Off"), Value::Bool(false));
        assert_eq!(one("~"), Value::Null);
        assert_eq!(one("'5'"), Value::from("5"));
        assert_eq!(one("!!str 5"), Value::from("5"));
        assert_eq!(one("2026-01-02"), Value::Timestamp("2026-01-02".into()));
        assert!(matches!(one("-.inf"), Value::Float(f) if f == f64::NEG_INFINITY));
    }

    #[test]
    fn merge_keys_put_the_merged_pairs_first() {
        let value = safe_load("b: &b {x: 1, y: 2}\nc:\n  y: 3\n  <<: *b\n").unwrap();
        let c = value.as_map().unwrap().get("c").unwrap().as_map().unwrap();
        let keys: Vec<_> = c.iter().map(|(k, _)| k.py_str()).collect();
        assert_eq!(keys, ["x", "y"]);
        assert_eq!(c.get("y"), Some(&Value::Int(3)));
    }

    #[test]
    fn refusals() {
        assert!(safe_load("a: =").is_err());
        assert!(safe_load("a: !foo x").is_err());
        assert!(safe_load("a\n---\nb").is_err());
        assert!(safe_load("? [1]\n: x").is_err());
        assert_eq!(safe_load("").unwrap(), Value::Null);
    }
}
