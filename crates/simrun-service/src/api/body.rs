//! The bodies and query parameters of the routes, validated as `FastAPI` validates
//! them: the JSON decoded, then the fields of the model with pydantic's lax
//! semantics (the schemas of the python models, `data/bodies.json`, written by
//! the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)), a workflow by the core. A refusal is a 422 whose
//! `detail` is the list of the errors, `{"type", "loc", "msg", "input"}`, the
//! location starting with `body` or `query`.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::de::DeserializeOwned;
use serde_json::Value as Json;
use simrun_core::error::{FieldError, Loc};
use simrun_core::schema::Schema;
use simrun_core::value::Value;
use simrun_core::workflow::{Refusal, Workflow};

use super::ApiError;

const BODIES: &str = include_str!("../../data/bodies.json");

struct Model {
    schema: Schema,
    fields: Vec<String>,
}

static MODELS: LazyLock<HashMap<String, Model>> = LazyLock::new(|| {
    let bodies: serde_json::Map<String, Json> =
        serde_json::from_str(BODIES).expect("the bodies are JSON");
    bodies
        .into_iter()
        .map(|(name, schema)| {
            let fields = schema["properties"]
                .as_object()
                .map(|p| p.keys().cloned().collect())
                .unwrap_or_default();
            let schema = Schema::parse(&schema).expect("a body schema is of the subset");
            (name, Model { schema, fields })
        })
        .collect()
});

fn loc_json(prefix: &str, loc: &[Loc]) -> Json {
    let mut items = vec![Json::from(prefix)];
    items.extend(loc.iter().map(|l| match l {
        Loc::Key(k) => Json::from(k.clone()),
        Loc::Index(i) => Json::from(*i),
    }));
    Json::Array(items)
}

/// The value at a location of a document; for a missing key the object which
/// lacks it, as pydantic names the input of an error `missing`.
fn input_at<'a>(document: &'a Json, loc: &[Loc]) -> &'a Json {
    let mut current = document;
    for step in loc {
        let next = match (step, current) {
            (Loc::Key(k), Json::Object(map)) => map.get(k),
            (Loc::Index(i), Json::Array(items)) => items.get(*i),
            _ => None,
        };
        match next {
            Some(next) => current = next,
            None => return current,
        }
    }
    current
}

/// An error of the detail of a 422.
pub fn error_json(prefix: &str, error: &FieldError, document: &Json) -> Json {
    serde_json::json!({
        "type": error.kind,
        "loc": loc_json(prefix, &error.loc),
        "msg": error.msg,
        "input": input_at(document, &error.loc),
    })
}

/// The body of a request as JSON, None for an empty body.
///
/// # Errors
///
/// A body which is no JSON, the error `json_invalid` at its position.
pub fn decode(bytes: &[u8]) -> Result<Option<Json>, ApiError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(bytes).map(Some).map_err(|e| {
        let text = String::from_utf8_lossy(bytes);
        // the position python's decoder names: the end of a text which ended
        // early, else the character where it failed
        let position: usize = if e.is_eof() {
            text.chars().count()
        } else {
            text.split_inclusive('\n')
                .take(e.line().saturating_sub(1))
                .map(|l| l.chars().count())
                .sum::<usize>()
                + e.column().saturating_sub(1)
        };
        ApiError::validation(vec![serde_json::json!({
            "type": "json_invalid",
            "loc": ["body", position],
            "msg": "JSON decode error",
            "input": {},
        })])
    })
}

/// The refusal of a body which is required and missing.
pub fn missing_body() -> ApiError {
    ApiError::validation(vec![serde_json::json!({
        "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
    })])
}

/// The errors of a workflow, its location below `loc`.
pub fn workflow_errors(value: &Value, loc: &[Loc]) -> Result<Workflow, Vec<FieldError>> {
    Workflow::from_value(value).map_err(|refusal| match refusal {
        Refusal::Fields(errors) => errors
            .into_iter()
            .map(|mut e| {
                let mut at = loc.to_vec();
                at.append(&mut e.loc);
                e.loc = at;
                e
            })
            .collect(),
        Refusal::Structure(error) => vec![FieldError::new(
            loc,
            "value_error",
            format!("Value error, {error}"),
        )],
    })
}

/// Validate a body as the model `name` of the python service; a field
/// `workflow` is validated as a workflow.
///
/// # Errors
///
/// The 422 of the errors.
///
/// # Panics
///
/// For a model which is none of `data/bodies.json`.
pub fn model<T: DeserializeOwned>(name: &str, body: Option<&Json>) -> Result<T, ApiError> {
    let body = body.ok_or_else(missing_body)?;
    let model = &MODELS[name];
    let value = Value::from_json(body);
    let mut errors = Vec::new();
    let mut valid = match model.schema.validate(&value) {
        Ok(valid) => Some(valid.to_json()),
        Err(found) => {
            errors = found;
            None
        }
    };
    let mut workflow = None;
    if model.fields.iter().any(|f| f == "workflow")
        && let Some(raw) = body.get("workflow")
    {
        match workflow_errors(&Value::from_json(raw), &[Loc::Key("workflow".to_owned())]) {
            Ok(found) => workflow = Some(found),
            Err(found) => errors.extend(found),
        }
    }
    if !errors.is_empty() {
        // `FastAPI` validates a body from its attributes: a field of the body which
        // should be a model is refused as no object to extract the fields from
        for error in &mut errors {
            if error.kind == "model_type" && error.loc.len() == 1 {
                "model_attributes_type".clone_into(&mut error.kind);
                "Input should be a valid dictionary or object to extract fields from"
                    .clone_into(&mut error.msg);
            }
        }
        let position = |e: &FieldError| match e.loc.first() {
            Some(Loc::Key(k)) => model
                .fields
                .iter()
                .position(|f| f == k)
                .unwrap_or(usize::MAX),
            _ => usize::MAX,
        };
        errors.sort_by_key(position);
        return Err(ApiError::validation(
            errors.iter().map(|e| error_json("body", e, body)).collect(),
        ));
    }
    if let (Some(Json::Object(map)), Some(workflow)) = (valid.as_mut(), workflow) {
        map.insert(
            "workflow".to_owned(),
            serde_json::to_value(workflow).expect("a workflow serializes"),
        );
    }
    serde_json::from_value(valid.unwrap_or(Json::Null)).map_err(|e| {
        ApiError::validation(vec![serde_json::json!({
            "type": "value_error", "loc": ["body"], "msg": format!("Value error, {e}"), "input": body,
        })])
    })
}

/// A query parameter of a route, validated against the JSON Schema of the
/// parameter as `FastAPI` validates it; the default when it is not given.
///
/// # Errors
///
/// The error of the parameter, located at `query.<name>`.
///
/// # Panics
///
/// For a schema which is not of the subset of the core.
pub fn query(
    params: &[(String, String)],
    name: &str,
    schema: &Json,
) -> Result<Option<Json>, FieldErrorJson> {
    // the last of a repeated parameter, as Starlette's `QueryParams.get`
    let Some(raw) = params.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v) else {
        return Ok(schema.get("default").cloned());
    };
    let parsed = Schema::parse(schema).expect("a query schema is of the subset");
    let value = Value::Str(raw.clone());
    parsed
        .validate(&value)
        .map(|v| Some(v.to_json()))
        .map_err(|errors| {
            FieldErrorJson(
                errors
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "type": e.kind,
                            "loc": ["query", name],
                            "msg": e.msg,
                            "input": raw,
                        })
                    })
                    .collect(),
            )
        })
}

/// The errors of a parameter as the items of the detail of a 422.
#[derive(Debug)]
pub struct FieldErrorJson(pub Vec<Json>);

/// The refusal of a required query parameter which is missing.
pub fn missing_query(name: &str) -> Json {
    serde_json::json!({"type": "missing", "loc": ["query", name], "msg": "Field required", "input": null})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::SaveBody;
    use serde_json::json;

    fn detail(error: ApiError) -> Json {
        error.detail
    }

    #[test]
    fn a_body_is_validated_as_fastapi_validates_it() {
        let ok: SaveBody = model(
            "SaveBody",
            Some(&json!({"workflow": {"name": "w", "tasks": []}, "base": "b"})),
        )
        .unwrap();
        assert_eq!(ok.base, "b");
        assert!(!ok.force);
        let refused = detail(
            model::<SaveBody>(
                "SaveBody",
                Some(&json!({"workflow": {"tasks": 1}, "force": "x"})),
            )
            .unwrap_err(),
        );
        let locs: Vec<&Json> = refused
            .as_array()
            .unwrap()
            .iter()
            .map(|e| &e["loc"])
            .collect();
        assert_eq!(
            locs,
            [
                &json!(["body", "workflow", "name"]),
                &json!(["body", "workflow", "tasks"]),
                &json!(["body", "base"]),
                &json!(["body", "force"])
            ]
        );
        assert_eq!(
            refused[2]["input"],
            json!({"workflow": {"tasks": 1}, "force": "x"})
        );
        assert_eq!(
            refused[3]["msg"],
            "Input should be a valid boolean, unable to interpret input"
        );
        let cycle = detail(model::<SaveBody>("SaveBody", Some(&json!({"base": "", "workflow": {"name": "w", "tasks": [
            {"id": "a", "type": "t", "inputs": {"x": "b.out"}}, {"id": "b", "type": "t", "inputs": {"x": "a.out"}}]}}))).unwrap_err());
        assert_eq!(cycle[0]["type"], "value_error");
        assert_eq!(cycle[0]["loc"], json!(["body", "workflow"]));
        assert_eq!(
            detail(model::<SaveBody>("SaveBody", None).unwrap_err())[0]["type"],
            "missing"
        );
    }

    #[test]
    fn json_and_query_errors() {
        let error = detail(decode(b"{\n  x").unwrap_err());
        assert_eq!(error[0]["type"], "json_invalid");
        assert_eq!(error[0]["loc"], json!(["body", 4]));
        assert_eq!(decode(b"").unwrap(), None);
        let schema = json!({"type": "number", "minimum": 0, "maximum": 300.0, "default": 60.0});
        let params = vec![
            ("timeout".to_owned(), "1".to_owned()),
            ("timeout".to_owned(), "2.5".to_owned()),
        ];
        assert_eq!(
            query(&params, "timeout", &schema).unwrap(),
            Some(json!(2.5))
        );
        assert_eq!(query(&[], "timeout", &schema).unwrap(), Some(json!(60.0)));
        let bad = query(
            &[("timeout".to_owned(), "-1".to_owned())],
            "timeout",
            &schema,
        )
        .unwrap_err();
        assert_eq!(
            bad.0[0]["msg"],
            "Input should be greater than or equal to 0"
        );
        assert_eq!(bad.0[0]["loc"], json!(["query", "timeout"]));
    }
}
