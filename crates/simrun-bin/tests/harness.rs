//! The commands of the harness end to end: `simrun-worker`, `simrun-merge`
//! and `simrun-exec` on task directories as the service lays them out, with
//! every carrier, the behaviour of `tests/test_worker.py` and
//! `tests/test_exec.py` (the exit codes, the ledger, the reports, the
//! progress), and the conformance kit on the example module and on faulty
//! ones.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};
use simrun_core::ledger::State;

/// The example unit module, built once for `wasm32-wasip1`.
fn module() -> PathBuf {
    static MODULE: OnceLock<PathBuf> = OnceLock::new();
    MODULE
        .get_or_init(|| {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| root.join("target"), PathBuf::from);
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
            let status = Command::new(cargo)
                .current_dir(&root)
                .args([
                    "build",
                    "--target",
                    "wasm32-wasip1",
                    "--profile",
                    "unit",
                    "-p",
                    "simrun-unit-example",
                ])
                .env("CARGO_TARGET_DIR", &target)
                .status()
                .expect("cargo runs");
            assert!(status.success(), "the example module builds");
            target.join("wasm32-wasip1/unit/simrun_unit_example.wasm")
        })
        .clone()
}

fn bin(name: &str) -> &'static str {
    match name {
        "simrun-worker" => env!("CARGO_BIN_EXE_simrun-worker"),
        "simrun-merge" => env!("CARGO_BIN_EXE_simrun-merge"),
        "simrun-exec" => env!("CARGO_BIN_EXE_simrun-exec"),
        _ => env!("CARGO_BIN_EXE_simrun-abi"),
    }
}

/// A store with one task and the manifests of the test types.
struct Store {
    _dir: tempfile::TempDir,
    root: PathBuf,
    task_dir: PathBuf,
    types: PathBuf,
}

const SH_UNIT: &str = r#"i="$1"; out="$2"; mkdir -p "$out/squares"; printf '{"i": %d, "square": %d}' "$i" $((i*i)) > "$out/squares/.$i.tmp" && mv "$out/squares/.$i.tmp" "$out/squares/$i.json""#;
const SH_MERGE: &str = r#"n=$(sed -E 's/.*"n": *([0-9]+).*/\1/' "$1"); s=0; i=0; while [ $i -lt $n ]; do s=$((s+i*i)); i=$((i+1)); done; printf '{"sum": %d, "n": %d}' $s $n > "$2/summary.json""#;

fn store(settings: &Json) -> Store {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let task_dir = root.join("runs/r1/tasks/squares");
    std::fs::create_dir_all(&task_dir).unwrap();
    std::fs::write(task_dir.join("settings.json"), settings.to_string()).unwrap();
    let types = dir.path().join("types");
    std::fs::create_dir_all(&types).unwrap();
    let schema: Json = serde_json::from_str(include_str!(
        "../../simrun-core/manifests/demo.squares.json"
    ))
    .unwrap();
    let mut schema = schema["settings"].clone();
    schema["properties"]["echo"] = json!({"default": false, "type": "boolean"});
    let module = module();
    let abi = bin("simrun-abi");
    let ops = json!(["count_units", "setup", "unit", "merge"]);
    let implementations = [
        (
            "test.wasm",
            json!({"kind": "wasm", "module": module, "abi": "simrun.unit/1", "ops": ops, "requires": ["simrun.echo/1"]}),
        ),
        (
            "test.serve",
            json!({"kind": "serve", "argv": [abi, "serve", module], "ops": ops}),
        ),
        (
            "test.command",
            json!({"kind": "command",
            "count_units": {"setting": "n"},
            "unit": [abi, "call", module, "unit", "--settings", "@{settings}", "--index", "{index}", "--out", "{out}"],
            "merge": [abi, "call", module, "merge", "--settings", "@{settings}", "--out", "{out}"]}),
        ),
        (
            "test.sh",
            json!({"kind": "command",
            "count_units": {"setting": "n"},
            "unit": ["sh", "-c", SH_UNIT, "unit", "{index}", "{out}"],
            "merge": ["sh", "-c", SH_MERGE, "merge", "{settings}", "{out}"]}),
        ),
        (
            "test.dies",
            json!({"kind": "serve", "argv": ["sh", "-c",
            r#"while read -r line; do case "$line" in *count_units*) echo '{"ok": 3}';; *'"op":"setup"'*) echo '{"ok": null}';; *) kill -9 $$;; esac; done"#],
            "ops": ops}),
        ),
    ];
    for (name, implementation) in implementations {
        let manifest = json!({
            "format": "simrun.task-type/1", "name": name, "settings": schema,
            "outputs": ["squares"], "splittable": true, "implementations": [implementation],
        });
        std::fs::write(types.join(format!("{name}.json")), manifest.to_string()).unwrap();
    }
    Store {
        _dir: dir,
        root,
        task_dir,
        types,
    }
}

impl Store {
    fn command(&self, name: &str, task_type: &str, envs: &[(&str, &str)]) -> Command {
        let mut command = Command::new(bin(name));
        command
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("SIMRUN_TASK_DIR", &self.task_dir)
            .env("SIMRUN_TASK_TYPE", task_type)
            .env("SIMRUN_TASK_TYPES", &self.types)
            .env("SIMRUN_SCRATCH", self.root.join("../scratch"))
            .env("SIMRUN_MEMORY_SOURCE", "process")
            .env("SIMRUN_CORES", "2")
            .env("SIMRUN_NODE", "test-node")
            // no python plugins in these tests
            .env("SIMRUN_PYTHON", "/nonexistent/python");
        for (k, v) in envs {
            command.env(k, v);
        }
        command
    }

    fn worker(&self, task_type: &str, worker: &str, envs: &[(&str, &str)]) -> Command {
        let mut command = self.command("simrun-worker", task_type, envs);
        command.env("SIMRUN_WORKER", worker);
        command
    }

    fn out(&self) -> PathBuf {
        self.task_dir.join("out")
    }

    fn names(&self, state: State) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(self.task_dir.join("units").join(state.dir()))
                .map(|d| {
                    d.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
        names.sort();
        names
    }

    fn report(&self, worker: &str, attempt: u64) -> Json {
        let path = self
            .task_dir
            .join(format!("workers/{worker}-{attempt}.json"));
        serde_json::from_str(
            &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
        )
        .unwrap()
    }

    fn progress(&self) -> Vec<Json> {
        std::fs::read_to_string(self.task_dir.join("progress.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn run(mut command: Command) -> Output {
    let output = command.output().expect("the command runs");
    if !output.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&output.stderr));
    }
    output
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// The outputs of `demo.squares` as the python implementation writes them.
fn assert_squares(store: &Store, n: i64) {
    for i in 0..n {
        let text = std::fs::read_to_string(store.out().join(format!("squares/{i}.json"))).unwrap();
        assert_eq!(text, format!("{{\"i\": {i}, \"square\": {}}}", i * i));
    }
    let sum: i64 = (0..n).map(|i| i * i).sum();
    assert_eq!(
        std::fs::read_to_string(store.out().join("summary.json")).unwrap(),
        format!("{{\"sum\": {sum}, \"n\": {n}}}")
    );
}

#[test]
fn every_carrier_gives_the_outputs_of_the_python_implementation() {
    for task_type in [
        "demo.squares",
        "test.wasm",
        "test.serve",
        "test.command",
        "test.sh",
    ] {
        let store = store(&json!({"n": 6}));
        let output = run(store.worker(
            task_type,
            "squares-w0",
            &[("SIMRUN_ROLE", "base"), ("SIMRUN_MERGE", "1")],
        ));
        assert_eq!(code(&output), 0, "{task_type}");
        assert_squares(&store, 6);
        assert!(store.out().join(".simrun-merged").exists());
        assert_eq!(store.names(State::Done).len(), 6, "{task_type}");
        assert!(store.names(State::Pending).is_empty() && store.names(State::Claimed).is_empty());
        let report = store.report("squares-w0", 0);
        assert_eq!(report["units_done"], json!([0, 1, 2, 3, 4, 5]));
        assert_eq!(report["node"], "test-node");
        assert_eq!(report["failed"], false);
        assert_eq!(report["processes"], 2);
        let keys: Vec<&str> = report
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "worker",
                "node",
                "processes",
                "units_done",
                "seconds",
                "peak_memory_bytes",
                "memory_limit_bytes",
                "per_worker_gb",
                "oom_kills",
                "unit_seconds",
                "failed",
                "started",
                "prepare_seconds",
                "cpu_seconds",
                "throttled_seconds"
            ]
        );
        let done: Vec<i64> = store
            .progress()
            .iter()
            .filter(|l| l["event"] == "unit_done")
            .map(|l| l["unit"].as_i64().unwrap())
            .collect();
        assert_eq!(done.len(), 6, "{task_type}");
    }
}

#[test]
fn a_module_asks_the_host() {
    let store = store(&json!({"n": 4, "echo": true}));
    let output = run(store.worker(
        "test.wasm",
        "w0",
        &[("SIMRUN_ROLE", "base"), ("SIMRUN_MERGE", "1")],
    ));
    assert_eq!(code(&output), 0);
    assert_squares(&store, 4);
    // the progress of the units, in the lines of the task
    let squares: Vec<i64> = store
        .progress()
        .iter()
        .filter(|l| l["event"] == "progress")
        .map(|l| l["square"].as_i64().unwrap())
        .collect();
    assert_eq!(squares.len(), 4);
}

#[test]
fn two_workers_share_a_task() {
    let store = store(&json!({"n": 12, "sleep_s": 0.05}));
    let extra = store
        .worker("demo.squares", "squares-extra", &[])
        .spawn()
        .unwrap();
    let base = run(store.worker(
        "demo.squares",
        "squares-w0",
        &[("SIMRUN_ROLE", "base"), ("SIMRUN_MERGE", "1")],
    ));
    let extra = extra.wait_with_output().unwrap();
    assert_eq!(code(&base), 0);
    assert_eq!(code(&extra), 0);
    let mut all: Vec<i64> = ["squares-w0", "squares-extra"]
        .iter()
        .flat_map(|w| store.report(w, 0)["units_done"].as_array().unwrap().clone())
        .map(|v| v.as_i64().unwrap())
        .collect();
    all.sort_unstable();
    assert_eq!(all, (0..12).collect::<Vec<_>>());
    assert_squares(&store, 12);
}

#[test]
fn a_failed_unit_exits_3_and_is_released() {
    let store = store(&json!({"n": 4, "fail_at": 2}));
    let output = run(store.worker("demo.squares", "w0", &[("SIMRUN_ATTEMPT", "2")]));
    assert_eq!(code(&output), 3);
    let report = store.report("w0", 2);
    assert_eq!(report["failed"], true);
    assert!(store.names(State::Pending).contains(&"2".to_owned()));
    assert_eq!(store.names(State::Claimed), Vec::<String>::new());
}

#[test]
fn configuration_errors_exit_4() {
    let store = store(&json!({"n": 2}));
    for envs in [
        vec![("SIMRUN_ROLE", "boss")],
        vec![("SIMRUN_CORES", "zero")],
        vec![("SIMRUN_MEMORY_SOURCE", "disk")],
        vec![("SIMRUN_IMPLEMENTATION", "fortran")],
        vec![("SIMRUN_IMPLEMENTATION", "wasm")],
    ] {
        assert_eq!(
            code(&run(store.worker("demo.squares", "w0", &envs))),
            4,
            "{envs:?}"
        );
    }
    assert_eq!(code(&run(store.worker("no.such.type", "w0", &[]))), 4);
    assert_eq!(
        code(&run(store.command("simrun-worker", "demo.squares", &[]))),
        4,
        "no worker id"
    );
    let mut command = store.worker("demo.squares", "w0", &[]);
    command.env_remove("SIMRUN_TASK_DIR");
    assert_eq!(code(&run(command)), 4);
    let bad = self::store(&json!({"n": "many"}));
    assert_eq!(
        code(&run(bad.worker("demo.squares", "w0", &[]))),
        4,
        "settings"
    );
    // a configuration error leaves no ledger and no report
    assert!(!bad.task_dir.join("units").exists());
}

fn wait_for(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} did not appear",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn sigterm(child: &Child) {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
}

#[test]
fn sigterm_releases_the_running_units() {
    for task_type in ["demo.squares", "test.wasm", "test.serve"] {
        let store = store(&json!({"n": 4, "sleep_s": 30.0}));
        let child = store
            .worker(task_type, "w0", &[("SIMRUN_GRACE_S", "0.5")])
            .spawn()
            .unwrap();
        wait_for(
            &store.task_dir.join("units/claimed/1@w0"),
            Duration::from_secs(20),
        );
        sigterm(&child);
        let begun = Instant::now();
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 143, "{task_type}");
        assert!(
            begun.elapsed() < Duration::from_secs(10),
            "{task_type}: the grace"
        );
        assert_eq!(store.names(State::Pending).len(), 4, "{task_type}");
        assert_eq!(store.report("w0", 0)["failed"], false);
    }
}

#[test]
fn a_module_beyond_its_memory_exits_137() {
    let store = store(&json!({"n": 2, "memory_mb": 64}));
    let output = run(store.worker(
        "test.wasm",
        "w0",
        &[("SIMRUN_MEMORY_PER_WORKER_GB", "0.03")],
    ));
    assert_eq!(code(&output), 137);
    assert_eq!(store.report("w0", 0)["failed"], false);
    assert_eq!(store.names(State::Pending).len(), 2);
}

#[test]
fn a_killed_serve_process_exits_137() {
    let store = store(&json!({"n": 3}));
    assert_eq!(code(&run(store.worker("test.dies", "w0", &[]))), 137);
    assert_eq!(store.names(State::Pending).len(), 3);
}

#[test]
fn the_coordinator_recomputes_the_units_of_a_dead_worker() {
    let store = store(&json!({"n": 3}));
    let mut ledger = simrun_exec::ledger_fs::create(&store.task_dir.join("units"), 3).unwrap();
    assert_eq!(ledger.claim("dead").unwrap(), Some(0));
    let output = run(store.worker(
        "demo.squares",
        "w0",
        &[
            ("SIMRUN_ROLE", "base"),
            ("SIMRUN_STALE_S", "1"),
            ("SIMRUN_MERGE", "1"),
        ],
    ));
    assert_eq!(code(&output), 0);
    assert_eq!(store.names(State::Done).len(), 3);
    assert_squares(&store, 3);
}

#[test]
fn an_extra_worker_returns_while_others_hold_claims() {
    let store = store(&json!({"n": 2}));
    let mut ledger = simrun_exec::ledger_fs::create(&store.task_dir.join("units"), 2).unwrap();
    ledger.claim("other").unwrap();
    assert_eq!(code(&run(store.worker("demo.squares", "w1", &[]))), 0);
    assert_eq!(store.names(State::Claimed), ["0@other"]);
    assert_eq!(store.names(State::Done), ["1"]);
}

#[test]
fn a_restarted_worker_releases_its_earlier_claims() {
    let store = store(&json!({"n": 2}));
    let mut ledger = simrun_exec::ledger_fs::create(&store.task_dir.join("units"), 2).unwrap();
    ledger.claim("w0").unwrap();
    assert_eq!(code(&run(store.worker("demo.squares", "w0", &[]))), 0);
    assert_eq!(store.names(State::Done), ["0", "1"]);
}

#[test]
fn the_merge() {
    let store = store(&json!({"n": 3}));
    let output = run(store.command("simrun-merge", "demo.squares", &[]));
    assert_eq!(code(&output), 3, "no ledger");
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing units: 0, 1, 2"));
    assert_eq!(code(&run(store.worker("demo.squares", "w0", &[]))), 0);
    assert!(!store.out().join(".simrun-merged").exists());
    assert_eq!(
        code(&run(store.command("simrun-merge", "demo.squares", &[]))),
        0
    );
    assert!(store.out().join(".simrun-merged").exists());
    assert_squares(&store, 3);
}

#[test]
fn exec_runs_the_command_and_reports() {
    let store = store(&json!({}));
    let exec = |args: &[&str], envs: &[(&str, &str)]| {
        let mut command = store.command("simrun-exec", "demo.report", envs);
        command.args(args);
        command
    };
    let out = store.root.join("threads");
    let script = format!("echo $OMP_NUM_THREADS > {}", out.display());
    let output = run(exec(
        &["--", "sh", "-c", &script],
        &[
            ("SIMRUN_ATTEMPT", "1"),
            ("SIMRUN_MEMORY_PER_WORKER_GB", "1.5"),
        ],
    ));
    assert_eq!(code(&output), 0);
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), "1");
    let report = store.report("squares", 1);
    assert_eq!(report["failed"], false);
    assert_eq!(report["per_worker_gb"], 1.5);
    assert_eq!(report["units_done"], json!([]));
    assert_eq!(code(&run(exec(&["sh", "-c", "exit 2"], &[]))), 3);
    assert_eq!(store.report("squares", 0)["failed"], true);
    assert_eq!(code(&run(exec(&["sh", "-c", "kill -9 $$"], &[]))), 137);
    assert_eq!(store.report("squares", 0)["failed"], false);
    assert_eq!(code(&run(exec(&["sh", "-c", "exit 137"], &[]))), 137);
    assert_eq!(code(&run(exec(&[], &[]))), 4);
    assert_eq!(code(&run(exec(&["/nonexistent/command"], &[]))), 4);
    let started = store.root.join("started");
    let script = format!(
        "trap 'exit 0' TERM; touch {}; while true; do sleep 0.05; done",
        started.display()
    );
    let child = exec(&["sh", "-c", &script], &[]).spawn().unwrap();
    wait_for(&started, Duration::from_secs(10));
    sigterm(&child);
    assert_eq!(code(&child.wait_with_output().unwrap()), 143);
}

#[test]
fn the_conformance_kit_passes_the_example_module() {
    let module = module();
    for settings in [r#"{"n": 7}"#, r#"{"n": 3, "echo": true}"#, r#"{"n": 0}"#] {
        let output = Command::new(bin("simrun-abi"))
            .args(["check"])
            .arg(&module)
            .args(["--settings", settings, "--json"])
            .output()
            .unwrap();
        let report: Json = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["passed"], true, "{settings}: {report}");
        assert!(output.status.success());
    }
}

#[test]
fn the_conformance_kit_finds_faults() {
    let module = module();
    for (fault, check) in [("torn", "atomic"), ("split", "split"), ("random", "split")] {
        let settings = json!({"n": 4, "fault": fault}).to_string();
        let output = Command::new(bin("simrun-abi"))
            .args(["check"])
            .arg(&module)
            .args(["--settings", &settings, "--json"])
            .output()
            .unwrap();
        let report: Json = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["passed"], false, "{fault}");
        let failed: Vec<&str> = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["passed"] == false)
            .map(|c| c["check"].as_str().unwrap())
            .collect();
        assert!(failed.contains(&check), "{fault}: {report}");
        assert_eq!(output.status.code(), Some(1));
    }
}

#[test]
fn the_conformance_kit_checks_the_manifest() {
    let store = store(&json!({}));
    let module = module();
    let manifest = store.types.join("test.wasm.json");
    // the module describes itself as demo.squares
    let output = Command::new(bin("simrun-abi"))
        .args(["check"])
        .arg(&module)
        .args(["--settings", r#"{"n": 2}"#, "--manifest"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("FAIL manifest: the manifest is of test.wasm, the module of demo.squares")
    );
}
