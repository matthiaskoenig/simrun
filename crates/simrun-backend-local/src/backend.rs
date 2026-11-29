//! [`LocalBackend`]: the tasks of a run as processes on this machine.
//!
//! A thread per run starts the processes of the run, a thread per process
//! waits for its end; the state lives under one mutex with its condition
//! variable, and the callbacks of `subscribe` are called outside of it after
//! every start and end of a process.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use nix::sys::signal::Signal;
use serde_json::{Value as Json, json};
use simrun_core::admission::{self, Candidate, Grant};
use simrun_core::backend::{
    Backend, BackendError, BackendKind, BackendStatus, Callback, FailedAttempt, Placement, PodLog,
    RETRYING_PHASE,
};
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::{Pod, Registry};
use simrun_core::planner::{Node as MachineNode, PodShape, TaskPlan};
use simrun_core::podspec::{self, EXEC_COMMAND, STALE_MARGIN_S, WORKER_COMMAND};
use simrun_core::resources::{LearnedWork, ResourceKey, resource_key};
use simrun_core::store::{LocalCommands, RunRecord};
use simrun_core::value::Value;

use crate::env;
use crate::process::{
    SYS_CPU, cmdline, container, cpu_list, cpu_order, cpus, docker_kill, machine_memory_gb,
    on_cpus, signal_group, start_time, tail, which,
};

/// The phase of a node which waits for its cores.
pub const PENDING: &str = "Pending";
/// The phase of a node whose process runs.
pub const RUNNING: &str = "Running";
/// The phase of a node whose process succeeded.
pub const SUCCEEDED: &str = "Succeeded";
/// The phase of a node which failed.
pub const FAILED: &str = "Failed";
/// The phase of a node which never runs: a dependency failed or the run was
/// cancelled before it started.
pub const OMITTED: &str = "Omitted";
/// The refusal of what the local backend does not have.
pub const NOT_LOCAL: &str = "not on the local backend";
/// The retries of a node, `simrun.argo.RETRY_LIMIT`.
pub const RETRY_LIMIT: i64 = 100;
/// The ended runs whose status the backend keeps, the latest; an older one is
/// unknown, which the controller resolves from its record.
pub const ENDED_KEPT: usize = 64;
/// Seconds a process has to stop after SIGTERM, `simrun.worker.GRACE_S`.
pub const GRACE_S: f64 = 60.0;
/// The exit of a process which cannot start (a configuration error).
pub const EXIT_CONFIGURATION: i64 = 4;
/// The exit of a kill, as the out of memory killer kills: retried with the
/// retry memory.
pub const EXIT_POOL_BROKEN: i64 = 137;
/// The exit of a stop on SIGTERM: retried.
pub const EXIT_TERMINATED: i64 = 143;
/// The python harness the Rust harness replaces itself with for a type whose
/// implementation is `python` (`simrun_exec::bridge`), by the Rust command.
const BRIDGES: [(&str, &str); 3] = [
    ("simrun-worker", "from simrun.worker import main; main()"),
    (
        "simrun-merge",
        "from simrun.worker import merge_main; merge_main()",
    ),
    (
        "simrun-exec",
        "from simrun.worker import exec_main; exec_main()",
    ),
];

fn ended(phase: Option<&str>) -> bool {
    matches!(phase, Some(SUCCEEDED | FAILED | OMITTED))
}

fn waiting_phase(phase: Option<&str>) -> bool {
    matches!(phase, Some(PENDING | RETRYING_PHASE))
}

/// The name of the workflow of a run, `simrun.argo.workflow_name`.
pub fn workflow_name(run_id: &str) -> String {
    format!("simrun-{run_id}")
}

/// The work of a task as learned from the reports of the workers of its key and
/// its settings (`ResourceStore::work` of the service), by which the waiting
/// tasks share the cores of the machine.
#[derive(Clone)]
pub struct Learned(pub Arc<LearnedFn>);

/// What [`Learned`] calls with the key and the settings of a task.
pub type LearnedFn = dyn Fn(&ResourceKey, &IndexMap<String, Value>) -> LearnedWork + Send + Sync;

impl std::fmt::Debug for Learned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Learned")
    }
}

/// How the backend is set up; [`Options::new`] has the defaults of the python
/// backend and of the environment of the service.
#[derive(Debug, Clone)]
pub struct Options {
    /// The root of the store.
    pub store: PathBuf,
    /// The root of the scratch directories of the processes.
    pub scratch: PathBuf,
    /// The root of the venvs of the runs with snapshots, `envs` beside
    /// `scratch` without.
    pub envs: Option<PathBuf>,
    /// How a `command` task runs unless its run says otherwise
    /// (`RunRecord.local_commands`).
    pub commands: LocalCommands,
    /// The cores of the machine the tasks share, the CPUs of the process
    /// without.
    pub cores: Option<i64>,
    /// The memory of the machine in GiB, its physical memory without.
    pub memory_gb: Option<f64>,
    /// The python of the service: the base of the venvs of the runs with
    /// snapshots, activated on the `PATH` of the processes and the python of
    /// the python harness (`SIMRUN_PYTHON`); `SIMRUN_PYTHON` of the service by
    /// default, none without (then a run with snapshots cannot run, and a
    /// python type runs with the `python3` of `PATH`).
    pub python: Option<PathBuf>,
    /// The directory of the harness binaries (`simrun-worker`, `simrun-exec`):
    /// `SIMRUN_HARNESS_BIN` of the service, else the directory of the running
    /// executable.
    pub harness_bin: PathBuf,
    /// The manifest directories of the harness (`SIMRUN_TASK_TYPES`, a path
    /// list), the ones of the service by default.
    pub task_types: Option<OsString>,
    /// The environment of the processes before their `SIMRUN_*`: the one of the
    /// service without its `SIMRUN_*` by default.
    pub env: Vec<(OsString, OsString)>,
    /// Seconds a process has to stop after SIGTERM before it is killed.
    pub grace: Duration,
    /// The ended runs whose status the backend keeps.
    pub ended_kept: usize,
    /// The work of the tasks as learned; without it the waiting tasks share
    /// the cores equally.
    pub learned: Option<Learned>,
}

impl Options {
    /// The options of a store and a scratch directory with the defaults.
    pub fn new(store: impl Into<PathBuf>, scratch: impl Into<PathBuf>) -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let harness_bin = var("SIMRUN_HARNESS_BIN").map_or_else(
            || {
                std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(Path::to_path_buf))
                    .unwrap_or_default()
            },
            PathBuf::from,
        );
        Self {
            store: store.into(),
            scratch: scratch.into(),
            envs: None,
            commands: LocalCommands::Direct,
            cores: None,
            memory_gb: None,
            python: var("SIMRUN_PYTHON").map(PathBuf::from),
            harness_bin,
            task_types: var("SIMRUN_TASK_TYPES"),
            // the variables of the service, e.g. of a shell, are no business of a task
            env: std::env::vars_os()
                .filter(|(k, _)| !k.as_encoded_bytes().starts_with(b"SIMRUN_"))
                .collect(),
            grace: Duration::from_secs_f64(GRACE_S),
            ended_kept: ENDED_KEPT,
            learned: None,
        }
    }
}

/// The settings of the backend, resolved.
#[derive(Debug)]
struct Config {
    store: PathBuf,
    scratch: PathBuf,
    envs: PathBuf,
    commands: LocalCommands,
    cores: i64,
    /// The CPU of every core (slot) of the machine, which a process of its
    /// cores is pinned to, in [`cpu_order`]; None with more cores than the
    /// CPUs of the service, and on macOS, which cannot pin a process.
    cpus: Option<Vec<usize>>,
    memory_gb: f64,
    hostname: String,
    python: Option<PathBuf>,
    harness_bin: PathBuf,
    task_types: Option<OsString>,
    env: Vec<(OsString, OsString)>,
    grace: Duration,
    ended_kept: usize,
    learned: Option<Learned>,
}

impl Config {
    fn task_dir(&self, run_id: &str, task_id: &str) -> PathBuf {
        self.store
            .join("runs")
            .join(run_id)
            .join("tasks")
            .join(task_id)
    }

    fn path(&self) -> Option<&OsStr> {
        self.env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.as_os_str())
    }
}

/// A running process of a node.
#[derive(Debug, Clone)]
struct Running {
    pid: u32,
    exited: Arc<AtomicBool>,
}

/// A node of the DAG of a run: one process per attempt.
#[derive(Debug)]
struct Node {
    /// `<task>-w0` or `<task>`, as Argo names it; the key of its failed attempts.
    name: String,
    task_id: String,
    /// The names of the nodes it reads from.
    dependencies: Vec<String>,
    /// The command of its process, inside the container with an image.
    command: Vec<String>,
    /// The `SIMRUN_*` of its process besides the ones of the attempt.
    env: IndexMap<String, String>,
    shape: PodShape,
    /// The fewest cores it runs with, its cores for a task of fixed cores.
    min_cores: i64,
    /// The most cores it can use: the processes of its plan.
    max_cores: i64,
    /// Its memory besides its processes in GiB, the hint of its type; None for
    /// a task whose cores and memory are those of its plan, not a share.
    memory_base_gb: Option<f64>,
    /// The CPU seconds of its work as learned.
    work_s: Option<f64>,
    /// The cores (slots of the machine) and the memory of its admission, until
    /// its attempt ended.
    grant: Option<Taken>,
    scratch: PathBuf,
    /// Its `SIMRUN_WORKER`, None for an unsplit task.
    worker: Option<String>,
    /// The image its command runs in with `docker run`, None to run it directly.
    image: Option<String>,
    /// Whether it runs the harness, which gets the python and the manifests.
    harness: bool,
    /// None while it waits for its dependencies.
    phase: Option<&'static str>,
    /// Whether its cores are taken and its process is to be started.
    admitted: bool,
    attempt: i64,
    /// Whether the attempt has the retry memory: the one before was killed.
    retry_memory: bool,
    process: Option<Running>,
    container: Option<String>,
    failed: Vec<FailedAttempt>,
}

/// What an admitted node holds of the machine.
#[derive(Debug, Clone)]
struct Taken {
    /// The cores, by their slots.
    slots: Vec<usize>,
    grant: Grant,
}

impl Node {
    /// What it waits for in its admission, with the retry memory per process
    /// after a kill for memory.
    fn candidate(&self) -> Candidate {
        let shape = &self.shape;
        let Some(memory_base_gb) = self.memory_base_gb else {
            let memory = if self.retry_memory {
                shape.retry_memory_gb
            } else {
                shape.memory_gb
            };
            return Candidate {
                min_cores: self.min_cores,
                max_cores: self.max_cores,
                memory_base_gb: memory as f64,
                per_worker_gb: 0.0,
                work_s: self.work_s,
            };
        };
        let mut candidate = Candidate {
            min_cores: self.min_cores,
            max_cores: self.max_cores,
            memory_base_gb,
            per_worker_gb: shape.per_worker_gb,
            work_s: self.work_s,
        };
        if self.retry_memory {
            // the processes the retry memory of the plan holds
            candidate.per_worker_gb = shape.retry_per_worker_gb;
            while candidate.max_cores > 1
                && candidate.memory_gb(candidate.max_cores) > shape.retry_memory_gb
            {
                candidate.max_cores -= 1;
            }
        }
        candidate
    }
}

/// Give back what a node holds of the machine.
fn release(taken: &mut [bool], memory_used: &mut i64, node: &mut Node) {
    if let Some(held) = node.grant.take() {
        for slot in held.slots {
            taken[slot] = false;
        }
        *memory_used -= held.grant.memory_gb;
    }
}

/// A submitted run: its nodes in topological order.
#[derive(Debug)]
struct Run {
    name: String,
    id: String,
    nodes: IndexMap<String, Node>,
    /// The paths of its snapshots, installed into its venv.
    snapshots: Vec<String>,
    cancelled: bool,
    /// The python of its venv once created.
    python: Option<PathBuf>,
    /// Why its venv could not be created, for every later process.
    env_error: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    /// The runs by name, in the order of their submission.
    runs: IndexMap<String, Run>,
    /// The runs with a node which has not ended, in the order of submission.
    active: Vec<String>,
    /// The ended runs in the order of their end, the latest `ended_kept`.
    ended: VecDeque<String>,
    /// Whether a core (slot) of the machine is held by a node.
    taken: Vec<bool>,
    /// The memory the admitted nodes hold in GiB.
    memory_used: i64,
    closed: bool,
    /// The threads of the runs which have not returned.
    drivers: usize,
}

struct Inner {
    config: Config,
    state: Mutex<State>,
    cond: Condvar,
    callbacks: Mutex<Vec<Arc<Callback>>>,
}

/// The statuses of runs, the placements and the active runs in one consistent
/// view of the backend.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// The status of every run asked for, in the order asked.
    pub statuses: Vec<Result<BackendStatus, BackendError>>,
    /// A placement per running process.
    pub placements: Vec<Placement>,
    /// The runs with a node which has not ended, in the order of submission.
    pub active: Vec<String>,
}

/// A backend which runs the tasks of a run as processes on this machine.
///
/// A split task runs as its coordinator (`simrun-worker` with
/// `SIMRUN_ROLE=base` and `SIMRUN_MERGE=1`, which merges itself), the command
/// of an unsplit plugin type through `simrun-exec` and a `command` task with
/// its args directly or in its image with `docker run`. A task starts when the
/// tasks it reads from succeeded and its cores fit into the free cores of the
/// machine; the tasks of several runs take them in the order of their
/// submission.
pub struct LocalBackend {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBackend")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

impl LocalBackend {
    /// The backend of the options.
    pub fn new(options: Options) -> Self {
        let scratch = absolute(&options.scratch);
        let envs = options.envs.as_deref().map_or_else(
            || {
                absolute(
                    &options
                        .scratch
                        .parent()
                        .unwrap_or(Path::new(""))
                        .join("envs"),
                )
            },
            absolute,
        );
        let available = cpu_order(&cpus(), Path::new(SYS_CPU));
        let cores = options
            .cores
            .filter(|&c| c > 0)
            .unwrap_or((available.len() as i64).max(1));
        let config = Config {
            store: absolute(&options.store),
            scratch,
            envs,
            commands: options.commands,
            cores,
            #[cfg(target_os = "linux")]
            cpus: (available.len() as i64 >= cores).then(|| available[..cores as usize].to_vec()),
            // macOS cannot pin a process to CPUs
            #[cfg(target_os = "macos")]
            cpus: None,
            memory_gb: options.memory_gb.unwrap_or_else(machine_memory_gb),
            hostname: nix::unistd::gethostname()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "localhost".to_owned()),
            python: options.python,
            harness_bin: options.harness_bin,
            task_types: options.task_types,
            env: options.env,
            grace: options.grace,
            ended_kept: options.ended_kept,
            learned: options.learned,
        };
        let state = State {
            taken: vec![false; cores as usize],
            ..State::default()
        };
        Self {
            inner: Arc::new(Inner {
                config,
                state: Mutex::new(state),
                cond: Condvar::new(),
                callbacks: Mutex::new(Vec::new()),
            }),
        }
    }

    /// The root of the store.
    pub fn store(&self) -> &Path {
        &self.inner.config.store
    }

    /// The root of the scratch directories.
    pub fn scratch(&self) -> &Path {
        &self.inner.config.scratch
    }

    /// The root of the venvs of the runs with snapshots.
    pub fn envs(&self) -> &Path {
        &self.inner.config.envs
    }

    /// The CPU of every core of the machine, which a process of its cores runs
    /// on; None when the processes are not pinned.
    pub fn cpus(&self) -> Option<&[usize]> {
        self.inner.config.cpus.as_deref()
    }

    /// The cores of the machine the tasks share.
    pub fn cores(&self) -> i64 {
        self.inner.config.cores
    }

    /// The memory of the machine in GiB.
    pub fn memory_gb(&self) -> f64 {
        self.inner.config.memory_gb
    }

    /// The name of the machine, its one node.
    pub fn hostname(&self) -> &str {
        &self.inner.config.hostname
    }

    /// The directory of the harness binaries.
    pub fn harness_bin(&self) -> &Path {
        &self.inner.config.harness_bin
    }

    /// The statuses of runs, the placements and the active runs at one moment.
    pub fn view(&self, names: &[&str]) -> View {
        let state = self.inner.lock();
        View {
            statuses: names.iter().map(|n| status_of(&state, n)).collect(),
            placements: self.inner.placements(&state),
            active: state.active.clone(),
        }
    }

    /// Kill the processes of runs which a service before left running.
    ///
    /// A service which died without ending its processes (SIGKILL, out of
    /// memory) leaves their pid files beside their logs. The process group of
    /// each is killed, and its container, unless its run is one of this backend
    /// or its leader is not the process of the file any more (another start time
    /// or command line: a reused pid); the files are removed. Returns the
    /// process groups killed.
    pub fn kill_orphans(&self) -> usize {
        let live: HashSet<String> = self
            .inner
            .lock()
            .runs
            .values()
            .map(|r| r.id.clone())
            .collect();
        let mut killed = 0;
        for path in pid_files(&self.inner.config.store) {
            let run_id = path
                .ancestors()
                .nth(4)
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if live.contains(&run_id) {
                continue;
            }
            let record = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str::<Json>(&text).map_err(|e| e.to_string()))
                .and_then(|record| match pid_of(&record) {
                    Some(pid) => Ok((record, pid)),
                    None => Err("no pid".to_owned()),
                });
            let (record, pid) = match record {
                Ok(found) => found,
                Err(error) => {
                    log::warn!("pid file {}: {error}", path.display());
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
            };
            let argv: Option<Vec<String>> = record
                .get("argv")
                .and_then(|a| serde_json::from_value(a.clone()).ok());
            let same = record
                .get("start")
                .and_then(Json::as_u64)
                .is_some_and(|start| {
                    start_time(pid) == Some(start)
                        && argv
                            .as_deref()
                            .zip(cmdline(pid))
                            .is_some_and(|(argv, line)| same_command(argv, &line))
                });
            if same {
                log::warn!(
                    "killing the orphaned process group {pid} ({})",
                    path.display()
                );
                signal_group(pid, Signal::SIGKILL);
                killed += 1;
            }
            if let Some(container) = record.get("container").and_then(Json::as_str) {
                docker_kill(container, None, self.inner.config.path());
            }
            let _ = std::fs::remove_file(&path);
        }
        killed
    }
}

/// The pid of a pid file, as python's `int(record["pid"])` reads it.
fn pid_of(record: &Json) -> Option<u32> {
    let pid = record.get("pid")?;
    let value = match pid {
        Json::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Json::String(s) => s.trim().parse().ok(),
        Json::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }?;
    u32::try_from(value).ok()
}

/// Whether the command line of a process is the one a backend started: the
/// argv of its pid file, or the python harness the Rust harness replaced itself
/// with (the bridge of a python type), whose start time stays the one of the file.
fn same_command(argv: &[String], line: &[String]) -> bool {
    if argv == line {
        return true;
    }
    let Some(command) = argv
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(OsStr::to_str)
    else {
        return false;
    };
    BRIDGES.iter().any(|(name, code)| {
        *name == command && line.get(1..3) == Some(&["-c".to_owned(), (*code).to_owned()][..])
    })
}

/// The pid files below the store, `runs/*/tasks/*/logs/*.pid`.
fn pid_files(store: &Path) -> Vec<PathBuf> {
    let dirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    let mut files = Vec::new();
    for run in dirs(&store.join("runs")) {
        for task in dirs(&run.join("tasks")) {
            files.extend(
                dirs(&task.join("logs"))
                    .into_iter()
                    .filter(|p| p.extension().is_some_and(|x| x == "pid")),
            );
        }
    }
    files
}

fn status_of(state: &State, name: &str) -> Result<BackendStatus, BackendError> {
    let run = state
        .runs
        .get(name)
        .ok_or_else(|| BackendError::Unknown(name.to_owned()))?;
    let nodes: Vec<&Node> = run.nodes.values().collect();
    let phase = if run.cancelled {
        FAILED
    } else if nodes.iter().any(|n| !ended(n.phase)) {
        RUNNING
    } else if nodes.iter().all(|n| n.phase == Some(SUCCEEDED)) {
        SUCCEEDED
    } else {
        FAILED
    };
    Ok(BackendStatus {
        phase: phase.to_owned(),
        tasks: nodes
            .iter()
            .filter_map(|n| n.phase.map(|p| (n.name.clone(), p.to_owned())))
            .collect(),
        failed: nodes
            .iter()
            .filter(|n| !n.failed.is_empty())
            .map(|n| (n.name.clone(), n.failed.clone()))
            .collect(),
    })
}

/// Put the directory of `python` first on the `PATH` of `env`, as `activate`
/// does, and name its venv in `VIRTUAL_ENV`.
fn activate(env: &mut BTreeMap<OsString, OsString>, python: &Path, venv: Option<&Path>) {
    if let Some(venv) = venv {
        env.insert("VIRTUAL_ENV".into(), venv.into());
    }
    let mut path = python
        .parent()
        .unwrap_or(Path::new(""))
        .as_os_str()
        .to_owned();
    if let Some(old) = env.get(OsStr::new("PATH")).filter(|p| !p.is_empty()) {
        path.push(":");
        path.push(old);
    }
    env.insert("PATH".into(), path);
}

/// The venv of a python, the directory above its `bin` when it has a
/// `pyvenv.cfg` (`sys.prefix != sys.base_prefix`).
fn venv_of(python: &Path) -> Option<&Path> {
    python
        .parent()
        .and_then(Path::parent)
        .filter(|prefix| prefix.join("pyvenv.cfg").is_file())
}

/// What the start of an attempt needs of its node, taken under the lock.
struct Launch {
    run_id: String,
    task_id: String,
    node: String,
    attempt: i64,
    command: Vec<String>,
    env: IndexMap<String, String>,
    shape: PodShape,
    retry_memory: bool,
    scratch: PathBuf,
    image: Option<String>,
    harness: bool,
    snapshots: bool,
    /// Its cores and memory.
    grant: Grant,
    /// The CPUs of its cores, None when they are not pinned.
    cpus: Option<Vec<usize>>,
}

/// A started process and its container.
struct Started {
    child: Child,
    container: Option<String>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // a panic of a thread of the backend leaves the state as it was
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.cond
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn placements(&self, state: &State) -> Vec<Placement> {
        let hostname = &self.config.hostname;
        state
            .runs
            .values()
            .flat_map(|run| {
                run.nodes
                    .values()
                    .filter(|n| n.process.is_some())
                    .map(|node| Placement {
                        workflow: run.name.clone(),
                        dag_task: node.name.clone(),
                        pod: format!("{}-{}-{}", run.name, node.name, node.attempt),
                        node: Some(hostname.clone()),
                        phase: RUNNING.to_owned(),
                        cores: node.grant.as_ref().map_or(0, |t| t.grant.cores) as f64,
                        memory_gb: node.grant.as_ref().map_or(0, |t| t.grant.memory_gb) as f64,
                        worker: node.worker.clone(),
                        attempt: Some(node.attempt),
                    })
            })
            .collect()
    }

    /// The nodes of a run in topological order, with commands and environment.
    fn nodes(
        &self,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        cluster: &ClusterConfig,
    ) -> Result<IndexMap<String, Node>, BackendError> {
        let config = &self.config;
        let invalid = |e: &dyn std::fmt::Display| BackendError::Invalid(e.to_string());
        let commands = record.local_commands.unwrap_or(config.commands);
        let type_of = |name: &str| {
            types.get(name).ok_or_else(|| {
                BackendError::Invalid(format!(
                    "unknown task type {}",
                    simrun_core::pyfmt::repr_str(name)
                ))
            })
        };
        let mut names = IndexMap::new();
        for task in &record.workflow.tasks {
            let name = if type_of(&task.task_type)?.splittable {
                format!("{}-w0", task.id)
            } else {
                task.id.clone()
            };
            names.insert(task.id.as_str(), name);
        }
        let store = config.store.to_string_lossy().into_owned();
        let mut nodes = IndexMap::new();
        for task in record.workflow.order().map_err(|e| invalid(&e))? {
            let task_type = type_of(&task.task_type)?;
            let shape = plans
                .get(&task.id)
                .ok_or_else(|| BackendError::Invalid(format!("no plan of task {}", task.id)))?
                .shape
                .clone();
            let name = names[task.id.as_str()].clone();
            let max_cores = shape.cores.min(config.cores).max(1);
            // a command of its cores, or one process: its plan; else a share
            let fixed =
                !task_type.splittable && (task_type.pod == Pod::Settings || !task_type.uses_cores);
            let plan = &plans[&task.id];
            let work_s = config.learned.as_ref().and_then(|learned| {
                let model = record.sources.first().map_or("", |s| s.name.as_str());
                let key = resource_key(task_type, &task.settings, model);
                (learned.0)(&key, &task.settings).of(plan.units)
            });
            let mut scratch = config.scratch.join(&record.id).join(&task.id);
            if task_type.splittable {
                scratch = scratch.join(&name);
            }
            let scratch_text = scratch.to_string_lossy().into_owned();
            let mut env =
                podspec::env_values(record, task, task_type, &shape, &store, &scratch_text)
                    .map_err(|e| invalid(&e))?;
            env.insert("SIMRUN_NODE".to_owned(), config.hostname.clone());
            // the cgroup is the one of the machine or the session, not the task's
            env.insert("SIMRUN_MEMORY_SOURCE".to_owned(), "process".to_owned());
            if !env["SIMRUN_EDITABLE"].is_empty() {
                // installed into the venv of the run, which the harness runs in
                env.insert("SIMRUN_SOURCES_INSTALLED".to_owned(), "1".to_owned());
            }
            let mut image = None;
            let mut worker = None;
            let harness;
            let command = if task_type.splittable {
                harness = true;
                worker = Some(name.clone());
                env.insert("SIMRUN_WORKER".to_owned(), name.clone());
                env.insert("SIMRUN_ROLE".to_owned(), "base".to_owned());
                env.insert("SIMRUN_MERGE".to_owned(), "1".to_owned());
                env.insert(
                    "SIMRUN_STALE_S".to_owned(),
                    (cluster.grace_s + STALE_MARGIN_S).to_string(),
                );
                vec![self.bin(WORKER_COMMAND)]
            } else {
                // a run of this backend has no image: a plugin type runs its
                // command here and a `command` task its args, in its image with
                // `docker run`
                let argv = podspec::unsplit_argv(record, task, task_type, &store, &scratch_text)
                    .map_err(|e| invalid(&e))?;
                harness = argv[0] == EXEC_COMMAND;
                if harness {
                    let mut command = vec![self.bin(EXEC_COMMAND)];
                    command.extend(argv[1..].iter().cloned());
                    command
                } else {
                    if commands == LocalCommands::Docker {
                        image = Some(
                            podspec::unsplit_command(
                                record,
                                task,
                                task_type,
                                &store,
                                &scratch_text,
                            )
                            .map_err(|e| invalid(&e))?
                            .0,
                        );
                    }
                    argv
                }
            };
            if harness && let Some(dirs) = &config.task_types {
                env.insert(
                    "SIMRUN_TASK_TYPES".to_owned(),
                    dirs.to_string_lossy().into_owned(),
                );
            }
            nodes.insert(
                name.clone(),
                Node {
                    name,
                    task_id: task.id.clone(),
                    dependencies: task
                        .dependencies()
                        .iter()
                        .map(|d| names.get(d).cloned().unwrap_or_else(|| (*d).to_owned()))
                        .collect(),
                    command,
                    env,
                    shape,
                    min_cores: if fixed { max_cores } else { 1 },
                    max_cores,
                    memory_base_gb: (!fixed).then_some(task_type.hint.memory_base_gb),
                    work_s,
                    grant: None,
                    scratch,
                    worker,
                    image,
                    harness,
                    phase: None,
                    admitted: false,
                    attempt: 0,
                    retry_memory: false,
                    process: None,
                    container: None,
                    failed: Vec::new(),
                },
            );
        }
        Ok(nodes)
    }

    fn bin(&self, command: &str) -> String {
        self.config
            .harness_bin
            .join(command)
            .to_string_lossy()
            .into_owned()
    }

    /// Decide the nodes which wait or are omitted, admit the ones which fit.
    ///
    /// A node whose dependencies succeeded waits for its cores (`Pending`), one
    /// whose dependency failed or was omitted is omitted. The waiting nodes are
    /// admitted in the order of their runs and of the DAG with a share of the
    /// free cores and memory ([`admission::admit`]): the first which does not
    /// fit stops the admission, so a large task is not passed by smaller ones
    /// forever.
    fn advance(&self, state: &mut State) {
        let State {
            runs,
            active,
            ended: ended_runs,
            taken,
            memory_used,
            ..
        } = state;
        active.retain(|name| {
            let Some(run) = runs.get_mut(name) else {
                return false;
            };
            let keys: Vec<String> = run.nodes.keys().cloned().collect();
            for key in keys {
                if run.nodes[&key].phase.is_some() {
                    continue;
                }
                let phases: Vec<Option<&str>> = run.nodes[&key]
                    .dependencies
                    .iter()
                    .map(|d| run.nodes.get(d).and_then(|n| n.phase))
                    .collect();
                let cancelled = run.cancelled;
                let node = &mut run.nodes[&key];
                if cancelled || phases.iter().any(|p| matches!(p, Some(FAILED | OMITTED))) {
                    node.phase = Some(OMITTED);
                } else if phases.iter().all(|p| *p == Some(SUCCEEDED)) {
                    node.phase = Some(PENDING);
                }
            }
            if run.nodes.values().all(|n| ended(n.phase)) {
                ended_runs.push_back(run.name.clone());
                return false;
            }
            true
        });
        while ended_runs.len() > self.config.ended_kept {
            if let Some(name) = ended_runs.pop_front() {
                runs.shift_remove(&name);
            }
        }
        let mut waiting: Vec<(String, String)> = Vec::new();
        let mut candidates = Vec::new();
        for name in active.iter() {
            let Some(run) = runs.get(name) else {
                continue;
            };
            if run.cancelled {
                continue;
            }
            for node in run.nodes.values() {
                if waiting_phase(node.phase) && !node.admitted && node.grant.is_none() {
                    waiting.push((name.clone(), node.name.clone()));
                    candidates.push(node.candidate());
                }
            }
        }
        if !candidates.is_empty() {
            let free = taken.iter().filter(|t| !**t).count() as i64;
            let idle = free == taken.len() as i64 && *memory_used == 0;
            let grants = admission::admit(
                free,
                self.config.memory_gb - *memory_used as f64,
                idle,
                &candidates,
            );
            for ((name, node), grant) in waiting.iter().zip(grants) {
                let slots: Vec<usize> = (0..taken.len())
                    .filter(|&slot| !taken[slot])
                    .take(grant.cores as usize)
                    .collect();
                for &slot in &slots {
                    taken[slot] = true;
                }
                *memory_used += grant.memory_gb;
                let node = &mut runs[name].nodes[node];
                node.grant = Some(Taken { slots, grant });
                node.admitted = true;
            }
        }
        self.cond.notify_all();
    }

    fn submit(
        self: &Arc<Self>,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        cluster: &ClusterConfig,
    ) -> Result<String, BackendError> {
        let name = workflow_name(&record.id);
        let closed = || BackendError::Failed("the local backend is closed".to_owned());
        {
            let state = self.lock();
            if state.closed {
                return Err(closed());
            }
            if state.runs.contains_key(&name) {
                return Ok(name);
            }
        }
        let snapshots: Vec<String> = record
            .sources
            .iter()
            .filter(|s| !s.snapshot.is_empty())
            .map(|s| {
                self.config
                    .store
                    .join(&s.snapshot)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let run = Run {
            name: name.clone(),
            id: record.id.clone(),
            nodes: self.nodes(record, plans, types, cluster)?,
            snapshots: snapshots.clone(),
            cancelled: false,
            python: None,
            env_error: None,
        };
        {
            let mut state = self.lock();
            if state.closed {
                return Err(closed());
            }
            if state.runs.contains_key(&name) {
                return Ok(name);
            }
            state.runs.insert(name.clone(), run);
            state.active.push(name.clone());
            state.drivers += 1;
            self.advance(&mut state);
        }
        let inner = Arc::clone(self);
        let (thread_name, run_id) = (name.clone(), record.id.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("local-{}", record.id))
            .spawn(move || inner.drive(&thread_name, &run_id, !snapshots.is_empty()));
        if let Err(error) = spawned {
            let mut state = self.lock();
            state.drivers -= 1;
            drop(state);
            log::error!("run {}: its thread cannot start: {error}", record.id);
        }
        log::info!("run {} submitted to the local backend", record.id);
        Ok(name)
    }

    /// Start the admitted nodes of a run until every node of it ended.
    fn drive(self: &Arc<Self>, name: &str, run_id: &str, snapshots: bool) {
        loop {
            let mut starts = Vec::new();
            {
                let mut state = self.lock();
                while let Some(run) = state.runs.get_mut(name) {
                    starts = run
                        .nodes
                        .values()
                        .filter(|n| n.admitted)
                        .map(|n| n.name.clone())
                        .collect();
                    if !starts.is_empty() || run.nodes.values().all(|n| ended(n.phase)) {
                        for node in &starts {
                            // running from here: a cancel leaves it to `start`
                            let node = &mut run.nodes[node];
                            node.admitted = false;
                            node.phase = Some(RUNNING);
                        }
                        break;
                    }
                    state = self.wait(state);
                }
            }
            if starts.is_empty() {
                if snapshots {
                    let _ = std::fs::remove_dir_all(self.config.envs.join(run_id));
                }
                log::info!("run {run_id} ended on the local backend");
                let mut state = self.lock();
                state.drivers -= 1;
                self.cond.notify_all();
                return;
            }
            for node in starts {
                self.start(name, &node);
            }
        }
    }

    /// Start the process of the current attempt of a node, unless cancelled.
    ///
    /// A process which cannot start fails the attempt with exit 4, so its cores
    /// are free again.
    fn start(self: &Arc<Self>, name: &str, node_name: &str) {
        let launch = {
            let mut guard = self.lock();
            let state = &mut *guard;
            let Some(run) = state.runs.get_mut(name) else {
                return;
            };
            let node = &mut run.nodes[node_name];
            if run.cancelled {
                node.phase = Some(if node.attempt == 0 { OMITTED } else { FAILED });
                release(&mut state.taken, &mut state.memory_used, node);
                self.advance(state);
                return;
            }
            let held = node.grant.clone().expect("a started node was admitted");
            Launch {
                run_id: run.id.clone(),
                task_id: node.task_id.clone(),
                node: node.name.clone(),
                attempt: node.attempt,
                command: node.command.clone(),
                env: node.env.clone(),
                shape: node.shape.clone(),
                retry_memory: node.retry_memory,
                scratch: node.scratch.clone(),
                image: node.image.clone(),
                harness: node.harness,
                snapshots: !run.snapshots.is_empty(),
                grant: held.grant,
                cpus: self
                    .config
                    .cpus
                    .as_ref()
                    .map(|cpus| held.slots.iter().map(|&slot| cpus[slot]).collect()),
            }
        };
        let Some(started) = self.launch(name, &launch) else {
            self.finish(name, node_name, EXIT_CONFIGURATION);
            return;
        };
        let running = Running {
            pid: started.child.id(),
            exited: Arc::new(AtomicBool::new(false)),
        };
        let cancelled = {
            let mut state = self.lock();
            match state.runs.get_mut(name) {
                Some(run) => {
                    run.nodes[node_name].process = Some(running.clone());
                    run.cancelled
                }
                None => true,
            }
        };
        if cancelled {
            self.terminate(vec![(running.clone(), started.container.clone())]);
        }
        let inner = Arc::clone(self);
        let thread_name = format!("local-{}-{node_name}", launch.run_id);
        let what = format!("run {}: no thread waits for {}", launch.run_id, launch.node);
        let (name, node_name) = (name.to_owned(), node_name.to_owned());
        let thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || inner.wait_for(&name, &node_name, &launch, started, &running));
        if let Err(error) = thread {
            // the process runs on without a waiter: it is ended with its group
            log::error!("{what}: {error}");
        }
        self.notify();
    }

    /// The process of the current attempt of a node, None (and a line in its
    /// log) when the command cannot start.
    ///
    /// The first process of a run with snapshots creates the venv of the run,
    /// the output of its installer in the log of the process.
    fn launch(&self, name: &str, launch: &Launch) -> Option<Started> {
        let config = &self.config;
        let logs = config
            .task_dir(&launch.run_id, &launch.task_id)
            .join("logs");
        if let Err(error) =
            std::fs::create_dir_all(&logs).and(std::fs::create_dir_all(&launch.scratch))
        {
            log::error!(
                "run {}: {} cannot start: {error}",
                launch.run_id,
                launch.node
            );
            return None;
        }
        let shape = &launch.shape;
        let mut values = launch.env.clone();
        values.insert("SIMRUN_ATTEMPT".to_owned(), launch.attempt.to_string());
        // the cores and the memory of its admission, by which the harness sizes
        // its pool
        values.insert("SIMRUN_CORES".to_owned(), launch.grant.cores.to_string());
        values.insert(
            "SIMRUN_MEMORY_LIMIT_GB".to_owned(),
            podspec::number(launch.grant.memory_gb as f64),
        );
        if launch.retry_memory {
            values.insert(
                "SIMRUN_MEMORY_PER_WORKER_GB".to_owned(),
                podspec::number(shape.retry_per_worker_gb),
            );
        }
        let mut env: BTreeMap<OsString, OsString> = config.env.iter().cloned().collect();
        if let Some(root) = values.get_mut("PYTHONPATH")
            && let Some(path) = env.get(OsStr::new("PYTHONPATH")).filter(|p| !p.is_empty())
        {
            // the root of the model first, the path of the service after it
            *root = format!("{root}:{}", path.to_string_lossy());
        }
        env.extend(values.iter().map(|(k, v)| (k.into(), v.into())));
        let log_path = logs.join(format!("{}-{}.log", launch.node, launch.attempt));
        let mut out = match OpenOptions::new().create(true).append(true).open(&log_path) {
            Ok(out) => out,
            Err(error) => {
                log::error!(
                    "run {}: {} cannot start: {error}",
                    launch.run_id,
                    launch.node
                );
                return None;
            }
        };
        let mut argv = launch.command.clone();
        let mut container_name = None;
        let mut error = None;
        let mut python = config.python.clone();
        if let Some(image) = &launch.image {
            let name_of = container(&launch.run_id, &launch.node, launch.attempt);
            if let Some(run) = self.lock().runs.get_mut(name) {
                run.nodes[&launch.node].container = Some(name_of.clone());
            }
            let ids = format!(
                "{}:{}",
                nix::unistd::getuid().as_raw(),
                nix::unistd::getgid().as_raw()
            );
            let volume = |p: &Path| format!("{}:{}", p.display(), p.display());
            let mut docker: Vec<String> = ["docker", "run", "--rm", "--init", "--name"]
                .map(str::to_owned)
                .to_vec();
            docker.extend([
                name_of.clone(),
                "-v".to_owned(),
                volume(&config.store),
                "-v".to_owned(),
                volume(&config.scratch),
                "--user".to_owned(),
                ids,
            ]);
            if let Some(cpus) = &launch.cpus {
                docker.push(format!("--cpuset-cpus={}", cpu_list(cpus)));
            }
            for (k, v) in &values {
                docker.push("-e".to_owned());
                docker.push(format!("{k}={v}"));
            }
            docker.push(image.clone());
            docker.extend(launch.command.iter().cloned());
            argv = docker;
            container_name = Some(name_of);
            if which(
                "docker",
                env.get(OsStr::new("PATH")).map(OsString::as_os_str),
            )
            .is_none()
            {
                error = Some(format!(
                    "docker is not installed: task {} cannot run",
                    launch.task_id
                ));
            }
        } else if launch.snapshots {
            match self.environment(name, &launch.node, &mut out) {
                Some(venv_python) => {
                    if config
                        .python
                        .as_ref()
                        .is_some_and(|p| argv.first().map(String::as_str) == p.to_str())
                    {
                        argv[0] = venv_python.to_string_lossy().into_owned();
                    }
                    activate(
                        &mut env,
                        &venv_python,
                        venv_python.parent().and_then(Path::parent),
                    );
                    python = Some(venv_python);
                }
                None => {
                    error = self
                        .lock()
                        .runs
                        .get(name)
                        .and_then(|r| r.env_error.clone())
                        .or_else(|| Some("the venv of the run cannot be created".to_owned()));
                }
            }
        } else if let Some(python) = &config.python {
            // the environment of the service, activated as the one of an image
            // is: a command of a plugin (`python -m ...`) finds its python
            activate(&mut env, python, venv_of(python));
        }
        if launch.harness
            && let Some(python) = &python
        {
            // the python of the python plugins and of the bridge of the harness
            env.insert("SIMRUN_PYTHON".into(), python.into());
        }
        if error.is_none() {
            match on_cpus(launch.cpus.as_deref(), || spawn(&argv, &env, &out)) {
                Ok(child) => {
                    write_pid(&logs, launch, child.id(), &argv, container_name.as_deref());
                    return Some(Started {
                        child,
                        container: container_name,
                    });
                }
                Err(e) => {
                    error = Some(format!(
                        "the command of task {} cannot start: {e}",
                        launch.task_id
                    ));
                }
            }
        }
        let error = error.unwrap_or_default();
        let _ = writeln!(out, "{error}");
        log::error!("run {}: {error}", launch.run_id);
        None
    }

    /// The python of the venv of a run, created by its first process.
    ///
    /// Called by the thread of the run only, so the venv is created once.
    fn environment(&self, name: &str, node: &str, log: &mut File) -> Option<PathBuf> {
        let (run_id, snapshots) = {
            let state = self.lock();
            let run = state.runs.get(name)?;
            if run.python.is_some() || run.env_error.is_some() {
                return run.python.clone();
            }
            (run.id.clone(), run.snapshots.clone())
        };
        let created = match &self.config.python {
            Some(python) => env::create(
                &self.config.envs.join(&run_id),
                python,
                self.config.path(),
                &snapshots,
                log,
                &|| self.lock().runs.get(name).is_none_or(|r| r.cancelled),
            ),
            None => Err(env::RunEnvironmentError(
                "the venv of the run cannot be created: the service has no python".to_owned(),
            )),
        };
        let mut state = self.lock();
        let run = state.runs.get_mut(name)?;
        match created {
            Ok(python) => run.python = Some(python),
            Err(error) => run.env_error = Some(format!("{error} (see the log of {node})")),
        }
        run.python.clone()
    }

    /// Wait for the end of a process, then end the rest of its process group.
    fn wait_for(
        self: &Arc<Self>,
        name: &str,
        node: &str,
        launch: &Launch,
        mut started: Started,
        running: &Running,
    ) {
        let logs = self
            .config
            .task_dir(&launch.run_id, &launch.task_id)
            .join("logs");
        let code = match started.child.wait() {
            // a process killed by a signal exits 128 + the signal, as in a container
            Ok(status) => status
                .code()
                .map_or_else(|| 128 + i64::from(status.signal().unwrap_or(0)), i64::from),
            Err(error) => {
                log::error!("run {}: the end of {node}: {error}", launch.run_id);
                EXIT_CONFIGURATION
            }
        };
        running.exited.store(true, Ordering::SeqCst);
        signal_group(running.pid, Signal::SIGKILL);
        if let Some(container) = &started.container
            && code != 0
        {
            // a docker client which was killed leaves its container running
            docker_kill(container, None, self.config.path());
        }
        let _ = std::fs::remove_file(pid_file(&logs, &launch.node, launch.attempt));
        let _ = std::fs::remove_dir_all(&launch.scratch);
        self.finish(name, node, code);
    }

    /// Record the end of an attempt: done, retried after a stop, or failed.
    ///
    /// A stop (exit 137 or 143) is retried as on the cluster, after 137 with the
    /// retry memory; never in a cancelled run.
    fn finish(&self, name: &str, node_name: &str, code: i64) {
        let run_id = {
            let mut guard = self.lock();
            let state = &mut *guard;
            let Some(run) = state.runs.get_mut(name) else {
                return;
            };
            let cancelled = run.cancelled;
            let node = &mut run.nodes[node_name];
            node.process = None;
            node.container = None;
            release(&mut state.taken, &mut state.memory_used, node);
            if code == 0 {
                node.phase = Some(SUCCEEDED);
            } else {
                node.failed.push(FailedAttempt {
                    attempt: node.attempt,
                    exit_code: Some(code),
                    oom_killed: false,
                });
                let retry = matches!(code, EXIT_POOL_BROKEN | EXIT_TERMINATED)
                    && node.attempt < RETRY_LIMIT;
                if retry && !cancelled {
                    node.attempt += 1;
                    node.retry_memory = code == EXIT_POOL_BROKEN;
                    node.phase = Some(RETRYING_PHASE);
                } else {
                    node.phase = Some(FAILED);
                }
            }
            let run_id = run.id.clone();
            self.advance(state);
            run_id
        };
        log::info!("run {run_id}: {node_name} exited {code}");
        self.notify();
    }

    /// SIGTERM to the process groups and containers, SIGKILL after the grace.
    ///
    /// Only the processes alive after the grace are killed; the `docker kill`
    /// of the containers runs in a thread, so a cancel does not wait for docker.
    fn terminate(self: &Arc<Self>, targets: Vec<(Running, Option<String>)>) {
        if targets.is_empty() {
            return;
        }
        for (running, _) in &targets {
            signal_group(running.pid, Signal::SIGTERM);
        }
        let containers: Vec<String> = targets.iter().filter_map(|(_, c)| c.clone()).collect();
        if !containers.is_empty() {
            let inner = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("local-docker-term".to_owned())
                .spawn(move || {
                    for container in containers {
                        docker_kill(&container, Some("TERM"), inner.config.path());
                    }
                });
        }
        let inner = Arc::clone(self);
        let deadline = Instant::now() + self.config.grace;
        let _ = std::thread::Builder::new()
            .name("local-kill".to_owned())
            .spawn(move || {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                for (running, container) in targets {
                    // an ended leader: its waiter killed the rest of its group
                    if !running.exited.load(Ordering::SeqCst) {
                        signal_group(running.pid, Signal::SIGKILL);
                        if let Some(container) = container {
                            docker_kill(&container, None, inner.config.path());
                        }
                    }
                }
            });
    }

    fn cancel(self: &Arc<Self>, name: &str) -> Result<(), BackendError> {
        let mut targets = Vec::new();
        {
            let mut guard = self.lock();
            let state = &mut *guard;
            let run = state
                .runs
                .get_mut(name)
                .ok_or_else(|| BackendError::Unknown(name.to_owned()))?;
            run.cancelled = true;
            for node in run.nodes.values_mut() {
                if node.admitted {
                    node.admitted = false;
                    release(&mut state.taken, &mut state.memory_used, node);
                }
                if node.phase == Some(RUNNING) {
                    if let Some(running) = &node.process {
                        targets.push((running.clone(), node.container.clone()));
                    }
                } else if node.phase == Some(RETRYING_PHASE) {
                    node.phase = Some(FAILED);
                } else if !ended(node.phase) {
                    node.phase = Some(OMITTED);
                }
            }
            self.advance(state);
        }
        self.terminate(targets);
        self.notify();
        Ok(())
    }

    fn logs(&self, name: &str, task_id: &str, tail_lines: Option<usize>) -> Vec<PodLog> {
        let (run_id, running) = {
            let state = self.lock();
            match state.runs.get(name) {
                Some(run) => (
                    run.id.clone(),
                    run.nodes
                        .values()
                        .filter(|n| n.phase == Some(RUNNING))
                        .map(|n| (n.name.clone(), n.attempt))
                        .collect::<HashSet<_>>(),
                ),
                None => (
                    name.strip_prefix(&workflow_name(""))
                        .unwrap_or(name)
                        .to_owned(),
                    HashSet::new(),
                ),
            }
        };
        let directory = self.config.task_dir(&run_id, task_id).join("logs");
        let split = format!("{task_id}-w0");
        let mut found: Vec<(i64, String, PathBuf)> = std::fs::read_dir(&directory)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let file = entry.file_name().into_string().ok()?;
                        let (node, attempt) = file.strip_suffix(".log")?.rsplit_once('-')?;
                        if !(node == task_id || node == split)
                            || attempt.is_empty()
                            || !attempt.bytes().all(|b| b.is_ascii_digit())
                        {
                            return None;
                        }
                        Some((attempt.parse().ok()?, node.to_owned(), entry.path()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
            .into_iter()
            .filter_map(|(attempt, node, path)| {
                let text = std::fs::read(&path).ok()?;
                Some(PodLog {
                    pod: format!("{name}-{node}-{attempt}"),
                    text: tail(&String::from_utf8_lossy(&text), tail_lines),
                    done: !running.contains(&(node.clone(), attempt)),
                    node,
                })
            })
            .collect()
    }

    fn close(self: &Arc<Self>) {
        let names: Vec<String> = {
            let mut state = self.lock();
            state.closed = true;
            state.runs.keys().cloned().collect()
        };
        for name in &names {
            let _ = self.cancel(name);
        }
        let deadline = Instant::now() + self.config.grace + Duration::from_secs(5);
        let mut state = self.lock();
        while state.drivers > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!("{} runs of the local backend did not end", state.drivers);
                break;
            }
            state = self
                .cond
                .wait_timeout(state, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Call the callbacks of `subscribe`, without the lock held.
    fn notify(&self) {
        let callbacks: Vec<Arc<Callback>> = self
            .callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for callback in callbacks {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())).is_err() {
                log::error!("a callback of the local backend failed");
            }
        }
    }
}

fn pid_file(logs: &Path, node: &str, attempt: i64) -> PathBuf {
    logs.join(format!("{node}-{attempt}.pid"))
}

/// Name a started process beside its log: its group, start and command line.
fn write_pid(logs: &Path, launch: &Launch, pid: u32, argv: &[String], container: Option<&str>) {
    let record = json!({
        "pid": pid,
        "start": start_time(pid),
        "argv": argv,
        "container": container,
    });
    // the text of python's `json.dumps`, so either service reads the other's
    let text = simrun_core::pyfmt::json_dumps(&Value::from_json(&record), false);
    if let Err(error) = std::fs::write(pid_file(logs, &launch.node, launch.attempt), text) {
        log::error!("the pid file of {} cannot be written: {error}", launch.node);
    }
}

/// Start a command in its own process group with its output in `out`.
fn spawn(
    argv: &[String],
    env: &BTreeMap<OsString, OsString>,
    out: &File,
) -> std::io::Result<Child> {
    Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out.try_clone()?)
        .process_group(0)
        .spawn()
}

impl Backend for LocalBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }

    fn runs_images(&self) -> bool {
        false
    }

    /// The machine is one node: a split task is its coordinator with all the cores.
    fn extra_workers(&self) -> bool {
        false
    }

    /// Start the run in a thread of its own; a run submitted before is kept.
    fn submit(
        &self,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        cluster: &ClusterConfig,
    ) -> Result<String, BackendError> {
        self.inner.submit(record, plans, types, cluster)
    }

    /// Call `callback` after every start and end of a process.
    fn subscribe(&self, callback: Callback) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(callback));
    }

    fn status(&self, name: &str) -> Result<BackendStatus, BackendError> {
        status_of(&self.inner.lock(), name)
    }

    /// End a run: SIGTERM to its processes, SIGKILL after the grace; a
    /// container gets the same signals with `docker kill`. No process of the run
    /// starts or is retried any more.
    fn cancel(&self, name: &str) -> Result<(), BackendError> {
        self.inner.cancel(name)
    }

    /// End a run whose state is decided, as `cancel`.
    fn stop(&self, name: &str) -> Result<(), BackendError> {
        self.inner.cancel(name)
    }

    /// The logs of the processes of a task, oldest first; the logs of a run the
    /// backend forgot are read from the store.
    fn logs(
        &self,
        name: &str,
        task_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<PodLog>, BackendError> {
        Ok(self.inner.logs(name, task_id, tail_lines))
    }

    /// This machine.
    fn nodes(&self) -> Vec<MachineNode> {
        let config = &self.inner.config;
        vec![MachineNode::new(
            &config.hostname,
            config.cores,
            config.memory_gb,
        )]
    }

    /// A placement per running process.
    fn placements(&self) -> Vec<Placement> {
        self.inner.placements(&self.inner.lock())
    }

    fn reserve(&self, _node: &str, _run_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Failed(NOT_LOCAL.to_owned()))
    }

    fn unreserve(&self, _node: &str, _run_id: &str) -> Result<(), BackendError> {
        Err(BackendError::Failed(NOT_LOCAL.to_owned()))
    }

    fn build_image(&self, _context: &Path, _reference: &str) -> Result<(), BackendError> {
        Err(BackendError::Failed(NOT_LOCAL.to_owned()))
    }

    /// True: the local backend needs no image.
    fn has_image(&self, _reference: &str) -> Result<bool, BackendError> {
        Ok(true)
    }

    /// Refuse new runs, cancel every run and wait for the end of its processes.
    fn close(&self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bridged_harness_is_the_process_of_its_file() {
        let argv = ["/bin/simrun-worker".to_owned()];
        let bridged = ["/venv/bin/python", "-c", BRIDGES[0].1].map(str::to_owned);
        assert!(same_command(&argv, &argv));
        assert!(same_command(&argv, &bridged));
        assert!(!same_command(&argv, &["/bin/sleep".to_owned()]));
        let exec = ["/bin/simrun-exec".to_owned(), "x".to_owned()];
        assert!(!same_command(&exec, &bridged));
    }

    #[test]
    fn a_pid_is_read_as_python_reads_it() {
        assert_eq!(pid_of(&json!({"pid": 12})), Some(12));
        assert_eq!(pid_of(&json!({"pid": "13"})), Some(13));
        assert_eq!(pid_of(&json!({"pid": 14.7})), Some(14));
        assert_eq!(pid_of(&json!({"pid": null})), None);
        assert_eq!(pid_of(&json!([1])), None);
    }
}
