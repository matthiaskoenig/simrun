//! A backend in memory for the tests of the service, advanced by the test,
//! `simrun.testing.FakeBackend`, with the nodes and the task types of the tests.
//!
//! A submitted workflow is `Pending` without nodes. [`FakeBackend::start`] sets
//! every node running, [`FakeBackend::finish`] every node succeeded,
//! [`FakeBackend::fail`] and [`FakeBackend::set_node`] one node,
//! [`FakeBackend::fail_attempt`] and [`FakeBackend::oom_kill`] fail attempts of a
//! pod; `finish_after` finishes a workflow that many seconds after its
//! submission. The attempts of a pod are numbered from 0 in the order they fail. A
//! coordinator which merges and succeeds writes the marker of a merge into the
//! output of its task in `store`, as the harness does, unless `merges` is false
//! (the harness of simrun 0.1.0). The calls which change the cluster are recorded
//! in [`FakeBackend::calls`]. The overrides of the python tests (a subclass which
//! fails a call, a test which wraps `submit`) are the hooks and the failures of
//! [`FakeBackend::hooks`].
//!
//! The nodes of the workflow are the ones Argo names: `<task>` of an unsplit task,
//! `<task>-w0`, `<task>-extra(<i>:<i + 1>)` for every further pod and
//! `<task>-merge` unless the coordinator merges.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use indexmap::IndexMap;
use serde_json::Value as Json;
use simrun_core::backend::{
    Backend, BackendError, BackendKind, BackendStatus, Callback, FINAL_PHASES, FailedAttempt,
    Placement, PodLog,
};
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::{Node, TaskPlan};
use simrun_core::store::RunRecord;
use simrun_exec::worker::MERGED_MARKER;

/// The nodes of the tests of the planner: one large server and eleven small ones.
pub fn test_nodes() -> Vec<Node> {
    let mut nodes = vec![Node::new("srv-01", 104, 1000.0)];
    nodes.extend((2..13).map(|i| Node::new(&format!("srv-{i:02}"), 40, 188.0)));
    nodes
}

/// The task types of the tests of the service (`tests/conftest.py`): `command`,
/// `demo.squares`, `demo.report` (an unsplit plugin type whose command runs
/// through `simrun-exec`) and `demo.subset` (a split type whose cost depends on
/// the setting `subset`).
///
/// # Panics
///
/// Never: the manifests are valid.
pub fn test_types() -> Registry {
    let mut registry = Registry::builtin();
    let squares = serde_json::to_value(registry.get("demo.squares").expect("demo.squares"))
        .expect("a manifest serializes");
    let mut subset = squares.clone();
    subset["name"] = "demo.subset".into();
    subset["cost_setting"] = "subset".into();
    subset["settings"]["properties"]["subset"] =
        serde_json::json!({"default": "all", "title": "Subset", "type": "string"});
    subset["settings"]["title"] = "SubsetSettings".into();
    let report = serde_json::json!({
        "format": "simrun.task-type/1",
        "name": "demo.report",
        "description": "",
        "settings": {
            "properties": {"title": {"default": "report", "title": "Title", "type": "string"}},
            "title": "ReportSettings",
            "type": "object"
        },
        "inputs": [],
        "outputs": [],
        "hint": {"memory_base_gb": 0.5, "memory_per_worker_gb": 1.0, "scratch_gb": 0.0, "gpus": 0},
        "checkpoints": false,
        "uses_cores": false,
        "cost_setting": null,
        "image": null,
        "pod": "harness",
        "splittable": false,
        "implementations": [
            {"kind": "command", "run": ["report", "--settings", "{settings}", "--out", "{out}"]}
        ]
    });
    for manifest in [subset, report] {
        registry
            .add(Manifest::from_json(manifest).expect("a test manifest is valid"))
            .expect("the names of the test types are distinct");
    }
    registry
}

/// The names of the nodes of the workflow of a run, as Argo names them.
pub fn dag_nodes(
    record: &RunRecord,
    plans: &IndexMap<String, TaskPlan>,
    types: &Registry,
) -> Vec<String> {
    let mut names = Vec::new();
    let order = record
        .workflow
        .order()
        .unwrap_or_else(|_| record.workflow.tasks.iter().collect());
    for task in order {
        let splittable = types.get(&task.task_type).is_some_and(|t| t.splittable);
        let Some(plan) = plans.get(&task.id).filter(|_| splittable) else {
            names.push(task.id.clone());
            continue;
        };
        names.push(format!("{}-w0", task.id));
        for index in 0..plan.pods - 1 {
            names.push(format!("{}-extra({index}:{})", task.id, index + 1));
        }
        if !plan.coordinator_merges {
            names.push(format!("{}-merge", task.id));
        }
    }
    names
}

/// A call of the backend which changes the cluster, as the fake records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `submit` of a workflow.
    Submit(String),
    /// `cancel` of a workflow.
    Cancel(String),
    /// `stop` of a workflow.
    Stop(String),
    /// `logs` of a task of a workflow.
    Logs(String, String),
    /// `reserve` of a node for a run.
    Reserve(String, String),
    /// `unreserve` of a node for a run.
    Unreserve(String, String),
    /// `build_image` of a reference with the files of the context.
    BuildImage(String, Vec<String>),
}

impl Call {
    /// The name of the call, `submit`, `cancel`, ...
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Submit(_) => "submit",
            Self::Cancel(_) => "cancel",
            Self::Stop(_) => "stop",
            Self::Logs(..) => "logs",
            Self::Reserve(..) => "reserve",
            Self::Unreserve(..) => "unreserve",
            Self::BuildImage(..) => "build_image",
        }
    }
}

/// A hook of a call, called before the fake does it.
pub type Hook = Arc<dyn Fn(&RunRecord) + Send + Sync>;
/// A hook of a reservation, called with the node and the run before it.
pub type ReserveHook = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// A hook of a build, called with the reference of the image before it.
pub type BuildHook = Arc<dyn Fn(&str) + Send + Sync>;

/// What the tests change of the behaviour of the fake.
#[derive(Default)]
pub struct Hooks {
    /// Called with the record before a submission, e.g. to cancel the run.
    pub before_submit: Option<Hook>,
    /// Called after the workflow was created by a submission, which then fails
    /// with its error (a submission which created the workflow and timed out).
    pub submit_error: Option<BackendError>,
    /// Called with the node and the run before a reservation.
    pub before_reserve: Option<ReserveHook>,
    /// The error of every release, e.g. an API which is down.
    pub unreserve_error: Option<BackendError>,
    /// The error of every cancellation.
    pub cancel_error: Option<BackendError>,
    /// Called with the reference before a build, e.g. to wait until the test
    /// releases it (a slow build).
    pub before_build: Option<BuildHook>,
    /// The error of every build after its hook, e.g. `BuildKit` which is down.
    pub build_error: Option<BackendError>,
    /// The error of every question whether the registry has an image, e.g. a
    /// registry which answers 401.
    pub has_image_error: Option<BackendError>,
}

#[derive(Default)]
struct State {
    nodes: IndexMap<String, Node>,
    images: BTreeSet<String>,
    workflows: IndexMap<String, Vec<String>>,
    status: IndexMap<String, BackendStatus>,
    submitted: IndexMap<String, Instant>,
    placed: Vec<Placement>,
    merging: IndexMap<String, IndexMap<String, PathBuf>>,
    calls: Vec<Call>,
    pod_logs: IndexMap<(String, String), Vec<PodLog>>,
    subscribed: usize,
    callbacks: Vec<Arc<Callback>>,
    store: Option<PathBuf>,
    merges: bool,
    runs_images: bool,
    extra_workers: bool,
    kind: Option<BackendKind>,
    finish_after: Option<f64>,
    hooks: Hooks,
}

/// A backend whose workflows change only when the test says so.
pub struct FakeBackend {
    state: Mutex<State>,
}

impl std::fmt::Debug for FakeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeBackend").finish_non_exhaustive()
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new(test_nodes())
    }
}

fn unknown(name: &str) -> BackendError {
    BackendError::Unknown(name.to_owned())
}

impl FakeBackend {
    /// A backend of nodes, which runs no images and runs extra workers.
    pub fn new(nodes: Vec<Node>) -> Self {
        let state = State {
            nodes: nodes.into_iter().map(|n| (n.name.clone(), n)).collect(),
            merges: true,
            extra_workers: true,
            ..State::default()
        };
        Self {
            state: Mutex::new(state),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Set the store where a coordinator which merges writes the marker of its merge.
    pub fn set_store(&self, store: &Path) {
        self.state().store = Some(store.to_owned());
    }

    /// Whether a coordinator which merges writes the marker.
    pub fn set_merges(&self, merges: bool) {
        self.state().merges = merges;
    }

    /// Whether the backend runs images (`runs_images`).
    pub fn set_runs_images(&self, runs_images: bool) {
        self.state().runs_images = runs_images;
    }

    /// Where the backend runs the runs (`kind`), a cluster by default.
    pub fn set_kind(&self, kind: BackendKind) {
        self.state().kind = Some(kind);
    }

    /// Whether a split task may run as several pods (`extra_workers`).
    pub fn set_extra_workers(&self, extra_workers: bool) {
        self.state().extra_workers = extra_workers;
    }

    /// Finish a workflow that many seconds after its submission.
    pub fn set_finish_after(&self, seconds: Option<f64>) {
        self.state().finish_after = seconds;
    }

    /// Change the hooks of the backend.
    pub fn hooks(&self, change: impl FnOnce(&mut Hooks)) {
        change(&mut self.state().hooks);
    }

    /// The calls which changed the cluster, in their order.
    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    /// The calls without the reads of logs.
    pub fn changes(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| !matches!(c, Call::Logs(..)))
            .collect()
    }

    /// The names of the submitted workflows with their nodes.
    pub fn workflows(&self) -> IndexMap<String, Vec<String>> {
        self.state().workflows.clone()
    }

    /// The number of callbacks registered with `subscribe`.
    pub fn subscribed(&self) -> usize {
        self.state().subscribed
    }

    /// Call the callbacks registered with `subscribe`, as a backend after a change.
    pub fn notify(&self) {
        let callbacks = self.state().callbacks.clone();
        for callback in callbacks {
            callback();
        }
    }

    /// Add an image to the registry.
    pub fn add_image(&self, reference: &str) {
        self.state().images.insert(reference.to_owned());
    }

    fn set_all(state: &mut State, name: &str, phase: &str) {
        let nodes = state.workflows.get(name).cloned().unwrap_or_default();
        if let Some(status) = state.status.get_mut(name) {
            phase.clone_into(&mut status.phase);
            status.tasks = nodes
                .iter()
                .map(|n| (n.clone(), phase.to_owned()))
                .collect();
        }
        for node in &nodes {
            Self::merged(state, name, node, phase);
        }
    }

    /// Write the marker of a merge of a coordinator which merges and succeeded.
    fn merged(state: &State, name: &str, node: &str, phase: &str) {
        let Some(out) = state.merging.get(name).and_then(|m| m.get(node)) else {
            return;
        };
        let (Some(store), true) = (&state.store, phase == "Succeeded") else {
            return;
        };
        if state.merges {
            let dir = store.join(out);
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(MERGED_MARKER), b"");
        }
    }

    /// Set every node of a workflow running.
    pub fn start(&self, name: &str) {
        Self::set_all(&mut self.state(), name, "Running");
    }

    /// Let every node of a workflow succeed.
    pub fn finish(&self, name: &str) {
        Self::set_all(&mut self.state(), name, "Succeeded");
    }

    /// Set the phase of one node.
    pub fn set_node(&self, name: &str, node: &str, phase: &str) {
        let mut state = self.state();
        if let Some(status) = state.status.get_mut(name) {
            status.tasks.insert(node.to_owned(), phase.to_owned());
        }
        Self::merged(&state, name, node, phase);
    }

    /// Fail a node, given by its name or by a task id (its coordinator `-w0`).
    pub fn fail(&self, name: &str, node: &str) {
        let mut state = self.state();
        let nodes = state.workflows.get(name).cloned().unwrap_or_default();
        let target = if nodes.iter().any(|n| n == node) {
            node.to_owned()
        } else {
            format!("{node}-w0")
        };
        if let Some(status) = state.status.get_mut(name) {
            status.tasks.insert(target, "Failed".to_owned());
        }
    }

    /// Remove a workflow, as its time to live does.
    pub fn delete(&self, name: &str) {
        self.state().status.shift_remove(name);
    }

    /// Fail the next attempt of a pod of a worker, merge or unsplit task.
    pub fn fail_attempt(&self, name: &str, worker: &str, exit_code: Option<i64>, oom_killed: bool) {
        let mut state = self.state();
        if let Some(status) = state.status.get_mut(name) {
            let attempts = status.failed.entry(worker.to_owned()).or_default();
            attempts.push(FailedAttempt {
                attempt: attempts.len() as i64,
                exit_code,
                oom_killed,
            });
        }
    }

    /// Let the next attempts of a pod be killed by the out of memory killer.
    pub fn oom_kill(&self, name: &str, worker: &str, count: usize) {
        for _ in 0..count {
            self.fail_attempt(name, worker, Some(137), true);
        }
    }

    /// Add the log of a pod of a task, the pod named `<workflow>-<node>`.
    pub fn add_log(&self, name: &str, task_id: &str, node: &str, text: &str, done: bool) {
        let pod = PodLog {
            node: node.to_owned(),
            pod: format!("{name}-{node}"),
            text: text.to_owned(),
            done,
        };
        self.state()
            .pod_logs
            .entry((name.to_owned(), task_id.to_owned()))
            .or_default()
            .push(pod);
    }

    /// Place a pod, listed by `placements` until its workflow has ended; a
    /// placement of a pod placed before replaces it.
    pub fn place(&self, placement: Placement) {
        let mut state = self.state();
        state.placed.retain(|p| p.pod != placement.pod);
        state.placed.push(placement);
    }
}

impl Backend for FakeBackend {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn kind(&self) -> BackendKind {
        self.state().kind.unwrap_or(BackendKind::Cluster)
    }

    fn runs_images(&self) -> bool {
        self.state().runs_images
    }

    fn extra_workers(&self) -> bool {
        self.state().extra_workers
    }

    /// Accept the workflow of a run, pending without nodes; one which exists is kept.
    fn submit(
        &self,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        _cluster: &ClusterConfig,
    ) -> Result<String, BackendError> {
        let hook = self.state().hooks.before_submit.clone();
        if let Some(hook) = hook {
            hook(record);
        }
        let name = format!("simrun-{}", record.id);
        let mut state = self.state();
        if !state.workflows.contains_key(&name) {
            state
                .workflows
                .insert(name.clone(), dag_nodes(record, plans, types));
            let merging = record
                .workflow
                .tasks
                .iter()
                .filter(|t| {
                    types.get(&t.task_type).is_some_and(|t| t.splittable)
                        && plans.get(&t.id).is_some_and(|p| p.coordinator_merges)
                })
                .map(|t| {
                    let out = Path::new("runs")
                        .join(&record.id)
                        .join("tasks")
                        .join(&t.id)
                        .join("out");
                    (format!("{}-w0", t.id), out)
                })
                .collect();
            state.merging.insert(name.clone(), merging);
            state.status.insert(
                name.clone(),
                BackendStatus {
                    phase: "Pending".to_owned(),
                    ..BackendStatus::default()
                },
            );
            state.submitted.insert(name.clone(), Instant::now());
        }
        state.calls.push(Call::Submit(name.clone()));
        if let Some(error) = state.hooks.submit_error.clone() {
            return Err(error);
        }
        Ok(name)
    }

    fn subscribe(&self, callback: Callback) {
        let mut state = self.state();
        state.subscribed += 1;
        state.callbacks.push(Arc::new(callback));
    }

    /// The status of a workflow; [`BackendError::Unknown`] for an unknown one.
    fn status(&self, name: &str) -> Result<BackendStatus, BackendError> {
        let mut state = self.state();
        let submitted = *state.submitted.get(name).ok_or_else(|| unknown(name))?;
        let phase = state
            .status
            .get(name)
            .ok_or_else(|| unknown(name))?
            .phase
            .clone();
        if let Some(after) = state.finish_after
            && submitted.elapsed().as_secs_f64() >= after
            && !FINAL_PHASES.contains(&phase.as_str())
        {
            Self::set_all(&mut state, name, "Succeeded");
        }
        Ok(state.status[name].clone())
    }

    fn cancel(&self, name: &str) -> Result<(), BackendError> {
        let mut state = self.state();
        if let Some(error) = state.hooks.cancel_error.clone() {
            return Err(error);
        }
        state.calls.push(Call::Cancel(name.to_owned()));
        let status = state.status.get_mut(name).ok_or_else(|| unknown(name))?;
        "Failed".clone_into(&mut status.phase);
        Ok(())
    }

    fn stop(&self, name: &str) -> Result<(), BackendError> {
        let mut state = self.state();
        state.calls.push(Call::Stop(name.to_owned()));
        let status = state.status.get_mut(name).ok_or_else(|| unknown(name))?;
        "Failed".clone_into(&mut status.phase);
        Ok(())
    }

    /// The logs added with `add_log`, the last `tail_lines` lines of each.
    fn logs(
        &self,
        name: &str,
        task_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<PodLog>, BackendError> {
        let mut state = self.state();
        state
            .calls
            .push(Call::Logs(name.to_owned(), task_id.to_owned()));
        let logs = state
            .pod_logs
            .get(&(name.to_owned(), task_id.to_owned()))
            .cloned()
            .unwrap_or_default();
        let Some(tail) = tail_lines else {
            return Ok(logs);
        };
        Ok(logs
            .into_iter()
            .map(|mut log| {
                let lines: Vec<&str> = log.text.split_inclusive('\n').collect();
                log.text = lines[lines.len().saturating_sub(tail)..].concat();
                log
            })
            .collect())
    }

    fn nodes(&self) -> Vec<Node> {
        self.state().nodes.values().cloned().collect()
    }

    fn placements(&self) -> Vec<Placement> {
        let state = self.state();
        state
            .placed
            .iter()
            .filter(|p| {
                state
                    .status
                    .get(&p.workflow)
                    .is_some_and(|s| !FINAL_PHASES.contains(&s.phase.as_str()))
            })
            .cloned()
            .collect()
    }

    /// Reserve a node; [`BackendError::Unknown`] for an unknown one.
    fn reserve(&self, node: &str, run_id: &str) -> Result<(), BackendError> {
        let hook = self.state().hooks.before_reserve.clone();
        if let Some(hook) = hook {
            hook(node, run_id);
        }
        let mut state = self.state();
        let found = state.nodes.get_mut(node).ok_or_else(|| unknown(node))?;
        found.reserved_by = Some(run_id.to_owned());
        state
            .calls
            .push(Call::Reserve(node.to_owned(), run_id.to_owned()));
        Ok(())
    }

    /// Release a node reserved by the run; [`BackendError::Unknown`] for an
    /// unknown node.
    fn unreserve(&self, node: &str, run_id: &str) -> Result<(), BackendError> {
        let mut state = self.state();
        if let Some(error) = state.hooks.unreserve_error.clone() {
            return Err(error);
        }
        state
            .calls
            .push(Call::Unreserve(node.to_owned(), run_id.to_owned()));
        let found = state.nodes.get_mut(node).ok_or_else(|| unknown(node))?;
        if found.reserved_by.as_deref() == Some(run_id) {
            found.reserved_by = None;
        }
        Ok(())
    }

    /// Record the build and add the image to the registry.
    fn build_image(&self, context: &Path, reference: &str) -> Result<(), BackendError> {
        let hook = self.state().hooks.before_build.clone();
        if let Some(hook) = hook {
            hook(reference);
        }
        if let Some(error) = self.state().hooks.build_error.clone() {
            return Err(error);
        }
        let mut files: Vec<String> = std::fs::read_dir(context)
            .map_err(|e| BackendError::Failed(e.to_string()))?
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        let mut state = self.state();
        state
            .calls
            .push(Call::BuildImage(reference.to_owned(), files));
        state.images.insert(reference.to_owned());
        Ok(())
    }

    /// Whether the image was given or built.
    fn has_image(&self, reference: &str) -> Result<bool, BackendError> {
        let state = self.state();
        match &state.hooks.has_image_error {
            Some(error) => Err(error.clone()),
            None => Ok(state.images.contains(reference)),
        }
    }
}

/// The value of a field of a plan, for the checks of the tests.
pub fn plan_field<'a>(record: &'a RunRecord, task_id: &str, field: &str) -> Option<&'a Json> {
    record.plans.get(task_id).and_then(|p| p.get(field))
}
