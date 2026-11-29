//! The validation of a value against a JSON Schema as pydantic validates it.
//!
//! The settings of a task type are declared as the JSON Schema which pydantic
//! writes for a model (`model_json_schema()`, draft 2020-12), and validated with
//! the semantics of pydantic in its lax mode: `"3"` is an integer, `1` is a float
//! and `"yes"` is a boolean, a union tries its members strictly first. Every
//! error is the one pydantic reports, its location, message and type, so that
//! the service and the Editor show the same refusals as the python
//! implementation.
//!
//! The schema is a subset of JSON Schema, the keywords pydantic writes for the
//! types a workflow holds: `type`, `properties`, `required`,
//! `additionalProperties`, `items`, `prefixItems`, `minItems`, `maxItems`,
//! `anyOf`, `enum`, `const`, `$ref` and `$defs`, the bounds `minimum`,
//! `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, the strings
//! `pattern`, `minLength`, `maxLength` and the format `path`, and the
//! annotations `default`, `title`, `description`, `examples`, `readOnly`,
//! `writeOnly` and `deprecated`. A schema with another keyword is refused, so a
//! constraint is never dropped silently. What a validator of a pydantic model
//! checks beyond its schema (`field_validator`, `model_validator`) is not part
//! of a schema: a task type checks it in its `plan`.
//!
//! An object with `properties` is a model: a missing field takes its `default`
//! (a model, a dictionary or a list without one its empty value, as a
//! `default_factory` makes it), its `additionalProperties` say what happens to
//! a key which is no field: absent ignores it (pydantic's `extra="ignore"`),
//! `false` refuses it (`"forbid"`), `true` or a schema keeps it (`"allow"`).
//! An object without `properties` is a dictionary.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Number, Value as Json};

use crate::error::{FieldError, Loc};
use crate::pyfmt::{repr, repr_float};
use crate::value::{Map, Value};

/// A schema which is not of the supported subset.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SchemaError(pub String);

const KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "prefixItems",
    "minItems",
    "maxItems",
    "anyOf",
    "enum",
    "const",
    "$ref",
    "$defs",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "pattern",
    "minLength",
    "maxLength",
    "format",
    "default",
    "title",
    "description",
    "examples",
    "readOnly",
    "writeOnly",
    "deprecated",
];

/// A schema of the settings of a task type or of a workflow, parsed and checked.
#[derive(Debug, Clone)]
pub struct Schema {
    root: Node,
    defs: IndexMap<String, Node>,
}

#[derive(Debug, Clone)]
struct Node {
    kind: Kind,
    default: Option<Json>,
}

#[derive(Debug, Clone)]
enum Kind {
    Any,
    Str(StrRules),
    Int(Bounds),
    Float(Bounds),
    Bool,
    Null,
    List {
        items: Box<Node>,
        min: Option<usize>,
        max: Option<usize>,
    },
    Tuple {
        prefix: Vec<Node>,
        rest: Option<Box<Node>>,
    },
    Dict(Box<Node>),
    Model(Model),
    Literal {
        values: Vec<Value>,
        title: Option<String>,
    },
    Nullable(Box<Node>),
    Union(Vec<Node>),
    Ref(String),
}

#[derive(Debug, Clone, Default)]
struct StrRules {
    min: Option<usize>,
    max: Option<usize>,
    pattern: Option<(String, Regex)>,
    path: bool,
}

#[derive(Debug, Clone, Default)]
struct Bounds {
    multiple_of: Option<Number>,
    le: Option<Number>,
    lt: Option<Number>,
    ge: Option<Number>,
    gt: Option<Number>,
}

#[derive(Debug, Clone)]
struct Model {
    title: String,
    fields: Vec<Field>,
    extra: Extra,
}

#[derive(Debug, Clone)]
struct Field {
    name: String,
    node: Node,
    required: bool,
}

#[derive(Debug, Clone)]
enum Extra {
    Ignore,
    Forbid,
    Allow(Box<Node>),
}

/// The outcome of a validation: the value as the model dumps it
/// (`model_dump(mode="json")`, the defaults filled in) or the errors.
pub type Validated = Result<Value, Vec<FieldError>>;

impl Schema {
    /// Parse a schema, refusing keywords out of the subset and references to
    /// definitions which are missing.
    ///
    /// # Errors
    ///
    /// The schema is not of the supported subset.
    pub fn parse(json: &Json) -> Result<Self, SchemaError> {
        let mut defs = IndexMap::new();
        if let Some(raw) = json.get("$defs") {
            let raw = raw
                .as_object()
                .ok_or_else(|| SchemaError("$defs is no object".to_owned()))?;
            for (name, def) in raw {
                defs.insert(name.clone(), parse_node(def, &format!("$defs.{name}"))?);
            }
        }
        let schema = Self {
            root: parse_node(json, "the schema")?,
            defs,
        };
        schema.check_refs(&schema.root)?;
        for def in schema.defs.values() {
            schema.check_refs(def)?;
        }
        Ok(schema)
    }

    fn check_refs(&self, node: &Node) -> Result<(), SchemaError> {
        match &node.kind {
            Kind::Ref(name) if !self.defs.contains_key(name) => Err(SchemaError(format!(
                "the reference #/$defs/{name} has no definition"
            ))),
            Kind::List { items, .. } => self.check_refs(items),
            Kind::Tuple { prefix, rest } => {
                prefix.iter().try_for_each(|n| self.check_refs(n))?;
                rest.as_deref().map_or(Ok(()), |n| self.check_refs(n))
            }
            Kind::Dict(values) | Kind::Nullable(values) => self.check_refs(values),
            Kind::Model(model) => {
                model
                    .fields
                    .iter()
                    .try_for_each(|f| self.check_refs(&f.node))?;
                match &model.extra {
                    Extra::Allow(n) => self.check_refs(n),
                    _ => Ok(()),
                }
            }
            Kind::Union(members) => members.iter().try_for_each(|n| self.check_refs(n)),
            _ => Ok(()),
        }
    }

    /// Validate a value as pydantic validates it in its lax mode.
    ///
    /// # Errors
    ///
    /// The errors of the value, in the order pydantic reports them.
    pub fn validate(&self, value: &Value) -> Validated {
        let mut errors = Vec::new();
        let mut loc = Vec::new();
        let out = self.check(&self.root, value, &mut loc, false, &mut errors);
        match out {
            Some(v) if errors.is_empty() => Ok(v),
            _ => Err(errors),
        }
    }

    /// The fields of the root model, `None` when the root is no model or keeps
    /// every key (`additionalProperties: true`): the keys a value may have.
    pub fn known_keys(&self) -> Option<Vec<&str>> {
        match &self.resolve(&self.root).kind {
            Kind::Model(model) if !matches!(model.extra, Extra::Allow(_)) => {
                Some(model.fields.iter().map(|f| f.name.as_str()).collect())
            }
            _ => None,
        }
    }

    /// The type of a field of the root model: `integer`, `number`, `string`,
    /// `boolean`, `null` or `other`, a nullable field the type of its value;
    /// `None` without such a field.
    pub fn field_type(&self, name: &str) -> Option<&'static str> {
        let Kind::Model(model) = &self.resolve(&self.root).kind else {
            return None;
        };
        let field = model.fields.iter().find(|f| f.name == name)?;
        let mut node = self.resolve(&field.node);
        if let Kind::Nullable(inner) = &node.kind {
            node = self.resolve(inner);
        }
        Some(match node.kind {
            Kind::Int(_) => "integer",
            Kind::Float(_) => "number",
            Kind::Str(_) => "string",
            Kind::Bool => "boolean",
            Kind::Null => "null",
            _ => "other",
        })
    }

    /// Whether a field of the root model is required.
    pub fn is_required(&self, name: &str) -> bool {
        match &self.resolve(&self.root).kind {
            Kind::Model(model) => model.fields.iter().any(|f| f.name == name && f.required),
            _ => false,
        }
    }

    fn resolve<'a>(&'a self, node: &'a Node) -> &'a Node {
        match &node.kind {
            Kind::Ref(name) => self.resolve(&self.defs[name]),
            _ => node,
        }
    }

    fn check(
        &self,
        node: &Node,
        value: &Value,
        loc: &mut Vec<Loc>,
        strict: bool,
        errors: &mut Vec<FieldError>,
    ) -> Option<Value> {
        match &node.kind {
            Kind::Any => Some(value.clone()),
            Kind::Ref(name) => self.check(&self.defs[name], value, loc, strict, errors),
            Kind::Null => {
                if *value == Value::Null {
                    Some(Value::Null)
                } else {
                    errors.push(FieldError::new(
                        loc,
                        "none_required",
                        "Input should be None",
                    ));
                    None
                }
            }
            Kind::Bool => check_bool(value, loc, strict, errors),
            Kind::Int(bounds) => {
                let v = check_int(value, loc, strict, errors)?;
                check_bounds(bounds_f64(v), bounds, loc, errors).then_some(Value::Int(v))
            }
            Kind::Float(bounds) => {
                let v = check_float(value, loc, strict, errors)?;
                check_bounds(v, bounds, loc, errors).then_some(Value::Float(v))
            }
            Kind::Str(rules) => check_str(value, rules, loc, errors),
            Kind::Literal { values, .. } => {
                if values.iter().any(|v| literal_eq(v, value)) {
                    Some(value.clone())
                } else {
                    let kind = if node_is_enum(&node.kind) {
                        "enum"
                    } else {
                        "literal_error"
                    };
                    errors.push(FieldError::new(
                        loc,
                        kind,
                        format!("Input should be {}", expected(values)),
                    ));
                    None
                }
            }
            Kind::Nullable(inner) => {
                if *value == Value::Null {
                    Some(Value::Null)
                } else {
                    self.check(inner, value, loc, strict, errors)
                }
            }
            Kind::Union(members) => self.check_union(members, value, loc, strict, errors),
            Kind::List { items, min, max } => {
                let Value::List(list) = value else {
                    errors.push(FieldError::new(
                        loc,
                        "list_type",
                        "Input should be a valid list",
                    ));
                    return None;
                };
                let out = self.check_items(items, list, loc, strict, errors);
                let n = list.len();
                if let Some(min) = min
                    && n < *min
                {
                    errors.push(FieldError::new(
                        loc,
                        "too_short",
                        format!(
                            "List should have at least {min} item{} after validation, not {n}",
                            plural(*min)
                        ),
                    ));
                    return None;
                }
                if let Some(max) = max
                    && n > *max
                {
                    errors.push(FieldError::new(
                        loc,
                        "too_long",
                        format!(
                            "List should have at most {max} item{} after validation, not {n}",
                            plural(*max)
                        ),
                    ));
                    return None;
                }
                out
            }
            Kind::Tuple { prefix, rest } => {
                self.check_tuple(prefix, rest.as_deref(), value, loc, strict, errors)
            }
            Kind::Dict(values) => {
                let Value::Map(map) = value else {
                    errors.push(FieldError::new(
                        loc,
                        "dict_type",
                        "Input should be a valid dictionary",
                    ));
                    return None;
                };
                let mut out = Map::new();
                let mut ok = true;
                for (k, v) in map.iter() {
                    loc.push(Loc::Key(k.py_str()));
                    if !matches!(k, Value::Str(_)) {
                        loc.push(Loc::Key("[key]".to_owned()));
                        errors.push(FieldError::new(
                            loc,
                            "string_type",
                            "Input should be a valid string",
                        ));
                        loc.pop();
                        ok = false;
                    }
                    match self.check(values, v, loc, strict, errors) {
                        Some(v) => out.insert(k.clone(), v),
                        None => ok = false,
                    }
                    loc.pop();
                }
                ok.then_some(Value::Map(out))
            }
            Kind::Model(model) => self.check_model(model, value, loc, strict, errors),
        }
    }

    fn check_items(
        &self,
        items: &Node,
        list: &[Value],
        loc: &mut Vec<Loc>,
        strict: bool,
        errors: &mut Vec<FieldError>,
    ) -> Option<Value> {
        let mut out = Vec::with_capacity(list.len());
        let mut ok = true;
        for (i, item) in list.iter().enumerate() {
            loc.push(Loc::Index(i));
            match self.check(items, item, loc, strict, errors) {
                Some(v) => out.push(v),
                None => ok = false,
            }
            loc.pop();
        }
        ok.then_some(Value::List(out))
    }

    fn check_tuple(
        &self,
        prefix: &[Node],
        rest: Option<&Node>,
        value: &Value,
        loc: &mut Vec<Loc>,
        strict: bool,
        errors: &mut Vec<FieldError>,
    ) -> Option<Value> {
        let Value::List(list) = value else {
            errors.push(FieldError::new(
                loc,
                "tuple_type",
                "Input should be a valid tuple",
            ));
            return None;
        };
        let mut out = Vec::with_capacity(list.len());
        let mut ok = true;
        for (i, node) in prefix.iter().enumerate() {
            loc.push(Loc::Index(i));
            match list.get(i) {
                Some(item) => match self.check(node, item, loc, strict, errors) {
                    Some(v) => out.push(v),
                    None => ok = false,
                },
                None => {
                    errors.push(FieldError::new(loc, "missing", "Field required"));
                    ok = false;
                }
            }
            loc.pop();
        }
        if list.len() > prefix.len() {
            match rest {
                Some(node) => {
                    for (i, item) in list.iter().enumerate().skip(prefix.len()) {
                        loc.push(Loc::Index(i));
                        match self.check(node, item, loc, strict, errors) {
                            Some(v) => out.push(v),
                            None => ok = false,
                        }
                        loc.pop();
                    }
                }
                None => {
                    let max = prefix.len();
                    errors.push(FieldError::new(
                        loc,
                        "too_long",
                        format!(
                            "Tuple should have at most {max} item{} after validation, not {}",
                            plural(max),
                            list.len()
                        ),
                    ));
                    return None;
                }
            }
        }
        ok.then_some(Value::List(out))
    }

    fn check_model(
        &self,
        model: &Model,
        value: &Value,
        loc: &mut Vec<Loc>,
        strict: bool,
        errors: &mut Vec<FieldError>,
    ) -> Option<Value> {
        let Value::Map(map) = value else {
            errors.push(FieldError::new(
                loc,
                "model_type",
                format!(
                    "Input should be a valid dictionary or instance of {}",
                    model.title
                ),
            ));
            return None;
        };
        let mut out = Map::new();
        let mut ok = true;
        for field in &model.fields {
            loc.push(Loc::Key(field.name.clone()));
            match map.get(&field.name) {
                Some(v) => match self.check(&field.node, v, loc, strict, errors) {
                    Some(v) => out.insert_str(&field.name, v),
                    None => ok = false,
                },
                None if field.required => {
                    errors.push(FieldError::new(loc, "missing", "Field required"));
                    ok = false;
                }
                None => out.insert_str(&field.name, self.default_of(&field.node)),
            }
            loc.pop();
        }
        let known: BTreeSet<&str> = model.fields.iter().map(|f| f.name.as_str()).collect();
        for (k, v) in map.iter() {
            if matches!(k, Value::Str(s) if known.contains(s.as_str())) {
                continue;
            }
            match &model.extra {
                Extra::Ignore => {}
                Extra::Forbid => {
                    loc.push(Loc::Key(k.py_str()));
                    errors.push(FieldError::new(
                        loc,
                        "extra_forbidden",
                        "Extra inputs are not permitted",
                    ));
                    loc.pop();
                    ok = false;
                }
                Extra::Allow(node) => {
                    loc.push(Loc::Key(k.py_str()));
                    match self.check(node, v, loc, strict, errors) {
                        Some(v) => out.insert(k.clone(), v),
                        None => ok = false,
                    }
                    loc.pop();
                }
            }
        }
        ok.then_some(Value::Map(out))
    }

    /// A union in pydantic's smart mode: the first member which takes the value
    /// strictly, else the first which takes it in the lax mode, else the errors of
    /// every member, each below the label of its member.
    fn check_union(
        &self,
        members: &[Node],
        value: &Value,
        loc: &mut Vec<Loc>,
        strict: bool,
        errors: &mut Vec<FieldError>,
    ) -> Option<Value> {
        for member in members {
            let mut scratch = Vec::new();
            if let Some(v) = self.check(member, value, loc, true, &mut scratch)
                && scratch.is_empty()
            {
                return Some(v);
            }
        }
        if !strict {
            for member in members {
                let mut scratch = Vec::new();
                if let Some(v) = self.check(member, value, loc, false, &mut scratch)
                    && scratch.is_empty()
                {
                    return Some(v);
                }
            }
        }
        for member in members {
            loc.push(Loc::Key(self.label(member)));
            self.check(member, value, loc, strict, errors);
            loc.pop();
        }
        None
    }

    /// The label of a member of a union in the location of its errors, as
    /// pydantic names it: `str`, `int`, `list[str]`, `dict[str,float]`, the name
    /// of a model.
    fn label(&self, node: &Node) -> String {
        match &node.kind {
            Kind::Any => "any".to_owned(),
            Kind::Str(_) => "str".to_owned(),
            Kind::Int(_) => "int".to_owned(),
            Kind::Float(_) => "float".to_owned(),
            Kind::Bool => "bool".to_owned(),
            Kind::Null => "none".to_owned(),
            Kind::List { items, .. } => format!("list[{}]", self.label(items)),
            Kind::Tuple { prefix, .. } => format!(
                "tuple[{}]",
                prefix
                    .iter()
                    .map(|n| self.label(n))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Kind::Dict(values) => format!("dict[str,{}]", self.label(values)),
            Kind::Model(model) => model.title.clone(),
            Kind::Literal { values, title } => title.clone().unwrap_or_else(|| {
                format!(
                    "literal[{}]",
                    values.iter().map(repr).collect::<Vec<_>>().join(",")
                )
            }),
            Kind::Nullable(inner) => format!("nullable[{}]", self.label(inner)),
            Kind::Union(members) => format!(
                "union[{}]",
                members
                    .iter()
                    .map(|n| self.label(n))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Kind::Ref(name) => self.label(&self.defs[name]),
        }
    }

    /// The value of a field which is not given: its default, else the empty value
    /// a `default_factory` of its type makes.
    fn default_of(&self, node: &Node) -> Value {
        if let Some(default) = &node.default {
            // the dump serializes a default as its field, an integer default of a
            // float field as a float
            let default = Value::from_json(default);
            return self
                .check(node, &default, &mut Vec::new(), false, &mut Vec::new())
                .unwrap_or(default);
        }
        match &self.resolve(node).kind {
            Kind::Model(model) => self
                .check_model(
                    model,
                    &Value::Map(Map::new()),
                    &mut Vec::new(),
                    false,
                    &mut Vec::new(),
                )
                .unwrap_or(Value::Null),
            Kind::Dict(_) => Value::Map(Map::new()),
            Kind::List { .. } => Value::List(Vec::new()),
            _ => Value::Null,
        }
    }
}

fn node_is_enum(kind: &Kind) -> bool {
    matches!(kind, Kind::Literal { title: Some(_), .. })
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// The expected values of a literal as pydantic lists them: `'a'`, `'a' or 'b'`,
/// `'a', 'b' or 'c'`.
fn expected(values: &[Value]) -> String {
    let reprs: Vec<String> = values.iter().map(repr).collect();
    match reprs.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

fn literal_eq(expected: &Value, value: &Value) -> bool {
    match (expected, value) {
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

fn check_bool(
    value: &Value,
    loc: &[Loc],
    strict: bool,
    errors: &mut Vec<FieldError>,
) -> Option<Value> {
    let parsing = || {
        FieldError::new(
            loc,
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input",
        )
    };
    let result = match value {
        Value::Bool(b) => Ok(*b),
        _ if strict => Err(FieldError::new(
            loc,
            "bool_type",
            "Input should be a valid boolean",
        )),
        Value::Int(0) => Ok(false),
        Value::Int(1) => Ok(true),
        Value::Int(_) => Err(parsing()),
        Value::Float(f) if *f == 0.0 => Ok(false),
        Value::Float(f) if *f == 1.0 => Ok(true),
        // an integral float within the range of an i64 is read as an integer
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.223_372_036_854_776e18 => Err(parsing()),
        Value::Str(s) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err(parsing()),
        },
        _ => Err(FieldError::new(
            loc,
            "bool_type",
            "Input should be a valid boolean",
        )),
    };
    match result {
        Ok(b) => Some(Value::Bool(b)),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

fn int_type(loc: &[Loc]) -> FieldError {
    FieldError::new(loc, "int_type", "Input should be a valid integer")
}

fn check_int(
    value: &Value,
    loc: &[Loc],
    strict: bool,
    errors: &mut Vec<FieldError>,
) -> Option<i128> {
    let result = match value {
        Value::Int(i) => Ok(*i),
        _ if strict => Err(int_type(loc)),
        Value::Bool(b) => Ok(i128::from(*b)),
        Value::Float(f) if !f.is_finite() => Err(FieldError::new(
            loc,
            "finite_number",
            "Input should be a finite number",
        )),
        Value::Float(f) if f.fract() != 0.0 => Err(FieldError::new(
            loc,
            "int_from_float",
            "Input should be a valid integer, got a number with a fractional part",
        )),
        Value::Float(f) if f.abs() > 9.223_372_036_854_776e18 => Err(FieldError::new(
            loc,
            "int_parsing_size",
            "Unable to parse input string as an integer, exceeded maximum size",
        )),
        Value::Float(f) => Ok(*f as i128),
        Value::Str(s) => parse_int(s).ok_or_else(|| {
            FieldError::new(
                loc,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
        _ => Err(int_type(loc)),
    };
    match result {
        Ok(i) => Some(i),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

/// An integer of a string as pydantic reads it: surrounding whitespace, a sign,
/// underscores between digits and a fraction of zeros allowed.
fn parse_int(text: &str) -> Option<i128> {
    let text = text.trim();
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    if !frac.chars().all(|c| c == '0') {
        return None;
    }
    let (sign, digits) = match int.as_bytes().first() {
        Some(b'-') => (-1, &int[1..]),
        Some(b'+') => (1, &int[1..]),
        _ => (1, int),
    };
    if !underscores_between_digits(digits) {
        return None;
    }
    digits
        .replace('_', "")
        .parse::<i128>()
        .ok()
        .map(|v| sign * v)
}

/// Whether a text is ASCII digits with single underscores between them.
fn underscores_between_digits(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('_')
        && !text.ends_with('_')
        && !text.contains("__")
        && text.chars().all(|c| c.is_ascii_digit() || c == '_')
}

fn check_float(
    value: &Value,
    loc: &[Loc],
    strict: bool,
    errors: &mut Vec<FieldError>,
) -> Option<f64> {
    let result = match value {
        Value::Float(f) => Ok(*f),
        Value::Int(i) => Ok(*i as f64),
        _ if strict => Err(FieldError::new(
            loc,
            "float_type",
            "Input should be a valid number",
        )),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Str(s) => parse_float(s).ok_or_else(|| {
            FieldError::new(
                loc,
                "float_parsing",
                "Input should be a valid number, unable to parse string as a number",
            )
        }),
        _ => Err(FieldError::new(
            loc,
            "float_type",
            "Input should be a valid number",
        )),
    };
    match result {
        Ok(f) => Some(f),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

/// A float of a string as python's `float()` reads it.
fn parse_float(text: &str) -> Option<f64> {
    let text = text.trim();
    let (sign, body) = match text.as_bytes().first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text),
    };
    match body.to_ascii_lowercase().as_str() {
        "inf" | "infinity" => return Some(sign * f64::INFINITY),
        "nan" => return Some(f64::NAN),
        _ => {}
    }
    // an underscore only between digits, as python's grammar of a number has it
    let bytes = body.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'_' {
            let before = i.checked_sub(1).and_then(|j| bytes.get(j));
            let after = bytes.get(i + 1);
            if !(before.is_some_and(u8::is_ascii_digit) && after.is_some_and(u8::is_ascii_digit)) {
                return None;
            }
        } else if !(b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) {
            return None;
        }
    }
    body.replace('_', "").parse::<f64>().ok().map(|v| sign * v)
}

fn bounds_f64(v: i128) -> f64 {
    v as f64
}

fn number_text(n: &Number) -> String {
    if n.is_f64() {
        repr_float(n.as_f64().unwrap_or(f64::NAN))
    } else {
        n.to_string()
    }
}

/// A bound, whether a value keeps it, the type and the text of its error.
type BoundCheck<'a> = (&'a Option<Number>, fn(f64, f64) -> bool, &'a str, &'a str);

fn check_bounds(v: f64, bounds: &Bounds, loc: &[Loc], errors: &mut Vec<FieldError>) -> bool {
    let limit = |n: &Number| n.as_f64().unwrap_or(f64::NAN);
    if let Some(m) = &bounds.multiple_of
        && (v % limit(m)) != 0.0
    {
        errors.push(FieldError::new(
            loc,
            "multiple_of",
            format!("Input should be a multiple of {}", number_text(m)),
        ));
        return false;
    }
    let checks: [BoundCheck<'_>; 4] = [
        (
            &bounds.le,
            |v, l| v <= l,
            "less_than_equal",
            "less than or equal to",
        ),
        (&bounds.lt, |v, l| v < l, "less_than", "less than"),
        (
            &bounds.ge,
            |v, l| v >= l,
            "greater_than_equal",
            "greater than or equal to",
        ),
        (&bounds.gt, |v, l| v > l, "greater_than", "greater than"),
    ];
    for (bound, holds, kind, text) in checks {
        if let Some(n) = bound
            && !holds(v, limit(n))
        {
            errors.push(FieldError::new(
                loc,
                kind,
                format!("Input should be {text} {}", number_text(n)),
            ));
            return false;
        }
    }
    true
}

fn check_str(
    value: &Value,
    rules: &StrRules,
    loc: &[Loc],
    errors: &mut Vec<FieldError>,
) -> Option<Value> {
    let Value::Str(s) = value else {
        if rules.path {
            errors.push(FieldError::new(
                loc,
                "path_type",
                "Input is not a valid path for <class 'pathlib.Path'>",
            ));
        } else {
            errors.push(FieldError::new(
                loc,
                "string_type",
                "Input should be a valid string",
            ));
        }
        return None;
    };
    let n = s.chars().count();
    if let Some(min) = rules.min
        && n < min
    {
        errors.push(FieldError::new(
            loc,
            "string_too_short",
            format!("String should have at least {min} character{}", plural(min)),
        ));
        return None;
    }
    if let Some(max) = rules.max
        && n > max
    {
        errors.push(FieldError::new(
            loc,
            "string_too_long",
            format!("String should have at most {max} character{}", plural(max)),
        ));
        return None;
    }
    if let Some((text, pattern)) = &rules.pattern
        && !pattern.is_match(s)
    {
        errors.push(FieldError::new(
            loc,
            "string_pattern_mismatch",
            format!("String should match pattern '{text}'"),
        ));
        return None;
    }
    if rules.path {
        return Some(Value::Str(posix_path(s)));
    }
    Some(value.clone())
}

/// A path as python's `str(PurePosixPath(text))` writes it: repeated slashes
/// and `.` components dropped, two leading slashes kept, `.` for an empty path.
fn posix_path(text: &str) -> String {
    let root = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = text
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let path = format!("{root}{}", parts.join("/"));
    if path.is_empty() {
        ".".to_owned()
    } else {
        path
    }
}

fn parse_node(json: &Json, at: &str) -> Result<Node, SchemaError> {
    let Some(obj) = json.as_object() else {
        if json.as_bool() == Some(true) {
            return Ok(Node {
                kind: Kind::Any,
                default: None,
            });
        }
        return Err(SchemaError(format!("{at}: a schema is an object")));
    };
    let unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !KEYWORDS.contains(k))
        .collect();
    if !unknown.is_empty() {
        return Err(SchemaError(format!(
            "{at}: unsupported keywords {}",
            unknown.join(", ")
        )));
    }
    let default = obj.get("default").cloned();
    let title = obj.get("title").and_then(Json::as_str).map(str::to_owned);
    let kind = if let Some(reference) = obj.get("$ref") {
        let name = reference
            .as_str()
            .and_then(|r| r.strip_prefix("#/$defs/"))
            .ok_or_else(|| SchemaError(format!("{at}: a reference is #/$defs/<name>")))?;
        Kind::Ref(name.to_owned())
    } else if let Some(members) = obj.get("anyOf") {
        let members = members
            .as_array()
            .ok_or_else(|| SchemaError(format!("{at}: anyOf is a list")))?
            .iter()
            .enumerate()
            .map(|(i, m)| parse_node(m, &format!("{at}.anyOf.{i}")))
            .collect::<Result<Vec<_>, _>>()?;
        let nullable = members.iter().any(|m| matches!(m.kind, Kind::Null));
        let mut others: Vec<Node> = members
            .into_iter()
            .filter(|m| !matches!(m.kind, Kind::Null))
            .collect();
        let inner = if others.len() == 1 {
            others.remove(0)
        } else {
            Node {
                kind: Kind::Union(others),
                default: None,
            }
        };
        if nullable {
            Kind::Nullable(Box::new(inner))
        } else {
            inner.kind
        }
    } else if let Some(values) = obj.get("enum") {
        let values = values
            .as_array()
            .ok_or_else(|| SchemaError(format!("{at}: enum is a list")))?;
        Kind::Literal {
            values: values.iter().map(Value::from_json).collect(),
            title: at
                .starts_with("$defs.")
                .then(|| title.clone().unwrap_or_default()),
        }
    } else if let Some(value) = obj.get("const") {
        Kind::Literal {
            values: vec![Value::from_json(value)],
            title: None,
        }
    } else {
        match obj.get("type").map(|t| t.as_str()) {
            None => Kind::Any,
            Some(Some("string")) => Kind::Str(parse_str(obj, at)?),
            Some(Some("integer")) => Kind::Int(parse_bounds(obj, at)?),
            Some(Some("number")) => Kind::Float(parse_bounds(obj, at)?),
            Some(Some("boolean")) => Kind::Bool,
            Some(Some("null")) => Kind::Null,
            Some(Some("array")) => parse_array(obj, at)?,
            Some(Some("object")) => parse_object(obj, at, title)?,
            Some(_) => {
                return Err(SchemaError(format!(
                    "{at}: unsupported type {}",
                    obj["type"]
                )));
            }
        }
    };
    Ok(Node { kind, default })
}

fn usize_of(
    obj: &serde_json::Map<String, Json>,
    key: &str,
    at: &str,
) -> Result<Option<usize>, SchemaError> {
    obj.get(key)
        .map(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .ok_or_else(|| SchemaError(format!("{at}: {key} is a count")))
        })
        .transpose()
}

fn parse_str(obj: &serde_json::Map<String, Json>, at: &str) -> Result<StrRules, SchemaError> {
    let path = match obj.get("format").map(Json::as_str) {
        None => false,
        Some(Some("path")) => true,
        Some(other) => {
            return Err(SchemaError(format!(
                "{at}: unsupported format {}",
                other.unwrap_or("?")
            )));
        }
    };
    let pattern = obj
        .get("pattern")
        .map(|p| {
            let text = p
                .as_str()
                .ok_or_else(|| SchemaError(format!("{at}: pattern is a string")))?;
            Regex::new(text)
                .map(|r| (text.to_owned(), r))
                .map_err(|e| SchemaError(format!("{at}: pattern {text}: {e}")))
        })
        .transpose()?;
    Ok(StrRules {
        min: usize_of(obj, "minLength", at)?,
        max: usize_of(obj, "maxLength", at)?,
        pattern,
        path,
    })
}

fn parse_bounds(obj: &serde_json::Map<String, Json>, at: &str) -> Result<Bounds, SchemaError> {
    let number = |key: &str| -> Result<Option<Number>, SchemaError> {
        obj.get(key)
            .map(|v| match v {
                Json::Number(n) => Ok(n.clone()),
                _ => Err(SchemaError(format!("{at}: {key} is a number"))),
            })
            .transpose()
    };
    if obj.contains_key("format") {
        return Err(SchemaError(format!("{at}: unsupported format of a number")));
    }
    Ok(Bounds {
        multiple_of: number("multipleOf")?,
        le: number("maximum")?,
        lt: number("exclusiveMaximum")?,
        ge: number("minimum")?,
        gt: number("exclusiveMinimum")?,
    })
}

fn parse_array(obj: &serde_json::Map<String, Json>, at: &str) -> Result<Kind, SchemaError> {
    let items = obj
        .get("items")
        .map(|i| parse_node(i, &format!("{at}.items")))
        .transpose()?;
    if let Some(prefix) = obj.get("prefixItems") {
        let prefix = prefix
            .as_array()
            .ok_or_else(|| SchemaError(format!("{at}: prefixItems is a list")))?
            .iter()
            .enumerate()
            .map(|(i, n)| parse_node(n, &format!("{at}.prefixItems.{i}")))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Kind::Tuple {
            prefix,
            rest: items.map(Box::new),
        });
    }
    Ok(Kind::List {
        items: Box::new(items.unwrap_or(Node {
            kind: Kind::Any,
            default: None,
        })),
        min: usize_of(obj, "minItems", at)?,
        max: usize_of(obj, "maxItems", at)?,
    })
}

fn parse_object(
    obj: &serde_json::Map<String, Json>,
    at: &str,
    title: Option<String>,
) -> Result<Kind, SchemaError> {
    let additional = obj.get("additionalProperties");
    let Some(properties) = obj.get("properties") else {
        let values = match additional {
            None | Some(Json::Bool(true)) => Node {
                kind: Kind::Any,
                default: None,
            },
            Some(schema) => parse_node(schema, &format!("{at}.additionalProperties"))?,
        };
        return Ok(Kind::Dict(Box::new(values)));
    };
    let properties = properties
        .as_object()
        .ok_or_else(|| SchemaError(format!("{at}: properties is an object")))?;
    let required: Vec<&str> = obj
        .get("required")
        .and_then(Json::as_array)
        .map(|r| r.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default();
    let fields = properties
        .iter()
        .map(|(name, schema)| {
            Ok(Field {
                name: name.clone(),
                node: parse_node(schema, &format!("{at}.{name}"))?,
                required: required.contains(&name.as_str()),
            })
        })
        .collect::<Result<Vec<_>, SchemaError>>()?;
    if let Some(missing) = required.iter().find(|r| !properties.contains_key(**r)) {
        return Err(SchemaError(format!(
            "{at}: the required field {missing} is no property"
        )));
    }
    let extra = match additional {
        None => Extra::Ignore,
        Some(Json::Bool(false)) => Extra::Forbid,
        Some(Json::Bool(true)) => Extra::Allow(Box::new(Node {
            kind: Kind::Any,
            default: None,
        })),
        Some(schema) => Extra::Allow(Box::new(parse_node(
            schema,
            &format!("{at}.additionalProperties"),
        )?)),
    };
    Ok(Kind::Model(Model {
        title: title.unwrap_or_default(),
        fields,
        extra,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn errors(schema: &Json, value: &Json) -> Vec<String> {
        let schema = Schema::parse(schema).unwrap();
        match schema.validate(&Value::from_json(value)) {
            Ok(_) => Vec::new(),
            Err(e) => e.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn lax_numbers_as_pydantic() {
        let schema = json!({"properties": {"i": {"type": "integer"}, "f": {"type": "number", "exclusiveMinimum": 0}}, "title": "M", "type": "object"});
        assert_eq!(
            errors(&schema, &json!({"i": "3", "f": "2.5"})),
            Vec::<String>::new()
        );
        assert_eq!(
            errors(&schema, &json!({"i": 2.0, "f": true})),
            Vec::<String>::new()
        );
        assert_eq!(
            errors(&schema, &json!({"i": 2.5, "f": 0})),
            [
                "i: Input should be a valid integer, got a number with a fractional part",
                "f: Input should be greater than 0"
            ]
        );
    }

    #[test]
    fn unions_label_their_members() {
        let schema = json!({"properties": {"start": {"anyOf": [{"additionalProperties": {"type": "number"}, "type": "object"}, {"type": "string"}, {"type": "null"}], "default": null}}, "title": "M", "type": "object"});
        assert_eq!(
            errors(&schema, &json!({"start": 5})),
            [
                "start.dict[str,float]: Input should be a valid dictionary",
                "start.str: Input should be a valid string"
            ]
        );
    }

    #[test]
    fn unsupported_keywords_are_refused() {
        let err = Schema::parse(&json!({"type": "string", "format": "email"})).unwrap_err();
        assert!(err.0.contains("unsupported format"));
        let err = Schema::parse(&json!({"type": "string", "oneOf": []})).unwrap_err();
        assert!(err.0.contains("oneOf"));
    }

    #[test]
    fn paths_are_normalized() {
        assert_eq!(posix_path(""), ".");
        assert_eq!(posix_path("./a//b/"), "a/b");
        assert_eq!(posix_path("//a"), "//a");
        assert_eq!(posix_path("///a"), "/a");
    }
}
