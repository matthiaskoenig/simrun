//! The submission of a run in the background, `simrun.service.submission`.
//!
//! `POST /runs` validates and plans a run, writes its record `submitting` (with the
//! deterministic name of its workflow and the settings of its tasks,
//! [`Submitter::write_submitting`]) and returns its id at once. The controller then
//! runs [`Submitter::run`] in its pool of submissions
//! ([`Controller::start_submission`]): it records the time the run was ready
//! (`built`, from which the grace of a submission counts), reserves the node of the
//! run and submits its workflow; the run is queued then.
//!
//! The Rust service submits to a backend which runs no images (the local backend):
//! there is no environment to resolve and no image to build, the run keeps the
//! image it was written with. A backend which runs images (the cluster) needs the
//! environments and the builds of phase 6 of the migration and is refused by
//! [`Submitter::new`].
//!
//! A failure lands in the record: the run fails with a message, its node is
//! released and a workflow a failed submission may have created is cancelled. A run
//! cancelled before its workflow is submitted is not submitted; one cancelled while
//! its workflow is submitted has the workflow cancelled; the workflow of one
//! cancelled and deleted meanwhile is cancelled as an orphan.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value as Json, json};
use simrun_core::backend::{Backend, BackendError};
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::Registry;
use simrun_core::pyfmt::repr_str;
use simrun_core::store::{PROVENANCE_FILE, RunRecord, RunState, SETTINGS_FILE, SourceProvenance};
use simrun_core::time::Timestamp;
use simrun_core::workflow::TaskSpec;
use simrun_exec::pyjson;

use crate::controller::{Controller, ControllerError, Job, closed, task_plans};
use crate::index::IndexedRunStore;
use crate::service_log;
use crate::store::{StoreError, write_atomic};

/// A submission which cannot go on; the message is the one of the record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SubmissionError(pub String);

/// The settings of a task as `settings.json` has them: `json.dumps(settings,
/// indent=2)` of the settings as submitted.
pub fn settings_json(task: &TaskSpec) -> String {
    pyjson::dumps_indent(&task.settings_value().to_json(), 2)
}

/// The sources of a run as `provenance.json` has them: `json.dumps([...],
/// indent=2)` of the fields of every source.
pub fn provenance_json(sources: &[SourceProvenance]) -> String {
    let sources: Vec<Json> = sources
        .iter()
        .map(|s| {
            json!({
                "name": s.name,
                "branch": s.branch,
                "commit": s.commit,
                "dirty": s.dirty,
                "changed_files": s.changed_files,
                "diff_sha256": s.diff_sha256,
                "snapshot": s.snapshot,
                "patch": s.patch,
                "path": s.path,
            })
        })
        .collect();
    pyjson::dumps_indent(&Json::Array(sources), 2)
}

/// What a run which ended during its submission still has to undo: the workflow
/// is cancelled and the node released (the submission may have reserved it after
/// the end of the run released it; a release removes only the reservation of its
/// run, so it may be repeated), and the logs kept.
fn undo(current: &RunRecord, record: &RunRecord) -> RunRecord {
    let mut out = current.clone();
    out.pending_cancel = true;
    out.pending_release = current
        .pending_release
        .clone()
        .or_else(|| record.reserve.clone());
    out.pending_logs = true;
    out
}

/// Submits the runs written `submitting`.
pub struct Submitter {
    store: Arc<IndexedRunStore>,
    backend: Arc<dyn Backend>,
    types: Registry,
    controller: Arc<Controller>,
    cluster: ClusterConfig,
    reserve_lock: Mutex<()>,
}

impl std::fmt::Debug for Submitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submitter").finish_non_exhaustive()
    }
}

impl Submitter {
    /// The submitter of a controller (the store, the backend and the types are the
    /// controller's) to a cluster; the controller resumes a lost submission with it.
    ///
    /// # Errors
    ///
    /// A backend which runs images: the Rust service does not resolve the
    /// environments of runs and builds no images yet (phase 6 of the migration).
    pub fn new(
        controller: &Arc<Controller>,
        cluster: ClusterConfig,
    ) -> Result<Arc<Self>, SubmissionError> {
        let backend = Arc::clone(controller.backend());
        if backend.runs_images() {
            return Err(SubmissionError(
                "the Rust service submits only to a backend which runs no images (the local \
                 backend); the environments and the images of a cluster come with phase 6"
                    .to_owned(),
            ));
        }
        let submitter = Arc::new(Self {
            store: Arc::clone(controller.store()),
            backend,
            types: controller.types().clone(),
            controller: Arc::clone(controller),
            cluster,
            reserve_lock: Mutex::new(()),
        });
        controller.set_resume(submitter.job());
        Ok(submitter)
    }

    /// The job of the pool of the controller which submits a run,
    /// [`Submitter::run`]; it does not keep the submitter alive.
    pub fn job(self: &Arc<Self>) -> Job {
        let weak = Arc::downgrade(self);
        Arc::new(move |run_id: &str| match weak.upgrade() {
            Some(submitter) => submitter.run(run_id),
            None => Err("the submitter is gone".to_owned()),
        })
    }

    /// Write the record of a run `submitting`, then the settings and the provenance
    /// of every task, `_Service._write` of the python app.
    ///
    /// The settings are written as submitted, not as the type validates them: the
    /// worker validates them itself. The provenance is the list of the sources of
    /// the run, which a task reads through `SIMRUN_PROVENANCE`.
    pub fn write_submitting(&self, record: &RunRecord) -> io::Result<()> {
        {
            let _guard = self.controller.lock();
            self.store.write(record)?;
        }
        let provenance = provenance_json(&record.sources);
        for task in &record.workflow.tasks {
            let task_dir = self.store.task_dir(&record.id, &task.id);
            std::fs::create_dir_all(&task_dir)?;
            write_atomic(&task_dir.join(SETTINGS_FILE), &settings_json(task))?;
            write_atomic(&task_dir.join(PROVENANCE_FILE), &provenance)?;
        }
        Ok(())
    }

    /// Write a run `submitting` ([`Submitter::write_submitting`]) and start its
    /// submission in the pool of the controller.
    pub fn submit(self: &Arc<Self>, record: &RunRecord) -> Result<(), ControllerError> {
        self.write_submitting(record)?;
        self.controller.start_submission(&record.id, self.job())
    }

    /// Submit a run written `submitting`; a run which is not (any more) is left.
    ///
    /// # Errors
    ///
    /// A record which cannot be read or written; the controller fails the run then.
    pub fn run(&self, run_id: &str) -> Result<(), String> {
        let mut record = match self.store.read(run_id) {
            Ok(record) => record,
            Err(StoreError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        if record.state != RunState::Submitting {
            return Ok(());
        }
        // no environment to resolve and no image to build: the run is ready
        let mut built = record.clone();
        built.built = Some(Timestamp::now());
        if !self
            .controller
            .write_if_unchanged(&record, &built)
            .map_err(|e| e.to_string())?
        {
            service_log::info(&format!(
                "run {run_id} changed while it was built: not submitted"
            ));
            return Ok(());
        }
        record = built;
        if let Some(node) = record.reserve.clone()
            && let Err(error) = self.reserve(&node, run_id)
        {
            self.fail(&record, &error.0);
            return Ok(());
        }
        let plans = task_plans(&record).map_err(|e| e.to_string())?;
        match self
            .backend
            .submit(&record, &plans, &self.types, &self.cluster)
        {
            // the run cannot be built: it fails with the reason
            Err(BackendError::Invalid(message)) => self.fail(&record, &message),
            Err(error) => self.abort(&record, &error),
            Ok(_) => self.submitted(&record).map_err(|e| e.to_string())?,
        }
        Ok(())
    }

    /// Reserve the node of a run, unless another run took it meanwhile.
    fn reserve(&self, node: &str, run_id: &str) -> Result<(), SubmissionError> {
        let _guard = self
            .reserve_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let found = self.backend.nodes().into_iter().find(|n| n.name == node);
        let Some(found) = found else {
            return Err(SubmissionError(format!(
                "unknown node {} to reserve",
                repr_str(node)
            )));
        };
        if let Some(other) = &found.reserved_by
            && other != run_id
        {
            return Err(SubmissionError(format!(
                "node {} is reserved by run {other}",
                repr_str(node)
            )));
        }
        self.backend.reserve(node, run_id).map_err(|error| {
            SubmissionError(format!("reserving node {} failed: {error}", repr_str(node)))
        })
    }

    /// Fail a run whose submission cannot go on; nothing was submitted.
    fn fail(&self, record: &RunRecord, message: &str) {
        service_log::error(&format!(
            "the submission of run {} failed: {message}",
            record.id
        ));
        let mut failed = closed(
            record,
            RunState::Failed,
            &record.tasks,
            Some(message.to_owned()),
        );
        failed.pending_logs = false;
        match self.controller.write_if_unchanged(record, &failed) {
            Ok(true) => self.controller.settle(&record.id),
            Ok(false) => {}
            Err(error) => service_log::error(&format!(
                "writing the failed record of run {} failed: {error}",
                record.id
            )),
        }
    }

    /// Fail a run whose submission of the workflow failed, then settle it. The
    /// workflow may have been created although the submission failed, so it is
    /// cancelled like the node is released, retried by the controller on failure.
    fn abort(&self, record: &RunRecord, error: &BackendError) {
        service_log::error(&format!("submitting run {} failed: {error}", record.id));
        let mut failed = closed(
            record,
            RunState::Failed,
            &record.tasks,
            Some(format!("submitting failed: {error}")),
        );
        failed.pending_cancel = true;
        match self.controller.write_if_unchanged(record, &failed) {
            Ok(true) => self.controller.settle(&record.id),
            // cancelled meanwhile: the cancellation is retried by the controller
            Ok(false) => {
                if let Err(error) = self.cancel_if_pending(record) {
                    service_log::error(&format!(
                        "cancelling the workflow of run {} failed: {error}",
                        record.id
                    ));
                }
            }
            Err(error) => {
                service_log::error(&format!(
                    "writing the failed record of run {} failed: {error}",
                    record.id
                ));
                if let Some(node) = &record.reserve {
                    let _ = self.backend.unreserve(node, &record.id);
                }
            }
        }
    }

    /// Cancel the workflow of a run which ended or was deleted meanwhile.
    fn cancel_if_pending(&self, record: &RunRecord) -> Result<(), ControllerError> {
        let current = {
            let _guard = self.controller.lock();
            let current = match self.store.read(&record.id) {
                Ok(current) => Some(current),
                Err(StoreError::NotFound(_)) => None,
                Err(error) => return Err(error.into()),
            };
            if let Some(current) = &current
                && current.state.ended()
            {
                self.store.write(&undo(current, record))?;
            }
            current
        };
        if current.is_none() {
            self.cancel_orphan(record);
        } else {
            self.controller.settle(&record.id);
        }
        Ok(())
    }

    /// Queue a submitted run, or cancel its workflow when it ended meanwhile.
    fn submitted(&self, record: &RunRecord) -> Result<(), ControllerError> {
        let (current, ended) = {
            let _guard = self.controller.lock();
            match self.store.read(&record.id) {
                Ok(current) => {
                    let ended = current.state.ended();
                    let current = if ended {
                        // cancelled while it was submitted: cancel the workflow
                        undo(&current, record)
                    } else {
                        let mut queued = current;
                        queued.state = RunState::Queued;
                        queued
                    };
                    self.store.write(&current)?;
                    (Some(current), ended)
                }
                Err(StoreError::NotFound(_)) => (None, false),
                Err(error) => return Err(error.into()),
            }
        };
        if current.is_none() {
            self.cancel_orphan(record);
            return Ok(());
        }
        if ended {
            self.controller.settle(&record.id);
        }
        service_log::info(&format!(
            "run {} submitted by {}",
            record.id, record.submitted_by
        ));
        Ok(())
    }

    /// Undo the submission of a run cancelled and deleted while it was submitted:
    /// its workflow is cancelled and its node released; no record is left to retry
    /// either, so both are best effort and logged.
    fn cancel_orphan(&self, record: &RunRecord) {
        service_log::warning(&format!(
            "run {} was cancelled and deleted while it was submitted",
            record.id
        ));
        if let Some(name) = &record.backend_name {
            match self.backend.cancel(name) {
                Ok(()) | Err(BackendError::Unknown(_)) => {}
                Err(error) => service_log::error(&format!(
                    "cancelling the orphan workflow {name} failed: {error}"
                )),
            }
        }
        if let Some(node) = &record.reserve {
            match self.backend.unreserve(node, &record.id) {
                Ok(()) | Err(BackendError::Unknown(_)) => {}
                Err(error) => service_log::error(&format!(
                    "releasing node {node} of the orphan run {} failed: {error}",
                    record.id
                )),
            }
        }
    }
}
