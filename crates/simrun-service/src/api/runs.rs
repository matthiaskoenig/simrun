//! The routes of the runs, the task types, the snapshots and the read models.

use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value as Json;
use simrun_core::backend::Placement;
use simrun_core::estimate::{EstimateContext, TaskEstimate};
use simrun_core::planner::{Node, ResolvedResources, TaskPlan, plan_task};
use simrun_core::pyfmt::repr_str;
use simrun_core::resources::resource_key;
use simrun_core::store::{LocalCommands, RunRecord, RunState, SourceProvenance, TaskState};
use simrun_core::time::Timestamp;
use simrun_core::value::Value;
use simrun_core::workflow::{Priority, SplitMode, Workflow};

use super::body::{self, FieldErrorJson};
use super::views::{
    self, CleanupResult, OutputFile, PodUsage, RunItem, ServerUsage, TaskProgress, Usage,
    WorkerView,
};
use super::{ApiError, Service, blocking, json_response, ok, plain};
use crate::auth::{Identity, IdentityKind, priority_of};
use crate::engine::{CancelError, IndexedRun, ReadError, RunFilter, run_dir};
use crate::snapshots;
use crate::task_types::UnitsError;

/// Seconds between two reads of a record while a route waits for its end.
pub const WAIT_POLL_S: f64 = 0.2;
/// The longest wait of `/runs/{id}/wait`.
pub const WAIT_MAX_S: i64 = 300;
/// A snapshot younger than this is kept by a cleanup: a client may be submitting it.
pub const SNAPSHOT_GRACE_S: f64 = 3600.0;
/// The largest file list of `POST /snapshots/{name}/missing`, read into memory.
pub const FILE_LIST_MAX_BYTES: usize = 64 * 1024 * 1024;
/// An ended run is moved to `runs/<prefix><id>-<pid>` under the lock, then removed.
pub const TRASH_PREFIX: &str = ".trash-";
/// The runs of the stream `/events`.
pub const EVENTS_MAX_RUNS: usize = 200;
/// The lines of every pod an agent or a person gets by default.
pub const DEFAULT_TAIL_LINES: i64 = 300;

type Params = Query<Vec<(String, String)>>;
type Shared = State<Arc<Service>>;

/// A submission of a workflow, `SubmitRequest`.
#[derive(Debug, Clone, Deserialize)]
pub struct SubmitRequest {
    /// The workflow.
    pub workflow: Workflow,
    /// The snapshots of the sources, the model first.
    #[serde(default)]
    pub sources: Vec<SourceProvenance>,
    /// Group of the run.
    #[serde(default)]
    pub group: Option<String>,
    /// Split mode of every task.
    #[serde(default)]
    pub split: Option<SplitMode>,
    /// A node reserved for the run.
    #[serde(default)]
    pub reserve: Option<String>,
    /// How the local backend runs the `command` tasks.
    #[serde(default)]
    pub local_commands: Option<LocalCommands>,
}

#[derive(Debug, Deserialize)]
struct EstimateContextRequest {
    #[serde(default)]
    sources: Vec<SourceProvenance>,
}

#[derive(Debug, Deserialize)]
struct CleanupRequest {
    older_than_days: f64,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    failed_only: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize)]
struct CompareRequest {
    runs: Vec<String>,
}

fn json_body(bytes: &Bytes) -> Result<Option<Json>, ApiError> {
    body::decode(bytes)
}

/// The query parameters of a route, validated; errors of several parameters
/// together.
fn params(
    given: &[(String, String)],
    specs: &[(&str, Json)],
) -> Result<Vec<Option<Json>>, ApiError> {
    let mut errors = Vec::new();
    let mut values = Vec::new();
    for (name, schema) in specs {
        match body::query(given, name, schema) {
            Ok(value) => values.push(value),
            Err(FieldErrorJson(found)) => {
                errors.extend(found);
                values.push(None);
            }
        }
    }
    if errors.is_empty() {
        Ok(values)
    } else {
        Err(ApiError::validation(errors))
    }
}

fn optional_str() -> Json {
    serde_json::json!({"anyOf": [{"type": "string"}, {"type": "null"}], "default": null})
}

fn optional_state() -> Json {
    // an enum of python, which pydantic refers to by its definition
    serde_json::json!({
        "anyOf": [{"$ref": "#/$defs/RunState"}, {"type": "null"}],
        "default": null,
        "$defs": {"RunState": {"enum": ["submitting", "queued", "running", "succeeded", "failed", "cancelled"], "title": "RunState", "type": "string"}},
    })
}

fn filter_of(values: &[Option<Json>]) -> RunFilter {
    let text = |i: usize| values[i].as_ref().and_then(Json::as_str).map(str::to_owned);
    RunFilter {
        group: text(0),
        owner: text(1),
        agent: text(2),
        state: values[3]
            .clone()
            .and_then(|v| serde_json::from_value(v).ok()),
    }
}

fn filter_params(given: &[(String, String)]) -> Result<RunFilter, ApiError> {
    let values = params(
        given,
        &[
            ("group", optional_str()),
            ("owner", optional_str()),
            ("agent", optional_str()),
            ("state", optional_state()),
        ],
    )?;
    Ok(filter_of(&values))
}

impl Service {
    /// The record of a run; 404 when unknown.
    pub fn read(&self, run_id: &str) -> Result<RunRecord, ApiError> {
        self.engine.read(run_id).map_err(|e| match e {
            ReadError::Unknown(_) => {
                ApiError::new(404, format!("unknown run {}", repr_str(run_id)))
            }
            ReadError::Failed(error) => ApiError::internal(&error),
        })
    }

    /// The directory of a task of a run; 404 when the run has no such task.
    pub fn task_dir(&self, record: &RunRecord, task_id: &str) -> Result<PathBuf, ApiError> {
        if !record.tasks.contains_key(task_id) {
            return Err(ApiError::new(
                404,
                format!("run {} has no task {}", record.id, repr_str(task_id)),
            ));
        }
        Ok(run_dir(self.engine.store(), &record.id)
            .join("tasks")
            .join(task_id))
    }

    fn index(&self, filter: &RunFilter) -> Result<Vec<IndexedRun>, ApiError> {
        self.engine.runs(filter).map_err(|e| ApiError::internal(&e))
    }

    fn nodes(&self, reserve: Option<&str>) -> Result<Vec<Node>, ApiError> {
        let nodes = self.engine.backend().nodes();
        let Some(name) = reserve else {
            return Ok(nodes);
        };
        let node = nodes.into_iter().find(|n| n.name == name).ok_or_else(|| {
            ApiError::new(422, format!("unknown node {} to reserve", repr_str(name)))
        })?;
        if let Some(run) = &node.reserved_by {
            return Err(ApiError::new(
                409,
                format!("node {} is reserved by run {run}", repr_str(name)),
            ));
        }
        Ok(vec![Node {
            reserved_by: None,
            ..node
        }])
    }

    /// Check that the snapshots of the sources are below the store and exist in
    /// it; a source without a snapshot only where the backend runs no images.
    fn check_sources(&self, sources: &[SourceProvenance]) -> Result<(), ApiError> {
        for source in sources {
            let name = repr_str(&source.name);
            if source.snapshot.is_empty() {
                if self.engine.backend().runs_images() {
                    return Err(ApiError::new(
                        422,
                        format!(
                            "source {name} has no snapshot; the pods of the cluster need the code of the working tree"
                        ),
                    ));
                }
                continue;
            }
            for rel in std::iter::once(&source.snapshot).chain(source.patch.iter()) {
                let parts: Vec<&str> = rel.split('/').collect();
                if rel.starts_with('/') || parts.contains(&"..") {
                    return Err(ApiError::new(
                        422,
                        format!(
                            "source {name}: {} is not relative to the store",
                            repr_str(rel)
                        ),
                    ));
                }
            }
            if !self.settings.store.join(&source.snapshot).is_dir() {
                return Err(ApiError::new(
                    422,
                    format!(
                        "source {name}: the snapshot {} is not in the store of the service; is SIMRUN_STORE the mount of its store?",
                        repr_str(&source.snapshot)
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Resolve the resources and plan every task, in the order of the workflow.
    fn plan(
        &self,
        request: &SubmitRequest,
        priority: Priority,
    ) -> Result<IndexMap<String, (ResolvedResources, TaskPlan)>, ApiError> {
        let workflow = &request.workflow;
        let registry = self.types.registry();
        let errors = simrun_core::validate::validate_workflow(workflow, registry);
        if !errors.is_empty() {
            return Err(ApiError::new(422, errors.join("; ")));
        }
        self.check_sources(&request.sources)?;
        let nodes = self.nodes(request.reserve.as_deref().or(workflow.reserve.as_deref()))?;
        let model = request
            .sources
            .first()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let backend = self.engine.backend();
        let mut planned = IndexMap::new();
        let order = workflow
            .order()
            .map_err(|e| ApiError::new(422, e.to_string()))?;
        for task in order {
            let task_type = self
                .types
                .get(&task.task_type)
                .ok_or_else(|| ApiError::internal(&"a validated task type is known"))?;
            let id = repr_str(&task.id);
            let units = if task_type.splittable {
                match self.types.units(task) {
                    Ok(units) => Some(units),
                    Err(UnitsError::Refused(error)) => {
                        return Err(ApiError::new(422, format!("task {id}: {error}")));
                    }
                    Err(UnitsError::Failed(error)) => return Err(ApiError::internal(&error)),
                }
            } else {
                None
            };
            let key = resource_key(task_type, &task.settings, &model);
            let resources = self
                .engine
                .resolve(&key, &task_type.hint, task.resources.as_ref());
            let mut mode = request.split.or(task.split).unwrap_or(workflow.split);
            if !backend.extra_workers() {
                mode = SplitMode::SingleServer;
            }
            let task_plan = plan_task(
                task,
                task_type,
                &resources,
                &nodes,
                mode,
                priority,
                units,
                self.settings.cluster.pod_start_s,
            )
            .map_err(|e| ApiError::new(422, format!("task {id}: {e}")))?;
            for warning in task_plan.warnings {
                crate::service_log::warning(&warning);
            }
            planned.insert(task.id.clone(), (resources, task_plan.plan));
        }
        Ok(planned)
    }

    /// The image of a run without its own environment, the default image.
    fn image(&self, request: &SubmitRequest) -> Result<Option<String>, ApiError> {
        let model_project = request.sources.first().is_some_and(|s| {
            self.settings
                .store
                .join(&s.snapshot)
                .join("pyproject.toml")
                .is_file()
        });
        if !self.engine.backend().runs_images() || model_project {
            return Ok(None);
        }
        let needs = request.workflow.tasks.iter().any(|t| {
            t.task_type != "command"
                && self
                    .types
                    .get(&t.task_type)
                    .is_some_and(|m| m.image.is_none())
        });
        if self.settings.default_image.is_none() && needs {
            return Err(ApiError::new(
                422,
                "the run needs an image: its model has no pyproject.toml and the service has no default_image",
            ));
        }
        Ok(self.settings.default_image.clone())
    }

    /// Plan a run and write it `submitting`; the rest follows in the background.
    fn submit(&self, request: SubmitRequest, identity: &Identity) -> Result<RunRecord, ApiError> {
        let priority = priority_of(identity, &self.settings.owner);
        let planned = self.plan(&request, priority)?;
        let image = self.image(&request)?;
        let run_id = self.engine.new_run_id();
        let workflow = request.workflow;
        let plans = planned
            .iter()
            .map(|(k, (_, plan))| {
                (
                    k.clone(),
                    serde_json::to_value(plan).expect("a plan serializes"),
                )
            })
            .collect();
        let record = RunRecord {
            id: run_id.clone(),
            submitted_by: identity.name.clone(),
            owner: identity.owner.clone(),
            agent: (identity.kind == IdentityKind::Agent).then(|| identity.name.clone()),
            priority,
            group: request.group,
            reserve: request.reserve.or_else(|| workflow.reserve.clone()),
            tasks: workflow
                .tasks
                .iter()
                .map(|t| (t.id.clone(), TaskState::Waiting))
                .collect(),
            workflow,
            sources: request.sources,
            image,
            state: RunState::Submitting,
            plans,
            backend_name: Some(views::workflow_name(&run_id)),
            created: Timestamp::now(),
            finished: None,
            message: None,
            built: None,
            oom_kills: IndexMap::new(),
            merge_pending: IndexMap::new(),
            pending_release: None,
            pending_cancel: false,
            pending_logs: false,
            local_commands: request.local_commands,
            rest: IndexMap::new(),
        };
        self.write(&record).map_err(|e| ApiError::internal(&e))?;
        self.engine.start_submission(&record.id);
        crate::service_log::info(&format!(
            "run {} accepted from {}",
            record.id, identity.name
        ));
        Ok(record)
    }

    /// Write the record under the lock, then the settings as submitted and the
    /// provenance of every task.
    fn write(&self, record: &RunRecord) -> std::io::Result<()> {
        let mut written = Ok(());
        self.engine
            .with_lock(&mut || written = self.engine.write_record(record));
        written?;
        let dir = run_dir(self.engine.store(), &record.id);
        let sources: Vec<Json> = record
            .sources
            .iter()
            .map(|s| serde_json::to_value(s).expect("a source serializes"))
            .collect();
        let provenance = simrun_exec::pyjson::dumps_indent(&Json::Array(sources), 2);
        for task in &record.workflow.tasks {
            let task_dir = dir.join("tasks").join(&task.id);
            std::fs::create_dir_all(&task_dir)?;
            let settings: serde_json::Map<String, Json> = task
                .settings
                .iter()
                .map(|(k, v)| (k.clone(), v.to_json()))
                .collect();
            std::fs::write(
                task_dir.join(simrun_core::store::SETTINGS_FILE),
                simrun_exec::pyjson::dumps_indent(&Json::Object(settings), 2),
            )?;
            std::fs::write(
                task_dir.join(simrun_core::store::PROVENANCE_FILE),
                &provenance,
            )?;
        }
        Ok(())
    }

    /// The pods of the workers of a run which have not terminated: none before
    /// its workflow was submitted and none once it ended.
    fn live_pods(&self, record: &RunRecord) -> Vec<Placement> {
        let Some(name) = &record.backend_name else {
            return Vec::new();
        };
        if record.state.ended() {
            return Vec::new();
        }
        self.engine
            .backend()
            .placements()
            .into_iter()
            .filter(|p| &p.workflow == name && p.worker.is_some())
            .collect()
    }

    fn workers_of(
        &self,
        record: &RunRecord,
        task_id: &str,
        pods: &[Placement],
    ) -> Result<Vec<WorkerView>, ApiError> {
        let task_dir = self.task_dir(record, task_id)?;
        Ok(views::workers(record, &task_dir, task_id, pods))
    }

    fn progress_of(&self, record: &RunRecord) -> IndexMap<String, TaskProgress> {
        views::progress(record, &run_dir(self.engine.store(), &record.id))
    }

    fn run_progress(&self, summary_state: RunState, run_id: &str) -> Option<f64> {
        if summary_state.ended() {
            return None;
        }
        let record = self.engine.read(run_id).ok()?;
        let dir = run_dir(self.engine.store(), run_id);
        let counts: HashMap<String, Option<views::LedgerCounts>> = record
            .tasks
            .keys()
            .map(|t| {
                (
                    t.clone(),
                    views::counts(&record, &dir.join("tasks").join(t), t),
                )
            })
            .collect();
        Some(views::run_progress(&record.tasks, &counts))
    }

    fn run_items(&self, filter: &RunFilter, limit: usize) -> Result<Vec<RunItem>, ApiError> {
        let mut runs = self.index(filter)?;
        runs.sort_by(|a, b| {
            (b.summary.created, &b.summary.id).cmp(&(a.summary.created, &a.summary.id))
        });
        Ok(runs
            .into_iter()
            .take(limit)
            .map(|r| RunItem {
                progress: self.run_progress(r.summary.state, &r.summary.id),
                summary: r.summary,
                owner: r.owner,
                workflow: r.workflow,
            })
            .collect())
    }

    fn servers(&self) -> Result<Vec<ServerUsage>, ApiError> {
        let ids: HashMap<String, String> = self
            .index(&RunFilter::default())?
            .into_iter()
            .map(|r| (views::workflow_name(&r.summary.id), r.summary.id))
            .collect();
        let backend = self.engine.backend();
        let mut pods: HashMap<String, Vec<PodUsage>> = HashMap::new();
        for p in backend.placements() {
            let Some(node) = p.node.clone() else {
                continue;
            };
            pods.entry(node).or_default().push(PodUsage {
                run_id: ids.get(&p.workflow).cloned(),
                task_id: views::task_of(&p.dag_task).to_owned(),
                pod: p.pod,
                phase: p.phase,
                cores: p.cores,
                memory_gb: p.memory_gb,
            });
        }
        Ok(backend
            .nodes()
            .into_iter()
            .map(|n| ServerUsage {
                pods: pods.remove(&n.name).unwrap_or_default(),
                name: n.name,
                cores: n.allocatable_cores,
                memory_gb: n.allocatable_memory_gb,
                gpus: n.gpus,
                reserved_by: n.reserved_by,
            })
            .collect())
    }

    fn run_state(&self, record: &RunRecord) -> Result<(IndexMap<String, String>, bool), ApiError> {
        let final_states = [TaskState::Done, TaskState::Failed, TaskState::Skipped];
        let complete =
            record.state.ended() && record.tasks.values().all(|s| final_states.contains(s));
        let pods = self.live_pods(record);
        let mut workers = IndexMap::new();
        for task_id in record.tasks.keys() {
            workers.insert(task_id.clone(), self.workers_of(record, task_id, &pods)?);
        }
        let mut events = IndexMap::new();
        events.insert(
            "run".to_owned(),
            serde_json::to_string(record).expect("a record serializes"),
        );
        events.insert(
            "progress".to_owned(),
            serde_json::to_string(&self.progress_of(record)).expect("progress serializes"),
        );
        events.insert(
            "workers".to_owned(),
            serde_json::to_string(&workers).expect("workers serialize"),
        );
        Ok((events, complete))
    }

    /// Move an ended run out of the runs, to remove it without the lock; None
    /// when it is gone, or has not ended and `check` is false.
    fn trash(&self, run_id: &str, check: bool) -> Result<Option<PathBuf>, ApiError> {
        let mut outcome: Result<Option<PathBuf>, ApiError> = Ok(None);
        self.engine.with_lock(&mut || {
            outcome = (|| {
                let record = match self.engine.read(run_id) {
                    Ok(record) => record,
                    Err(ReadError::Unknown(_)) => return Ok(None),
                    Err(ReadError::Failed(e)) => return Err(ApiError::internal(&e)),
                };
                if !record.state.ended() {
                    if check {
                        return Err(ApiError::new(
                            409,
                            format!("run {run_id} is {}, not ended", record.state.as_str()),
                        ));
                    }
                    return Ok(None);
                }
                if record.pending_release.is_some() || record.pending_cancel {
                    if check {
                        return Err(ApiError::new(
                            409,
                            format!(
                                "run {run_id} still has to release its node or cancel its workflow"
                            ),
                        ));
                    }
                    return Ok(None);
                }
                let trash = self
                    .engine
                    .store()
                    .join("runs")
                    .join(format!("{TRASH_PREFIX}{run_id}-{}", std::process::id()));
                std::fs::rename(run_dir(self.engine.store(), run_id), &trash)
                    .map_err(|e| ApiError::internal(&e))?;
                self.engine.forget(run_id);
                Ok(Some(trash))
            })();
        });
        outcome
    }

    fn delete(&self, run_id: &str) -> Result<CleanupResult, ApiError> {
        let trash = self
            .trash(run_id, true)?
            .ok_or_else(|| ApiError::new(404, format!("unknown run {}", repr_str(run_id))))?;
        let freed = views::freed_bytes(std::slice::from_ref(&trash));
        snapshots::remove_tree(&trash);
        crate::service_log::info(&format!("run {run_id} deleted"));
        Ok(CleanupResult {
            runs: vec![run_id.to_owned()],
            snapshots: Vec::new(),
            bytes_freed: freed,
            dry_run: false,
        })
    }

    /// The snapshots older than `cutoff` which no kept run references; the target
    /// of `latest` and the snapshots younger than [`SNAPSHOT_GRACE_S`] stay.
    fn unreferenced_snapshots(&self, referenced: &HashSet<String>, cutoff: f64) -> Vec<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let root = self.settings.store.join("snapshots");
        let young = Timestamp::now().secs_f64() - SNAPSHOT_GRACE_S;
        let mut found = Vec::new();
        let mut parents: Vec<PathBuf> = std::fs::read_dir(&root)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        parents.sort();
        for parent in parents {
            let latest = parent.join(snapshots::LATEST_LINK);
            let target = std::fs::read_link(&latest)
                .ok()
                .map(|t| t.to_string_lossy().into_owned());
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&parent)
                .map(|d| d.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            entries.sort();
            for entry in entries {
                let name = entry
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let is_link =
                    std::fs::symlink_metadata(&entry).is_ok_and(|m| m.file_type().is_symlink());
                if name == snapshots::LATEST_LINK
                    || target.as_deref() == Some(name.as_str())
                    || name.starts_with('.')
                    || is_link
                    || !entry.is_dir()
                {
                    continue;
                }
                let Ok(st) = std::fs::metadata(&entry) else {
                    continue;
                };
                let rel = entry
                    .strip_prefix(&self.settings.store)
                    .unwrap_or(&entry)
                    .to_string_lossy()
                    .into_owned();
                let mtime = st.mtime() as f64 + f64::from(st.mtime_nsec() as i32) / 1e9;
                let ctime = st.ctime() as f64 + f64::from(st.ctime_nsec() as i32) / 1e9;
                if referenced.contains(&rel) || mtime >= cutoff || ctime >= young {
                    continue;
                }
                found.push(entry);
            }
        }
        found
    }

    fn cleanup(&self, request: &CleanupRequest) -> Result<CleanupResult, ApiError> {
        let cutoff = Timestamp::now().secs_f64() - request.older_than_days * 86_400.0;
        let runs = self.index(&RunFilter::default())?;
        let mut chosen: Vec<String> = runs
            .iter()
            .filter(|r| {
                r.summary.state.ended()
                    && r.summary.finished.unwrap_or(r.summary.created).secs_f64() <= cutoff
                    && request
                        .group
                        .as_ref()
                        .is_none_or(|g| r.summary.group.as_ref() == Some(g))
                    && (!request.failed_only || r.summary.state == RunState::Failed)
                    && !r.pending
            })
            .map(|r| r.summary.id.clone())
            .collect();
        let referenced: HashSet<String> = runs
            .iter()
            .filter(|r| !chosen.contains(&r.summary.id))
            .flat_map(|r| r.snapshots.iter().cloned())
            .collect();
        let found = self.unreferenced_snapshots(&referenced, cutoff);
        let patches: Vec<PathBuf> = found
            .iter()
            .flat_map(|s| {
                let name = s.file_name().unwrap_or_default().to_string_lossy();
                [
                    s.with_file_name(format!("{name}.patch")),
                    snapshots::manifest_path(s),
                ]
            })
            .filter(|p| p.is_file())
            .collect();
        let mut removed: Vec<PathBuf>;
        if request.dry_run {
            removed = chosen
                .iter()
                .map(|id| run_dir(self.engine.store(), id))
                .collect();
        } else {
            let mut kept = Vec::new();
            removed = Vec::new();
            for run_id in &chosen {
                if let Some(path) = self.trash(run_id, false)? {
                    kept.push(run_id.clone());
                    removed.push(path);
                }
            }
            chosen = kept;
            let runs_dir = self.engine.store().join("runs");
            if let Ok(entries) = std::fs::read_dir(&runs_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(TRASH_PREFIX)
                        && !removed.contains(&path)
                    {
                        removed.push(path);
                    }
                }
            }
        }
        let mut paths = removed;
        paths.extend(found.iter().cloned());
        paths.extend(patches);
        let freed = views::freed_bytes(&paths);
        if !request.dry_run {
            for path in &paths {
                if path.is_dir() {
                    snapshots::remove_tree(path);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
            crate::service_log::info(&format!(
                "cleanup removed {} runs and {} snapshots",
                chosen.len(),
                found.len()
            ));
        }
        chosen.sort();
        Ok(CleanupResult {
            runs: chosen,
            snapshots: found
                .iter()
                .map(|s| {
                    s.strip_prefix(&self.settings.store)
                        .unwrap_or(s)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            bytes_freed: freed,
            dry_run: request.dry_run,
        })
    }

    fn output_file(
        &self,
        record: &RunRecord,
        task_id: &str,
        path: &str,
    ) -> Result<PathBuf, ApiError> {
        let out = self.task_dir(record, task_id)?.join("out");
        let none = || ApiError::new(404, format!("no output file {}", repr_str(path)));
        let root = out.canonicalize().map_err(|_| none())?;
        if path.contains('\0') {
            return Err(none());
        }
        let file = out.join(path).canonicalize().map_err(|_| none())?;
        if !file.starts_with(&root)
            || !file.is_file()
            || file.file_name().is_some_and(|n| n == views::MERGED_MARKER)
        {
            return Err(none());
        }
        Ok(file)
    }

    fn archive_files(out: &FsPath) -> Vec<(PathBuf, String)> {
        if !out.is_dir() {
            return Vec::new();
        }
        let Ok(root) = out.canonicalize() else {
            return Vec::new();
        };
        views::rglob(out)
            .into_iter()
            .filter_map(|path| {
                let real = path.canonicalize().ok()?;
                let keep = real.starts_with(&root)
                    && real.is_file()
                    && path.file_name().is_some_and(|n| n != views::MERGED_MARKER);
                keep.then(|| {
                    let name = path
                        .strip_prefix(out)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned();
                    (real, name)
                })
            })
            .collect()
    }
}

pub(super) async fn validate(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    s.caller(&headers)?;
    let body = body.ok_or_else(body::missing_body)?;
    if !body.is_object() {
        return Err(ApiError::validation(vec![serde_json::json!({
            "type": "dict_type", "loc": ["body"], "msg": "Input should be a valid dictionary", "input": body,
        })]));
    }
    let result = simrun_core::validate::validate(&Value::from_json(&body), s.types.registry());
    Ok(ok(&result))
}

pub(super) async fn task_types(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    Ok(ok(&s.types.views()))
}

pub(super) async fn task_type_manifests(
    State(s): Shared,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    Ok(ok(&s.types.manifests()))
}

/// `GET /task-types/{name}/modules/{file}`: the WebAssembly module of a `wasm`
/// implementation of a task type, the file its manifest names in the directory
/// of the manifest.
pub(super) async fn task_type_module(
    State(s): Shared,
    Path((name, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let missing = ApiError::new(
        404,
        format!(
            "task type {} has no module {}",
            repr_str(&name),
            repr_str(&file)
        ),
    );
    let Some(path) = s.types.module(&name, &file) else {
        return Err(missing);
    };
    let bytes = blocking(move || std::fs::read(&path).map_err(|_| missing)).await?;
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/wasm"),
    );
    Ok(response)
}

/// `GET /backends`: the backends which run the runs of the service.
pub(super) async fn backends(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    Ok(ok(&[s.engine.backend().view()]))
}

pub(super) async fn workflow_yaml(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    s.caller(&headers)?;
    let body = body.ok_or_else(body::missing_body)?;
    let workflow = body::workflow_errors(&Value::from_json(&body), &[]).map_err(|errors| {
        ApiError::validation(
            errors
                .iter()
                .map(|e| body::error_json("body", e, &body))
                .collect(),
        )
    })?;
    Ok(plain(
        StatusCode::OK,
        &simrun_core::workflow::workflow_yaml(&workflow),
    ))
}

pub(super) async fn snapshot_missing(
    State(s): Shared,
    Path(name): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    snapshots::check_name(&name).map_err(|e| ApiError::new(422, e.0))?;
    if bytes.len() > FILE_LIST_MAX_BYTES {
        return Err(ApiError::new(
            413,
            format!("the body is larger than {FILE_LIST_MAX_BYTES} bytes"),
        ));
    }
    let files = snapshots::parse_file_list(&bytes).map_err(|e| ApiError::new(422, e.0))?;
    snapshots::check_files(&files).map_err(|e| ApiError::new(422, e.0))?;
    let store = s.settings.store.clone();
    let lacking = blocking(move || Ok(snapshots::missing(&store, &name, &files))).await?;
    Ok(ok(&lacking))
}

pub(super) async fn snapshot_upload(
    State(s): Shared,
    Path(name): Path<String>,
    headers: HeaderMap,
    multipart: Result<Multipart, axum::extract::multipart::MultipartRejection>,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    snapshots::check_name(&name).map_err(|e| ApiError::new(422, e.0))?;
    let limit = s.settings.max_upload_bytes;
    let too_large = || ApiError::new(413, format!("the body is larger than {limit} bytes"));
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > limit)
    {
        return Err(too_large());
    }
    let mut multipart =
        multipart.map_err(|_| ApiError::new(422, "the body is not multipart/form-data"))?;
    let parent = s.settings.store.join("snapshots").join(&name);
    std::fs::create_dir_all(&parent).map_err(|e| ApiError::internal(&e))?;
    let spool = tempfile::NamedTempFile::new_in(&parent).map_err(|e| ApiError::internal(&e))?;
    let mut scan: Option<Vec<u8>> = None;
    let mut files = false;
    let mut size: u64 = 0;
    let mut writer = spool.reopen().map_err(|e| ApiError::internal(&e))?;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(422, e.body_text()))?
    {
        let part = field.name().unwrap_or_default().to_owned();
        let is_file = field.file_name().is_some();
        let mut data = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| ApiError::new(422, e.body_text()))?
        {
            size += chunk.len() as u64;
            if size > limit {
                return Err(too_large());
            }
            if part == "files" && is_file {
                std::io::Write::write_all(&mut writer, &chunk)
                    .map_err(|e| ApiError::internal(&e))?;
            } else if part == "scan" {
                data.extend_from_slice(&chunk);
            }
        }
        match part.as_str() {
            "scan" => scan = Some(data),
            "files" if is_file => files = true,
            _ => {}
        }
    }
    let (Some(scan), true) = (scan, files) else {
        return Err(ApiError::new(
            422,
            "the body needs the parts scan and files",
        ));
    };
    let scan = snapshots::parse_scan(&scan).map_err(|e| ApiError::new(422, e.0))?;
    snapshots::check_scan(&scan).map_err(|e| ApiError::new(422, e.0))?;
    let store = s.settings.store.clone();
    let provenance = blocking(move || {
        let archive = std::fs::File::open(spool.path()).map_err(|e| ApiError::internal(&e))?;
        snapshots::upload(&store, &name, &scan, archive).map_err(|e| match e {
            snapshots::UploadError::Snapshot(e) => ApiError::new(422, e.0),
            snapshots::UploadError::Missing(e) => ApiError::new(409, e.0),
            snapshots::UploadError::Io(e) => ApiError::internal(&e),
        })
    })
    .await?;
    Ok(ok(&provenance))
}

pub(super) async fn estimate_context(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    let caller = s.caller(&headers)?;
    let request: EstimateContextRequest = body::model("EstimateContextRequest", body.as_ref())?;
    blocking(move || {
        s.check_sources(&request.sources)?;
        let model = request
            .sources
            .first()
            .map(|x| x.name.clone())
            .unwrap_or_default();
        let backend = s.engine.backend();
        let context = EstimateContext {
            priority: priority_of(&caller, &s.settings.owner),
            nodes: backend.nodes(),
            pod_start_s: s.settings.cluster.pod_start_s,
            extra_workers: backend.extra_workers(),
            observations: s.engine.observations_of_model(&model),
            model,
        };
        Ok(ok(&context))
    })
    .await
}

pub(super) async fn estimate(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    let caller = s.caller(&headers)?;
    let request: SubmitRequest = body::model("SubmitRequest", body.as_ref())?;
    blocking(move || {
        let priority = priority_of(&caller, &s.settings.owner);
        let mut result: IndexMap<String, TaskEstimate> = IndexMap::new();
        for (task_id, (resources, plan)) in s.plan(&request, priority)? {
            let seconds = match (resources.seconds_per_unit, plan.units) {
                (Some(seconds), Some(units)) => {
                    let slots = plan.pods * plan.shape.processes;
                    let rounds = if slots == 0 {
                        0
                    } else {
                        (units + slots - 1).div_euclid(slots)
                    };
                    Some(seconds * rounds as f64)
                }
                _ => None,
            };
            result.insert(
                task_id,
                TaskEstimate {
                    resources,
                    plan,
                    seconds,
                },
            );
        }
        Ok(ok(&result))
    })
    .await
}

pub(super) async fn submit(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    let caller = s.caller(&headers)?;
    let request: SubmitRequest = body::model("SubmitRequest", body.as_ref())?;
    blocking(move || {
        let record = s.submit(request, &caller)?;
        Ok(json_response(StatusCode::CREATED, &record.summary()))
    })
    .await
}

pub(super) async fn me(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    Ok(ok(&s.caller(&headers)?))
}

pub(super) async fn servers(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || Ok(ok(&s.servers()?))).await
}

pub(super) async fn events(
    State(s): Shared,
    headers: HeaderMap,
    Query(q): Params,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let filter = filter_params(&q)?;
    let (poll, max) = (s.settings.events_poll_s, s.settings.events_max_s);
    Ok(super::events::stream(
        move || {
            let runs = s
                .run_items(&filter, EVENTS_MAX_RUNS)
                .map_err(|e| e.detail.to_string())?;
            let servers = s.servers().map_err(|e| e.detail.to_string())?;
            let mut events = IndexMap::new();
            events.insert(
                "runs".to_owned(),
                serde_json::to_string(&runs).map_err(|e| e.to_string())?,
            );
            events.insert(
                "servers".to_owned(),
                serde_json::to_string(&servers).map_err(|e| e.to_string())?,
            );
            Ok((events, false))
        },
        poll,
        max,
    ))
}

pub(super) async fn run_events(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let found = s.clone();
    let id = run_id.clone();
    blocking(move || found.read(&id).map(|_| ())).await?;
    let (poll, max) = (s.settings.events_poll_s, s.settings.events_max_s);
    Ok(super::events::stream(
        move || {
            let record = s.read(&run_id).map_err(|e| e.detail.to_string())?;
            s.run_state(&record).map_err(|e| e.detail.to_string())
        },
        poll,
        max,
    ))
}

pub(super) async fn workers(
    State(s): Shared,
    Path((run_id, task_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || {
        let record = s.read(&run_id)?;
        let pods = s.live_pods(&record);
        Ok(ok(&s.workers_of(&record, &task_id, &pods)?))
    })
    .await
}

pub(super) async fn list_runs(
    State(s): Shared,
    headers: HeaderMap,
    Query(q): Params,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let filter = filter_params(&q)?;
    blocking(move || {
        let runs = s.index(&filter)?;
        let summaries: Vec<_> = runs.into_iter().map(|r| r.summary).collect();
        Ok(ok(&summaries))
    })
    .await
}

pub(super) async fn get_run(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || Ok(ok(&s.read(&run_id)?))).await
}

/// `GET /runs/import`, the record of the run `import`, as `GET /runs/{run}`.
pub(super) async fn get_import(state: Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    get_run(state, Path("import".to_owned()), headers).await
}

/// `DELETE /runs/import`, the removal of the run `import`, as `DELETE /runs/{run}`.
pub(super) async fn delete_import(state: Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    delete(state, Path("import".to_owned()), headers).await
}

pub(super) async fn wait(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    Query(q): Params,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let values = params(
        &q,
        &[(
            "timeout",
            serde_json::json!({"type": "number", "minimum": 0, "maximum": WAIT_MAX_S, "default": 60.0}),
        )],
    )?;
    // the bound as pydantic writes it in its message, `300`
    let timeout = values[0].as_ref().and_then(Json::as_f64).unwrap_or(60.0);
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    loop {
        let found = s.clone();
        let id = run_id.clone();
        let record = blocking(move || found.read(&id)).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if record.state.ended() || remaining.is_zero() {
            return Ok(ok(&record.summary()));
        }
        tokio::time::sleep(remaining.min(Duration::from_secs_f64(WAIT_POLL_S))).await;
    }
}

pub(super) async fn progress(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || {
        let record = s.read(&run_id)?;
        Ok(ok(&s.progress_of(&record)))
    })
    .await
}

pub(super) async fn logs(
    State(s): Shared,
    Path((run_id, task_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Params,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let values = params(
        &q,
        &[(
            "tail_lines",
            serde_json::json!({"type": "integer", "minimum": 0, "default": DEFAULT_TAIL_LINES}),
        )],
    )?;
    let tail = values[0].as_ref().and_then(Json::as_u64).unwrap_or(0);
    blocking(move || {
        let record = s.read(&run_id)?;
        let task_dir = s.task_dir(&record, &task_id)?;
        let lines = (tail > 0).then_some(tail as usize);
        let found = match s.engine.kept_logs(&task_dir, lines) {
            Some(found) => found,
            None => {
                let name = record
                    .backend_name
                    .as_ref()
                    .ok_or_else(|| ApiError::new(409, format!("run {run_id} has no workflow")))?;
                s.engine
                    .backend()
                    .logs(name, &task_id, lines)
                    .map_err(|e| ApiError::internal(&e))?
            }
        };
        let text: Vec<String> = found
            .iter()
            .map(|log| format!("==> {} ({}) <==\n{}", log.node, log.pod, log.text))
            .collect();
        Ok(plain(StatusCode::OK, &text.join("\n")))
    })
    .await
}

pub(super) async fn outputs(
    State(s): Shared,
    Path((run_id, task_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || {
        let record = s.read(&run_id)?;
        let task_dir = s.task_dir(&record, &task_id)?;
        let files: Vec<OutputFile> = views::outputs(&s.settings.store, &task_dir);
        Ok(ok(&files))
    })
    .await
}

fn stream_file(
    file: &FsPath,
    content_type: &'static str,
    extra: Option<(header::HeaderName, String)>,
) -> Result<Response, ApiError> {
    let handle = std::fs::File::open(file).map_err(|e| ApiError::internal(&e))?;
    let length = handle.metadata().map_err(|e| ApiError::internal(&e))?.len();
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(handle));
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    if let Some((name, value)) = extra
        && let Ok(value) = HeaderValue::from_str(&value)
    {
        headers.insert(name, value);
    }
    Ok(response)
}

pub(super) async fn output_file(
    State(s): Shared,
    Path((run_id, task_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Params,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let path = q
        .iter()
        .rev()
        .find(|(k, _)| k == "path")
        .map(|(_, v)| v.clone())
        .ok_or_else(|| ApiError::validation(vec![body::missing_query("path")]))?;
    let file = blocking(move || {
        let record = s.read(&run_id)?;
        s.output_file(&record, &task_id, &path)
    })
    .await?;
    stream_file(&file, "application/octet-stream", None)
}

pub(super) async fn output_archive(
    State(s): Shared,
    Path((run_id, task_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    let (out, name) = {
        let (id, task) = (run_id.clone(), task_id.clone());
        blocking(move || {
            let record = s.read(&id)?;
            Ok(s.task_dir(&record, &task)?.join("out"))
        })
        .await
        .map(|out| {
            (
                out,
                format!("attachment; filename=\"{run_id}-{task_id}.tar\""),
            )
        })?
    };
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::task::spawn_blocking(move || {
        let files = Service::archive_files(&out);
        super::archive::chunks(files, |chunk| {
            sender.blocking_send(Ok(Bytes::from(chunk))).is_ok()
        });
    });
    let mut response = Response::new(Body::from_stream(
        tokio_stream::wrappers::ReceiverStream::new(receiver),
    ));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    if let Ok(value) = HeaderValue::from_str(&name) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

pub(super) async fn cancel(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || match s.engine.cancel(&run_id) {
        Ok(record) => Ok(ok(&record.summary())),
        Err(CancelError::Unknown(_)) => Err(ApiError::new(
            404,
            format!("unknown run {}", repr_str(&run_id)),
        )),
        Err(CancelError::Refused(error)) => Err(ApiError::new(409, error)),
        Err(CancelError::Failed(error)) => Err(ApiError::internal(&error)),
    })
    .await
}

pub(super) async fn delete(
    State(s): Shared,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || Ok(ok(&s.delete(&run_id)?))).await
}

pub(super) async fn cleanup(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    s.caller(&headers)?;
    let request: CleanupRequest = body::model("CleanupRequest", body.as_ref())?;
    blocking(move || Ok(ok(&s.cleanup(&request)?))).await
}

pub(super) async fn usage(State(s): Shared, headers: HeaderMap) -> Result<Response, ApiError> {
    s.caller(&headers)?;
    blocking(move || {
        let mut usage = Usage {
            runs: IndexMap::new(),
            groups: IndexMap::new(),
        };
        for run in s.index(&RunFilter::default())? {
            let size = views::disk_usage(&run_dir(s.engine.store(), &run.summary.id));
            usage.runs.insert(run.summary.id.clone(), size);
            *usage
                .groups
                .entry(run.summary.group.clone().unwrap_or_default())
                .or_default() += size;
        }
        Ok(ok(&usage))
    })
    .await
}

pub(super) async fn compare(
    State(s): Shared,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    let body = json_body(&bytes)?;
    s.caller(&headers)?;
    let request: CompareRequest = body::model("CompareRequest", body.as_ref())?;
    blocking(move || {
        let store = s.engine.store().to_path_buf();
        crate::compare::compare_runs(&store, |id| s.engine.read(id).ok(), &request.runs)
            .map(|table| ok(&table))
            .map_err(|id| ApiError::new(404, format!("unknown run {}", repr_str(&id))))
    })
    .await
}
