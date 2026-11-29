//! The python and the Rust service on the same files: the index of the runs, the
//! records and the learned resources written by one and read by the other.
//!
//! The python is the one of the virtual environment of the checkout (`.venv`,
//! `uv sync --extra dev`) or `SIMRUN_PYTHON`; without it the tests say so and pass.

use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_core::resources::ResourceKey;
use simrun_core::store::{RunRecord, RunState};
use simrun_core::value::Value;
use simrun_exec::report::WorkerReport;
use simrun_service::index::{IndexedRunStore, RunFilter, RunIndex};
use simrun_service::resources::{ResourceStore, settings_digest};
use simrun_service::testing::test_types;

fn python() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SIMRUN_PYTHON") {
        return Some(PathBuf::from(path));
    }
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    if venv.is_file() {
        Some(venv)
    } else {
        eprintln!("no python of the checkout (.venv): the python side is not run");
        None
    }
}

/// Run python code with arguments; its standard output as JSON.
fn run(python: &Path, code: &str, args: &[&str]) -> Json {
    let output = Command::new(python)
        .arg("-c")
        .arg(code)
        .args(args)
        .output()
        .expect("python runs");
    assert!(
        output.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("python answers JSON")
}

const PYTHON_RECORDS: &str = r#"
import json, sys
from datetime import UTC, datetime
from pathlib import Path
from simrun.service.index import IndexedRunStore, RunIndex
from simrun.store import RunRecord, RunState, TaskState
from simrun.workflow import Priority, Workflow

root, db, mode = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
store = IndexedRunStore(root, RunIndex(db))

def record(run_id, **update):
    return RunRecord(
        id=run_id, submitted_by="mk", owner="mk", agent=None, priority=Priority.OWNER,
        group="g é", workflow=Workflow(name="w", tasks=[{"id": "a", "type": "demo.squares", "settings": {"x": 1e-7}}]),
        sources=[], image=None, reserve=None, state=RunState.QUEUED,
        tasks={"a": TaskState.WAITING}, plans={}, backend_name=f"simrun-{run_id}",
        created=datetime(2026, 11, 29, 12, 0, 0, 5, tzinfo=UTC), finished=None, message=None,
    ).model_copy(update=update)

if mode == "write":
    store.write(record("p1"))
    store.write(record("p2", state=RunState.SUCCEEDED, owner="alice", finished=datetime(2026, 11, 29, 13, tzinfo=UTC)))
    store.write(record("p3", state=RunState.FAILED, pending_release="srv-02", agent="mk-bot"))
    print(json.dumps({"ok": True}))
else:
    index = store.index
    runs = [
        {"summary": r.summary.model_dump(mode="json"), "owner": r.owner, "workflow": r.workflow,
         "pending": r.pending, "snapshots": list(r.snapshots)}
        for r in index.runs()
    ]
    records = {run_id: store.read(run_id).model_dump_json(indent=2) for run_id in store.ids()}
    print(json.dumps({"live": index.live_ids(), "unended": index.any_unended(),
                      "alice": [r.summary.id for r in index.runs(owner="alice")],
                      "runs": runs, "records": records}))
"#;

#[test]
fn the_index_and_the_records_are_shared() {
    let Some(python) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let db = dir.path().join("simrun.sqlite");
    let (root_s, db_s) = (root.to_str().unwrap(), db.to_str().unwrap());
    run(&python, PYTHON_RECORDS, &[root_s, db_s, "write"]);
    // the Rust service reads what the python one wrote
    let store = IndexedRunStore::with_index(&root, RunIndex::open(&db).unwrap());
    assert_eq!(store.index().live_ids().unwrap(), ["p1", "p3"]);
    let alice = RunFilter {
        owner: Some("alice".into()),
        ..RunFilter::default()
    };
    let found = store.index().runs(&alice).unwrap();
    assert_eq!(found[0].summary.id, "p2");
    assert_eq!(
        found[0].summary.finished.unwrap().isoformat(),
        "2026-11-29T13:00:00Z"
    );
    let p1 = store.read("p1").unwrap();
    assert_eq!(
        p1.to_json(),
        std::fs::read_to_string(store.run_dir("p1").join("run.json")).unwrap()
    );
    // the Rust service writes, the python one reads
    let mut r1 = p1.clone();
    r1.id = "r1".into();
    r1.backend_name = Some("simrun-r1".into());
    r1.owner = "alice".into();
    r1.state = RunState::Cancelled;
    r1.pending_cancel = true;
    r1.message = Some("cancelled ✓".into());
    store.write(&r1).unwrap();
    store
        .write(&{
            let mut p2 = store.read("p2").unwrap();
            p2.pending_logs = true;
            p2
        })
        .unwrap();
    let answer = run(&python, PYTHON_RECORDS, &[root_s, db_s, "read"]);
    assert_eq!(answer["live"], json!(["p1", "p2", "p3", "r1"]));
    assert_eq!(answer["unended"], json!(true));
    assert_eq!(answer["alice"], json!(["p2", "r1"]));
    let rust_runs: Vec<Json> = store
        .index()
        .runs(&RunFilter::default())
        .unwrap()
        .into_iter()
        .map(|r| {
            json!({
                "summary": serde_json::from_str::<Json>(&r.summary.to_json_compact()).unwrap(),
                "owner": r.owner, "workflow": r.workflow, "pending": r.pending,
                "snapshots": r.snapshots,
            })
        })
        .collect();
    assert_eq!(answer["runs"], Json::Array(rust_runs));
    // every record pydantic writes of what it read is the text the Rust store wrote
    for (run_id, text) in answer["records"].as_object().unwrap() {
        let written = std::fs::read_to_string(store.run_dir(run_id).join("run.json")).unwrap();
        assert_eq!(text.as_str().unwrap(), written, "{run_id}");
        assert_eq!(RunRecord::from_json(&written).unwrap().to_json(), written);
    }
}

const PYTHON_RESOURCES: &str = r#"
import dataclasses, json, sys
from pathlib import Path
from simrun.resources import ResourceKey, ResourceStore, settings_digest
from simrun.plugins import ResourceHint
from simrun.worker import WorkerReport

db, mode = Path(sys.argv[1]), sys.argv[2]
store = ResourceStore(db)
hint = ResourceHint(memory_base_gb=0.5, memory_per_worker_gb=0.5)
keys = [ResourceKey("demo.squares", "", "0.0"), ResourceKey("demo.subset", "hctz", "a é"), ResourceKey("x", "hctz")]
digests = [settings_digest({"n": 4, "sleep_s": 0.0}), settings_digest({"b": [1, 2.5, None], "a": "é"})]
if mode == "write":
    for i in range(25):
        report = WorkerReport(worker=f"w{i}", node="n", processes=1 + i % 3, units_done=list(range(i % 4)),
                              unit_seconds=1.5 * i, peak_memory_bytes=(1 + i) * 2**29, memory_limit_bytes=8 * 2**30,
                              seconds=0.75 * (i % 6))
        store.record(keys[i % 3], report, 0.5, oom=i % 7 == 3, run=f"py{i % 5}", settings=digests[i % 2])
    print(json.dumps({"ok": True}))
else:
    print(json.dumps({
        "resolved": [dataclasses.asdict(store.resolve(k, hint, None)) for k in keys],
        "observations": [[dataclasses.asdict(o) for o in store.observations(k)] for k in keys],
        "model": sorted(k.text() for k in store.observations_of_model("hctz")),
        "work": [dataclasses.asdict(store.work(k, d)) for k in keys for d in ["", *digests]],
        "digests": digests,
    }))
"#;

#[test]
fn the_resources_are_shared() {
    let Some(python) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db").join("simrun.sqlite");
    let db_s = db.to_str().unwrap();
    run(&python, PYTHON_RESOURCES, &[db_s, "write"]);
    let store = ResourceStore::open(&db).unwrap();
    let keys = [
        ("demo.squares", "", "0.0"),
        ("demo.subset", "hctz", "a é"),
        ("x", "hctz", ""),
    ]
    .map(|(t, m, v)| ResourceKey {
        task_type: t.into(),
        model: m.into(),
        variant: v.into(),
    });
    let types = test_types();
    let hint = types.get("demo.squares").unwrap().hint;
    let settings = |json: Json| -> IndexMap<String, Value> {
        json.as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), Value::from_json(v)))
            .collect()
    };
    // the digests of the settings are those of python
    let digests = [
        settings_digest(&settings(json!({"n": 4, "sleep_s": 0.0}))),
        settings_digest(&settings(json!({"b": [1, 2.5, null], "a": "é"}))),
    ];
    let compare = |answer: &Json| {
        assert_eq!(answer["digests"], json!(digests));
        for (i, key) in keys.iter().enumerate() {
            let resolved = serde_json::to_value(store.resolve(key, &hint, None).unwrap()).unwrap();
            assert_eq!(answer["resolved"][i], resolved, "{key:?}");
            let observations = serde_json::to_value(store.observations(key).unwrap()).unwrap();
            assert_eq!(answer["observations"][i], observations, "{key:?}");
            for (j, digest) in ["", &digests[0], &digests[1]].iter().enumerate() {
                let work = store.work(key, digest).unwrap();
                let expected = &answer["work"][i * 3 + j];
                assert_eq!(
                    (work.core_seconds, work.seconds_per_unit),
                    (
                        expected["core_seconds"].as_f64(),
                        expected["seconds_per_unit"].as_f64()
                    ),
                    "{key:?} {digest}"
                );
            }
        }
        let model: Vec<String> = store
            .observations_of_model("hctz")
            .unwrap()
            .keys()
            .map(ResourceKey::text)
            .collect();
        assert_eq!(answer["model"], json!(model));
    };
    // the Rust store resolves what the python one recorded
    compare(&run(&python, PYTHON_RESOURCES, &[db_s, "read"]));
    // the python store resolves what the Rust one recorded
    for i in 0..30u64 {
        let report = WorkerReport {
            worker: format!("r{i}"),
            node: "n".into(),
            processes: 1 + i % 4,
            units_done: (0..i % 3).collect(),
            unit_seconds: 0.25 * i as f64,
            peak_memory_bytes: Some((2 + i) << 28),
            memory_limit_bytes: (i % 5 != 0).then_some(6 << 30),
            seconds: 0.5 * (i % 7) as f64,
            ..WorkerReport::default()
        };
        store
            .record(
                &keys[(i % 3) as usize],
                &report,
                0.5,
                i % 6 == 1,
                &format!("rs{}", i % 4),
                &digests[(i % 2) as usize],
            )
            .unwrap();
    }
    compare(&run(&python, PYTHON_RESOURCES, &[db_s, "read"]));
}
