//! What the service needs of the backend which runs the workflows of its runs,
//! `simrun.service.backend`: the status of a workflow, its failed attempts, the
//! logs and placements of its pods, its name and kind ([`BackendView`]), and the
//! trait [`Backend`] of the local and the cluster backend.
//!
//! The trait has no I/O of its own; an implementation (the local backend of
//! `simrun-backend-local`) runs the processes or talks to a cluster.

use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::config::ClusterConfig;
use crate::manifest::Registry;
use crate::planner::{Node, TaskPlan};
use crate::store::RunRecord;

/// The phases of a workflow or a node which do not change any more.
pub const FINAL_PHASES: [&str; 3] = ["Succeeded", "Failed", "Error"];
/// The phase of a task node whose pod was evicted (or lost) and waits for its retry.
pub const PREEMPTED_PHASE: &str = "Preempted";
/// The phase of a task node whose pod failed of itself and waits for its retry.
pub const RETRYING_PHASE: &str = "Retrying";

/// An attempt of a pod which failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedAttempt {
    /// The number of the attempt, from 0 (`SIMRUN_ATTEMPT`).
    pub attempt: i64,
    /// The exit code of its main container, None without one.
    #[serde(default)]
    pub exit_code: Option<i64>,
    /// Whether the main container was killed by the out of memory killer.
    #[serde(default)]
    pub oom_killed: bool,
}

/// The log of the main container of one pod (one attempt) of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodLog {
    /// The node of the pod in the workflow, e.g. `squares-w0`.
    pub node: String,
    /// The name of the pod.
    pub pod: String,
    /// The log.
    pub text: String,
    /// Whether the pod has terminated, so its log is complete.
    pub done: bool,
}

/// A pod of a run which has not terminated, with its node and requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    /// The backend name of the run.
    pub workflow: String,
    /// The DAG task of the pod: `<task>-w0`, `<task>-extra`, `<task>-merge` or `<task>`.
    pub dag_task: String,
    /// Name of the pod.
    pub pod: String,
    /// The node the pod is bound to, None while it is not.
    pub node: Option<String>,
    /// The phase of the pod.
    pub phase: String,
    /// The cores the pod requests.
    pub cores: f64,
    /// The GiB of memory the pod requests.
    pub memory_gb: f64,
    /// The worker id of the pod (`SIMRUN_WORKER`), None for a pod without one.
    #[serde(default)]
    pub worker: Option<String>,
    /// The attempt of the pod (`SIMRUN_ATTEMPT`), None when unknown.
    #[serde(default)]
    pub attempt: Option<i64>,
}

/// The state of a workflow in the backend; the service decides the state of the
/// run from it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackendStatus {
    /// Phase of the workflow, e.g. `Pending`, `Running`, `Succeeded`.
    pub phase: String,
    /// Phase of every node of the DAG by its name; a node not yet created is missing.
    pub tasks: IndexMap<String, String>,
    /// The attempts of pods which failed, in the order of their number: per worker
    /// id, per task id of an unsplit task and per `<task>-merge` of a merge.
    #[serde(default)]
    pub failed: IndexMap<String, Vec<FailedAttempt>>,
}

/// A failure of a call of the backend.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// The workflow does not exist (any more); `KeyError` of the python backends.
    #[error("unknown workflow {0}")]
    Unknown(String),
    /// The run cannot be submitted, the message is the one of the failed run;
    /// `ValueError` of the python backends.
    #[error("{0}")]
    Invalid(String),
    /// Anything else, e.g. a closed backend or an operation it does not have;
    /// `RuntimeError` of the python backends.
    #[error("{0}")]
    Failed(String),
}

/// Where a backend runs the runs, `BackendKind` of `simrun.service.backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// On this machine.
    Local,
    /// On the servers of a cluster.
    Cluster,
}

/// A backend which runs the runs of a service, `BackendView` of `GET /backends`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendView {
    /// Its name, e.g. `local` or `argo`.
    pub name: String,
    /// Where it runs the runs.
    pub kind: BackendKind,
}

/// A callback of the backend after a change of the status of a run.
pub type Callback = Box<dyn Fn() + Send + Sync>;

/// What the service needs of a cluster, `simrun.service.backend.Backend`.
pub trait Backend: Send + Sync {
    /// The name of the backend, e.g. `local` or `argo` (`GET /backends`).
    fn name(&self) -> &str;

    /// Where the backend runs the runs: on this machine or on a cluster; the
    /// web app offers it beside its own, the browser.
    fn kind(&self) -> BackendKind;

    /// The view of the backend of `GET /backends`.
    fn view(&self) -> BackendView {
        BackendView {
            name: self.name().to_owned(),
            kind: self.kind(),
        }
    }

    /// Whether the runs of the backend are containers: the service resolves the
    /// environment of a run and builds its image.
    fn runs_images(&self) -> bool;

    /// Whether a split task may run as several pods; false plans one pod per
    /// split task, e.g. on one machine.
    fn extra_workers(&self) -> bool;

    /// Submit a run and return the name of its workflow.
    fn submit(
        &self,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        cluster: &ClusterConfig,
    ) -> Result<String, BackendError>;

    /// Register a callback the backend calls when the status of a run changed.
    fn subscribe(&self, callback: Callback);

    /// The status of a workflow; [`BackendError::Unknown`] when it does not exist.
    fn status(&self, name: &str) -> Result<BackendStatus, BackendError>;

    /// Terminate a workflow and its pods.
    fn cancel(&self, name: &str) -> Result<(), BackendError>;

    /// Stop a workflow whose run is decided: pods still pending are removed.
    fn stop(&self, name: &str) -> Result<(), BackendError>;

    /// The logs of the pods of a task of a workflow, oldest first; `tail_lines`
    /// limits each log to its last lines.
    fn logs(
        &self,
        name: &str,
        task_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<PodLog>, BackendError>;

    /// The nodes of the cluster.
    fn nodes(&self) -> Vec<Node>;

    /// The pods of the runs which have not terminated.
    fn placements(&self) -> Vec<Placement>;

    /// Reserve a node for a run.
    fn reserve(&self, node: &str, run_id: &str) -> Result<(), BackendError>;

    /// Release the reservation of a run.
    fn unreserve(&self, node: &str, run_id: &str) -> Result<(), BackendError>;

    /// Build the image of a build context and push it as `reference`.
    fn build_image(&self, context: &Path, reference: &str) -> Result<(), BackendError>;

    /// Whether the registry has the image `reference`; an error when the registry
    /// answers neither found nor not found.
    fn has_image(&self, reference: &str) -> Result<bool, BackendError>;

    /// Refuse new runs, cancel every run and wait for the end of its processes.
    fn close(&self) {}
}
