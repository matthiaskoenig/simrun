//! An engine of the tests of the routes: records in a store directory, the index
//! a scan of it, a backend of one node which runs nothing, and the calls of the
//! controller recorded.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use indexmap::IndexMap;
use simrun_core::backend::{
    Backend, BackendError, BackendKind, BackendStatus, Callback, Placement, PodLog,
};
use simrun_core::config::ClusterConfig;
use simrun_core::estimate::KeyObservations;
use simrun_core::manifest::{Hint, Registry};
use simrun_core::planner::{Node, ResolvedResources, TaskPlan};
use simrun_core::resources::ResourceKey;
use simrun_core::store::{RunRecord, RunState};
use simrun_core::time::Timestamp;
use simrun_core::workflow::ResourceOverride;

use crate::engine::{CancelError, Engine, IndexedRun, ReadError, RunFilter, run_dir};

/// A backend of one node without images and extra workers, which runs nothing.
#[derive(Debug, Default)]
pub struct NullBackend {
    /// The placements it answers.
    pub placements: Mutex<Vec<Placement>>,
    /// The logs it answers.
    pub logs: Mutex<Vec<PodLog>>,
}

impl Backend for NullBackend {
    fn name(&self) -> &'static str {
        "null"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }
    fn runs_images(&self) -> bool {
        false
    }
    fn extra_workers(&self) -> bool {
        false
    }
    fn submit(
        &self,
        record: &RunRecord,
        _: &IndexMap<String, TaskPlan>,
        _: &Registry,
        _: &ClusterConfig,
    ) -> Result<String, BackendError> {
        Ok(record.backend_name.clone().unwrap_or_default())
    }
    fn subscribe(&self, _: Callback) {}
    fn status(&self, name: &str) -> Result<BackendStatus, BackendError> {
        Err(BackendError::Unknown(name.to_owned()))
    }
    fn cancel(&self, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    fn stop(&self, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    fn logs(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<PodLog>, BackendError> {
        Ok(self.logs.lock().unwrap().clone())
    }
    fn nodes(&self) -> Vec<Node> {
        vec![Node::new("machine", 8, 16.0)]
    }
    fn placements(&self) -> Vec<Placement> {
        self.placements.lock().unwrap().clone()
    }
    fn reserve(&self, _: &str, _: &str) -> Result<(), BackendError> {
        Err(BackendError::Failed("no reservations".to_owned()))
    }
    fn unreserve(&self, _: &str, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    fn build_image(&self, _: &Path, _: &str) -> Result<(), BackendError> {
        Err(BackendError::Failed("no images".to_owned()))
    }
    fn has_image(&self, _: &str) -> Result<bool, BackendError> {
        Ok(false)
    }
}

/// The engine of the tests.
#[derive(Debug)]
pub struct FakeEngine {
    root: PathBuf,
    /// The backend.
    pub backend: NullBackend,
    lock: Mutex<()>,
    /// The runs whose submission was started.
    pub submitted: Mutex<Vec<String>>,
    counter: Mutex<u32>,
}

impl FakeEngine {
    /// An engine of a store directory.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            backend: NullBackend::default(),
            lock: Mutex::new(()),
            submitted: Mutex::new(Vec::new()),
            counter: Mutex::new(0),
        }
    }

    /// Change the record of a run.
    pub fn change(&self, run_id: &str, change: impl FnOnce(&mut RunRecord)) {
        let mut record = self.read(run_id).unwrap();
        change(&mut record);
        self.write_record(&record).unwrap();
    }
}

impl Engine for FakeEngine {
    fn store(&self) -> &Path {
        &self.root
    }
    fn backend(&self) -> &dyn Backend {
        &self.backend
    }
    fn read(&self, run_id: &str) -> Result<RunRecord, ReadError> {
        let path = run_dir(&self.root, run_id).join("run.json");
        let text =
            std::fs::read_to_string(path).map_err(|_| ReadError::Unknown(run_id.to_owned()))?;
        RunRecord::from_json(&text).map_err(|e| ReadError::Failed(e.to_string()))
    }
    fn runs(&self, filter: &RunFilter) -> Result<Vec<IndexedRun>, String> {
        let mut ids: Vec<String> = std::fs::read_dir(self.root.join("runs"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| !n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        Ok(ids
            .iter()
            .filter_map(|id| self.read(id).ok())
            .filter(|r| {
                filter
                    .group
                    .as_ref()
                    .is_none_or(|g| r.group.as_ref() == Some(g))
                    && filter.owner.as_ref().is_none_or(|o| &r.owner == o)
                    && filter
                        .agent
                        .as_ref()
                        .is_none_or(|a| r.agent.as_ref() == Some(a))
                    && filter.state.is_none_or(|s| r.state == s)
            })
            .map(|r| IndexedRun {
                summary: r.summary(),
                owner: r.owner.clone(),
                workflow: r.workflow.name.clone(),
                pending: r.pending_release.is_some() || r.pending_cancel,
                snapshots: r.sources.iter().map(|s| s.snapshot.clone()).collect(),
            })
            .collect())
    }
    fn any_unended(&self) -> Result<bool, String> {
        Ok(self
            .runs(&RunFilter::default())?
            .iter()
            .any(|r| !r.summary.state.ended()))
    }
    fn new_run_id(&self) -> String {
        let mut counter = self.counter.lock().unwrap();
        *counter += 1;
        format!("{}-{:06x}", Timestamp::now().compact_utc(), *counter)
    }
    fn with_lock(&self, f: &mut dyn FnMut()) {
        let _guard = self.lock.lock().unwrap();
        f();
    }
    fn write_record(&self, record: &RunRecord) -> std::io::Result<()> {
        let dir = run_dir(&self.root, &record.id);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("run.json"), record.to_json())
    }
    fn forget(&self, _: &str) {}
    fn start_submission(&self, run_id: &str) {
        self.submitted.lock().unwrap().push(run_id.to_owned());
        self.change(run_id, |r| r.state = RunState::Queued);
    }
    fn cancel(&self, run_id: &str) -> Result<RunRecord, CancelError> {
        let mut record = self
            .read(run_id)
            .map_err(|_| CancelError::Unknown(run_id.to_owned()))?;
        if record.state.ended() {
            return Err(CancelError::Refused(format!(
                "run {run_id} is {}",
                record.state.as_str()
            )));
        }
        record.state = RunState::Cancelled;
        record.finished = Some(Timestamp::now());
        self.write_record(&record)
            .map_err(|e| CancelError::Failed(e.to_string()))?;
        Ok(record)
    }
    fn resolve(
        &self,
        _: &ResourceKey,
        hint: &Hint,
        request: Option<&ResourceOverride>,
    ) -> ResolvedResources {
        simrun_core::resources::resolve(&[], hint, request)
    }
    fn observations_of_model(&self, _: &str) -> Vec<KeyObservations> {
        Vec::new()
    }
    fn kept_logs(&self, task_dir: &Path, _: Option<usize>) -> Option<Vec<PodLog>> {
        let text = std::fs::read_to_string(task_dir.join("logs").join("kept.log")).ok()?;
        Some(vec![PodLog {
            node: "squares-w0".to_owned(),
            pod: "p".to_owned(),
            text,
            done: true,
        }])
    }
    fn recover(&self) -> Result<(), String> {
        Ok(())
    }
    fn reconcile(&self) -> Result<(), String> {
        Ok(())
    }
    fn wait_for_wake(&self, timeout_s: f64) {
        std::thread::sleep(std::time::Duration::from_secs_f64(timeout_s.min(0.05)));
    }
    fn wake(&self) {}
    fn close(&self) {}
}
