//! The CWL workflows of runs against the goldens of `simrun.cwl.to_cwl`
//! (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`), `tests/data/parity/cwl.json`): the runs of the
//! Argo cases (split and unsplit tasks, one to eight pods, every kind of
//! command, sources with and without snapshots), the runs of
//! `tests/test_cwl.py`, and the refusals with their messages.

use std::path::Path;

use indexmap::IndexMap;
use serde_json::Value as Json;
use simrun_core::cwl;
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::TaskPlan;
use simrun_core::store::RunRecord;

#[test]
fn the_documents_are_the_ones_of_the_python_export() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/parity/cwl.json");
    let file: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let manifests = file["types"].as_object().unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert!(cases.len() > 80);
    let mut refused = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let record = RunRecord::from_json(&case["record"].to_string()).unwrap();
        let plans: IndexMap<String, TaskPlan> =
            serde_json::from_value(case["plans"].clone()).unwrap();
        let mut types = Registry::default();
        for type_name in case["types"].as_array().unwrap() {
            let manifest = &manifests[type_name.as_str().unwrap()];
            types
                .add(Manifest::from_json(manifest.clone()).unwrap())
                .unwrap();
        }
        let scratch = case["scratch"].as_str().unwrap();
        let grace_s = case["grace_s"].as_i64().unwrap();
        match cwl::to_cwl(&record, &plans, &types, scratch, grace_s) {
            Ok(document) => assert_eq!(document, case["document"], "{name}"),
            Err(error) => {
                refused += 1;
                assert_eq!(
                    error.0,
                    case["error"].as_str().unwrap_or("(none)"),
                    "{name}"
                );
            }
        }
    }
    assert!(refused > 0 && refused < cases.len() / 2);
}
