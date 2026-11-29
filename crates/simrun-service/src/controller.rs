//! The controller: follows the workflows of the runs and records their end,
//! `simrun.service.controller`.
//!
//! The state of a run is the service's, not the one of the backend: a split task
//! is done when its `<task>-merge` node succeeded (when its coordinator
//! `<task>-w0` merges, `TaskPlan::coordinator_merges`, there is no such node and it
//! is done when `<task>-w0` succeeded and wrote `out/.simrun-merged`; without the
//! marker it waits for it, running, up to [`MERGE_MARKER_GRACE_S`] from the first
//! poll which saw the coordinator succeeded (`RunRecord::merge_pending`), and fails
//! after it) and failed when its `<task>-w0` or its merge failed, an extra worker
//! never fails a task; an unsplit task is its node `<task>`. When every task is
//! done the run succeeded, when a task failed the run failed; in both cases the
//! controller stops the workflow and releases the reserved node.
//!
//! A pod is retried once with the retry memory after a kill for memory: a worker, a
//! merge or an unsplit task killed for memory again with the retry memory fails the
//! run, whose message names the retry memory. A kill for memory needs the evidence
//! of the out of memory killer: the reason `OOMKilled` of the backend, or the
//! report of an attempt which exited 137 counting kills of the out of memory killer
//! in its cgroup; a pod killed after its grace period was evicted.
//!
//! The states of the tasks and the out of memory kills are stored in the record at
//! every poll. When the workflow is gone the tasks are resolved from these states
//! and from the store: a split task whose merge wrote `out/.simrun-merged` is done,
//! one which waits for the marker of its merge keeps the run open until the marker
//! is there or its wait is over; only the tasks still undetermined fail.
//!
//! The reports of the workers of a task are recorded as resource observations once
//! the state of the task is final, each marked in `tasks/<task>/recorded/` right
//! after its observation; a kill for memory of an attempt without a report is an
//! observation of the pod shape at its limit. The logs of the pods of a task are
//! kept in the run store once the task is final and its pods terminated
//! ([`crate::logs`]); an ended run stays followed (`pending_logs`) until its logs
//! are kept or its workflow is gone.
//!
//! A terminal record is written first; a release of the node or a cancellation of
//! the workflow which fails stays in the record (`pending_release`,
//! `pending_cancel`) and is retried at the next polls. No call of the backend is
//! made while the record lock is held. The controller keeps no state in memory:
//! every [`Controller::reconcile`] reads the records of the live runs of the index
//! of the store, so a restarted service continues where the one before stopped.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::ThreadId;
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::Value as Json;
use simrun_core::backend::{
    Backend, BackendError, BackendStatus, FINAL_PHASES, FailedAttempt, PREEMPTED_PHASE,
    RETRYING_PHASE,
};
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::TaskPlan;
use simrun_core::pyfmt::repr_float;
use simrun_core::resources::resource_key;
use simrun_core::store::{RunRecord, RunState, TaskState};
use simrun_core::time::Timestamp;
use simrun_core::workflow::{TaskSpec, Workflow};
use simrun_exec::report::{WORKERS_DIR, WorkerReport};
use simrun_exec::worker::MERGED_MARKER;

use crate::index::{IndexError, IndexedRunStore};
use crate::logs;
use crate::resources::{GIB, ResourceStore, settings_digest};
use crate::service_log;
use crate::store::StoreError;

/// The phases of a node which failed.
pub const FAILED_PHASES: [&str; 2] = ["Failed", "Error"];
/// The phases of a node which was skipped.
pub const SKIPPED_PHASES: [&str; 2] = ["Skipped", "Omitted"];
/// Seconds a run may stay submitting after its image was ready (or after its
/// creation when it has none yet) and while no submission of it runs in this
/// process, before the controller takes the submission as lost.
pub const SUBMIT_GRACE_S: f64 = 120.0;
/// Seconds a split task whose coordinator merges and succeeded waits for the
/// marker of its merge before it fails: a store on NFS may answer a lookup from
/// its attribute cache for a while after a pod wrote the marker.
pub const MERGE_MARKER_GRACE_S: f64 = 120.0;
/// Submissions which run at the same time.
pub const SUBMIT_WORKERS: usize = 8;
/// A marker per report of a task recorded as an observation.
pub const RECORDED_DIR: &str = "recorded";
/// Seconds after the end of a run after which the logs of its pods are kept even
/// when a pod has not terminated.
pub const LOGS_WAIT_S: f64 = 600.0;
/// The exit of the harness when the analysis failed.
pub const EXIT_ANALYSIS: i64 = 3;
/// The exit of the harness on a configuration error.
pub const EXIT_CONFIGURATION: i64 = 4;
/// The exit of a worker whose pool lost a process to a kill, `128 + SIGKILL`.
pub const EXIT_POOL_BROKEN: i64 = 137;
/// The name of the task type of commands, which learns nothing.
pub const COMMAND: &str = "command";

/// The waits of the controller, the constants of the python module; the tests
/// shorten them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Waits {
    /// [`SUBMIT_GRACE_S`].
    pub submit_grace_s: f64,
    /// [`MERGE_MARKER_GRACE_S`].
    pub merge_marker_grace_s: f64,
    /// [`LOGS_WAIT_S`].
    pub logs_wait_s: f64,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            submit_grace_s: SUBMIT_GRACE_S,
            merge_marker_grace_s: MERGE_MARKER_GRACE_S,
            logs_wait_s: LOGS_WAIT_S,
        }
    }
}

/// A failure of the controller.
#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    /// A record cannot be read, or the run does not exist.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A file cannot be written or read.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The index failed.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// The store of the resources failed.
    #[error(transparent)]
    Resources(#[from] rusqlite::Error),
    /// The backend failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// The run has ended, e.g. for a cancellation; `ValueError` of python.
    #[error("{0}")]
    Ended(String),
    /// A task of a record has a type the service does not know.
    #[error("unknown task type {0}")]
    UnknownType(String),
    /// A plan of a record is no plan.
    #[error("the plan of task {0} is invalid: {1}")]
    Plan(String, serde_json::Error),
    /// The controller was closed, it takes no submissions.
    #[error("the controller is closed")]
    Closed,
}

impl ControllerError {
    /// Whether the run does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Store(StoreError::NotFound(_)))
    }
}

/// The result of the controller.
pub type Result<T, E = ControllerError> = std::result::Result<T, E>;

/// A submission of a run, called with its id: resolves, builds and submits it
/// (`Submitter::run`); an error or a panic fails a run which is still submitting.
pub type Job = Arc<dyn Fn(&str) -> std::result::Result<(), String> + Send + Sync>;

/// A lock which the thread holding it may take again, python's `RLock`: held by
/// every read-modify-write of a record, by the controller and the API.
#[derive(Debug, Default)]
pub struct RecordLock {
    owner: Mutex<(Option<ThreadId>, usize)>,
    released: Condvar,
}

/// The lock of the records, held until dropped.
#[derive(Debug)]
pub struct RecordGuard<'a> {
    lock: &'a RecordLock,
}

impl RecordLock {
    fn state(&self) -> MutexGuard<'_, (Option<ThreadId>, usize)> {
        self.owner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the lock, waiting while another thread holds it.
    pub fn lock(&self) -> RecordGuard<'_> {
        let me = std::thread::current().id();
        let mut state = self.state();
        loop {
            match state.0 {
                None => {
                    *state = (Some(me), 1);
                    break;
                }
                Some(owner) if owner == me => {
                    state.1 += 1;
                    break;
                }
                Some(_) => {
                    state = self
                        .released
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
        RecordGuard { lock: self }
    }
}

impl Drop for RecordGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.lock.state();
        state.1 -= 1;
        if state.1 == 0 {
            state.0 = None;
            self.lock.released.notify_one();
        }
    }
}

/// Whether the output of a task has the marker of a merge, `out/.simrun-merged`.
///
/// The directories are listed instead of looking up the marker: on NFS a listing
/// revalidates the directory, while a lookup may answer from a cached negative
/// entry of a lookup before the pod wrote the file. The task directory is listed
/// first, so a cached negative entry of `out/` itself does not hide it either.
pub fn has_merge_marker(task_dir: &Path) -> bool {
    let lists = |dir: &Path, name: &str| -> bool {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(std::result::Result::ok)
                .any(|e| e.file_name() == name),
            Err(error) => {
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) {
                    service_log::warning(&format!("{} cannot be listed: {error}", dir.display()));
                }
                false
            }
        }
    };
    lists(task_dir, "out") && lists(&task_dir.join("out"), MERGED_MARKER)
}

/// Whether a node is an extra worker of a task: `<task>-extra` or
/// `<task>-extra(<i>:<item>)`.
fn is_extra(node: &str, task_id: &str) -> bool {
    let Some(rest) = node
        .strip_prefix(task_id)
        .and_then(|r| r.strip_prefix("-extra"))
    else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(inner) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    inner
        .split_once(':')
        .is_some_and(|(a, b)| is_digits(a) && is_digits(b))
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// Whether a key is a worker of a task: `<task>-w<digits>`.
fn is_worker(key: &str, task_id: &str) -> bool {
    key.strip_prefix(task_id)
        .and_then(|r| r.strip_prefix("-w"))
        .is_some_and(is_digits)
}

/// The state of a split task from the phases of its nodes; `merge_state` is the
/// state after its coordinator which merges succeeded, asked only then.
fn split_state(
    task_id: &str,
    nodes: &IndexMap<String, String>,
    coordinator_merges: bool,
    merge_state: impl FnOnce() -> TaskState,
) -> TaskState {
    let w0 = nodes.get(&format!("{task_id}-w0")).map(String::as_str);
    let merge = nodes.get(&format!("{task_id}-merge")).map(String::as_str);
    if coordinator_merges && w0 == Some("Succeeded") {
        return merge_state();
    }
    let extras: Vec<&str> = nodes
        .iter()
        .filter(|(node, _)| is_extra(node, task_id))
        .map(|(_, phase)| phase.as_str())
        .collect();
    let failed = |p: Option<&str>| p.is_some_and(|p| FAILED_PHASES.contains(&p));
    let any = |phase: &str| w0 == Some(phase) || merge == Some(phase) || extras.contains(&phase);
    if merge == Some("Succeeded") {
        TaskState::Done
    } else if failed(w0) || failed(merge) {
        TaskState::Failed
    } else if w0.is_some_and(|p| SKIPPED_PHASES.contains(&p)) {
        TaskState::Skipped
    } else if any("Running") || w0 == Some("Succeeded") {
        TaskState::Running
    } else if any(PREEMPTED_PHASE) {
        TaskState::Preempted
    } else if any(RETRYING_PHASE) {
        TaskState::Retrying
    } else if w0.is_some() || merge.is_some() || !extras.is_empty() {
        TaskState::Queued
    } else {
        TaskState::Waiting
    }
}

fn unsplit_state(phase: Option<&str>) -> TaskState {
    match phase {
        None => TaskState::Waiting,
        Some("Succeeded") => TaskState::Done,
        Some(p) if FAILED_PHASES.contains(&p) => TaskState::Failed,
        Some(p) if SKIPPED_PHASES.contains(&p) => TaskState::Skipped,
        Some("Running") => TaskState::Running,
        Some(PREEMPTED_PHASE) => TaskState::Preempted,
        Some(RETRYING_PHASE) => TaskState::Retrying,
        Some(_) => TaskState::Queued,
    }
}

/// The plans of the tasks of a run from its record; a plan written before
/// `coordinator_merges` existed reads it as false.
pub fn task_plans(record: &RunRecord) -> Result<IndexMap<String, TaskPlan>> {
    record
        .plans
        .iter()
        .map(|(task_id, plan)| {
            serde_json::from_value(plan.clone())
                .map(|plan| (task_id.clone(), plan))
                .map_err(|e| ControllerError::Plan(task_id.clone(), e))
        })
        .collect()
}

fn task_type<'a>(types: &'a Registry, task: &TaskSpec) -> Result<&'a Manifest> {
    types
        .get(&task.task_type)
        .ok_or_else(|| ControllerError::UnknownType(task.task_type.clone()))
}

/// The state of every task of a workflow from the phases of its nodes.
///
/// A task is running when one of its pods runs (or its coordinator is done and
/// the merge waits), preempted when none runs and a pod evicted waits for its
/// retry, retrying when none runs and a pod which failed otherwise waits for its
/// retry, queued when it has pods of which none runs, waiting without pods. The
/// state of a split task whose plan merges in the coordinator is
/// `merge_state(task)` once `<task>-w0` succeeded.
pub fn task_states(
    workflow: &Workflow,
    types: &Registry,
    status: &BackendStatus,
    plans: &IndexMap<String, TaskPlan>,
    mut merge_state: impl FnMut(&str) -> TaskState,
) -> Result<IndexMap<String, TaskState>> {
    let mut out = IndexMap::new();
    for task in &workflow.tasks {
        let state = if task_type(types, task)?.splittable {
            let merges = plans.get(&task.id).is_some_and(|p| p.coordinator_merges);
            split_state(&task.id, &status.tasks, merges, || merge_state(&task.id))
        } else {
            unsplit_state(status.tasks.get(&task.id).map(String::as_str))
        };
        out.insert(task.id.clone(), state);
    }
    Ok(out)
}

/// The attempt of a report file `<worker>-<attempt>.json`, 0 without one.
pub fn attempt_of(name: &str) -> i64 {
    let stem = name.strip_suffix(".json").unwrap_or(name);
    stem.rsplit_once('-')
        .and_then(|(_, attempt)| attempt.trim().parse().ok())
        .unwrap_or(0)
}

/// Whether a report is of a worker which was killed for memory: the attempt is one
/// killed for memory (`RunRecord::oom_kills`), or the report counts kills of the
/// out of memory killer in its cgroup. A peak near the limit is no kill.
pub fn is_oom(report: &WorkerReport, attempt: i64, kills: &IndexMap<String, Vec<i64>>) -> bool {
    report.oom_kills > 0
        || kills
            .get(&report.worker)
            .is_some_and(|a| a.contains(&attempt))
}

/// A report of a worker from its JSON, `WorkerReport.from_json`: a field this
/// version does not know is ignored, `worker`, `node` and `processes` are needed.
pub fn read_report(text: &str) -> std::result::Result<WorkerReport, String> {
    let json: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let object = json.as_object().ok_or("a report is an object")?;
    let text = |name: &str| -> std::result::Result<String, String> {
        object
            .get(name)
            .and_then(Json::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("the report has no {name}"))
    };
    let float = |name: &str, default: f64| -> std::result::Result<f64, String> {
        match object.get(name) {
            None => Ok(default),
            Some(value) => value.as_f64().ok_or_else(|| format!("{name} is no number")),
        }
    };
    let optional_float = |name: &str| -> std::result::Result<Option<f64>, String> {
        match object.get(name) {
            None | Some(Json::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .map(Some)
                .ok_or_else(|| format!("{name} is no number")),
        }
    };
    let optional_bytes = |name: &str| -> std::result::Result<Option<u64>, String> {
        match object.get(name) {
            None | Some(Json::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .or_else(|| value.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
                .map(Some)
                .ok_or_else(|| format!("{name} is no number of bytes")),
        }
    };
    let units_done = match object.get("units_done") {
        None => Vec::new(),
        Some(Json::Array(items)) => items
            .iter()
            .map(|i| i.as_u64().ok_or("a unit is no index"))
            .collect::<std::result::Result<_, _>>()?,
        Some(_) => return Err("units_done is no list".to_owned()),
    };
    Ok(WorkerReport {
        worker: text("worker")?,
        node: text("node")?,
        processes: object
            .get("processes")
            .and_then(Json::as_u64)
            .ok_or("the report has no processes")?,
        units_done,
        seconds: float("seconds", 0.0)?,
        peak_memory_bytes: optional_bytes("peak_memory_bytes")?,
        memory_limit_bytes: optional_bytes("memory_limit_bytes")?,
        per_worker_gb: float("per_worker_gb", 0.0)?,
        oom_kills: object.get("oom_kills").and_then(Json::as_i64).unwrap_or(0),
        unit_seconds: float("unit_seconds", 0.0)?,
        failed: object
            .get("failed")
            .and_then(Json::as_bool)
            .unwrap_or(false),
        started: optional_float("started")?,
        prepare_seconds: float("prepare_seconds", 0.0)?,
        cpu_seconds: float("cpu_seconds", 0.0)?,
        throttled_seconds: optional_float("throttled_seconds")?,
    })
}

/// Whether a JSON value is true as python's `bool` takes it.
fn truthy(value: Option<&Json>) -> bool {
    match value {
        None | Some(Json::Null) => false,
        Some(Json::Bool(b)) => *b,
        Some(Json::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Json::String(s)) => !s.is_empty(),
        Some(Json::Array(a)) => !a.is_empty(),
        Some(Json::Object(o)) => !o.is_empty(),
    }
}

/// A number of a plan as python's `str` writes it.
fn py_number(value: Option<&Json>) -> String {
    match value {
        Some(Json::Number(n)) if n.is_f64() => repr_float(n.as_f64().unwrap_or(f64::NAN)),
        Some(Json::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
        None => "None".to_owned(),
    }
}

fn is_final(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Done | TaskState::Failed | TaskState::Skipped
    )
}

/// The terminal record: tasks not final are skipped, the node is to release, the
/// logs of its pods to keep; the caller sets further fields.
pub fn closed(
    record: &RunRecord,
    state: RunState,
    tasks: &IndexMap<String, TaskState>,
    message: Option<String>,
) -> RunRecord {
    let mut out = record.clone();
    out.state = state;
    out.tasks = tasks
        .iter()
        .map(|(task, s)| {
            (
                task.clone(),
                if is_final(*s) { *s } else { TaskState::Skipped },
            )
        })
        .collect();
    out.message = message;
    out.finished = Some(Timestamp::now());
    out.pending_release.clone_from(&record.reserve);
    // the logs of its pods, kept once they ended (or the workflow is gone)
    out.pending_logs = record.backend_name.is_some();
    out.merge_pending = IndexMap::new();
    out
}

/// The failure of a task whose coordinator succeeded without its merge.
fn unmerged_message(task_id: &str) -> String {
    format!(
        "task {task_id} failed: {task_id}-w0 ended without merging the units; the harness \
         of its image does not merge in the coordinator, it needs a simrun newer than 0.1.0"
    )
}

/// The keys of the pods of a task: a worker `<task>-w<n>`, a merge `<task>-merge`
/// or an unsplit task `<task>`.
#[derive(Debug, Clone, PartialEq)]
enum PodKey {
    /// The key itself.
    Exact(String),
    /// The workers of a task.
    Workers(String),
}

impl PodKey {
    fn matches(&self, key: &str) -> bool {
        match self {
            Self::Exact(name) => name == key,
            Self::Workers(task_id) => is_worker(key, task_id),
        }
    }
}

/// What the message of a pod killed twice names of its shape: the retry memory
/// and the retry memory per process, as python writes them.
#[derive(Debug, Clone, PartialEq)]
struct RetryMemory {
    memory: String,
    per_process: String,
}

/// A queued submission of the pool.
type Task = Box<dyn FnOnce() + Send>;

/// The state of a submission pool.
struct Pool {
    sender: Option<Sender<Task>>,
    closed: bool,
}

/// Maps the status of the backend onto the records of the runs.
pub struct Controller {
    store: Arc<IndexedRunStore>,
    resources: ResourceStore,
    backend: Arc<dyn Backend>,
    types: Registry,
    lock: RecordLock,
    reports_lock: Mutex<()>,
    started: Timestamp,
    pool: Mutex<Pool>,
    in_flight: Mutex<HashSet<String>>,
    resume: Mutex<Option<Job>>,
    woken: Mutex<bool>,
    wake_signal: Condvar,
    waits: Mutex<Waits>,
    this: Weak<Controller>,
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controller")
            .field("store", &self.store.root())
            .field("started", &self.started)
            .finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "a panic".to_owned())
}

impl Controller {
    /// The controller of a store with its index, the store of the resource
    /// observations, the backend the workflows run on and the task types; its pool
    /// of [`SUBMIT_WORKERS`] submissions starts with it.
    pub fn new(
        store: Arc<IndexedRunStore>,
        resources: ResourceStore,
        backend: Arc<dyn Backend>,
        types: Registry,
    ) -> Arc<Self> {
        let (sender, receiver) = channel::<Task>();
        let receiver = Arc::new(Mutex::new(receiver));
        for i in 0..SUBMIT_WORKERS {
            let receiver: Arc<Mutex<Receiver<Task>>> = Arc::clone(&receiver);
            let spawned = std::thread::Builder::new()
                .name(format!("simrun-submit-{i}"))
                .spawn(move || {
                    loop {
                        let job = locked(&receiver).recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                });
            if let Err(error) = spawned {
                service_log::error(&format!("a thread of the submissions failed: {error}"));
            }
        }
        Arc::new_cyclic(|this| Self {
            store,
            resources,
            backend,
            types,
            lock: RecordLock::default(),
            reports_lock: Mutex::new(()),
            // a submission created before the controller started is not in flight
            started: Timestamp::now(),
            pool: Mutex::new(Pool {
                sender: Some(sender),
                closed: false,
            }),
            in_flight: Mutex::new(HashSet::new()),
            resume: Mutex::new(None),
            woken: Mutex::new(false),
            wake_signal: Condvar::new(),
            waits: Mutex::new(Waits::default()),
            this: this.clone(),
        })
    }

    /// The run store with its index.
    pub fn store(&self) -> &Arc<IndexedRunStore> {
        &self.store
    }

    /// The store of the resource observations.
    pub fn resources(&self) -> &ResourceStore {
        &self.resources
    }

    /// The backend.
    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    /// The task types.
    pub fn types(&self) -> &Registry {
        &self.types
    }

    /// When the controller started; a submission created before is not in flight.
    pub fn started(&self) -> Timestamp {
        self.started
    }

    /// The lock under which a record is read, changed and written, by the
    /// controller and the API; never held during a call of the backend.
    pub fn lock(&self) -> RecordGuard<'_> {
        self.lock.lock()
    }

    /// The waits of the controller.
    pub fn waits(&self) -> Waits {
        *locked(&self.waits)
    }

    /// Change the waits of the controller, e.g. in a test.
    pub fn set_waits(&self, waits: Waits) {
        *locked(&self.waits) = waits;
    }

    /// The submission a stopped service left is resumed with (`Submitter::run`).
    pub fn set_resume(&self, job: Job) {
        *locked(&self.resume) = Some(job);
    }

    /// Make the control loop reconcile now instead of at its next poll.
    pub fn wake(&self) {
        *locked(&self.woken) = true;
        self.wake_signal.notify_all();
    }

    /// Block until woken or `timeout` passed; clears the wake.
    pub fn wait_for_wake(&self, timeout: Duration) {
        let woken = locked(&self.woken);
        let (mut woken, _) = self
            .wake_signal
            .wait_timeout_while(woken, timeout, |woken| !*woken)
            .unwrap_or_else(PoisonError::into_inner);
        *woken = false;
    }

    /// Run the submission of a run (written `submitting`) in the background, see
    /// [`Controller::in_flight`]. A job which fails (or panics) fails a run which is
    /// still submitting; its workflow may exist, so it is cancelled.
    pub fn start_submission(&self, run_id: &str, job: Job) -> Result<()> {
        let this = self.this.upgrade().ok_or(ControllerError::Closed)?;
        {
            let _guard = self.lock();
            locked(&self.in_flight).insert(run_id.to_owned());
        }
        let id = run_id.to_owned();
        let task: Task = Box::new(move || {
            if !locked(&this.pool).closed {
                let outcome = catch_unwind(AssertUnwindSafe(|| job(&id)));
                let failure = match outcome {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error),
                    Err(panic) => Some(panic_message(panic.as_ref())),
                };
                if let Some(error) = failure {
                    service_log::error(&format!("the submission of run {id} failed: {error}"));
                    this.submission_failed(&id, &format!("the submission failed: {error}"));
                }
            }
            let _guard = this.lock();
            locked(&this.in_flight).remove(&id);
        });
        let pool = locked(&self.pool);
        let sent = match &pool.sender {
            Some(sender) if !pool.closed => sender.send(task).is_ok(),
            _ => false,
        };
        drop(pool);
        if sent {
            Ok(())
        } else {
            locked(&self.in_flight).remove(run_id);
            Err(ControllerError::Closed)
        }
    }

    /// Whether the submission of a run runs in this process.
    pub fn in_flight(&self, run_id: &str) -> bool {
        let _guard = self.lock();
        locked(&self.in_flight).contains(run_id)
    }

    /// Stop taking submissions, without waiting for the running ones; the queued
    /// ones do not start. A run left submitting is resumed at the next start of the
    /// service ([`Controller::recover`]), from its record.
    pub fn close(&self) {
        let mut pool = locked(&self.pool);
        pool.closed = true;
        pool.sender = None;
    }

    fn submission_failed(&self, run_id: &str, message: &str) {
        let record = match self.store.read(run_id) {
            Ok(record) => record,
            Err(StoreError::NotFound(_)) => return,
            Err(error) => {
                service_log::error(&format!(
                    "the record of run {run_id} cannot be read: {error}"
                ));
                return;
            }
        };
        if record.state == RunState::Submitting
            && let Err(error) = self.fail_submission(&record, message)
        {
            service_log::error(&format!(
                "failing the submission of run {run_id} failed: {error}"
            ));
        }
    }

    /// Fail a submitting run unless it changed, cancel its workflow, settle it.
    fn fail_submission(&self, record: &RunRecord, message: &str) -> Result<()> {
        let mut failed = closed(
            record,
            RunState::Failed,
            &record.tasks,
            Some(message.to_owned()),
        );
        failed.pending_cancel = record.backend_name.is_some();
        if self.write_if_unchanged(record, &failed)? {
            self.settle(&record.id);
        }
        Ok(())
    }

    /// Settle what a stopped service left: called at the start of the service.
    ///
    /// The service is one process, so a run submitting since before the controller
    /// started has lost its submission: it is resumed from its record (the resume
    /// job, idempotent). A submission created later may be in flight and is left
    /// to [`Controller::reconcile`]. A record which is not terminal and has no
    /// workflow name was written before names were stored, and fails. The pending
    /// logs, releases and cancellations of terminal runs are retried.
    pub fn recover(&self) -> Result<()> {
        for run_id in self.store.index().live_ids()? {
            if let Err(error) = self.recover_run(&run_id) {
                service_log::error(&format!("recovering run {run_id} failed: {error}"));
            }
        }
        Ok(())
    }

    fn recover_run(&self, run_id: &str) -> Result<()> {
        let record = self.store.read(run_id)?;
        if !record.state.ended() && record.backend_name.is_none() {
            self.submission_lost(&record)?;
        } else if record.state == RunState::Submitting
            && record.created < self.started
            && !self.in_flight(run_id)
        {
            let resume = locked(&self.resume).clone();
            match resume {
                None => self.submission_lost(&record)?,
                Some(job) => {
                    service_log::info(&format!("resuming the submission of run {run_id}"));
                    return self.start_submission(run_id, job);
                }
            }
        }
        self.settle(run_id);
        Ok(())
    }

    fn submission_lost(&self, record: &RunRecord) -> Result<()> {
        service_log::warning(&format!(
            "the submission of run {} did not complete, it fails",
            record.id
        ));
        self.fail_submission(record, "the submission of the run did not complete")
    }

    /// Bring the records of the live runs up to date with the backend.
    ///
    /// The live runs are the ones of the index which have not ended or have a
    /// release, a cancellation or the logs pending; an ended run is not read
    /// again. Runs missing from the index are indexed first
    /// ([`IndexedRunStore::reindex`]) and followed also while their index rows
    /// cannot be written. A failure of a run is logged and the others go on.
    pub fn reconcile(&self) -> Result<()> {
        let unindexed = {
            let _guard = self.lock();
            self.store.reindex()
        };
        let mut ids: BTreeSet<String> = self.store.index().live_ids()?.into_iter().collect();
        ids.extend(unindexed);
        for run_id in ids {
            if let Err(error) = self.reconcile_run(&run_id) {
                service_log::error(&format!("reconciling run {run_id} failed: {error}"));
            }
        }
        Ok(())
    }

    fn reconcile_run(&self, run_id: &str) -> Result<()> {
        let record = self.store.read(run_id)?;
        if record.state.ended() {
            self.settle(run_id);
            return Ok(());
        }
        if record.state == RunState::Submitting {
            if self.in_flight(run_id) {
                return Ok(()); // resolved, built or submitted: its workflow may not exist yet
            }
            let since = record.built.unwrap_or(record.created);
            if Timestamp::now().seconds_since(since) >= self.waits().submit_grace_s {
                self.submission_lost(&record)?;
            }
            return Ok(());
        }
        let Some(name) = record.backend_name.clone() else {
            return Ok(());
        };
        let status = match self.backend.status(&name) {
            Ok(status) => Some(status),
            Err(BackendError::Unknown(_)) => None,
            Err(error) => return Err(error.into()),
        };
        let (mut new, stop) = match &status {
            None => (self.gone(&record, &name)?, false),
            Some(status) => (
                self.next(&record, status)?,
                !FINAL_PHASES.contains(&status.phase.as_str()),
            ),
        };
        // recorded before the record is written: a failure is retried at the next poll
        self.record_reports(&new)?;
        if status.is_some() {
            let kept = self.keep_logs(&new);
            if new.state.ended() && kept {
                new.pending_logs = false;
            }
        }
        if new == record || !self.write_if_unchanged(&record, &new)? {
            return Ok(());
        }
        if new.state.ended() {
            service_log::info(&format!("run {run_id} {}", new.state.as_str()));
            if stop && let Err(error) = self.backend.stop(&name) {
                service_log::error(&format!("stopping the workflow {name} failed: {error}"));
            }
            self.settle(run_id);
        }
        Ok(())
    }

    /// Write `after` when the record on disk is still `before`; whether it was
    /// written, not when the run changed or is gone.
    pub fn write_if_unchanged(&self, before: &RunRecord, after: &RunRecord) -> Result<bool> {
        let _guard = self.lock();
        let current = match self.store.read(&before.id) {
            Ok(current) => current,
            Err(StoreError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if current != *before {
            return Ok(false);
        }
        self.store.write(after)?;
        Ok(true)
    }

    fn plan_of<'a>(record: &'a RunRecord, task_id: &str) -> Option<&'a Json> {
        record.plans.get(task_id)
    }

    fn coordinator_merges(record: &RunRecord, task_id: &str) -> bool {
        truthy(Self::plan_of(record, task_id).and_then(|p| p.get("coordinator_merges")))
    }

    /// The keys of the pods of a task with what their shapes say of the retry
    /// memory; a split task whose coordinator merges has no merge pod.
    fn pods(
        &self,
        task: &TaskSpec,
        shape: Option<&Json>,
        coordinator_merges: bool,
    ) -> Result<Vec<(PodKey, Option<RetryMemory>)>> {
        let task_type = task_type(&self.types, task)?;
        let worker = shape.map(|shape| RetryMemory {
            memory: py_number(shape.get("retry_memory_gb")),
            per_process: py_number(shape.get("retry_per_worker_gb")),
        });
        if !task_type.splittable {
            return Ok(vec![(PodKey::Exact(task.id.clone()), worker)]);
        }
        let workers = (PodKey::Workers(task.id.clone()), worker);
        if coordinator_merges {
            return Ok(vec![workers]);
        }
        // the merge: one process, the memory of one worker process besides the base
        let merge = shape.map(|shape| {
            let per_process = shape.get("retry_per_worker_gb");
            let value = per_process.and_then(Json::as_f64).unwrap_or(0.0);
            RetryMemory {
                memory: ((task_type.hint.memory_base_gb + value).ceil() as i64).to_string(),
                per_process: py_number(per_process),
            }
        });
        Ok(vec![
            workers,
            (PodKey::Exact(format!("{}-merge", task.id)), merge),
        ])
    }

    /// The task of a pod key: a worker, a merge or an unsplit task.
    fn task_of<'a>(&self, record: &'a RunRecord, key: &str) -> Result<Option<&'a TaskSpec>> {
        for task in &record.workflow.tasks {
            let merges = Self::coordinator_merges(record, &task.id);
            if self
                .pods(task, None, merges)?
                .iter()
                .any(|(p, _)| p.matches(key))
            {
                return Ok(Some(task));
            }
        }
        Ok(None)
    }

    /// Whether the report of an attempt counts kills of the out of memory killer:
    /// a worker which exits 137 itself because a process of its pool died writes
    /// its report first.
    fn reported_kill(&self, record: &RunRecord, key: &str, attempt: i64) -> Result<bool> {
        let Some(task) = self.task_of(record, key)? else {
            return Ok(false);
        };
        let path = self
            .store
            .task_dir(&record.id, &task.id)
            .join(WORKERS_DIR)
            .join(format!("{key}-{attempt}.json"));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                service_log::warning(&format!(
                    "report {} of run {}: {error}",
                    path.display(),
                    record.id
                ));
                return Ok(false);
            }
        };
        match String::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(|text| read_report(&text))
        {
            Ok(report) => Ok(report.oom_kills > 0),
            Err(error) => {
                service_log::warning(&format!(
                    "report {key}-{attempt}.json of run {}: {error}",
                    record.id
                ));
                Ok(false)
            }
        }
    }

    /// The attempts killed for memory per pod key, with the ones known before: its
    /// container `OOMKilled`, or an exit 137 whose report counts kills of the out
    /// of memory killer. A pod killed after its grace period was evicted.
    fn memory_kills(
        &self,
        record: &RunRecord,
        failed: &IndexMap<String, Vec<FailedAttempt>>,
    ) -> Result<IndexMap<String, Vec<i64>>> {
        let mut kills: BTreeMap<String, BTreeSet<i64>> = record
            .oom_kills
            .iter()
            .map(|(key, attempts)| (key.clone(), attempts.iter().copied().collect()))
            .collect();
        for (key, attempts) in failed {
            for a in attempts {
                if kills.get(key).is_some_and(|k| k.contains(&a.attempt)) {
                    continue;
                }
                if a.oom_killed
                    || (a.exit_code == Some(EXIT_POOL_BROKEN)
                        && self.reported_kill(record, key, a.attempt)?)
                {
                    kills.entry(key.clone()).or_default().insert(a.attempt);
                }
            }
        }
        Ok(kills
            .into_iter()
            .map(|(key, attempts)| (key, attempts.into_iter().collect()))
            .collect())
    }

    /// The task and the message of a pod killed for memory with the retry memory.
    ///
    /// The attempt after an exit 137 has the retry memory, so a kill for memory of
    /// such an attempt after a first kill fails the run instead of retrying again.
    /// An attempt after one which was preempted has the first memory again, and its
    /// kill does not count; the attempt after it has the retry memory again.
    fn killed_twice(
        &self,
        record: &RunRecord,
        failed: &IndexMap<String, Vec<FailedAttempt>>,
        kills: &IndexMap<String, Vec<i64>>,
    ) -> Result<Option<(String, String)>> {
        for task in &record.workflow.tasks {
            let Some(shape) = Self::plan_of(record, &task.id).and_then(|p| p.get("shape")) else {
                continue;
            };
            let merges = Self::coordinator_merges(record, &task.id);
            let pods = self.pods(task, Some(shape), merges)?;
            for (key, killed) in kills {
                let mut exits: IndexMap<i64, Option<i64>> = IndexMap::new();
                for a in failed.get(key).into_iter().flatten() {
                    exits.insert(a.attempt, a.exit_code);
                }
                let counted = killed
                    .iter()
                    .enumerate()
                    .filter(|(i, attempt)| {
                        *i == 0
                            || exits.get(&(**attempt - 1)).copied().flatten()
                                == Some(EXIT_POOL_BROKEN)
                    })
                    .count();
                if counted < 2 {
                    continue;
                }
                for (pattern, pod) in &pods {
                    if let Some(pod) = pod
                        && pattern.matches(key)
                    {
                        return Ok(Some((
                            task.id.clone(),
                            format!(
                                "task {}: {key} was killed for memory {} times, also with the \
                                 retry memory of {} GiB ({} GiB per process); give the task \
                                 more memory",
                                task.id,
                                killed.len(),
                                pod.memory,
                                pod.per_process
                            ),
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    fn merged(&self, record: &RunRecord, task_id: &str) -> bool {
        has_merge_marker(&self.store.task_dir(&record.id, task_id))
    }

    /// The state of a split task whose coordinator which merges succeeded: done
    /// with the marker of its merge; without it running for the grace of the
    /// marker from the first time it was seen without it, failed after.
    /// `pending` (since when tasks wait for their marker) is updated.
    fn merge_state(
        &self,
        record: &RunRecord,
        task_id: &str,
        pending: &mut IndexMap<String, Timestamp>,
        now: Timestamp,
    ) -> TaskState {
        if self.merged(record, task_id) {
            pending.shift_remove(task_id);
            return TaskState::Done;
        }
        let since = *pending.entry(task_id.to_owned()).or_insert(now);
        if now.seconds_since(since) < self.waits().merge_marker_grace_s {
            TaskState::Running
        } else {
            TaskState::Failed
        }
    }

    /// Whether the coordinator of a task which merges succeeded without merging.
    fn unmerged(
        &self,
        record: &RunRecord,
        task: &TaskSpec,
        nodes: &IndexMap<String, String>,
    ) -> Result<bool> {
        Ok(Self::coordinator_merges(record, &task.id)
            && task_type(&self.types, task)?.splittable
            && nodes.get(&format!("{}-w0", task.id)).map(String::as_str) == Some("Succeeded")
            && !self.merged(record, &task.id))
    }

    /// Why a task failed: the exit of its last failed pod, for the run message.
    ///
    /// Exit 3 and 4 are the analysis and a configuration error of the harness; a
    /// `command` task exits as its command does. A coordinator which succeeded
    /// without merging ran the harness of simrun 0.1.0, which does not merge.
    fn failure(
        &self,
        record: &RunRecord,
        task_id: &str,
        failed: &IndexMap<String, Vec<FailedAttempt>>,
        status_tasks: &IndexMap<String, String>,
    ) -> Result<String> {
        let Some(task) = record.workflow.tasks.iter().find(|t| t.id == task_id) else {
            return Ok(format!("task {task_id} failed"));
        };
        if self.unmerged(record, task, status_tasks)? {
            return Ok(unmerged_message(task_id));
        }
        let mut sorted: Vec<(&String, &Vec<FailedAttempt>)> = failed.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        let mut last: Option<(&str, &FailedAttempt)> = None;
        for (key, attempts) in sorted {
            if attempts.is_empty() || self.task_of(record, key)?.map(|t| &t.id) != Some(&task.id) {
                continue;
            }
            let mut attempt = &attempts[0];
            for a in attempts {
                if a.attempt > attempt.attempt {
                    attempt = a;
                }
            }
            if last.is_none_or(|(_, l)| attempt.attempt >= l.attempt) {
                last = Some((key, attempt));
            }
        }
        let Some((key, attempt)) = last else {
            return Ok(format!("task {task_id} failed"));
        };
        let Some(code) = attempt.exit_code else {
            return Ok(format!("task {task_id} failed"));
        };
        let mut reason = format!("{key} exited {code}");
        if task.task_type != COMMAND {
            match code {
                EXIT_ANALYSIS => reason.push_str(", the analysis failed"),
                EXIT_CONFIGURATION => reason.push_str(", a configuration error"),
                _ => {}
            }
        }
        Ok(format!("task {task_id} failed: {reason} (see its logs)"))
    }

    /// The record after a status of its workflow.
    fn next(&self, record: &RunRecord, status: &BackendStatus) -> Result<RunRecord> {
        let now = Timestamp::now();
        let mut pending = record.merge_pending.clone();
        let tasks = task_states(
            &record.workflow,
            &self.types,
            status,
            &task_plans(record)?,
            |task_id| self.merge_state(record, task_id, &mut pending, now),
        )?;
        // only the tasks which still wait for their marker
        let merging: IndexMap<String, Timestamp> = pending
            .into_iter()
            .filter(|(task_id, _)| tasks.get(task_id) == Some(&TaskState::Running))
            .collect();
        let kills = self.memory_kills(record, &status.failed)?;
        let mut record = record.clone();
        record.oom_kills = kills;
        record.merge_pending = merging;
        if let Some((task_id, message)) =
            self.killed_twice(&record, &status.failed, &record.oom_kills)?
        {
            let mut tasks = tasks;
            tasks.insert(task_id, TaskState::Failed);
            return Ok(closed(&record, RunState::Failed, &tasks, Some(message)));
        }
        let failed: Vec<&String> = tasks
            .iter()
            .filter(|(_, s)| **s == TaskState::Failed)
            .map(|(t, _)| t)
            .collect();
        if !failed.is_empty() {
            let message = failed
                .iter()
                .map(|task_id| self.failure(&record, task_id, &status.failed, &status.tasks))
                .collect::<Result<Vec<_>>>()?
                .join("; ");
            return Ok(closed(&record, RunState::Failed, &tasks, Some(message)));
        }
        if tasks.values().all(|s| *s == TaskState::Done) {
            return Ok(closed(&record, RunState::Succeeded, &tasks, None));
        }
        if FINAL_PHASES.contains(&status.phase.as_str()) && record.merge_pending.is_empty() {
            let message = format!("the workflow ended with phase {}", status.phase);
            return Ok(closed(&record, RunState::Failed, &tasks, Some(message)));
        }
        let started = tasks.values().any(|s| {
            matches!(
                s,
                TaskState::Running | TaskState::Preempted | TaskState::Retrying | TaskState::Done
            )
        });
        record.state = if started {
            RunState::Running
        } else {
            RunState::Queued
        };
        record.tasks = tasks;
        Ok(record)
    }

    /// The record of a run whose workflow is gone, resolved from the store. A task
    /// which waits for the marker of its merge keeps the run open while it waits
    /// and no other task failed.
    fn gone(&self, record: &RunRecord, name: &str) -> Result<RunRecord> {
        let now = Timestamp::now();
        let mut pending = record.merge_pending.clone();
        let mut tasks: IndexMap<String, TaskState> = IndexMap::new();
        let mut undetermined = Vec::new();
        let mut unmerged = Vec::new();
        for task in &record.workflow.tasks {
            let last = record
                .tasks
                .get(&task.id)
                .copied()
                .unwrap_or(TaskState::Waiting);
            let splittable = task_type(&self.types, task)?.splittable;
            let state = if is_final(last) {
                last
            } else if splittable && pending.contains_key(&task.id) {
                let state = self.merge_state(record, &task.id, &mut pending, now);
                if state == TaskState::Failed {
                    unmerged.push(task.id.clone());
                }
                state
            } else if splittable && self.merged(record, &task.id) {
                TaskState::Done
            } else {
                undetermined.push(task.id.clone());
                TaskState::Failed
            };
            tasks.insert(task.id.clone(), state);
        }
        let failed: Vec<&str> = tasks
            .iter()
            .filter(|(_, s)| **s == TaskState::Failed)
            .map(|(t, _)| t.as_str())
            .collect();
        if failed.is_empty() && tasks.values().any(|s| *s == TaskState::Running) {
            let merging = tasks
                .iter()
                .filter(|(_, s)| **s == TaskState::Running)
                .filter_map(|(t, _)| pending.get(t).map(|since| (t.clone(), *since)))
                .collect();
            let mut out = record.clone();
            out.tasks = tasks;
            out.merge_pending = merging;
            return Ok(out);
        }
        let mut causes: Vec<String> = unmerged.iter().map(|t| unmerged_message(t)).collect();
        if !undetermined.is_empty() {
            causes.insert(
                0,
                format!(
                    "the workflow {name} is gone: {} unknown",
                    undetermined.join(", ")
                ),
            );
        }
        let message = if !causes.is_empty() {
            causes.join("; ")
        } else if !failed.is_empty() {
            format!("task {} failed", failed.join(", "))
        } else if tasks.values().all(|s| *s == TaskState::Done) {
            return Ok(closed(record, RunState::Succeeded, &tasks, None));
        } else {
            format!("the workflow {name} is gone")
        };
        Ok(closed(record, RunState::Failed, &tasks, Some(message)))
    }

    /// Cancel a run: write it cancelled, then cancel its workflow and release its
    /// node; the record after it. A run which does not exist is
    /// [`ControllerError::Store`] (not found), one which has ended
    /// [`ControllerError::Ended`].
    pub fn cancel(&self, run_id: &str) -> Result<RunRecord> {
        {
            let _guard = self.lock();
            let record = self.store.read(run_id)?;
            if record.state.ended() {
                return Err(ControllerError::Ended(format!(
                    "run {run_id} has ended: {}",
                    record.state.as_str()
                )));
            }
            let mut cancelled = closed(
                &record,
                RunState::Cancelled,
                &record.tasks,
                Some("cancelled".to_owned()),
            );
            cancelled.pending_cancel = record.backend_name.is_some();
            self.store.write(&cancelled)?;
        }
        self.settle(run_id);
        Ok(self.store.read(run_id)?)
    }

    /// Retry the pending logs, release and cancellation of a terminal run.
    ///
    /// The logs are kept before the workflow is cancelled; a workflow which does
    /// not exist (any more) has no logs to keep. An unknown node counts as released
    /// and an unknown workflow as cancelled; a node is released only from the
    /// reservation of this run. A run which was deleted meanwhile is ignored, a
    /// failure is logged and retried at the next poll.
    pub fn settle(&self, run_id: &str) {
        if let Err(error) = self.try_settle(run_id) {
            service_log::error(&format!("settling run {run_id} failed: {error}"));
        }
    }

    fn try_settle(&self, run_id: &str) -> Result<()> {
        let record = match self.store.read(run_id) {
            Ok(record) => record,
            Err(StoreError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !record.state.ended() {
            return Ok(());
        }
        let mut logs_kept = !record.pending_logs || record.backend_name.is_none();
        if let (false, Some(name)) = (logs_kept, &record.backend_name) {
            match self.backend.status(name) {
                Ok(_) => logs_kept = self.keep_logs(&record),
                Err(BackendError::Unknown(_)) => logs_kept = true, // no workflow: no pods, no logs
                Err(error) => service_log::error(&format!(
                    "the status of the workflow {name} cannot be read: {error}"
                )),
            }
        }
        let mut cancelled = !record.pending_cancel || record.backend_name.is_none();
        if let (false, Some(name)) = (cancelled, &record.backend_name) {
            match self.backend.cancel(name) {
                Ok(()) | Err(BackendError::Unknown(_)) => cancelled = true,
                Err(error) => {
                    service_log::error(&format!("cancelling the workflow {name} failed: {error}"));
                }
            }
        }
        let mut released = record.pending_release.is_none();
        if let Some(node) = &record.pending_release {
            match self.backend.unreserve(node, &record.id) {
                Ok(()) => released = true,
                Err(BackendError::Unknown(_)) => {
                    service_log::info(&format!("node {node} is unknown, taken as released"));
                    released = true;
                }
                Err(error) => service_log::error(&format!("releasing node {node} failed: {error}")),
            }
        }
        let mut update = record.clone();
        if logs_kept && record.pending_logs {
            update.pending_logs = false;
        }
        if cancelled && record.pending_cancel {
            update.pending_cancel = false;
        }
        if released && record.pending_release.is_some() {
            update.pending_release = None;
        }
        if update != record {
            self.write_if_unchanged(&record, &update)?;
        }
        Ok(())
    }

    /// Keep the logs of the tasks in a final state whose logs are not kept yet;
    /// whether the logs of every final task are kept.
    ///
    /// A task's logs are kept once all its pods terminated, or the wait of the logs
    /// after the end of the run whatever they are. Called before the record is
    /// written, so the logs of the pods which ended are read before the workflow is
    /// stopped or cancelled; a failure is logged and retried at the next poll.
    fn keep_logs(&self, record: &RunRecord) -> bool {
        let Some(name) = &record.backend_name else {
            return true;
        };
        let waited = record
            .finished
            .is_some_and(|f| Timestamp::now().seconds_since(f) >= self.waits().logs_wait_s);
        let mut complete = true;
        for (task_id, state) in &record.tasks {
            let task_dir = self.store.task_dir(&record.id, task_id);
            if !is_final(*state) || logs::kept(&task_dir) {
                continue;
            }
            let kept = self
                .backend
                .logs(name, task_id, Some(logs::KEPT_TAIL_LINES))
                .map_err(|e| e.to_string())
                .and_then(|pods| {
                    if !waited && !pods.iter().all(|p| p.done) {
                        return Ok(false);
                    }
                    logs::keep(&task_dir, &pods)
                        .map(|()| true)
                        .map_err(|e| e.to_string())
                });
            match kept {
                Ok(true) => {}
                Ok(false) => complete = false,
                Err(error) => {
                    complete = false;
                    service_log::error(&format!(
                        "keeping the logs of task {task_id} of run {} failed: {error}",
                        record.id
                    ));
                }
            }
        }
        complete
    }

    /// Record the reports of the tasks in a final state not recorded before.
    fn record_reports(&self, record: &RunRecord) -> Result<()> {
        let _guard = locked(&self.reports_lock);
        for task in &record.workflow.tasks {
            // a command task has the memory of its settings, nothing to learn
            if record.tasks.get(&task.id).copied().is_some_and(is_final)
                && task.task_type != COMMAND
            {
                self.record_task(record, task)?;
            }
        }
        Ok(())
    }

    fn record_task(&self, record: &RunRecord, task: &TaskSpec) -> Result<()> {
        let task_id = &task.id;
        let task_dir = self.store.task_dir(&record.id, task_id);
        let reports_dir = task_dir.join(WORKERS_DIR);
        let marks = task_dir.join(RECORDED_DIR);
        let mut reports: Vec<String> = if reports_dir.is_dir() {
            std::fs::read_dir(&reports_dir)?
                .filter_map(std::result::Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    Path::new(n).extension().is_some_and(|e| e == "json")
                        && n.len() > ".json".len()
                        && !n.starts_with('.')
                })
                .collect()
        } else {
            Vec::new()
        };
        reports.sort();
        // the workers of a split task, an unsplit task by its id (`simrun-exec`)
        let kills: BTreeSet<(String, i64)> = record
            .oom_kills
            .iter()
            .filter(|(w, _)| *w == task_id || is_worker(w, task_id))
            .flat_map(|(w, attempts)| attempts.iter().map(move |a| (w.clone(), *a)))
            .collect();
        if reports.is_empty() && kills.is_empty() {
            return Ok(());
        }
        let task_type = task_type(&self.types, task)?;
        let model = record.sources.first().map_or("", |s| s.name.as_str());
        let key = resource_key(task_type, &task.settings, model);
        let digest = settings_digest(&task.settings);
        let base = task_type.hint.memory_base_gb;
        match std::fs::create_dir(&marks) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error.into()),
            _ => {}
        }
        let touch = |name: &str| std::fs::write(marks.join(name), b"");
        for name in &reports {
            if marks.join(name).exists() {
                continue;
            }
            let bytes = std::fs::read(reports_dir.join(name))?;
            let report = match String::from_utf8(bytes)
                .map_err(|e| e.to_string())
                .and_then(|text| read_report(&text))
            {
                Ok(report) => report,
                Err(error) => {
                    service_log::warning(&format!("report {name} of run {}: {error}", record.id));
                    touch(name)?;
                    continue;
                }
            };
            let oom = is_oom(&report, attempt_of(name), &record.oom_kills);
            self.resources
                .record(&key, &report, base, oom, &record.id, &digest)?;
            touch(name)?;
        }
        let shape = Self::plan_of(record, task_id).and_then(|p| p.get("shape"));
        for (w, attempt) in &kills {
            let mark = format!("{w}-{attempt}.oom");
            let Some(shape) = shape else { continue };
            if reports.contains(&format!("{w}-{attempt}.json")) || marks.join(&mark).exists() {
                continue;
            }
            let report = WorkerReport {
                worker: w.clone(),
                node: String::new(),
                processes: shape.get("processes").and_then(Json::as_u64).unwrap_or(1),
                memory_limit_bytes: shape
                    .get("memory_gb")
                    .and_then(Json::as_f64)
                    .map(|gb| (gb * GIB) as u64),
                ..WorkerReport::default()
            };
            self.resources
                .record(&key, &report, base, true, &record.id, &digest)?;
            touch(&mark)?;
        }
        Ok(())
    }
}
