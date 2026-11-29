//! The error of one value: its location, its message and its type, as pydantic
//! reports it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A step of the location of an error: a key of a mapping or an index of a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Loc {
    /// A key, as python's `str()` writes it.
    Key(String),
    /// An index.
    Index(usize),
}

impl fmt::Display for Loc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(k) => f.write_str(k),
            Self::Index(i) => write!(f, "{i}"),
        }
    }
}

/// The error of one value, a line of pydantic's `ValidationError.errors()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldError {
    /// Where the value is.
    pub loc: Vec<Loc>,
    /// What is wrong with it, pydantic's message.
    pub msg: String,
    /// The type of the error, pydantic's `type` (`missing`, `int_parsing`, ...).
    #[serde(rename = "type")]
    pub kind: String,
}

impl FieldError {
    /// An error at a location.
    pub fn new(loc: &[Loc], kind: &str, msg: impl Into<String>) -> Self {
        Self {
            loc: loc.to_vec(),
            msg: msg.into(),
            kind: kind.to_owned(),
        }
    }
}

impl fmt::Display for FieldError {
    /// `<loc>: <msg>`, the location dotted, the message alone without one: the
    /// line the service answers (`_errors` of `simrun.service.app`) and the
    /// Editor shows under the field.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.loc.is_empty() {
            return f.write_str(&self.msg);
        }
        let loc: Vec<String> = self.loc.iter().map(ToString::to_string).collect();
        write!(f, "{}: {}", loc.join("."), self.msg)
    }
}
