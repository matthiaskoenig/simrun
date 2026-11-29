//! The ledger replays the transitions of the python ledger (`simrun.ledger`)
//! on the memory store: `tests/data/parity/ledger.json` of
//! the python implementation of simrun 0.5 (its `scripts/rust_parity.py`), every answer and the state after it.

use std::path::Path;

use serde_json::{Value as Json, json};
use simrun_core::ledger::{Ledger, LedgerError, LedgerStore, MemoryStore};

fn answer<T: serde::Serialize, E: std::fmt::Display>(result: Result<T, LedgerError<E>>) -> Json {
    match result {
        Ok(value) => serde_json::to_value(value).unwrap(),
        Err(error) => json!({"error": error.to_string()}),
    }
}

/// Replay the golden on a ledger; `age` makes the heartbeat of a worker stale.
///
/// # Panics
///
/// An answer or a state which differs from the golden.
pub fn replay<S: LedgerStore>(ledger: &mut Ledger<S>, golden: &Json, age: &dyn Fn(&S, &str))
where
    S::Error: std::fmt::Debug,
{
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
                age(ledger.store(), &worker(0));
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
fn the_memory_ledger_replays_the_python_ledger() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/parity/ledger.json");
    let golden: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let n = golden["n_units"].as_u64().unwrap();
    let old = golden["old_beat"].as_f64().unwrap();
    let store = MemoryStore::new(n);
    store.set_now(1.0e9);
    let mut ledger = Ledger::new(store, n);
    replay(&mut ledger, &golden, &|store, worker| {
        store.set_beat(worker, old);
    });
}
