//! The ledger on a directory replays the transitions of the python ledger
//! (`tests/data/parity/ledger.json` of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)), and the
//! behaviour of `tests/test_ledger.py` which is the filesystem's.

use std::fs::{File, FileTimes};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value as Json, json};
use simrun_core::ledger::{Ledger, LedgerError, LedgerStore};
use simrun_exec::ledger_fs::{self, CreateError, FsStore};

fn answer<T: serde::Serialize, E: std::fmt::Display>(result: Result<T, LedgerError<E>>) -> Json {
    match result {
        Ok(value) => serde_json::to_value(value).unwrap(),
        Err(error) => json!({"error": error.to_string()}),
    }
}

fn replay(ledger: &mut Ledger<FsStore>, golden: &Json, old: f64) {
    for (i, case) in golden["cases"].as_array().unwrap().iter().enumerate() {
        let args = case["args"].as_array().unwrap();
        let worker = |k: usize| args[k].as_str().unwrap().to_owned();
        let result = match case["op"].as_str().unwrap() {
            "claim" => answer(ledger.claim(&worker(0))),
            "complete" => answer(ledger.complete(args[0].as_u64().unwrap(), &worker(1))),
            "release" => answer(ledger.release(args[0].as_u64().unwrap(), &worker(1))),
            "release_all" => answer(ledger.release_all(&worker(0))),
            "heartbeat" => answer(ledger.heartbeat(&worker(0))),
            "age" => {
                let path = ledger.store().root().join("heartbeats").join(worker(0));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let file = File::options()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .unwrap();
                let time = UNIX_EPOCH + Duration::from_secs_f64(old);
                file.set_times(FileTimes::new().set_modified(time).set_accessed(time))
                    .unwrap();
                Json::Null
            }
            "release_stale" => answer(ledger.release_stale(args[0].as_f64().unwrap(), &worker(1))),
            op => panic!("unknown op {op}"),
        };
        assert_eq!(result, case["result"], "case {i}: {case}");
        let counts = ledger.counts().unwrap();
        assert_eq!(
            json!([counts.pending, counts.claimed, counts.done]),
            case["counts"],
            "case {i}"
        );
        assert_eq!(
            serde_json::to_value(ledger.claims().unwrap()).unwrap(),
            case["claims"],
            "case {i}"
        );
        assert_eq!(
            json!(ledger.missing().unwrap()),
            case["missing"],
            "case {i}"
        );
    }
}

#[test]
fn the_ledger_on_a_directory_replays_the_python_ledger() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../simrun-core/tests/data/parity/ledger.json");
    let golden: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let n = golden["n_units"].as_u64().unwrap();
    let mut ledger = ledger_fs::create(&dir.path().join("units"), n).unwrap();
    replay(&mut ledger, &golden, golden["old_beat"].as_f64().unwrap());
}

#[test]
fn create_is_idempotent_and_refuses_another_size() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("units");
    let mut ledger = ledger_fs::create(&root, 3).unwrap();
    ledger.claim("w").unwrap();
    // an existing ledger is opened, not created again
    let again = ledger_fs::create(&root, 3).unwrap();
    assert_eq!(again.counts().unwrap().claimed, 1);
    let error = ledger_fs::create(&root, 4).err().unwrap();
    assert!(matches!(
        error,
        CreateError::OtherSize {
            size: 3,
            n_units: 4,
            ..
        }
    ));
    assert_eq!(
        error.to_string(),
        format!("ledger {} has 3 units, not 4", root.display())
    );
    assert_eq!(std::fs::read_to_string(root.join("size")).unwrap(), "3");
    // no temporary directory is left
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names, ["units"]);
}

#[test]
fn a_half_created_ledger_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    // the temporary directory of a creation which crashed
    std::fs::create_dir_all(dir.path().join(".units.tmp.1.x/pending")).unwrap();
    let ledger = ledger_fs::create(&dir.path().join("units"), 2).unwrap();
    assert_eq!(ledger.counts().unwrap().pending, 2);
}

#[test]
fn zero_units() {
    let dir = tempfile::tempdir().unwrap();
    let mut ledger = ledger_fs::create(&dir.path().join("units"), 0).unwrap();
    assert_eq!(ledger.claim("w").unwrap(), None);
    assert!(ledger.complete_ledger().unwrap());
}

#[test]
fn concurrent_claims_never_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("units");
    ledger_fs::create(&root, 200).unwrap();
    let threads: Vec<_> = (0..8)
        .map(|w| {
            let root = root.clone();
            std::thread::spawn(move || {
                let mut ledger = ledger_fs::open(&root, 200);
                let worker = format!("w{w}");
                let mut mine = Vec::new();
                while let Some(i) = ledger.claim(&worker).unwrap() {
                    ledger.complete(i, &worker).unwrap();
                    mine.push(i);
                }
                mine
            })
        })
        .collect();
    let mut all: Vec<u64> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    all.sort_unstable();
    assert_eq!(all, (0..200).collect::<Vec<_>>());
}

#[test]
fn heartbeats_are_set_by_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = ledger_fs::create(&dir.path().join("units"), 1).unwrap();
    assert_eq!(ledger.store().beat("w").unwrap(), None);
    ledger.heartbeat("w").unwrap();
    let first = ledger.store().beat("w").unwrap().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!((now - first).abs() < 5.0);
    assert!(ledger.heartbeat("a/b").is_err());
}
