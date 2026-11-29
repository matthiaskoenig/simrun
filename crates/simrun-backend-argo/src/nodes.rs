//! The worker nodes and the pods of a cluster, `simrun.service.argo_backend`:
//! the requests of a pod, the node of the planner of a Kubernetes node, the
//! placements of the pods of the runs and the pods of a task whose logs are
//! read.
//!
//! The nodes are the ones labelled `simrun/worker=true` without a taint which
//! keeps pods off, a reservation of simrun aside; their cores and memory are
//! the allocatable ones minus the wait container of the Argo executor and
//! minus the requests of the pods on them which are no pods of runs (the
//! `DaemonSets` of the cluster), rounded down to whole cores and GiB.

use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value as Json};
use simrun_core::backend::{BackendError, Placement};
use simrun_core::planner::Node;

use crate::py::{self, get, get_some, list, object, text, truthy};
use crate::quantity::parse_quantity;
use crate::workflow::{CONTAINER, GPU_RESOURCE, NODE_ANNOTATION, RESERVED_KEY, WORKFLOW_LABEL};

/// The cores of a container of the Argo executor
/// (`deploy/cluster/argo/controller-config.yaml`).
pub const EXECUTOR_CPU: f64 = 0.1;
/// The GiB of a container of the Argo executor.
pub const EXECUTOR_MEMORY_GB: f64 = 0.25;
/// The bytes of a GiB.
pub const GIB: u64 = 1 << 30;
/// The field selector of the pods which have not terminated.
pub const ACTIVE_PODS: &str = "status.phase!=Succeeded,status.phase!=Failed";
/// The field selector of the pods which wait, e.g. for their admission by Kueue.
pub const PENDING_PODS: &str = "status.phase=Pending";
/// The bytes of a log of a pod read at most.
pub const LOG_LIMIT_BYTES: u64 = 8 << 20;

/// A quantity of a map, `float(parse_quantity(map.get(key, "0")))`.
fn quantity(map: &Map<String, Json>, key: &str) -> Result<f64, BackendError> {
    match map.get(key) {
        None => Ok(0.0),
        Some(value) => parse_quantity(value),
    }
}

/// The cores and GiB a container requests.
fn requests(container: &Json) -> Result<(f64, f64), BackendError> {
    let resources = get(container, "resources").filter(|r| truthy(r));
    let empty = Map::new();
    let requests = resources.map_or(&empty, |r| object(r, "requests"));
    Ok((
        quantity(requests, "cpu")?,
        quantity(requests, "memory")? / GIB as f64,
    ))
}

/// `value.get(key) or {}` as a value.
fn or_empty<'a>(value: &'a Json, key: &str, empty: &'a Json) -> &'a Json {
    get(value, key).filter(|v| truthy(v)).unwrap_or(empty)
}

/// The cores and GiB a pod requests, as the scheduler counts them.
///
/// The containers together, or an init container alone when it requests more
/// (the init containers run before the containers, one at a time; a sidecar,
/// an init container which keeps running, counts with the containers and the
/// init containers after it), plus the overhead of the pod.
///
/// # Errors
///
/// A quantity is invalid.
pub fn pod_requests(pod: &Json) -> Result<(f64, f64), BackendError> {
    let empty = Json::Object(Map::new());
    let spec = or_empty(pod, "spec", &empty);
    let (mut cpu, mut memory) = (0.0, 0.0);
    for container in list(spec, "containers") {
        let (c, m) = requests(container)?;
        (cpu, memory) = (cpu + c, memory + m);
    }
    let (mut sidecar_cpu, mut sidecar_memory) = (0.0, 0.0);
    let (mut init_cpu, mut init_memory) = (0.0_f64, 0.0_f64);
    for container in list(spec, "initContainers") {
        let (c, m) = requests(container)?;
        if get(container, "restartPolicy").and_then(Json::as_str) == Some("Always") {
            (sidecar_cpu, sidecar_memory) = (sidecar_cpu + c, sidecar_memory + m);
        }
        init_cpu = py::max(init_cpu, sidecar_cpu + c);
        init_memory = py::max(init_memory, sidecar_memory + m);
    }
    let overhead = object(spec, "overhead");
    Ok((
        py::max(cpu + sidecar_cpu, init_cpu) + quantity(overhead, "cpu")?,
        py::max(memory + sidecar_memory, init_memory) + quantity(overhead, "memory")? / GIB as f64,
    ))
}

/// The node of the planner of a Kubernetes node, None when pods cannot run on
/// it: unschedulable, or with a taint other than a reservation which keeps
/// pods off.
///
/// `used` are the cores and GiB the pods on the node request which are no
/// pods of runs. The node has its allocatable cores and memory minus one
/// executor container and minus `used`, rounded down, for the planner, the
/// allocatable cores and memory minus `used` as the scheduler counts the
/// requests of the pods of the runs, and its reservation.
///
/// # Errors
///
/// A quantity is invalid, or the node has no name.
pub fn node_from(node: &Json, used: (f64, f64)) -> Result<Option<Node>, BackendError> {
    let empty = Json::Object(Map::new());
    let metadata = or_empty(node, "metadata", &empty);
    let spec = or_empty(node, "spec", &empty);
    if get(spec, "unschedulable").is_some_and(truthy) {
        return Ok(None);
    }
    let mut reserved = object(metadata, "labels").get(RESERVED_KEY);
    for taint in list(spec, "taints") {
        if get(taint, "key").and_then(Json::as_str) == Some(RESERVED_KEY) {
            if !reserved.is_some_and(truthy) {
                reserved = get(taint, "value");
            }
        } else if matches!(
            get(taint, "effect").and_then(Json::as_str),
            Some("NoSchedule" | "NoExecute")
        ) {
            return Ok(None);
        }
    }
    let status = or_empty(node, "status", &empty);
    let allocatable = object(status, "allocatable");
    let cpu = quantity(allocatable, "cpu")?;
    let memory = quantity(allocatable, "memory")? / GIB as f64;
    let gpus = quantity(allocatable, GPU_RESOURCE)?.trunc() as i64;
    let Some(name) = get(metadata, "name").and_then(Json::as_str) else {
        return Err(BackendError::Invalid(
            "the node has no metadata.name".to_owned(),
        ));
    };
    let (used_cpu, used_memory) = used;
    // the tolerance keeps an exact difference from rounding down below it
    let cores = (cpu - EXECUTOR_CPU - used_cpu + 1e-9).floor().max(0.0) as i64;
    let memory_gb = (memory - EXECUTOR_MEMORY_GB - used_memory + 1e-9)
        .floor()
        .max(0.0);
    Ok(Some(Node {
        name: name.to_owned(),
        cores,
        memory_gb: memory_gb + 0.0,
        gpus,
        reserved_by: reserved.and_then(Json::as_str).map(str::to_owned),
        allocatable_cores: py::max(0.0, cpu - used_cpu),
        allocatable_memory_gb: py::max(0.0, memory - used_memory),
    }))
}

/// Whether a pod is one of a run: a pod of a workflow in the namespace.
pub fn is_run_pod(pod: &Json, namespace: &str) -> bool {
    let empty = Json::Object(Map::new());
    let metadata = or_empty(pod, "metadata", &empty);
    get(metadata, "namespace").and_then(Json::as_str) == Some(namespace)
        && object(metadata, "labels").contains_key(WORKFLOW_LABEL)
}

/// The worker nodes on which pods can run, with their reservations, of the
/// worker nodes listed and the pods of every namespace which have not
/// terminated ([`ACTIVE_PODS`]).
///
/// The capacity of a node is the allocatable one less the requests of the pods
/// bound to it which are no pods of runs; Kueue counts the pods of the runs.
///
/// # Errors
///
/// A quantity is invalid, or a node has no name.
pub fn cluster_nodes(
    nodes: &[Json],
    pods: &[Json],
    namespace: &str,
) -> Result<Vec<Node>, BackendError> {
    let mut names = HashSet::new();
    for node in nodes {
        let name = get(node, "metadata")
            .and_then(|m| get(m, "name"))
            .and_then(Json::as_str)
            .ok_or_else(|| BackendError::Invalid("the node has no metadata.name".to_owned()))?;
        names.insert(name);
    }
    let mut used: IndexMap<&str, (f64, f64)> = IndexMap::new();
    let empty = Json::Object(Map::new());
    for pod in pods {
        let spec = or_empty(pod, "spec", &empty);
        let Some(node) = get(spec, "nodeName").and_then(Json::as_str) else {
            continue;
        };
        if !names.contains(node) || is_run_pod(pod, namespace) {
            continue;
        }
        let (cpu, memory) = pod_requests(pod)?;
        let before = used.get(node).copied().unwrap_or((0.0, 0.0));
        used.insert(node, (before.0 + cpu, before.1 + memory));
    }
    let mut found = Vec::new();
    for node in nodes {
        let name = get(node, "metadata")
            .and_then(|m| get(m, "name"))
            .and_then(Json::as_str)
            .unwrap_or_default();
        let node = node_from(node, used.get(name).copied().unwrap_or((0.0, 0.0)))?;
        found.extend(node);
    }
    Ok(found)
}

/// A variable of the environment of the main container of a pod, None without it.
fn env_of<'a>(pod: &'a Json, name: &str) -> Option<&'a Json> {
    let spec = get(pod, "spec").filter(|s| truthy(s));
    let containers = spec.map_or(&[][..], |s| list(s, "containers"));
    for container in containers {
        if get(container, "name").and_then(Json::as_str) != Some(CONTAINER) {
            continue;
        }
        for var in list(container, "env") {
            if get(var, "name").and_then(Json::as_str) == Some(name) {
                return get_some(var, "value");
            }
        }
    }
    None
}

/// The DAG task of a pod by the node it is annotated with: the node name
/// after the workflow without its attempt or item, e.g. `squares-extra`.
static DAG_TASK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(.*\)$").expect("a valid pattern"));

/// The placement of a pod of a run which has not terminated, with its node and
/// requests; None for a pod without the label of a workflow.
///
/// # Errors
///
/// A quantity is invalid.
pub fn placement_of(pod: &Json) -> Result<Option<Placement>, BackendError> {
    let empty = Json::Object(Map::new());
    let metadata = or_empty(pod, "metadata", &empty);
    let Some(workflow) = object(metadata, "labels").get(WORKFLOW_LABEL) else {
        return Ok(None);
    };
    if workflow.is_null() {
        return Ok(None);
    }
    let annotated = text(object(metadata, "annotations"), NODE_ANNOTATION).unwrap_or_default();
    let task = annotated.split_once('.').map_or("", |(_, rest)| rest);
    let (cores, memory_gb) = pod_requests(pod)?;
    let spec = or_empty(pod, "spec", &empty);
    let status = or_empty(pod, "status", &empty);
    Ok(Some(Placement {
        workflow: py::str_of(workflow),
        dag_task: DAG_TASK.replace(task, "").into_owned(),
        pod: get(metadata, "name")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        node: get(spec, "nodeName")
            .and_then(Json::as_str)
            .map(str::to_owned),
        phase: get(status, "phase")
            .and_then(Json::as_str)
            .unwrap_or("Unknown")
            .to_owned(),
        cores,
        memory_gb,
        worker: env_of(pod, "SIMRUN_WORKER")
            .and_then(Json::as_str)
            .map(str::to_owned),
        // the retries Argo set, None when it did not substitute `{{retries}}`
        attempt: env_of(pod, "SIMRUN_ATTEMPT")
            .and_then(Json::as_str)
            .and_then(py::int),
    }))
}

/// Whether a node name relative to its workflow is a pod of a task:
/// `<task>`, `<task>-w0`, `<task>-extra(<i>:<n>)` or `<task>-merge`, with an
/// attempt `(<attempt>)` or without.
pub fn task_node(relative: &str, task_id: &str) -> bool {
    let pattern = format!(
        r"^{}(-w0|-extra\(\d+:\d+\)|-merge)?(\(\d+\))?$",
        regex::escape(task_id)
    );
    Regex::new(&pattern).is_ok_and(|r| r.is_match(relative))
}

/// A pod of a task whose log is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPod {
    /// The node of the pod in the workflow, e.g. `squares-w0(0)`.
    pub node: String,
    /// The name of the pod.
    pub pod: String,
    /// Whether the pod has terminated, so its log is complete.
    pub done: bool,
}

/// The pods of a task of a workflow among the pods of the workflow, oldest
/// first (by `creationTimestamp`, every attempt), whose main containers have
/// the logs of the task.
///
/// # Errors
///
/// A pod has no metadata, or a pod of the task no name.
pub fn log_pods(
    pods: &[Json],
    workflow: &str,
    task_id: &str,
) -> Result<Vec<TaskPod>, BackendError> {
    let missing = |what: &str| BackendError::Invalid(format!("a pod has no {what}"));
    let mut keyed = Vec::new();
    for pod in pods {
        let metadata = get(pod, "metadata")
            .filter(|m| m.is_object())
            .ok_or_else(|| missing("metadata"))?;
        let created = match get(metadata, "creationTimestamp") {
            Some(value) if truthy(value) => py::str_of(value),
            _ => String::new(),
        };
        keyed.push((created, pod, metadata));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let prefix = format!("{workflow}.");
    let mut found = Vec::new();
    for (_, pod, metadata) in keyed {
        let annotated = text(object(metadata, "annotations"), NODE_ANNOTATION).unwrap_or_default();
        let node = annotated.strip_prefix(&prefix).unwrap_or(annotated);
        if !task_node(node, task_id) {
            continue;
        }
        let name = get(metadata, "name")
            .and_then(Json::as_str)
            .ok_or_else(|| missing("metadata.name"))?;
        let empty = Json::Object(Map::new());
        let phase = get(or_empty(pod, "status", &empty), "phase").and_then(Json::as_str);
        found.push(TaskPod {
            node: node.to_owned(),
            pod: name.to_owned(),
            done: matches!(phase, Some("Succeeded" | "Failed")),
        });
    }
    Ok(found)
}

/// The text of a log which cannot be read: the status and the reason of the
/// answer of the API (400 while the container waits, e.g. for its image).
pub fn log_unavailable(status: u16, reason: Option<&str>) -> String {
    if status == 400 {
        "(the pod has not started)\n".to_owned()
    } else {
        format!("(no logs: {})\n", reason.unwrap_or("None"))
    }
}
