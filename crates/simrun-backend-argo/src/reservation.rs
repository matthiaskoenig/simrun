//! The reservation of a node for a run, `reserve` and `unreserve` of
//! `simrun.service.argo_backend`: the taint `simrun/reserved=<run id>:NoExecute`,
//! which evicts the pods of other runs from the node, and the label
//! `simrun/reserved=<run id>`, which the pods of the run select.
//!
//! The patches of the node are made of the node as the API answered it; its
//! resource version guards the list of taints against a concurrent change.

use serde_json::{Map, Value as Json, json};
use simrun_core::backend::BackendError;

use crate::py::{get, list, object};
use crate::workflow::RESERVED_KEY;

/// The resource version of a node.
fn resource_version(node: &Json) -> Result<&Json, BackendError> {
    get(node, "metadata")
        .and_then(|m| get(m, "resourceVersion"))
        .ok_or_else(|| BackendError::Invalid("the node has no metadata.resourceVersion".to_owned()))
}

/// The taints of a node, `(node.get("spec") or {}).get("taints") or []`.
fn taints(node: &Json) -> &[Json] {
    match get(node, "spec") {
        Some(spec) => list(spec, "taints"),
        None => &[],
    }
}

fn is_reservation(taint: &Json) -> bool {
    get(taint, "key").and_then(Json::as_str) == Some(RESERVED_KEY)
}

/// The patch which taints and labels a node for a run; the taint replaces a
/// reservation the node had.
///
/// # Errors
///
/// The node has no resource version.
pub fn reserve_patch(node: &Json, run_id: &str) -> Result<Json, BackendError> {
    let mut kept: Vec<Json> = taints(node)
        .iter()
        .filter(|t| !is_reservation(t))
        .cloned()
        .collect();
    kept.push(json!({"key": RESERVED_KEY, "value": run_id, "effect": "NoExecute"}));
    Ok(json!({
        "metadata": {
            "labels": {RESERVED_KEY: run_id},
            "resourceVersion": resource_version(node)?,
        },
        "spec": {"taints": kept},
    }))
}

/// The patch which removes the taint and the label of the reservation of a
/// run, None when the node has neither.
///
/// # Errors
///
/// The node has no metadata or no resource version.
pub fn unreserve_patch(node: &Json, run_id: &str) -> Result<Option<Json>, BackendError> {
    let Some(metadata) = get(node, "metadata").filter(|m| m.is_object()) else {
        return Err(BackendError::Invalid("the node has no metadata".to_owned()));
    };
    let labels = object(metadata, "labels");
    let all = taints(node);
    let kept: Vec<Json> = all
        .iter()
        .filter(|t| !(is_reservation(t) && get(t, "value").and_then(Json::as_str) == Some(run_id)))
        .cloned()
        .collect();
    let mut patch_metadata = Map::new();
    let labelled = labels.get(RESERVED_KEY).and_then(Json::as_str) == Some(run_id);
    if labelled {
        patch_metadata.insert("labels".to_owned(), json!({ RESERVED_KEY: null }));
    }
    patch_metadata.insert(
        "resourceVersion".to_owned(),
        resource_version(node)?.clone(),
    );
    let tainted = kept.len() != all.len();
    if !labelled && !tainted {
        return Ok(None);
    }
    let mut body = Map::new();
    body.insert("metadata".to_owned(), Json::Object(patch_metadata));
    if tainted {
        body.insert("spec".to_owned(), json!({ "taints": kept }));
    }
    Ok(Some(Json::Object(body)))
}
