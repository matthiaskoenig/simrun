//! The status of a workflow from its Argo object, `workflow_status` of
//! `simrun.service.argo_backend`.
//!
//! A node retried by Argo (a `Retry` node) is `Pending` while its attempt waits
//! for admission (or after a kill for memory), `Preempted` while the attempt
//! after an eviction waits (a pod deleted by Kueue or lost, or a worker
//! stopped on SIGTERM), `Retrying` while the attempt after another failure
//! waits, `Running` while its attempt runs; the failed attempts are listed per
//! worker with their exit codes and whether the kernel killed them for memory
//! (`OOMKilled`).

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value as Json};
use simrun_core::backend::{
    BackendError, BackendStatus, FINAL_PHASES, FailedAttempt, PREEMPTED_PHASE, RETRYING_PHASE,
};

use crate::py::{self, get, list, object, str_of, truthy};
use crate::workflow::{CONTAINER, EXIT_TERMINATED};

/// Node types which are no task of the DAG.
pub const GROUP_TYPES: [&str; 4] = ["DAG", "TaskGroup", "Steps", "StepGroup"];
/// The phases of a failed attempt.
pub const FAILED_PHASES: [&str; 2] = ["Failed", "Error"];
/// The reason of a container killed by the out of memory killer.
pub const OOM_REASON: &str = "OOMKilled";
/// The message of an attempt whose container of the executor failed starts so.
pub const EXECUTOR_CONTAINERS: [&str; 2] = ["init: ", "wait: "];

/// The name of an attempt of a retried node ends in `(<attempt>)`.
static ATTEMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\((\d+)\)$").expect("a valid pattern"));
/// The exit code a message names.
static EXIT_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(exit code (-?\d+)\)").expect("a valid pattern"));

/// `node.get("message") or ""`.
fn message(node: &Json) -> String {
    match get(node, "message") {
        Some(value) if truthy(value) => str_of(value),
        _ => String::new(),
    }
}

/// `node.get(key) or default`.
fn or_default(node: &Json, key: &str, default: &str) -> String {
    match get(node, key) {
        Some(value) if truthy(value) => str_of(value),
        _ => default.to_owned(),
    }
}

fn starts_with_executor(message: &str) -> bool {
    EXECUTOR_CONTAINERS.iter().any(|p| message.starts_with(p))
}

/// Whether the main container of an attempt was killed by the out of memory
/// killer: Argo names the container in the message, e.g.
/// `main: OOMKilled (exit code 137)`; an exit 137 alone is no evidence.
fn killed_for_memory(node: &Json) -> bool {
    let message = message(node);
    if starts_with_executor(&message) {
        return false;
    }
    message
        .strip_prefix(&format!("{CONTAINER}: "))
        .unwrap_or(&message)
        .starts_with(OOM_REASON)
}

/// The exit code of the main container of an attempt, None without one: the
/// output of Argo, else the one its message names.
fn exit_code(node: &Json) -> Option<i64> {
    let message = message(node);
    if starts_with_executor(&message) {
        return None;
    }
    let mut text = match get(node, "outputs")
        .filter(|o| truthy(o))
        .and_then(|o| get(o, "exitCode"))
    {
        Some(value) if truthy(value) => str_of(value),
        _ => String::new(),
    };
    if text.is_empty() {
        text = EXIT_CODE
            .captures(&message)
            .map(|c| c[1].to_owned())
            .unwrap_or_default();
    }
    py::int(&text).filter(|code| *code >= 0)
}

/// The value of an input parameter of a node, None without it.
fn parameter<'a>(node: &'a Json, name: &str) -> Option<&'a Json> {
    let inputs = get(node, "inputs").filter(|i| truthy(i))?;
    list(inputs, "parameters")
        .iter()
        .find(|p| get(p, "name").and_then(Json::as_str) == Some(name))
        .and_then(|p| get(p, "value"))
}

fn phase_of(node: &Json) -> Option<&str> {
    get(node, "phase").and_then(Json::as_str)
}

fn failed_phase(node: &Json) -> bool {
    phase_of(node).is_some_and(|p| FAILED_PHASES.contains(&p))
}

/// Whether a failed attempt was evicted: its pod was deleted (no exit code of
/// the main container) or the worker stopped on SIGTERM (143).
fn evicted(node: &Json) -> bool {
    matches!(exit_code(node), None | Some(EXIT_TERMINATED))
}

/// The phase of a task node, from its last attempt when Argo retries it.
fn phase(node: &Json, nodes: &Map<String, Json>) -> String {
    let phase = or_default(node, "phase", "Pending");
    if get(node, "type").and_then(Json::as_str) != Some("Retry")
        || FINAL_PHASES.contains(&phase.as_str())
    {
        return phase;
    }
    let attempts: Vec<&Json> = list(node, "children")
        .iter()
        .filter_map(|c| c.as_str().and_then(|c| nodes.get(c)))
        .collect();
    let Some(last) = attempts.last() else {
        return "Pending".to_owned();
    };
    let last_phase = or_default(last, "phase", "Pending");
    if matches!(last_phase.as_str(), "Running" | "Succeeded") {
        return "Running".to_owned();
    }
    let mut failed = FAILED_PHASES
        .contains(&last_phase.as_str())
        .then_some(*last);
    if failed.is_none() && attempts.len() > 1 {
        let before = attempts[attempts.len() - 2];
        failed = failed_phase(before).then_some(before);
    }
    match failed {
        None => "Pending".to_owned(),
        Some(attempt) if killed_for_memory(attempt) => "Pending".to_owned(),
        Some(attempt) if evicted(attempt) => PREEMPTED_PHASE.to_owned(),
        Some(_) => RETRYING_PHASE.to_owned(),
    }
}

/// The status of a workflow from its Argo object.
///
/// The phase of the workflow, of every task node of its DAG by its name
/// relative to the workflow, and the failed attempts of the pods per worker
/// id, per task id of an unsplit task and per `<task>-merge` of a merge.
///
/// # Errors
///
/// The workflow has no `metadata.name`.
pub fn workflow_status(workflow: &Json) -> Result<BackendStatus, BackendError> {
    let name = get(workflow, "metadata")
        .and_then(|m| get(m, "name"))
        .and_then(Json::as_str)
        .ok_or_else(|| BackendError::Invalid("the workflow has no metadata.name".to_owned()))?;
    let status = get(workflow, "status").filter(|s| truthy(s));
    let empty = Json::Object(Map::new());
    let status = status.unwrap_or(&empty);
    let nodes = object(status, "nodes");
    let prefix = format!("{name}.");
    let mut tasks = IndexMap::new();
    let mut failed: IndexMap<String, Vec<FailedAttempt>> = IndexMap::new();
    for node in nodes.values() {
        let full = or_default(node, "name", "");
        let Some(relative) = full.strip_prefix(&prefix) else {
            continue;
        };
        let kind = get(node, "type").and_then(Json::as_str);
        let attempt = ATTEMPT.captures(relative);
        if kind == Some("Pod") && failed_phase(node) {
            // a worker by its id, an unsplit task or a merge by its DAG task
            let key = match parameter(node, "worker") {
                Some(worker) if truthy(worker) => str_of(worker),
                _ => ATTEMPT.replace(relative, "").into_owned(),
            };
            failed.entry(key).or_default().push(FailedAttempt {
                attempt: attempt
                    .as_ref()
                    .and_then(|c| c[1].parse().ok())
                    .unwrap_or(0),
                exit_code: exit_code(node),
                oom_killed: killed_for_memory(node),
            });
        }
        if kind.is_some_and(|k| GROUP_TYPES.contains(&k)) || attempt.is_some() {
            continue;
        }
        tasks.insert(relative.to_owned(), phase(node, nodes));
    }
    for attempts in failed.values_mut() {
        attempts.sort_by_key(|a| a.attempt);
    }
    Ok(BackendStatus {
        phase: or_default(status, "phase", "Pending"),
        tasks,
        failed,
    })
}
