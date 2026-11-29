//! The engine of the service over the real modules: the records with their index
//! ([`IndexedRunStore`]), the learned resources ([`ResourceStore`]), the
//! controller ([`Controller`]) and the background submission ([`Submitter`]),
//! as `_Service` of the python app composes them; and the engine of the local
//! service on the local backend of `simrun-backend-local`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use simrun_backend_local::{Learned, LocalBackend, Options};
use simrun_core::backend::{Backend, PodLog};
use simrun_core::estimate::KeyObservations;
use simrun_core::manifest::Hint;
use simrun_core::planner::ResolvedResources;
use simrun_core::resources::LearnedWork;
use simrun_core::resources::ResourceKey;
use simrun_core::store::RunRecord;
use simrun_core::workflow::ResourceOverride;

use crate::controller::{Controller, ControllerError};
use crate::engine::{CancelError, Engine, IndexedRun, ReadError, RunFilter};
use crate::index::IndexedRunStore;
use crate::local::Started;
use crate::resources::ResourceStore;
use crate::settings::ServiceSettings;
use crate::store::StoreError;
use crate::submission::Submitter;
use crate::task_types::TaskTypes;

/// The engine of the controller of a store on a backend.
pub struct ControllerEngine {
    store: Arc<IndexedRunStore>,
    resources: ResourceStore,
    controller: Arc<Controller>,
    submitter: Arc<Submitter>,
    backend: Arc<dyn Backend>,
}

impl std::fmt::Debug for ControllerEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerEngine").finish_non_exhaustive()
    }
}

impl ControllerEngine {
    /// The engine of the settings on a backend with the task types: the index
    /// rebuilt from the records (the store is the source of truth), the backend
    /// subscribed to wake the controller.
    ///
    /// # Errors
    ///
    /// The index or the store of the resources cannot be opened, or the backend
    /// runs images (which the Rust service does not build yet).
    pub fn new(
        settings: &ServiceSettings,
        backend: Arc<dyn Backend>,
        types: &TaskTypes,
    ) -> Result<Arc<Self>, String> {
        let store = Arc::new(
            IndexedRunStore::new(&settings.store, &settings.db).map_err(|e| e.to_string())?,
        );
        store.rebuild().map_err(|e| e.to_string())?;
        let resources = ResourceStore::open(&settings.db).map_err(|e| e.to_string())?;
        let controller = Controller::new(
            Arc::clone(&store),
            resources.clone(),
            Arc::clone(&backend),
            types.registry().clone(),
        );
        let submitter = Submitter::new(&controller, settings.cluster.clone()).map_err(|e| e.0)?;
        let woken = Arc::downgrade(&controller);
        backend.subscribe(Box::new(move || {
            if let Some(controller) = woken.upgrade() {
                controller.wake();
            }
        }));
        Ok(Arc::new(Self {
            store,
            resources,
            controller,
            submitter,
            backend,
        }))
    }

    /// The controller.
    pub fn controller(&self) -> &Arc<Controller> {
        &self.controller
    }
}

impl Engine for ControllerEngine {
    fn store(&self) -> &Path {
        self.store.root()
    }

    fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    fn read(&self, run_id: &str) -> Result<RunRecord, ReadError> {
        self.store.read(run_id).map_err(|e| match e {
            StoreError::NotFound(_) => ReadError::Unknown(run_id.to_owned()),
            other => ReadError::Failed(other.to_string()),
        })
    }

    fn runs(&self, filter: &RunFilter) -> Result<Vec<IndexedRun>, String> {
        self.store.index().runs(filter).map_err(|e| e.to_string())
    }

    fn any_unended(&self) -> Result<bool, String> {
        self.store.index().any_unended().map_err(|e| e.to_string())
    }

    fn new_run_id(&self) -> String {
        self.store.new_run_id()
    }

    fn with_lock(&self, f: &mut dyn FnMut()) {
        let _guard = self.controller.lock();
        f();
    }

    fn write_record(&self, record: &RunRecord) -> std::io::Result<()> {
        self.store.write(record)
    }

    fn forget(&self, run_id: &str) {
        if let Err(error) = self.store.forget(run_id) {
            crate::service_log::error(&format!(
                "removing run {run_id} from the index failed: {error}"
            ));
        }
    }

    fn start_submission(&self, run_id: &str) {
        if let Err(error) = self
            .controller
            .start_submission(run_id, self.submitter.job())
        {
            crate::service_log::error(&format!(
                "the submission of run {run_id} did not start: {error}"
            ));
        }
    }

    fn cancel(&self, run_id: &str) -> Result<RunRecord, CancelError> {
        self.controller.cancel(run_id).map_err(|e| match e {
            e if e.is_not_found() => CancelError::Unknown(run_id.to_owned()),
            ControllerError::Ended(message) => CancelError::Refused(message),
            other => CancelError::Failed(other.to_string()),
        })
    }

    fn resolve(
        &self,
        key: &ResourceKey,
        hint: &Hint,
        request: Option<&ResourceOverride>,
    ) -> ResolvedResources {
        self.resources
            .resolve(key, hint, request)
            .unwrap_or_else(|error| {
                crate::service_log::error(&format!(
                    "the observations of {} cannot be read: {error}",
                    key.text()
                ));
                simrun_core::resources::resolve(&[], hint, request)
            })
    }

    fn observations_of_model(&self, model: &str) -> Vec<KeyObservations> {
        match self.resources.observations_of_model(model) {
            Ok(found) => found
                .into_iter()
                .map(|(key, observations)| KeyObservations {
                    task_type: key.task_type,
                    variant: key.variant,
                    observations,
                })
                .collect(),
            Err(error) => {
                crate::service_log::error(&format!(
                    "the observations of {model} cannot be read: {error}"
                ));
                Vec::new()
            }
        }
    }

    fn kept_logs(&self, task_dir: &Path, tail_lines: Option<usize>) -> Option<Vec<PodLog>> {
        crate::logs::read_kept(task_dir, tail_lines).unwrap_or_else(|error| {
            crate::service_log::warning(&format!(
                "the kept logs of {}: {error}",
                task_dir.display()
            ));
            None
        })
    }

    fn recover(&self) -> Result<(), String> {
        self.controller.recover().map_err(|e| e.to_string())
    }

    fn reconcile(&self) -> Result<(), String> {
        self.controller.reconcile().map_err(|e| e.to_string())
    }

    fn wait_for_wake(&self, timeout_s: f64) {
        self.controller
            .wait_for_wake(Duration::from_secs_f64(timeout_s));
    }

    fn wake(&self) {
        self.controller.wake();
    }

    fn close(&self) {
        // the submissions stop first, as the lifespan of the python app closes the
        // controller before the local service closes its backend
        self.controller.close();
        self.backend.close();
    }
}

/// The engine of the local service of a directory: the controller on the local
/// backend, whose processes run in `.simrun/scratch` with the python of the
/// service; the orphans of a service before are killed first.
///
/// # Errors
///
/// See [`ControllerEngine::new`].
pub fn local_engine(
    settings: &ServiceSettings,
    directory: &Path,
    python: Option<&str>,
    types: &TaskTypes,
) -> Result<Started, String> {
    let mut options = Options::new(&settings.store, directory.join("scratch"));
    if let Some(python) = python {
        options.python = Some(PathBuf::from(python));
    }
    // the waiting tasks share the cores by the work their keys took before
    let resources = ResourceStore::open(&settings.db).map_err(|e| e.to_string())?;
    options.learned = Some(Learned(Arc::new(move |key, settings| {
        let digest = crate::resources::settings_digest(settings);
        resources.work(key, &digest).unwrap_or_else(|error| {
            crate::service_log::warning(&format!("the work of {key:?}: {error}"));
            LearnedWork::default()
        })
    })));
    let backend = Arc::new(LocalBackend::new(options));
    let killed = backend.kill_orphans();
    let engine = ControllerEngine::new(settings, backend, types)?;
    Ok(Started { engine, killed })
}
