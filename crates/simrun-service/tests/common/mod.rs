//! The service of the tests: the store, the index, the resources, the controller
//! and the submitter on a [`FakeBackend`], and `submit`, which plans and writes a
//! run as `POST /runs` of the python app does (`tests/conftest.py` `Service`).

#![allow(dead_code, missing_docs)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_core::config::ClusterConfig;
use simrun_core::planner::{Node, plan_task};
use simrun_core::resources::resource_key;
use simrun_core::store::{RunRecord, RunState, SourceProvenance, TaskState};
use simrun_core::time::Timestamp;
use simrun_core::value::Value;
use simrun_core::workflow::{Priority, SplitMode, Workflow};
use simrun_exec::report::WorkerReport;
use simrun_service::controller::Controller;
use simrun_service::index::IndexedRunStore;
use simrun_service::resources::{GIB, ResourceStore};
use simrun_service::submission::{Images, Submitter};
use simrun_service::testing::{FakeBackend, test_types};

/// The identities of the tokens of the tests: name, owner, agent.
fn identity(token: &str) -> (&'static str, &'static str, bool) {
    match token {
        "t-mk" => ("mk", "mk", false),
        "t-mk-bot" => ("mk-bot", "mk", true),
        "t-alice" => ("alice", "alice", false),
        "t-alice-bot" => ("alice-bot", "alice", true),
        other => panic!("unknown token {other}"),
    }
}

/// What `submit` sends: the body of `POST /runs` and the token.
#[derive(Debug, Clone)]
pub struct Submit {
    pub token: &'static str,
    pub workflow: Json,
    pub group: Option<String>,
    pub reserve: Option<String>,
    pub split: Option<SplitMode>,
    pub sources: Vec<SourceProvenance>,
    pub wait: bool,
}

impl Default for Submit {
    fn default() -> Self {
        Self {
            token: "t-mk",
            workflow: workflow(4),
            group: None,
            reserve: None,
            split: None,
            sources: Vec::new(),
            wait: true,
        }
    }
}

/// The workflow of the squares, `Service.workflow`.
pub fn workflow(n: i64) -> Json {
    json!({"name": "demo", "tasks": [{"id": "squares", "type": "demo.squares", "settings": {"n": n}}]})
}

/// The squares and a command, `_two_tasks`.
pub fn two_tasks() -> Json {
    let mut workflow = workflow(4);
    workflow["tasks"].as_array_mut().unwrap().push(json!({
        "id": "cmd",
        "type": "command",
        "settings": {"image": "localhost:5000/tools:1", "args": ["true"], "cores": 1, "memory_gb": 1.0}
    }));
    workflow
}

pub struct Service {
    pub root: PathBuf,
    pub db: PathBuf,
    pub store: Arc<IndexedRunStore>,
    pub resources: ResourceStore,
    pub backend: Arc<FakeBackend>,
    pub controller: Arc<Controller>,
    pub submitter: Arc<Submitter>,
}

impl Service {
    /// The service of a directory with a new fake backend.
    pub fn new(dir: &Path) -> Self {
        Self::with_backend(dir, Arc::new(FakeBackend::default()))
    }

    /// The service of a directory on a backend; the store and the index are the
    /// ones of the directory, so a second service is a restart. As the loop of the
    /// app, it recovers and reconciles once at its start.
    pub fn with_backend(dir: &Path, backend: Arc<FakeBackend>) -> Self {
        Self::with_images(dir, backend, Images::default())
    }

    /// The service of a directory on a backend, which builds the images of the
    /// environments with `images`.
    pub fn with_images(dir: &Path, backend: Arc<FakeBackend>, images: Images) -> Self {
        let root = dir.join("store");
        let db = dir.join("db").join("resources.sqlite");
        backend.set_store(&root);
        let store = Arc::new(IndexedRunStore::new(&root, &db).unwrap());
        store.rebuild().unwrap();
        let resources = ResourceStore::open(&db).unwrap();
        let controller = Controller::new(
            Arc::clone(&store),
            resources.clone(),
            backend.clone(),
            test_types(),
        );
        let submitter = Submitter::new(
            &controller,
            ClusterConfig::with_registry("localhost:5000"),
            images,
        );
        controller.recover().unwrap();
        controller.reconcile().unwrap();
        Self {
            root,
            db,
            store,
            resources,
            backend,
            controller,
            submitter,
        }
    }

    #[allow(clippy::unused_self)]
    pub fn name(&self, run_id: &str) -> String {
        format!("simrun-{run_id}")
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.store.run_dir(run_id)
    }

    pub fn task_dir(&self, run_id: &str, task_id: &str) -> PathBuf {
        self.store.task_dir(run_id, task_id)
    }

    pub fn read(&self, run_id: &str) -> RunRecord {
        self.store.read(run_id).unwrap()
    }

    pub fn state(&self, run_id: &str) -> RunState {
        self.read(run_id).state
    }

    pub fn reconcile(&self) {
        self.controller.reconcile().unwrap();
    }

    /// Submit the squares as `t-mk`, wait for the submission.
    pub fn submit_default(&self) -> RunRecord {
        self.submit(Submit::default())
    }

    /// Plan a run and write it `submitting` as `POST /runs` does, start its
    /// submission; with `wait` the record once its submission ended.
    pub fn submit(&self, request: Submit) -> RunRecord {
        let (name, owner, agent) = identity(request.token);
        let priority = if owner == "mk" {
            Priority::Owner
        } else if agent {
            Priority::Agent
        } else {
            Priority::Standard
        };
        let workflow = Workflow::from_json(&request.workflow).unwrap();
        let reserve = request.reserve.or_else(|| workflow.reserve.clone());
        let mut nodes: Vec<Node> = self.backend_nodes();
        if let Some(node) = &reserve {
            let mut found = nodes.into_iter().find(|n| &n.name == node).unwrap();
            assert_eq!(found.reserved_by, None, "node {node} is reserved");
            found.reserved_by = None;
            nodes = vec![found];
        }
        let types = test_types();
        let mut plans = IndexMap::new();
        for task in workflow.order().unwrap() {
            let task_type = types.get(&task.task_type).unwrap();
            let units = task_type.splittable.then(|| match task.settings.get("n") {
                Some(Value::Int(n)) => *n as i64,
                other => panic!("the units of {} are {other:?}", task.id),
            });
            let key = resource_key(task_type, &task.settings, "");
            let resources = self
                .resources
                .resolve(&key, &task_type.hint, task.resources.as_ref())
                .unwrap();
            let mut mode = request.split.or(task.split).unwrap_or(workflow.split);
            if !simrun_core::backend::Backend::extra_workers(self.backend.as_ref()) {
                mode = SplitMode::SingleServer;
            }
            let planned = plan_task(
                task, task_type, &resources, &nodes, mode, priority, units, 10.0,
            )
            .unwrap();
            plans.insert(task.id.clone(), serde_json::to_value(planned.plan).unwrap());
        }
        let run_id = self.store.new_run_id();
        let record = RunRecord {
            id: run_id.clone(),
            submitted_by: name.into(),
            owner: owner.into(),
            agent: agent.then(|| name.to_owned()),
            priority,
            group: request.group,
            tasks: workflow
                .tasks
                .iter()
                .map(|t| (t.id.clone(), TaskState::Waiting))
                .collect(),
            workflow,
            sources: request.sources,
            image: None,
            reserve,
            state: RunState::Submitting,
            plans,
            backend_name: Some(self.name(&run_id)),
            created: Timestamp::now(),
            finished: None,
            message: None,
            built: None,
            oom_kills: IndexMap::new(),
            merge_pending: IndexMap::new(),
            pending_release: None,
            pending_cancel: false,
            pending_logs: false,
            local_commands: None,
            backend: Some("fake".into()),
            rest: IndexMap::new(),
        };
        self.submitter.submit(&record).unwrap();
        if request.wait {
            self.submitted(&run_id)
        } else {
            record
        }
    }

    fn backend_nodes(&self) -> Vec<Node> {
        simrun_core::backend::Backend::nodes(self.backend.as_ref())
    }

    /// The record of a run once its submission in the background ended.
    pub fn submitted(&self, run_id: &str) -> RunRecord {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.controller.in_flight(run_id) {
            assert!(Instant::now() < deadline, "run {run_id} is still submitted");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.read(run_id)
    }

    /// The resolved samples of the key of the squares of `workflow(4)`.
    pub fn samples(&self) -> i64 {
        let types = test_types();
        let squares = types.get("demo.squares").unwrap();
        let key = resource_key(squares, &IndexMap::from([("n".into(), Value::Int(4))]), "");
        self.resources
            .resolve(&key, &squares.hint, None)
            .unwrap()
            .samples
    }

    /// Delete a run as `DELETE /runs/{id}` does: its directory and its row.
    pub fn delete(&self, run_id: &str) {
        std::fs::remove_dir_all(self.run_dir(run_id)).unwrap();
        self.store.forget(run_id).unwrap();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.controller.close();
    }
}

/// A report of a worker of two processes with a peak and a limit in GiB.
pub fn report(worker: &str, peak_gb: f64, limit_gb: f64) -> WorkerReport {
    WorkerReport {
        worker: worker.into(),
        node: "srv-02".into(),
        processes: 2,
        units_done: vec![0, 1],
        seconds: 4.0,
        peak_memory_bytes: Some((peak_gb * GIB) as u64),
        memory_limit_bytes: Some((limit_gb * GIB) as u64),
        ..WorkerReport::default()
    }
}
