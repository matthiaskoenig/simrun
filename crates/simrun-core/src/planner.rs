//! The planner: the shape of a worker pod and the number of pieces of a task, as
//! `simrun.planner` plans them.
//!
//! The arithmetic is the one of the python implementation, operation by
//! operation in the same order on the same doubles, so that a plan of the Rust
//! implementation is the plan of the python one (the parity tests compare them
//! on the cases of `tests/test_planner.py` and on a sweep of random cases).

use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, Pod};
use crate::pyfmt::repr_float;
use crate::value::Value;
use crate::workflow::{Priority, SplitMode, TaskSpec};

/// The most pods of a split task of the mode `fastest`.
pub const MAX_PIECES: i64 = 8;
/// The memory of a retry after a kill for memory, relative to the memory before.
pub const RETRY_FACTOR: f64 = 1.5;
/// Bytes of a GiB.
pub const GIB: i64 = 1 << 30;
/// About the seconds from the creation of a pod to its first unit on the cluster.
pub const POD_START_S: f64 = 10.0;
/// The priority classes and their values.
pub const PRIORITY_VALUES: [(&str, i64); 6] = [
    ("simrun-owner-base", 1000),
    ("simrun-owner-extra", 900),
    ("simrun-standard-base", 500),
    ("simrun-standard-extra", 400),
    ("simrun-agent-base", 200),
    ("simrun-agent-extra", 100),
];

/// A task which cannot be planned on the nodes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PlanError(pub String);

/// A node of the cluster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// Name of the node.
    pub name: String,
    /// The whole cores a worker pod of a run can have on the node.
    pub cores: i64,
    /// The GiB of memory a worker pod of a run can have on the node.
    pub memory_gb: f64,
    /// Number of GPUs.
    #[serde(default)]
    pub gpus: i64,
    /// Name of the reservation holding the node, None if free.
    #[serde(default)]
    pub reserved_by: Option<String>,
    /// The cores the scheduler gives the pods of the runs.
    pub allocatable_cores: f64,
    /// The GiB of memory the scheduler gives the pods of the runs.
    pub allocatable_memory_gb: f64,
}

impl Node {
    /// A free node without GPUs whose allocatable cores and memory are its own.
    pub fn new(name: &str, cores: i64, memory_gb: f64) -> Self {
        Self {
            name: name.to_owned(),
            cores,
            memory_gb,
            gpus: 0,
            reserved_by: None,
            allocatable_cores: cores as f64,
            allocatable_memory_gb: memory_gb,
        }
    }
}

/// The resources of a worker pod.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PodShape {
    /// Number of cores.
    pub cores: i64,
    /// Memory in GiB, rounded up.
    pub memory_gb: i64,
    /// Number of worker processes.
    pub processes: i64,
    /// Memory per worker process in GiB.
    pub per_worker_gb: f64,
    /// Memory of a retry in GiB.
    pub retry_memory_gb: i64,
    /// Memory per worker process of a retry in GiB.
    pub retry_per_worker_gb: f64,
    /// Local scratch in GiB, a number as python keeps it: the `0` (an int) of a
    /// command without the setting `scratch_gb`, whose default pydantic does not
    /// validate, else a float.
    pub scratch_gb: serde_json::Number,
    /// Number of GPUs.
    pub gpus: i64,
}

impl PodShape {
    /// The local scratch in GiB.
    pub fn scratch(&self) -> f64 {
        self.scratch_gb.as_f64().unwrap_or(0.0)
    }
}

/// A number of GiB as a float of JSON.
///
/// # Panics
///
/// Never for a finite number; a GiB is one.
pub fn gib(value: f64) -> serde_json::Number {
    serde_json::Number::from_f64(value).expect("a finite number of GiB")
}

/// The plan of a task, as the record of a run keeps it (`plans` of `run.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskPlan {
    /// Id of the task.
    pub task_id: String,
    /// Number of worker pods.
    pub pods: i64,
    /// Shape of a pod.
    pub shape: PodShape,
    /// Priority class of the first pods.
    pub base_priority: String,
    /// Priority class of the further pods.
    pub extra_priority: String,
    /// Number of units, None for an unsplit task.
    pub units: Option<i64>,
    /// Whether the coordinator of a split task merges once its ledger is
    /// complete, so the task has no merge pod.
    #[serde(default)]
    pub coordinator_merges: bool,
}

/// A plan and the warnings of its making.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    /// The plan.
    pub plan: TaskPlan,
    /// What the python implementation logs as a warning.
    pub warnings: Vec<String>,
}

/// The resources requested for a task, `simrun.resources.ResolvedResources`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedResources {
    /// Base memory in GiB.
    pub memory_base_gb: f64,
    /// Memory per worker in GiB.
    pub memory_per_worker_gb: f64,
    /// Local scratch in GiB.
    pub scratch_gb: f64,
    /// Number of GPUs.
    pub gpus: i64,
    /// Median seconds of a unit in one process, None without records.
    pub seconds_per_unit: Option<f64>,
    /// Number of memory observations the memory was learned from.
    pub samples: i64,
    /// `learned from N runs`, `plugin hint`, `default` or `override`.
    pub source: String,
}

/// The number of processes the cores and the memory allow,
/// `simrun.worker.processes`: `min(cores, floor((memory - base) / per_worker))`,
/// at least 1.
///
/// # Errors
///
/// Not even one process fits into the memory.
pub fn processes(
    cores: i64,
    memory_bytes: Option<i64>,
    base_gb: f64,
    per_worker_gb: f64,
) -> Result<i64, String> {
    let Some(memory_bytes) = memory_bytes else {
        return Ok(cores.max(1));
    };
    let gib = memory_bytes as f64 / GIB as f64;
    // the tolerance keeps an exact quotient from rounding down to the integer below
    let fit = ((gib - base_gb) / per_worker_gb + 1e-9).floor();
    if fit.is_nan() || fit < 1.0 {
        return Err(format!(
            "no process fits into {gib:.2} GiB with {} GiB base and {} GiB per process",
            repr_float(base_gb),
            repr_float(per_worker_gb)
        ));
    }
    Ok(cores.min(fit as i64).max(1))
}

/// GiB rounded up to whole GiB, ignoring floating point noise: python's
/// `math.ceil(round(gib, 6))`.
pub(crate) fn whole_gib(gib: f64) -> i64 {
    let rounded: f64 = format!("{gib:.6}")
        .parse()
        .expect("a formatted float reads back");
    rounded.ceil() as i64
}

fn usable(nodes: &[Node], gpus: i64) -> Vec<&Node> {
    nodes
        .iter()
        .filter(|n| n.reserved_by.is_none() && n.gpus >= gpus)
        .collect()
}

fn no_gpu_node(gpus: i64) -> PlanError {
    PlanError(format!("no node which is not reserved has {gpus} GPUs"))
}

/// The first of the items whose key is the largest, as python's `max` picks it.
fn first_max<T, K: PartialOrd>(
    items: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> Option<T> {
    let mut best: Option<(T, K)> = None;
    for item in items {
        let k = key(&item);
        if best.as_ref().is_none_or(|(_, b)| k > *b) {
            best = Some((item, k));
        }
    }
    best.map(|(item, _)| item)
}

/// The most common node by cores and memory, the larger on ties.
fn common_node(nodes: &[Node], gpus: i64) -> Result<&Node, PlanError> {
    let usable = usable(nodes, gpus);
    if usable.is_empty() {
        return Err(no_gpu_node(gpus));
    }
    let mut counts: Vec<((i64, f64), i64)> = Vec::new();
    for n in &usable {
        match counts
            .iter_mut()
            .find(|(k, _)| *k == (n.cores, n.memory_gb))
        {
            Some((_, c)) => *c += 1,
            None => counts.push(((n.cores, n.memory_gb), 1)),
        }
    }
    let ((cores, memory), _) =
        first_max(counts, |((cores, memory), count)| (*count, *memory, *cores))
            .expect("there is a usable node");
    Ok(usable
        .into_iter()
        .find(|n| (n.cores, n.memory_gb) == (cores, memory))
        .expect("the common node is usable"))
}

fn largest(nodes: &[Node], gpus: i64) -> Result<&Node, PlanError> {
    first_max(usable(nodes, gpus), |n| (n.memory_gb, n.cores)).ok_or_else(|| no_gpu_node(gpus))
}

/// The number of processes on the node, None if one does not fit.
fn fit(node: &Node, base: f64, per_worker: f64) -> Option<i64> {
    processes(
        node.cores,
        Some((node.memory_gb * GIB as f64) as i64),
        base,
        per_worker,
    )
    .ok()
}

/// Size a pod for the most common node which is not reserved; when one worker
/// does not fit that node, the largest usable node is taken.
///
/// # Errors
///
/// One worker fits on no node.
pub fn shape(
    resources: &ResolvedResources,
    nodes: &[Node],
    max_processes: Option<i64>,
    warnings: &mut Vec<String>,
) -> Result<PodShape, PlanError> {
    let base = resources.memory_base_gb;
    let per_worker = resources.memory_per_worker_gb;
    let mut node = common_node(nodes, resources.gpus)?;
    let mut n = fit(node, base, per_worker);
    if n.is_none() {
        node = largest(nodes, resources.gpus)?;
        n = fit(node, base, per_worker);
    }
    let Some(mut n) = n else {
        return Err(PlanError(format!(
            "one worker needs {} GiB besides {} GiB base, more than the largest node {} with {} GiB",
            repr_float(per_worker),
            repr_float(base),
            node.name,
            repr_float(node.memory_gb)
        )));
    };
    if let Some(max) = max_processes {
        n = n.min(max);
    }
    let mut retry_per_worker = per_worker * RETRY_FACTOR;
    let mut retry_node = node;
    let mut retry_n = fit(retry_node, base, retry_per_worker);
    if retry_n.is_none() {
        retry_node = largest(nodes, resources.gpus)?;
        retry_n = fit(retry_node, base, retry_per_worker);
    }
    let retry_memory = if let Some(retry_n) = retry_n {
        let retry_n = retry_n.min(n);
        whole_gib(base + retry_per_worker * retry_n as f64)
    } else {
        warnings.push(format!(
            "a retry with {} GiB per worker fits on no node, it takes the whole memory of {} with one process",
            repr_float(retry_per_worker),
            retry_node.name
        ));
        let memory = retry_node.memory_gb as i64;
        retry_per_worker = 0.0_f64.max(memory as f64 - base);
        memory
    };
    Ok(PodShape {
        cores: n,
        memory_gb: whole_gib(base + per_worker * n as f64),
        processes: n,
        per_worker_gb: per_worker,
        retry_memory_gb: retry_memory,
        retry_per_worker_gb: retry_per_worker,
        scratch_gb: gib(resources.scratch_gb),
        gpus: resources.gpus,
    })
}

fn number(settings: &Value, key: &str) -> f64 {
    match settings.as_map().and_then(|m| m.get(key)) {
        Some(Value::Int(i)) => *i as f64,
        Some(Value::Float(f)) => *f,
        _ => 0.0,
    }
}

fn integer(settings: &Value, key: &str) -> i64 {
    match settings.as_map().and_then(|m| m.get(key)) {
        Some(Value::Int(i)) => i64::try_from(*i).unwrap_or(i64::MAX),
        _ => 0,
    }
}

/// The scratch of the settings of a command as python reads it: a value given is
/// validated into a float, a default (the `0` of `command`) is not validated by
/// pydantic and keeps its type, an int when it is a whole number.
fn scratch_of(settings: &Value, given: &Value) -> serde_json::Number {
    let value = number(settings, "scratch_gb");
    let defaulted = given.as_map().is_none_or(|m| m.get("scratch_gb").is_none());
    if defaulted && value.fract() == 0.0 && value.abs() < 1e15 {
        serde_json::Number::from(value as i64)
    } else {
        gib(value)
    }
}

/// The pod of a task whose settings name its resources, the type `command`.
fn settings_shape(settings: &Value, given: &Value, nodes: &[Node]) -> Result<PodShape, PlanError> {
    let cores = integer(settings, "cores");
    let gpus = integer(settings, "gpus");
    let memory_gb = number(settings, "memory_gb");
    let memory = whole_gib(memory_gb);
    let fitting: Vec<&Node> = usable(nodes, gpus)
        .into_iter()
        .filter(|n| n.cores >= cores && n.memory_gb >= memory as f64)
        .collect();
    if fitting.is_empty() {
        let largest = largest(nodes, gpus)?;
        return Err(PlanError(format!(
            "the command needs {cores} cores, {memory} GiB and {gpus} GPUs, more than the largest node {} with {} cores and {} GiB",
            largest.name,
            largest.cores,
            repr_float(largest.memory_gb)
        )));
    }
    let node_memory = fitting
        .iter()
        .map(|n| n.memory_gb)
        .fold(f64::NEG_INFINITY, f64::max);
    let retry = memory.max(whole_gib(memory_gb * RETRY_FACTOR).min(node_memory as i64));
    Ok(PodShape {
        cores,
        memory_gb: memory,
        processes: 1,
        per_worker_gb: memory_gb,
        retry_memory_gb: retry,
        // processes is 1, so the memory per worker of a retry is its memory
        retry_per_worker_gb: retry as f64,
        scratch_gb: scratch_of(settings, given),
        gpus,
    })
}

fn slots(pod: &PodShape, nodes: &[Node]) -> i64 {
    let mut total = 0;
    for n in usable(nodes, pod.gpus) {
        let by_cores = if pod.cores == 0 {
            i64::MAX
        } else {
            n.cores.div_euclid(pod.cores)
        };
        let by_memory = if pod.memory_gb == 0 {
            i64::MAX
        } else {
            (n.memory_gb / pod.memory_gb as f64).floor() as i64
        };
        let mut fit = by_cores.min(by_memory);
        if pod.gpus != 0 {
            fit = fit.min(n.gpus.div_euclid(pod.gpus));
        }
        total += fit.max(0);
    }
    total
}

/// Plan the pods of a task.
///
/// A pod of a split task has no more processes than the task has units. A split
/// task of the mode `fastest` gets at most [`MAX_PIECES`] pods, as many as fit on
/// the nodes, and no pod without a unit for each of its processes. With the
/// learned seconds of a unit it gets a further pod only while every pod still has
/// at least `pod_start_s` of work.
///
/// # Errors
///
/// The task fits on no node, or its settings are not valid for a pod of the
/// settings.
#[allow(clippy::too_many_arguments)]
pub fn plan_task(
    task: &TaskSpec,
    task_type: &Manifest,
    resources: &ResolvedResources,
    nodes: &[Node],
    mode: SplitMode,
    priority: Priority,
    units: Option<i64>,
    pod_start_s: f64,
) -> Result<Planned, PlanError> {
    let base = format!("simrun-{}-base", priority.as_str());
    let extra = format!("simrun-{}-extra", priority.as_str());
    let mut warnings = Vec::new();
    if !task_type.splittable {
        let pod = if task_type.pod == Pod::Settings {
            let settings = task_type
                .validate_settings(&task.settings_value())
                .map_err(|errors| {
                    PlanError(
                        errors
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; "),
                    )
                })?;
            settings_shape(&settings, &task.settings_value(), nodes)?
        } else {
            // a single command is one process, unless it uses the cores of its pod
            shape(
                resources,
                nodes,
                (!task_type.uses_cores).then_some(1),
                &mut warnings,
            )?
        };
        return Ok(Planned {
            plan: TaskPlan {
                task_id: task.id.clone(),
                pods: 1,
                shape: pod,
                base_priority: base,
                extra_priority: extra,
                units: None,
                coordinator_merges: true,
            },
            warnings,
        });
    }
    if let Some(units) = units.filter(|u| *u < 0) {
        return Err(PlanError(format!("a split task cannot have {units} units")));
    }
    // no more processes than units: the other cores stay free for other tasks
    let pod = shape(resources, nodes, units, &mut warnings)?;
    let mut pods = 1;
    if mode == SplitMode::Fastest
        && let Some(units) = units
    {
        if pod.processes == 0 {
            return Err(PlanError(
                "a split task without units has no pod".to_owned(),
            ));
        }
        let rounds = (units as f64 / pod.processes as f64).ceil() as i64;
        pods = MAX_PIECES.min(slots(&pod, nodes)).min(rounds);
        if let Some(seconds) = resources.seconds_per_unit {
            // the wall time of the work on one pod, in seconds
            let work_s = seconds * units as f64 / pod.processes as f64;
            pods = pods.min((work_s / pod_start_s).floor() as i64);
        }
    }
    Ok(Planned {
        plan: TaskPlan {
            task_id: task.id.clone(),
            pods: pods.max(1),
            shape: pod,
            base_priority: base,
            extra_priority: extra,
            units,
            coordinator_merges: true,
        },
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scratch_of_a_command_is_a_number_as_python_reads_it() {
        let settings =
            |text: &str| crate::value::Value::from_json(&serde_json::from_str(text).unwrap());
        let given = settings(r#"{"scratch_gb": 0}"#);
        assert_eq!(
            serde_json::to_string(&scratch_of(&settings(r#"{"scratch_gb": 0.0}"#), &given))
                .unwrap(),
            "0.0"
        );
        let absent = settings("{}");
        assert_eq!(
            serde_json::to_string(&scratch_of(&settings(r#"{"scratch_gb": 0.0}"#), &absent))
                .unwrap(),
            "0"
        );
        assert_eq!(
            serde_json::to_string(&scratch_of(&settings(r#"{"scratch_gb": 2.5}"#), &given))
                .unwrap(),
            "2.5"
        );
    }

    fn res(per_worker: f64) -> ResolvedResources {
        ResolvedResources {
            memory_base_gb: 2.0,
            memory_per_worker_gb: per_worker,
            scratch_gb: 0.0,
            gpus: 0,
            seconds_per_unit: None,
            samples: 0,
            source: "default".into(),
        }
    }

    fn nodes() -> Vec<Node> {
        let mut nodes = vec![Node::new("srv-01", 104, 1000.0)];
        nodes.extend((2..13).map(|i| Node::new(&format!("srv-{i:02}"), 40, 188.0)));
        nodes
    }

    #[test]
    fn shape_memory_bound() {
        let s = shape(&res(5.1), &nodes(), None, &mut Vec::new()).unwrap();
        assert_eq!(
            (s.processes, s.cores, s.memory_gb, s.retry_memory_gb),
            (36, 36, 186, 186)
        );
        assert!((s.retry_per_worker_gb - 7.65).abs() < 1e-12);
    }

    #[test]
    fn retry_fits_nowhere_takes_whole_node() {
        let mut warnings = Vec::new();
        let s = shape(&res(800.0), &nodes(), None, &mut warnings).unwrap();
        assert_eq!((s.processes, s.retry_memory_gb), (1, 1000));
        assert!(warnings[0].contains("fits on no node"));
    }

    #[test]
    fn too_large() {
        let err = shape(&res(2000.0), &nodes(), None, &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.0,
            "one worker needs 2000.0 GiB besides 2.0 GiB base, more than the largest node srv-01 with 1000.0 GiB"
        );
    }

    #[test]
    fn whole_gib_ignores_noise() {
        assert_eq!(whole_gib(0.5 + 15.0 * (0.1 + 0.2) * 1.0), 5);
        assert_eq!(whole_gib(5.000_001), 6);
    }
}
