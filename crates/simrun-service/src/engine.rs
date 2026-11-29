//! What the routes need of the records, the index, the controller and the learned
//! resources: the [`Engine`] of the service.
//!
//! The routes are written against this trait, so the HTTP API does not depend on
//! how the controller and the index are made (the controller of
//! `simrun-service::controller` over the local backend in the local service, a
//! fake in the tests of the routes). The store stays the source of truth: a
//! record is written under the record lock of the controller and then indexed,
//! and the engine keeps no state of a run in memory.

use std::path::{Path, PathBuf};

use simrun_core::backend::{Backend, PodLog};
use simrun_core::estimate::KeyObservations;
use simrun_core::manifest::Hint;
use simrun_core::planner::ResolvedResources;
use simrun_core::resources::ResourceKey;
use simrun_core::store::{RunRecord, RunState, RunSummary};
use simrun_core::workflow::ResourceOverride;

/// A run as the index has it.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedRun {
    /// Its summary.
    pub summary: RunSummary,
    /// Its owner.
    pub owner: String,
    /// The name of its workflow.
    pub workflow: String,
    /// Whether a release of its node or a cancellation of its workflow is pending.
    pub pending: bool,
    /// The snapshots of its sources, relative to the store.
    pub snapshots: Vec<String>,
}

/// The filters of a listing of the runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFilter {
    /// Only the runs of this group.
    pub group: Option<String>,
    /// Only the runs of this owner.
    pub owner: Option<String>,
    /// Only the runs of this agent.
    pub agent: Option<String>,
    /// Only the runs in this state.
    pub state: Option<RunState>,
}

/// Why a record is not read.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The run does not exist; `KeyError` of the python store.
    #[error("unknown run {0}")]
    Unknown(String),
    /// The record cannot be read.
    #[error("{0}")]
    Failed(String),
}

/// Why a run is not cancelled.
#[derive(Debug, thiserror::Error)]
pub enum CancelError {
    /// The run does not exist: a 404.
    #[error("unknown run {0}")]
    Unknown(String),
    /// The run cannot be cancelled, e.g. it has ended: a 409 with the message.
    #[error("{0}")]
    Refused(String),
    /// Anything else: a 500.
    #[error("{0}")]
    Failed(String),
}

/// The records, the index, the controller and the learned resources of a service.
pub trait Engine: Send + Sync + 'static {
    /// The root of the run store.
    fn store(&self) -> &Path;

    /// The backend the runs run on.
    fn backend(&self) -> &dyn Backend;

    /// The record of a run.
    fn read(&self, run_id: &str) -> Result<RunRecord, ReadError>;

    /// The runs of the index which match the filter, sorted by id.
    fn runs(&self, filter: &RunFilter) -> Result<Vec<IndexedRun>, String>;

    /// Whether a run of the index has not ended.
    fn any_unended(&self) -> Result<bool, String>;

    /// A new run id.
    fn new_run_id(&self) -> String;

    /// Run `f` under the lock of the record writes of the controller.
    fn with_lock(&self, f: &mut dyn FnMut());

    /// Write a record and index it; the caller holds the lock.
    fn write_record(&self, record: &RunRecord) -> std::io::Result<()>;

    /// Remove a run from the index, once it was moved out of the runs; the
    /// caller holds the lock.
    fn forget(&self, run_id: &str);

    /// Start the background submission of a run written `submitting`.
    fn start_submission(&self, run_id: &str);

    /// Cancel a run.
    fn cancel(&self, run_id: &str) -> Result<RunRecord, CancelError>;

    /// The resources of a key from its observations, the hint and the request.
    fn resolve(
        &self,
        key: &ResourceKey,
        hint: &Hint,
        request: Option<&ResourceOverride>,
    ) -> ResolvedResources;

    /// The observations of every key of a model.
    fn observations_of_model(&self, model: &str) -> Vec<KeyObservations>;

    /// The logs of a task kept in its directory, None when they are not kept.
    fn kept_logs(&self, task_dir: &Path, tail_lines: Option<usize>) -> Option<Vec<PodLog>>;

    /// Recover the runs of a service before, at its start.
    fn recover(&self) -> Result<(), String>;

    /// Reconcile the records of the live runs with the backend.
    fn reconcile(&self) -> Result<(), String>;

    /// Wait until a change of the backend wakes the controller, at most
    /// `timeout_s` seconds.
    fn wait_for_wake(&self, timeout_s: f64);

    /// Wake the controller.
    fn wake(&self);

    /// Stop the submissions and the backend at the end of the service.
    fn close(&self);
}

/// The directory of a run in a store.
pub fn run_dir(store: &Path, run_id: &str) -> PathBuf {
    store.join(simrun_core::store::run_dir(run_id))
}
