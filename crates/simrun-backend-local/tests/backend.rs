//! The local backend end to end, the tests of `tests/service/test_local_backend.py`
//! ported: the tasks of runs as processes on this machine with the Rust harness
//! of the workspace (`simrun-worker`, `simrun-exec`), `command` tasks as `sh`
//! scripts, a fake `docker` on the `PATH`, and the outputs of the native
//! implementation of `demo.squares` and of the example unit module compared
//! with the ones of the python backend (`tests/data/squares.json`, written by
//! the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)).
//!
//! The harness binaries are those of `SIMRUN_HARNESS_BIN`, else `cargo build -p
//! simrun --bins` builds them into the target directory of the workspace
//! (`CARGO_BIN_EXE_*` names only the binaries of the own package). The example
//! module is built for `wasm32-wasip1` as `crates/simrun/tests/harness.rs`
//! builds it. A test of a python plugin runs with the python of the environment
//! of the repository (`.venv/bin/python`, `uv sync`, which has simrun's python
//! package) and says so when it is missing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_backend_local::{Learned, LocalBackend, Options, process};
use simrun_core::backend::{Backend, BackendError, BackendStatus, FailedAttempt, Placement};
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::{ResolvedResources, TaskPlan, plan_task};
use simrun_core::resources::{LearnedWork, ResourceKey};
use simrun_core::store::{LocalCommands, RunRecord, RunState, SourceProvenance};
use simrun_core::time::Timestamp;
use simrun_core::workflow::{Priority, SplitMode, Workflow};

const DEADLINE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root().join("target"), PathBuf::from)
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

/// The directory of the harness binaries, built once.
fn harness_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(dir) = std::env::var_os("SIMRUN_HARNESS_BIN").filter(|d| !d.is_empty()) {
            return PathBuf::from(dir);
        }
        let release = !cfg!(debug_assertions);
        let mut command = Command::new(cargo());
        command
            .current_dir(root())
            .args(["build", "-q", "-p", "simrun", "--bins"])
            .env("CARGO_TARGET_DIR", target_dir());
        if release {
            command.arg("--release");
        }
        assert!(command.status().unwrap().success(), "the harness builds");
        target_dir().join(if release { "release" } else { "debug" })
    })
    .clone()
}

/// The example unit module, built once for `wasm32-wasip1`.
fn module() -> PathBuf {
    static MODULE: OnceLock<PathBuf> = OnceLock::new();
    MODULE
        .get_or_init(|| {
            let status = Command::new(cargo())
                .current_dir(root())
                .args([
                    "build",
                    "-q",
                    "--target",
                    "wasm32-wasip1",
                    "--profile",
                    "unit",
                    "-p",
                    "simrun-unit-example",
                ])
                .env("CARGO_TARGET_DIR", target_dir())
                .status()
                .unwrap();
            assert!(status.success(), "the example module builds");
            target_dir().join("wasm32-wasip1/unit/simrun_unit_example.wasm")
        })
        .clone()
}

/// The python of the environment of the repository, None without one.
fn repository_python() -> Option<PathBuf> {
    let python = root().join(".venv/bin/python");
    if python.is_file() {
        Some(python)
    } else {
        eprintln!(
            "no {}: run `uv sync`; the test is skipped",
            python.display()
        );
        None
    }
}

fn base_env(path: &str) -> Vec<(OsString, OsString)> {
    vec![("PATH".into(), path.into())]
}

fn std_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
}

/// A backend on a store of a temporary directory, closed at the end.
struct Fixture {
    dir: tempfile::TempDir,
    backend: Arc<LocalBackend>,
    types: Registry,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.backend.close();
    }
}

fn options(dir: &Path) -> Options {
    let mut options = Options::new(dir.join("store"), dir.join("scratch"));
    options.harness_bin = harness_bin();
    options.python = None;
    options.task_types = None;
    options.env = base_env(&std_path());
    // the memory of a machine of the tests, whatever the runner has (7 GiB on
    // macos-15, less than a plugin type with its base needs)
    options.memory_gb = Some(16.0);
    options
}

fn fixture_with(change: impl FnOnce(&mut Options, &Path)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut options = options(dir.path());
    change(&mut options, dir.path());
    Fixture {
        backend: Arc::new(LocalBackend::new(options)),
        dir,
        types: Registry::builtin(),
    }
}

fn fixture(cores: i64) -> Fixture {
    fixture_with(|o, _| o.cores = Some(cores))
}

fn manifest(name: &str, run: &[&str]) -> Manifest {
    Manifest::from_json(json!({
        "format": "simrun.task-type/1",
        "name": name,
        "settings": {"properties": {"text": {"default": "hello", "type": "string"}}, "type": "object"},
        "outputs": ["out"],
        "implementations": [{"kind": "command", "run": run}],
    }))
    .unwrap()
}

static RUNS: AtomicUsize = AtomicUsize::new(0);

fn new_run_id() -> String {
    format!(
        "20261129-120000-{:06x}",
        RUNS.fetch_add(1, Ordering::SeqCst)
    )
}

fn source(snapshot: &str, path: Option<&Path>) -> SourceProvenance {
    SourceProvenance {
        name: "model".to_owned(),
        branch: Some("main".to_owned()),
        commit: "0".repeat(40),
        dirty: false,
        changed_files: Vec::new(),
        diff_sha256: "0".repeat(64),
        snapshot: snapshot.to_owned(),
        patch: None,
        path: path.map(|p| p.to_string_lossy().into_owned()),
        rest: IndexMap::new(),
    }
}

#[derive(Default)]
struct Run {
    id: Option<String>,
    sources: Vec<SourceProvenance>,
    local_commands: Option<LocalCommands>,
}

impl Fixture {
    fn store(&self) -> PathBuf {
        self.backend.store().to_path_buf()
    }

    fn task_dir(&self, run_id: &str, task_id: &str) -> PathBuf {
        self.store()
            .join("runs")
            .join(run_id)
            .join("tasks")
            .join(task_id)
    }

    /// Write a run of the tasks into the store and submit it.
    fn submit(&self, tasks: &Json, run: Run) -> (RunRecord, String) {
        let workflow = Workflow::from_json(&json!({"name": "local", "tasks": tasks})).unwrap();
        let mut record = RunRecord {
            id: run.id.unwrap_or_else(new_run_id),
            submitted_by: "mk".to_owned(),
            owner: "mk".to_owned(),
            agent: None,
            priority: Priority::Owner,
            group: None,
            sources: run.sources,
            image: None,
            reserve: None,
            state: RunState::Submitting,
            tasks: IndexMap::new(),
            plans: IndexMap::new(),
            backend_name: None,
            created: Timestamp::now(),
            finished: None,
            message: None,
            built: None,
            oom_kills: IndexMap::new(),
            merge_pending: IndexMap::new(),
            pending_release: None,
            pending_cancel: false,
            pending_logs: false,
            local_commands: run.local_commands,
            backend: Some("local".into()),
            rest: IndexMap::new(),
            workflow,
        };
        let mut plans: IndexMap<String, TaskPlan> = IndexMap::new();
        for task in &record.workflow.tasks {
            let task_type = self.types.get(&task.task_type).unwrap();
            let hint = &task_type.hint;
            let resources = ResolvedResources {
                memory_base_gb: hint.memory_base_gb,
                memory_per_worker_gb: hint.memory_per_worker_gb,
                scratch_gb: 0.0,
                gpus: 0,
                seconds_per_unit: None,
                samples: 0,
                source: "plugin hint".to_owned(),
            };
            let units = task_type
                .splittable
                .then(|| task.settings.get("n").and_then(|n| n.to_json().as_i64()))
                .flatten();
            let plan = plan_task(
                task,
                task_type,
                &resources,
                &self.backend.nodes(),
                SplitMode::Fastest,
                Priority::Owner,
                units,
                10.0,
            )
            .unwrap()
            .plan;
            plans.insert(task.id.clone(), plan);
        }
        record.plans = plans
            .iter()
            .map(|(k, p)| (k.clone(), serde_json::to_value(p).unwrap()))
            .collect();
        for task in &record.workflow.tasks {
            let dir = self.task_dir(&record.id, &task.id);
            std::fs::create_dir_all(&dir).unwrap();
            let settings: serde_json::Map<String, Json> = task
                .settings
                .iter()
                .map(|(k, v)| (k.clone(), v.to_json()))
                .collect();
            std::fs::write(
                dir.join("settings.json"),
                Json::Object(settings).to_string(),
            )
            .unwrap();
            std::fs::write(dir.join("provenance.json"), "[]").unwrap();
        }
        let cluster = ClusterConfig::with_registry("localhost:5000");
        let name = self
            .backend
            .submit(&record, &plans, &self.types, &cluster)
            .unwrap();
        (record, name)
    }

    /// Poll the status of a run until `until` holds.
    fn wait_until(&self, name: &str, until: impl Fn(&BackendStatus) -> bool) -> BackendStatus {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let status = self.backend.status(name).unwrap();
            if until(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "{status:?}");
            std::thread::sleep(POLL);
        }
    }

    /// Poll the status of a run until it ended.
    fn wait(&self, name: &str) -> BackendStatus {
        self.wait_until(name, |s| s.phase == "Succeeded" || s.phase == "Failed")
    }

    fn log(&self, name: &str, task_id: &str) -> String {
        self.backend
            .logs(name, task_id, None)
            .unwrap()
            .iter()
            .map(|l| l.text.as_str())
            .collect()
    }
}

/// A `command` task of a `sh` script with its arguments (`$0`, `$1`, ...).
fn command(task_id: &str, script: &str, args: &[&str], cores: i64) -> Json {
    let mut words = vec!["sh", "-c", script];
    words.extend(args);
    json!({
        "id": task_id,
        "type": "command",
        "settings": {"image": "localhost:5000/tools:1", "args": words, "cores": cores, "memory_gb": 0.5},
    })
}

fn with_inputs(mut task: Json, inputs: &Json) -> Json {
    task["inputs"] = inputs.clone();
    task
}

fn attempt(attempt: i64, code: i64) -> FailedAttempt {
    FailedAttempt {
        attempt,
        exit_code: Some(code),
        oom_killed: false,
    }
}

fn failed(entries: &[(&str, Vec<FailedAttempt>)]) -> IndexMap<String, Vec<FailedAttempt>> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn phases(entries: &[(&str, &str)]) -> IndexMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// The processes whose environment names a path below `directory`, from
/// `ps -E`, which writes the environment after the command line.
#[cfg(target_os = "macos")]
fn processes_of(directory: &Path) -> Vec<i32> {
    let needle = directory.to_string_lossy().into_owned();
    let out = Command::new("ps")
        .args(["-A", "-E", "-ww", "-o", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect()
}

/// The processes whose environment names a path below `directory`.
#[cfg(target_os = "linux")]
fn processes_of(directory: &Path) -> Vec<i32> {
    let needle = directory.to_string_lossy().into_owned();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let environ = std::fs::read(entry.path().join("environ")).ok()?;
            String::from_utf8_lossy(&environ)
                .contains(&needle)
                .then_some(pid)
        })
        .collect()
}

fn group_alive(group: i32) -> bool {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), None).is_ok()
}

fn wait_for(what: &str, until: impl Fn() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !until() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(POLL);
    }
}

#[test]
fn a_split_task_then_a_command_run_to_their_end() {
    let f = fixture(2);
    let squares = json!({"id": "squares", "type": "demo.squares", "settings": {"n": 20}});
    let total = with_inputs(
        command("sum", r#"echo "$@""#, &["sh", "{input}"], 1),
        &json!({"squares": "squares.squares"}),
    );
    let (run, name) = f.submit(&json!([squares, total]), Run::default());
    assert_eq!(name, format!("simrun-{}", run.id));
    let status = f.wait(&name);
    assert_eq!(status.phase, "Succeeded", "{status:?}");
    assert_eq!(
        status.tasks,
        phases(&[("squares-w0", "Succeeded"), ("sum", "Succeeded")])
    );
    assert_eq!(status.failed, failed(&[]));
    let squares = f.task_dir(&run.id, "squares");
    assert!(squares.join("out/.simrun-merged").is_file());
    let out = squares.join("out/squares");
    assert!(
        f.log(&name, "sum")
            .contains(&format!("squares={}", out.display()))
    );
    // the coordinator ran with the cores of its plan and wrote its report
    let report: Json = serde_json::from_str(
        &std::fs::read_to_string(squares.join("workers/squares-w0-0.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(report["processes"], 2);
    // the memory of its process tree, not the one of the cgroup of the machine
    let peak = report["peak_memory_bytes"].as_f64().unwrap();
    assert!(peak > 0.0 && peak < 4.0 * process::GIB, "{report}");
    assert_eq!(report["oom_kills"], 0);
    let logs = f.backend.logs(&name, "squares", None).unwrap();
    assert_eq!(
        logs.iter()
            .map(|l| (l.node.as_str(), l.done))
            .collect::<Vec<_>>(),
        [("squares-w0", true)]
    );
    assert_eq!(f.backend.placements(), Vec::<Placement>::new());
}

/// The files below a directory by their relative paths.
fn files(dir: &Path) -> IndexMap<String, String> {
    fn walk(dir: &Path, base: &Path, out: &mut IndexMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                let key = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(key, std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = IndexMap::new();
    walk(dir, dir, &mut out);
    out.sort_keys();
    out
}

fn python_squares() -> (Json, IndexMap<String, String>) {
    let golden: Json = serde_json::from_str(include_str!("data/squares.json")).unwrap();
    let files = golden["files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect::<IndexMap<_, _>>();
    let mut files = files;
    files.sort_keys();
    (golden["settings"].clone(), files)
}

#[test]
fn native_and_wasm_tasks_run_without_python_as_the_python_backend_runs_them() {
    let (settings, expected) = python_squares();
    let types_dir = tempfile::tempdir().unwrap();
    let squares: Json = serde_json::from_str(include_str!(
        "../../simrun-core/manifests/demo.squares.json"
    ))
    .unwrap();
    let wasm = json!({
        "format": "simrun.task-type/1",
        "name": "test.wasm-squares",
        "settings": squares["settings"],
        "outputs": ["squares"],
        "hint": squares["hint"],
        "splittable": true,
        "implementations": [{"kind": "wasm", "module": module(), "abi": "simrun.unit/1",
            "ops": ["count_units", "setup", "unit", "merge"]}],
    });
    std::fs::write(
        types_dir.path().join("test.wasm-squares.json"),
        wasm.to_string(),
    )
    .unwrap();
    let empty = tempfile::tempdir().unwrap();
    let mut f = fixture_with(|o, _| {
        o.cores = Some(2);
        // no python anywhere: an empty PATH and no python of the service
        o.env = base_env(&empty.path().to_string_lossy());
        o.task_types = Some(types_dir.path().as_os_str().to_owned());
    });
    f.types.add(Manifest::from_json(wasm).unwrap()).unwrap();
    let tasks = json!([
        {"id": "native", "type": "demo.squares", "settings": settings},
        {"id": "wasm", "type": "test.wasm-squares", "settings": settings},
    ]);
    let (run, name) = f.submit(&tasks, Run::default());
    let status = f.wait(&name);
    assert_eq!(
        status.phase,
        "Succeeded",
        "{status:?} {} {}",
        f.log(&name, "native"),
        f.log(&name, "wasm")
    );
    for task in ["native", "wasm"] {
        assert_eq!(
            files(&f.task_dir(&run.id, task).join("out")),
            expected,
            "the outputs of {task}"
        );
        assert!(
            !f.log(&name, task).contains("the python implementation"),
            "{}",
            f.log(&name, task)
        );
    }
}

#[test]
fn a_python_implementation_runs_as_the_processes_of_unit_serve() {
    let Some(python) = repository_python() else {
        return;
    };
    let (settings, expected) = python_squares();
    let f = fixture_with(|o, _| {
        o.cores = Some(2);
        o.python = Some(python.clone());
        // the python implementation of demo.squares instead of its native one
        o.env
            .push(("SIMRUN_IMPLEMENTATION".into(), "python".into()));
    });
    let tasks = json!([{"id": "squares", "type": "demo.squares", "settings": settings}]);
    let (run, name) = f.submit(&tasks, Run::default());
    let status = f.wait(&name);
    let log = f.log(&name, "squares");
    assert_eq!(status.phase, "Succeeded", "{status:?} {log}");
    assert!(
        log.contains("demo.squares: the python implementation"),
        "{log}"
    );
    assert_eq!(files(&f.task_dir(&run.id, "squares").join("out")), expected);
}

/// The `python` of a directory of its own, a link to the python of the system.
fn python_dir(dir: &Path) -> Option<PathBuf> {
    let system = process::which("python3", Some(std_path().as_ref()))?;
    let bin = dir.join("pybin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(system, bin.join("python")).unwrap();
    Some(bin.join("python"))
}

#[test]
fn a_plugin_command_finds_the_python_of_the_service() {
    // a command template names `python` (`python -m sbmlsim.run ...`): it is
    // the python of the service, as in a pod the python of the image
    let python_home = tempfile::tempdir().unwrap();
    let Some(python) = python_dir(python_home.path()) else {
        eprintln!("no python3: the test is skipped");
        return;
    };
    let code = "import pathlib, sys; out = pathlib.Path(sys.argv[1]); \
                out.mkdir(parents=True, exist_ok=True); \
                (out / 'python').write_text(sys.executable)";
    let mut f = fixture_with(|o, _| {
        o.cores = Some(2);
        o.python = Some(python.clone());
        o.env = base_env("/nonexistent");
    });
    f.types
        .add(manifest("test.python", &["python", "-c", code, "{out}"]))
        .unwrap();
    let (run, name) = f.submit(
        &json!([{"id": "py", "type": "test.python"}]),
        Run::default(),
    );
    let status = f.wait(&name);
    assert_eq!(
        status.phase,
        "Succeeded",
        "{status:?} {}",
        f.log(&name, "py")
    );
    let written = std::fs::read_to_string(f.task_dir(&run.id, "py").join("out/python")).unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(Path::new(&written).parent(), python.parent());
    // a python of macOS (a framework) names the file it runs, not the link
    #[cfg(target_os = "macos")]
    assert_eq!(
        std::fs::canonicalize(&written).unwrap(),
        std::fs::canonicalize(&python).unwrap()
    );
}

#[test]
fn a_plugin_command_imports_from_the_root_of_the_model() {
    // the working tree of the model, recorded without a snapshot, comes first on
    // the path of the task, before the PYTHONPATH of the service
    let python_home = tempfile::tempdir().unwrap();
    let Some(python) = python_dir(python_home.path()) else {
        eprintln!("no python3: the test is skipped");
        return;
    };
    let model = tempfile::tempdir().unwrap();
    std::fs::write(
        model.path().join("simrun_root_probe.py"),
        "VALUE = 'from the root'\n",
    )
    .unwrap();
    let code = "import os, pathlib, sys, simrun_root_probe; out = pathlib.Path(sys.argv[1]); \
                out.mkdir(parents=True, exist_ok=True); \
                (out / 'value').write_text(simrun_root_probe.VALUE); \
                (out / 'path').write_text(os.environ['PYTHONPATH'])";
    let mut f = fixture_with(|o, _| {
        o.cores = Some(2);
        o.python = Some(python.clone());
        o.env.push(("PYTHONPATH".into(), "/service/path".into()));
    });
    f.types
        .add(manifest("test.root", &["python", "-c", code, "{out}"]))
        .unwrap();
    let (run, name) = f.submit(
        &json!([{"id": "r", "type": "test.root"}]),
        Run {
            sources: vec![source("", Some(model.path()))],
            ..Run::default()
        },
    );
    let status = f.wait(&name);
    assert_eq!(
        status.phase,
        "Succeeded",
        "{status:?} {}",
        f.log(&name, "r")
    );
    let out = f.task_dir(&run.id, "r").join("out");
    assert_eq!(
        std::fs::read_to_string(out.join("value")).unwrap(),
        "from the root"
    );
    assert_eq!(
        std::fs::read_to_string(out.join("path")).unwrap(),
        format!("{}:/service/path", model.path().display())
    );
}

#[test]
fn a_process_reads_its_memory_from_its_process_tree() {
    let f = fixture(1);
    let (_, name) = f.submit(
        &json!([command(
            "a",
            r#"echo source "$SIMRUN_MEMORY_SOURCE""#,
            &[],
            1
        )]),
        Run::default(),
    );
    assert_eq!(f.wait(&name).phase, "Succeeded");
    assert!(f.log(&name, "a").contains("source process"));
}

#[test]
fn a_failed_task_omits_its_dependants() {
    let f = fixture(2);
    let squares =
        json!({"id": "squares", "type": "demo.squares", "settings": {"n": 6, "fail_at": 3}});
    let total = with_inputs(
        command("sum", "echo sum", &["sh", "{input}"], 1),
        &json!({"squares": "squares.squares"}),
    );
    let other = command("other", "echo other", &[], 1);
    let (_, name) = f.submit(&json!([squares, total, other]), Run::default());
    let status = f.wait(&name);
    assert_eq!(status.phase, "Failed");
    assert_eq!(
        status.tasks,
        phases(&[
            ("squares-w0", "Failed"),
            ("sum", "Omitted"),
            ("other", "Succeeded")
        ])
    );
    assert_eq!(
        status.failed,
        failed(&[("squares-w0", vec![attempt(0, 3)])])
    );
}

#[test]
fn cancel_ends_every_process_of_the_run() {
    let f = fixture(2);
    let squares =
        json!({"id": "squares", "type": "demo.squares", "settings": {"n": 4, "sleep_s": 1.0}});
    let after = with_inputs(
        command("after", "echo after", &["sh", "{input}"], 1),
        &json!({"squares": "squares.squares"}),
    );
    let (run, name) = f.submit(&json!([squares, after]), Run::default());
    let claimed = f.task_dir(&run.id, "squares").join("units/claimed");
    f.wait_until(&name, |s| {
        s.tasks.get("squares-w0").map(String::as_str) == Some("Running")
            && std::fs::read_dir(&claimed).is_ok_and(|mut d| d.next().is_some())
    });
    let processes = processes_of(&f.store());
    assert_ne!(processes, Vec::<i32>::new());
    let groups: Vec<i32> = processes
        .iter()
        .filter_map(|&pid| nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid))).ok())
        .map(nix::unistd::Pid::as_raw)
        .collect();
    f.backend.cancel(&name).unwrap();
    assert_eq!(f.backend.status(&name).unwrap().phase, "Failed");
    for group in groups {
        wait_for(&format!("process group {group} is alive"), || {
            !group_alive(group)
        });
    }
    let status = f.wait_until(&name, |s| {
        s.tasks.get("squares-w0").map(String::as_str) == Some("Failed")
    });
    assert_eq!(status.phase, "Failed");
    assert_eq!(
        status.tasks,
        phases(&[("squares-w0", "Failed"), ("after", "Omitted")])
    );
    // stopped on SIGTERM, which is retried, but not in a cancelled run
    assert_eq!(
        status.failed,
        failed(&[("squares-w0", vec![attempt(0, 143)])])
    );
    assert_eq!(f.backend.placements(), Vec::<Placement>::new());
    assert_eq!(processes_of(&f.store()), Vec::<i32>::new());
}

#[test]
fn cancel_kills_a_process_after_the_grace() {
    let f = fixture_with(|o, _| {
        o.cores = Some(1);
        o.grace = Duration::from_millis(200);
    });
    let stubborn = command("stubborn", "trap '' TERM; echo ready; sleep 30", &[], 1);
    let (_, name) = f.submit(&json!([stubborn]), Run::default());
    f.wait_until(&name, |_| f.log(&name, "stubborn").contains("ready"));
    f.backend.stop(&name).unwrap();
    let status = f.wait_until(&name, |s| s.tasks["stubborn"] == "Failed");
    assert_eq!(
        status.failed,
        failed(&[("stubborn", vec![attempt(0, 137)])])
    );
}

#[test]
fn tasks_of_two_runs_share_the_cores() {
    let f = fixture(2);
    let big = || json!([command("big", "sleep 0.5", &[], 2)]);
    let (_, first) = f.submit(&big(), Run::default());
    let (_, second) = f.submit(&big(), Run::default());
    let mut seen_waiting = false;
    let deadline = Instant::now() + DEADLINE;
    loop {
        // one consistent view of both runs
        let view = f.backend.view(&[&first, &second]);
        let a = view.statuses[0].clone().unwrap();
        let b = view.statuses[1].clone().unwrap();
        let cores: f64 = view.placements.iter().map(|p| p.cores).sum();
        assert!(cores <= 2.0);
        let phase = |s: &BackendStatus| s.tasks.get("big").cloned();
        assert!(
            !(phase(&a).as_deref() == Some("Running") && phase(&b).as_deref() == Some("Running"))
        );
        if phase(&a).as_deref() == Some("Running") && phase(&b).as_deref() == Some("Pending") {
            seen_waiting = true;
        }
        if a.phase == "Succeeded" && b.phase == "Succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "{a:?} {b:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(seen_waiting);
}

#[test]
fn a_task_waits_for_its_dependencies_without_a_phase() {
    let f = fixture(1);
    let first = command("first", "sleep 0.5", &[], 1);
    let second = with_inputs(
        command("second", "echo second", &["sh", "{input}"], 1),
        &json!({"x": "first.x"}),
    );
    let (_, name) = f.submit(&json!([first, second]), Run::default());
    let status = f.backend.status(&name).unwrap();
    assert_eq!(status.phase, "Running");
    assert!(!status.tasks.contains_key("second"));
    assert_eq!(f.wait(&name).phase, "Succeeded");
}

fn shape_field(run: &RunRecord, task: &str, field: &str) -> f64 {
    run.plans[task]["shape"][field].as_f64().unwrap()
}

fn py_float(value: f64) -> String {
    simrun_core::pyfmt::repr_float(value)
}

#[test]
fn a_kill_is_retried_with_the_retry_memory() {
    let f = fixture(1);
    let script = r#"echo memory "$SIMRUN_MEMORY_PER_WORKER_GB" "$SIMRUN_MEMORY_LIMIT_GB"; [ "$SIMRUN_ATTEMPT" = 0 ] && kill -9 $$; true"#;
    let (run, name) = f.submit(&json!([command("killed", script, &[], 1)]), Run::default());
    let status = f.wait(&name);
    assert_eq!(status.phase, "Succeeded");
    assert_eq!(status.failed, failed(&[("killed", vec![attempt(0, 137)])]));
    let logs = f.backend.logs(&name, "killed", None).unwrap();
    assert_eq!(
        logs.iter().map(|l| l.node.as_str()).collect::<Vec<_>>(),
        ["killed", "killed"]
    );
    let first = format!(
        "memory {} {}",
        py_float(shape_field(&run, "killed", "per_worker_gb")),
        py_float(shape_field(&run, "killed", "memory_gb"))
    );
    let retry = format!(
        "memory {} {}",
        py_float(shape_field(&run, "killed", "retry_per_worker_gb")),
        py_float(shape_field(&run, "killed", "retry_memory_gb"))
    );
    assert!(logs[0].text.contains(&first), "{} {first}", logs[0].text);
    assert!(logs[1].text.contains(&retry), "{} {retry}", logs[1].text);
}

#[test]
fn a_stop_from_outside_is_retried_with_the_first_memory() {
    let f = fixture(1);
    let script = r#"echo memory "$SIMRUN_MEMORY_PER_WORKER_GB"; [ "$SIMRUN_ATTEMPT" = 0 ] && kill -TERM $$; true"#;
    let (run, name) = f.submit(&json!([command("stopped", script, &[], 1)]), Run::default());
    let status = f.wait(&name);
    assert_eq!(status.phase, "Succeeded");
    assert_eq!(status.failed, failed(&[("stopped", vec![attempt(0, 143)])]));
    let logs = f.backend.logs(&name, "stopped", None).unwrap();
    let per_worker = format!(
        "memory {}",
        py_float(shape_field(&run, "stopped", "per_worker_gb"))
    );
    assert_eq!(
        logs.iter()
            .map(|l| l.text.contains(&per_worker))
            .collect::<Vec<_>>(),
        [true, true]
    );
}

#[test]
fn a_failed_start_fails_the_node_and_frees_its_cores() {
    let f = fixture(1);
    let run_id = new_run_id();
    // the logs of the task cannot be created: its directory is a file
    let logs = f.task_dir(&run_id, "broken").join("logs");
    std::fs::create_dir_all(logs.parent().unwrap()).unwrap();
    std::fs::write(&logs, "no directory").unwrap();
    let (_, name) = f.submit(
        &json!([command("broken", "true", &[], 1)]),
        Run {
            id: Some(run_id),
            ..Run::default()
        },
    );
    let status = f.wait(&name);
    assert_eq!(status.tasks, phases(&[("broken", "Failed")]));
    assert_eq!(status.failed, failed(&[("broken", vec![attempt(0, 4)])]));
    // the cores are free again: a later run starts
    let (_, later) = f.submit(&json!([command("later", "true", &[], 1)]), Run::default());
    assert_eq!(f.wait(&later).phase, "Succeeded");
}

#[test]
fn another_exit_fails_the_node() {
    let f = fixture(1);
    let (_, name) = f.submit(&json!([command("bad", "exit 5", &[], 1)]), Run::default());
    let status = f.wait(&name);
    assert_eq!(status.phase, "Failed");
    assert_eq!(status.tasks, phases(&[("bad", "Failed")]));
    assert_eq!(status.failed, failed(&[("bad", vec![attempt(0, 5)])]));
}

#[test]
fn docker_missing_fails_the_command_with_a_message() {
    let empty = tempfile::tempdir().unwrap();
    let f = fixture_with(|o, _| {
        o.cores = Some(1);
        o.commands = LocalCommands::Docker;
        o.env = base_env(&empty.path().to_string_lossy());
    });
    let (_, name) = f.submit(
        &json!([command("boxed", "echo boxed", &[], 1)]),
        Run::default(),
    );
    let status = f.wait(&name);
    assert_eq!(status.phase, "Failed");
    assert_eq!(status.tasks, phases(&[("boxed", "Failed")]));
    assert_eq!(status.failed, failed(&[("boxed", vec![attempt(0, 4)])]));
    assert!(f.log(&name, "boxed").contains("docker is not installed"));
}

/// A fake docker which records its calls, a line of the arguments each ended
/// by the unit separator per call; `run` of the image `localhost:5000/slow:1`
/// sleeps.
const FAKE_DOCKER: &str = r#"#!/bin/sh
# one write per call: calls of concurrent clients do not mix
sep=$(printf '\037'); line=
for a in "$@"; do line="$line$a$sep"; done
printf '%s\n' "$line" >> "$(dirname "$0")/../docker-calls"
echo docker "$@"
if [ "$1" = run ]; then
  for a in "$@"; do [ "$a" = localhost:5000/slow:1 ] && exec sleep 30; done
fi
true
"#;

struct Docker {
    calls: PathBuf,
}

impl Docker {
    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                line.split('\x1f')
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }
}

fn docker_fixture(change: impl FnOnce(&mut Options)) -> (Fixture, Docker) {
    let mut docker = None;
    let f = fixture_with(|o, dir| {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let path = bin.join("docker");
        std::fs::write(&path, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        o.env = base_env(&format!("{}:{}", bin.display(), std_path()));
        docker = Some(Docker {
            calls: dir.join("docker-calls"),
        });
        change(o);
    });
    (f, docker.unwrap())
}

#[test]
fn the_run_chooses_docker() {
    // the commands of the run win over the ones of the backend
    let (f, docker) = docker_fixture(|o| o.cores = Some(1));
    let (run, name) = f.submit(
        &json!([command("boxed", "echo boxed", &[], 1)]),
        Run {
            local_commands: Some(LocalCommands::Docker),
            ..Run::default()
        },
    );
    assert_eq!(f.wait(&name).phase, "Succeeded");
    let calls = docker.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let call = &calls[0];
    let store = f.store();
    let scratch = f.backend.scratch().to_path_buf();
    let ids = format!(
        "{}:{}",
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw()
    );
    // the container on the CPU of its core; macOS pins none
    #[cfg(target_os = "linux")]
    let options_start = {
        assert_eq!(
            call[11],
            format!("--cpuset-cpus={}", f.backend.cpus().unwrap()[0])
        );
        12
    };
    #[cfg(target_os = "macos")]
    let options_start = {
        assert_eq!(f.backend.cpus(), None);
        11
    };
    assert_eq!(call[options_start], "-e");
    assert_eq!(
        call[..11],
        [
            "run".to_owned(),
            "--rm".to_owned(),
            "--init".to_owned(),
            "--name".to_owned(),
            format!("simrun-{}-boxed-0", run.id),
            "-v".to_owned(),
            format!("{}:{}", store.display(), store.display()),
            "-v".to_owned(),
            format!("{}:{}", scratch.display(), scratch.display()),
            "--user".to_owned(),
            ids,
        ]
    );
    assert_eq!(
        call[call.len() - 4..],
        ["localhost:5000/tools:1", "sh", "-c", "echo boxed"]
    );
    let options = &call[options_start..call.len() - 4];
    assert!(options.iter().step_by(2).all(|o| o == "-e"));
    let env: IndexMap<&str, &str> = options
        .iter()
        .skip(1)
        .step_by(2)
        .map(|v| v.split_once('=').unwrap())
        .collect();
    let task_dir = f.task_dir(&run.id, "boxed");
    assert_eq!(env["SIMRUN_TASK_DIR"], task_dir.to_string_lossy());
    assert_eq!(env["SIMRUN_ATTEMPT"], "0");
    assert_eq!(env["SIMRUN_MEMORY_LIMIT_GB"], "1.0");
    assert!(env.keys().all(|k| k.starts_with("SIMRUN_")), "{env:?}");
    assert!(f.log(&name, "boxed").contains("boxed"));
}

#[test]
fn cancel_kills_the_container() {
    let (f, docker) = docker_fixture(|o| {
        o.cores = Some(1);
        o.commands = LocalCommands::Docker;
        o.grace = Duration::from_millis(200);
    });
    let mut task = command("boxed", "echo boxed", &[], 1);
    task["settings"]["image"] = json!("localhost:5000/slow:1");
    let (run, name) = f.submit(&json!([task]), Run::default());
    wait_for("docker runs", || !docker.calls().is_empty());
    f.backend.cancel(&name).unwrap();
    let container = format!("simrun-{}-boxed-0", run.id);
    // the SIGTERM of the cancel, in a thread, and the kill after the end of the
    // client, in either order
    let expected = [
        vec![
            "kill".to_owned(),
            "--signal".to_owned(),
            "TERM".to_owned(),
            container.clone(),
        ],
        vec!["kill".to_owned(), container],
    ];
    let deadline = Instant::now() + DEADLINE;
    while !expected.iter().all(|e| docker.calls().contains(e)) {
        assert!(Instant::now() < deadline, "{:?}", docker.calls());
        std::thread::sleep(POLL);
    }
    let status = f.wait_until(&name, |s| s.tasks["boxed"] == "Failed");
    assert_eq!(status.failed["boxed"].len(), 1);
}

#[test]
fn the_callback_follows_the_end_of_a_process() {
    let f = fixture(1);
    let seen: Arc<Mutex<Vec<IndexMap<String, String>>>> = Arc::default();
    let names: Arc<Mutex<Vec<String>>> = Arc::default();
    let (sender, ended) = std::sync::mpsc::channel();
    let backend = Arc::downgrade(&f.backend);
    let (seen_in, names_in) = (Arc::clone(&seen), Arc::clone(&names));
    let sender = Mutex::new(sender);
    f.backend.subscribe(Box::new(move || {
        // the callback may call the backend: it is not called under its lock
        let Some(name) = names_in.lock().unwrap().first().cloned() else {
            return;
        };
        let Some(backend) = backend.upgrade() else {
            return;
        };
        let tasks = backend.status(&name).unwrap().tasks;
        let done = tasks.get("quick").map(String::as_str) == Some("Succeeded");
        seen_in.lock().unwrap().push(tasks);
        if done {
            let _ = sender.lock().unwrap().send(());
        }
    }));
    let (_, name) = f.submit(&json!([command("quick", "true", &[], 1)]), Run::default());
    names.lock().unwrap().push(name);
    assert!(
        ended.recv_timeout(DEADLINE).is_ok(),
        "{:?}",
        seen.lock().unwrap()
    );
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        &phases(&[("quick", "Succeeded")])
    );
}

/// The CPUs of the machine, every one of which a process of macOS may run on.
#[cfg(target_os = "macos")]
fn allowed_cpus() -> i64 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as i64)
}

/// The CPUs this process may run on, from `Cpus_allowed_list` of its status.
#[cfg(target_os = "linux")]
fn allowed_cpus() -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let list = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .unwrap()
        .trim()
        .to_owned();
    list.split(',')
        .map(|range| match range.split_once('-') {
            Some((a, b)) => b.parse::<i64>().unwrap() - a.parse::<i64>().unwrap() + 1,
            None => 1,
        })
        .sum()
}

#[test]
fn the_machine_is_the_one_node() {
    let f = fixture_with(|o, _| {
        o.cores = Some(3);
        o.memory_gb = Some(7.5);
    });
    let nodes = f.backend.nodes();
    assert_eq!(nodes.len(), 1);
    assert_eq!((nodes[0].cores, nodes[0].memory_gb), (3, 7.5));
    assert!(!f.backend.runs_images());
    assert!(!f.backend.extra_workers());
    assert_eq!(f.backend.has_image("anything"), Ok(true));
    let refused = BackendError::Failed("not on the local backend".to_owned());
    assert_eq!(f.backend.reserve(&nodes[0].name, "r"), Err(refused.clone()));
    assert_eq!(
        f.backend.unreserve(&nodes[0].name, "r"),
        Err(refused.clone())
    );
    assert_eq!(f.backend.build_image(Path::new("."), "ref"), Err(refused));
    assert_eq!(
        f.backend.status("simrun-unknown"),
        Err(BackendError::Unknown("simrun-unknown".to_owned()))
    );
    let default = LocalBackend::new(Options::new("/nonexistent", "/nonexistent"));
    let machine = &default.nodes()[0];
    assert_eq!(machine.cores, allowed_cpus());
    assert!(machine.memory_gb > 0.0);
}

#[test]
fn placements_of_the_running_processes() {
    let f = fixture(2);
    let (run, name) = f.submit(
        &json!([command("slow", "echo ready; sleep 30", &[], 2)]),
        Run::default(),
    );
    f.wait_until(&name, |_| f.log(&name, "slow").contains("ready"));
    // the process may print before the backend recorded it
    wait_for("the placement", || !f.backend.placements().is_empty());
    let placements = f.backend.placements();
    assert_eq!(placements.len(), 1);
    let placement = &placements[0];
    assert_eq!(placement.workflow, name);
    assert_eq!(placement.dag_task, "slow");
    assert_eq!(placement.phase, "Running");
    assert_eq!(placement.cores, 2.0);
    assert_eq!(placement.memory_gb, shape_field(&run, "slow", "memory_gb"));
    assert_eq!(placement.attempt, Some(0));
    let logs = f.backend.logs(&name, "slow", Some(1)).unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].text, "ready\n");
    assert!(!logs[0].done);
}

#[test]
fn a_closed_backend_refuses_a_run() {
    let f = fixture(1);
    f.backend.close();
    let workflow =
        Workflow::from_json(&json!({"name": "late", "tasks": [command("late", "true", &[], 1)]}))
            .unwrap();
    let record = RunRecord {
        id: new_run_id(),
        submitted_by: "mk".to_owned(),
        owner: "mk".to_owned(),
        agent: None,
        priority: Priority::Owner,
        group: None,
        workflow,
        sources: Vec::new(),
        image: None,
        reserve: None,
        state: RunState::Submitting,
        tasks: IndexMap::new(),
        plans: IndexMap::new(),
        backend_name: None,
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
        backend: Some("local".into()),
        rest: IndexMap::new(),
    };
    let refused = f.backend.submit(
        &record,
        &IndexMap::new(),
        &f.types,
        &ClusterConfig::with_registry("localhost:5000"),
    );
    assert!(matches!(refused, Err(BackendError::Failed(m)) if m.contains("closed")));
    assert_eq!(f.backend.placements(), Vec::<Placement>::new());
}

/// A python which creates a venv and has neither the package uv nor pip.
const FAKE_PYTHON: &str = r#"#!/bin/sh
/bin/mkdir -p "$3/bin" && /bin/ln -s /bin/sh "$3/bin/python"
printf '{"python": "%s/bin/python", "uv": null, "pip": false}\n' "$3"
"#;

#[test]
fn without_an_installer_a_snapshot_run_fails_with_the_cause() {
    let empty = tempfile::tempdir().unwrap();
    let f = fixture_with(|o, dir| {
        let python = dir.join("python");
        std::fs::write(&python, FAKE_PYTHON).unwrap();
        std::fs::set_permissions(&python, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        o.python = Some(python);
        // no uv on the PATH
        o.env = base_env(&empty.path().to_string_lossy());
    });
    std::fs::create_dir_all(f.store().join("snapshots/m/1")).unwrap();
    let (run, name) = f.submit(
        &json!([command("a", "true", &[], 1), command("b", "true", &[], 1)]),
        Run {
            sources: vec![source("snapshots/m/1", None)],
            ..Run::default()
        },
    );
    let status = f.wait(&name);
    assert_eq!(status.tasks, phases(&[("a", "Failed"), ("b", "Failed")]));
    assert_eq!(status.failed["a"][0].exit_code, Some(4));
    assert!(
        f.log(&name, "a")
            .contains("neither uv nor pip is installed"),
        "{}",
        f.log(&name, "a")
    );
    // the venv is created once: the other task names the log with the cause
    assert!(f.log(&name, "b").contains("see the log of a"));
    // and removed at the end of the run
    wait_for("the venv is removed", || {
        !f.backend.envs().join(&run.id).exists()
    });
}

#[test]
fn a_kill_in_a_cancelled_run_is_not_retried() {
    let f = fixture(1);
    let ready = f.dir.path().join("ready");
    // exits 137 on SIGTERM, as a kill for memory would, which is retried otherwise
    let script = r#"trap 'exit 137' TERM; touch "$0"; sleep 30 & wait"#;
    let (_, name) = f.submit(
        &json!([command("a", script, &[&ready.to_string_lossy()], 1)]),
        Run::default(),
    );
    wait_for("ready", || ready.exists());
    f.backend.cancel(&name).unwrap();
    let status = f.wait_until(&name, |s| {
        s.tasks.get("a").map(String::as_str) == Some("Failed")
    });
    assert_eq!(status.failed, failed(&[("a", vec![attempt(0, 137)])]));
    std::thread::sleep(Duration::from_millis(200)); // no attempt follows
    assert_eq!(
        f.backend.status(&name).unwrap().tasks,
        phases(&[("a", "Failed")])
    );
    let pods: Vec<String> = f
        .backend
        .logs(&name, "a", None)
        .unwrap()
        .into_iter()
        .map(|l| l.pod)
        .collect();
    assert_eq!(pods, [format!("{name}-a-0")]);
    assert_eq!(f.backend.placements(), Vec::<Placement>::new());
}

#[test]
fn ended_runs_leave_the_active_ones_and_only_the_latest_are_kept() {
    let f = fixture_with(|o, _| o.ended_kept = 1);
    let (_, first) = f.submit(&json!([command("a", "echo first", &[], 1)]), Run::default());
    assert_eq!(f.wait(&first).phase, "Succeeded");
    assert!(!f.backend.view(&[]).active.contains(&first));
    assert_eq!(f.backend.status(&first).unwrap().phase, "Succeeded");
    let (_, second) = f.submit(
        &json!([command("a", "echo second", &[], 1)]),
        Run::default(),
    );
    assert_eq!(f.wait(&second).phase, "Succeeded");
    assert_eq!(f.backend.view(&[]).active, Vec::<String>::new());
    assert_eq!(
        f.backend.status(&first),
        Err(BackendError::Unknown(first.clone()))
    );
    // the logs of a run the backend forgot are read from the store
    assert!(f.log(&first, "a").contains("first"));
}

#[test]
fn kill_orphans_kills_only_the_processes_of_their_files() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let f = fixture(1);
    let sleep = || {
        Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap()
    };
    let mut orphan = sleep();
    let mut other = sleep();
    let logs = f.store().join("runs/r1/tasks/a/logs");
    std::fs::create_dir_all(&logs).unwrap();
    for (file, child, argv) in [
        ("a-0", &orphan, vec!["sleep", "60"]),
        // a reused pid: another command line
        ("a-1", &other, vec!["sleep", "1"]),
    ] {
        let record = json!({
            "pid": child.id(),
            "start": process::start_time(child.id()),
            "argv": argv,
            "container": null,
        });
        std::fs::write(logs.join(format!("{file}.pid")), record.to_string()).unwrap();
    }
    std::fs::write(logs.join("a-2.pid"), "not json").unwrap();
    assert_eq!(f.backend.kill_orphans(), 1);
    assert_eq!(orphan.wait().unwrap().signal(), Some(9));
    assert!(other.try_wait().unwrap().is_none());
    let left: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
        .collect();
    assert_eq!(left.len(), 0);
    let _ = other.kill();
    let _ = other.wait();
}

#[test]
fn a_running_process_is_named_by_its_pid_file() {
    let f = fixture(1);
    let ready = f.dir.path().join("ready");
    let script = r#"touch "$0"; sleep 30"#;
    let (run, name) = f.submit(
        &json!([command("a", script, &[&ready.to_string_lossy()], 1)]),
        Run::default(),
    );
    let logs = f.task_dir(&run.id, "a").join("logs");
    wait_for("ready", || ready.exists() && logs.join("a-0.pid").exists());
    let text = std::fs::read_to_string(logs.join("a-0.pid")).unwrap();
    let record: Json = serde_json::from_str(&text).unwrap();
    // the text python's `json.dumps` writes
    assert!(text.starts_with(r#"{"pid": "#), "{text}");
    let pid = i32::try_from(record["pid"].as_i64().unwrap()).unwrap();
    assert_eq!(
        nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
            .unwrap()
            .as_raw(),
        pid
    );
    let argv = record["argv"].as_array().unwrap();
    assert_eq!(
        argv[argv.len() - 2..],
        [json!(script), json!(ready.to_string_lossy())]
    );
    // the backend's own runs are not orphans
    assert_eq!(f.backend.kill_orphans(), 0);
    f.backend.cancel(&name).unwrap();
    f.wait_until(&name, |s| s.tasks["a"] == "Failed");
    // removed before the end is recorded
    assert!(!logs.join("a-0.pid").exists());
}

#[test]
fn an_unsplit_task_of_a_plugin_runs_without_an_image() {
    // a run without an image runs the command of an unsplit plugin type, as the
    // kinds of sbmlsim which are not split (`sbmlsim.simulate`, `sbmlsim.report`)
    let mut f = fixture(1);
    let script = r#"mkdir -p "$1" && printf %s "$(sed -E 's/.*"text": *"([^"]*)".*/\1/' "$0")" > "$1/echo.txt""#;
    f.types
        .add(manifest(
            "test.echo",
            &["sh", "-c", script, "{settings}", "{out}"],
        ))
        .unwrap();
    let (run, name) = f.submit(
        &json!([{"id": "echo", "type": "test.echo", "settings": {"text": "hi"}}]),
        Run::default(),
    );
    let status = f.wait(&name);
    assert_eq!(
        status.phase,
        "Succeeded",
        "{status:?} {}",
        f.log(&name, "echo")
    );
    let out = f.task_dir(&run.id, "echo").join("out");
    assert_eq!(std::fs::read_to_string(out.join("echo.txt")).unwrap(), "hi");
}

/// The report of the coordinator of a split task.
fn report(f: &Fixture, run_id: &str, task_id: &str) -> Json {
    let path = f
        .task_dir(run_id, task_id)
        .join(format!("workers/{task_id}-w0-0.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn independent_tasks_run_side_by_side_with_a_share_of_the_cores() {
    let f = fixture(4);
    let squares = |id: &str| json!({"id": id, "type": "demo.squares", "settings": {"n": 40, "sleep_s": 0.05}});
    let (run, name) = f.submit(&json!([squares("a"), squares("b")]), Run::default());
    let status = f.wait(&name);
    assert_eq!(status.phase, "Succeeded", "{status:?}");
    // each planned with the 4 cores of the machine, admitted with half of them
    assert_eq!(shape_field(&run, "a", "processes"), 4.0);
    let (a, b) = (report(&f, &run.id, "a"), report(&f, &run.id, "b"));
    // the harness runs no more processes than the CPUs of the machine
    let two = json!(process::cpus().len().min(2));
    assert_eq!(
        (a["processes"].clone(), b["processes"].clone()),
        (two.clone(), two)
    );
    let span = |r: &Json| {
        let start = r["started"].as_f64().unwrap();
        (
            start,
            start + r["prepare_seconds"].as_f64().unwrap() + r["seconds"].as_f64().unwrap(),
        )
    };
    let ((a0, a1), (b0, b1)) = (span(&a), span(&b));
    assert!(a0 < b1 && b0 < a1, "the tasks overlap: {a} {b}");
}

#[test]
fn the_longest_learned_work_gets_the_most_cores() {
    let f = fixture_with(|o, _| {
        o.cores = Some(8);
        // the key of demo.squares is its `sleep_s`: 0.02 is the long one
        o.learned = Some(Learned(Arc::new(|key: &ResourceKey, _: &_| LearnedWork {
            core_seconds: None,
            seconds_per_unit: Some(if key.variant == "0.02" { 1.0 } else { 0.01 }),
        })));
    });
    let squares = |id: &str, sleep: f64| json!({"id": id, "type": "demo.squares", "settings": {"n": 40, "sleep_s": sleep}});
    let (run, name) = f.submit(
        &json!([squares("short", 0.0), squares("long", 0.02)]),
        Run::default(),
    );
    assert_eq!(f.wait(&name).phase, "Succeeded");
    assert_eq!(report(&f, &run.id, "short")["processes"], 1);
    // the harness runs no more processes than the CPUs of the machine
    assert_eq!(
        report(&f, &run.id, "long")["processes"],
        json!(process::cpus().len().min(7))
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_process_runs_on_the_cpus_of_its_cores() {
    if simrun_backend_local::process::cpus().len() < 2 {
        eprintln!("one CPU: the test is skipped");
        return;
    }
    let f = fixture(2);
    let cpus = f.backend.cpus().unwrap().to_vec();
    let script = "grep Cpus_allowed_list /proc/self/status; sleep 0.5";
    let (_, name) = f.submit(
        &json!([
            command("one", script, &[], 1),
            command("two", script, &[], 1)
        ]),
        Run::default(),
    );
    assert_eq!(f.wait(&name).phase, "Succeeded");
    let allowed = |task: &str| {
        f.log(&name, task)
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap()
            .trim()
            .to_owned()
    };
    let mut seen = [allowed("one"), allowed("two")];
    seen.sort();
    let mut expected = [cpus[0].to_string(), cpus[1].to_string()];
    expected.sort();
    assert_eq!(seen, expected);
}
