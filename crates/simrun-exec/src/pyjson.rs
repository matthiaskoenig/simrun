//! JSON as python's `json.dumps` writes it: the separators `", "` and `": "`
//! (or `","` and newlines with an indent), `ensure_ascii`, floats as `repr`.
//! The files the python harness writes (reports, progress lines, summaries)
//! are written byte for byte as it writes them.

use serde_json::Value as Json;
use simrun_core::pyfmt::repr_float;

/// `json.dumps(value)`.
pub fn dumps(value: &Json) -> String {
    let mut out = String::new();
    write(&mut out, value, None, 0);
    out
}

/// `json.dumps(value, indent=indent)`.
pub fn dumps_indent(value: &Json, indent: usize) -> String {
    let mut out = String::new();
    write(&mut out, value, Some(indent), 0);
    out
}

fn newline(out: &mut String, indent: Option<usize>, level: usize) {
    if let Some(width) = indent {
        out.push('\n');
        out.push_str(&" ".repeat(width * level));
    }
}

fn write(out: &mut String, value: &Json, indent: Option<usize>, level: usize) {
    let item = if indent.is_some() { "," } else { ", " };
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(n) => {
            if n.is_f64() {
                let f = n.as_f64().unwrap_or(f64::NAN);
                out.push_str(&number(f));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Json::String(s) => string(out, s),
        Json::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                newline(out, indent, level + 1);
                write(out, v, indent, level + 1);
            }
            newline(out, indent, level);
            out.push(']');
        }
        Json::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                newline(out, indent, level + 1);
                string(out, k);
                out.push_str(": ");
                write(out, v, indent, level + 1);
            }
            newline(out, indent, level);
            out.push('}');
        }
    }
}

/// A float as `json.dumps` writes it: `repr`, `Infinity`, `-Infinity`, `NaN`.
pub fn number(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_owned()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else {
        repr_float(f)
    }
}

/// A string as `json.dumps` writes it with `ensure_ascii`.
pub fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn as_python_writes_it() {
        assert_eq!(
            dumps(&json!({"sum": 650, "n": 12})),
            r#"{"sum": 650, "n": 12}"#
        );
        assert_eq!(
            dumps(&json!({"a": [1, 2.5, 1e-5, 1e16], "b": "é\n", "c": null})),
            r#"{"a": [1, 2.5, 1e-05, 1e+16], "b": "\u00e9\n", "c": null}"#
        );
        assert_eq!(dumps(&json!({"x": 1.0})), r#"{"x": 1.0}"#);
        assert_eq!(
            dumps_indent(&json!({"w": "a", "u": [0, 1], "e": [], "o": {}}), 2),
            "{\n  \"w\": \"a\",\n  \"u\": [\n    0,\n    1\n  ],\n  \"e\": [],\n  \"o\": {}\n}"
        );
        assert_eq!(
            dumps(&json!("\u{1F600}\u{7f}\u{1f}")),
            "\"\\ud83d\\ude00\\u007f\\u001f\""
        );
    }
}
