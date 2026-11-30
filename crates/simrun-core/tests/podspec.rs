//! The environment and the commands of a pod against the goldens of
//! `simrun.podspec` (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`), `tests/data/parity/podspec.json`):
//! `env_values`, `unsplit_argv`, `unsplit_command`, `image` and `merge_shape`
//! over records with and without sources, every kind of task and shapes with
//! the numbers python writes in the scientific notation.

use std::path::Path;

use serde_json::{Value as Json, json};
use simrun_core::manifest::Manifest;
use simrun_core::planner::PodShape;
use simrun_core::podspec::{self, PodspecError};
use simrun_core::store::RunRecord;

fn answer<T: serde::Serialize>(result: Result<T, PodspecError>) -> Json {
    match result {
        Ok(value) => serde_json::to_value(value).unwrap(),
        Err(error) => json!({"error": error.0}),
    }
}

#[test]
fn the_pods_are_the_pods_of_the_python_podspec() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/parity/podspec.json");
    let cases: Vec<Json> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(cases.len() > 50);
    for case in &cases {
        let record = RunRecord::from_json(&case["record"].to_string()).unwrap();
        let task = record
            .workflow
            .task(case["task"].as_str().unwrap())
            .unwrap();
        let task_type = Manifest::from_json(case["type"].clone()).unwrap();
        let shape: PodShape = serde_json::from_value(case["shape"].clone()).unwrap();
        let store = case["store"].as_str().unwrap();
        let scratch = case["scratch"].as_str().unwrap();
        let what = || format!("{} of {}", task.id, case["record"]["sources"]);
        assert_eq!(
            answer(podspec::env_values(
                &record, task, &task_type, &shape, store, scratch
            )),
            case["env"],
            "env of {}",
            what()
        );
        assert_eq!(
            answer(podspec::unsplit_argv(
                &record, task, &task_type, store, scratch
            )),
            case["argv"],
            "argv of {}",
            what()
        );
        assert_eq!(
            answer(podspec::unsplit_command(
                &record, task, &task_type, store, scratch
            )),
            case["command"],
            "command of {}",
            what()
        );
        assert_eq!(
            answer(podspec::image(&record, task, &task_type)),
            case["image"],
            "image of {}",
            what()
        );
        assert_eq!(
            serde_json::to_value(podspec::merge_shape(&shape, task_type.hint.memory_base_gb))
                .unwrap(),
            case["merge_shape"],
            "merge shape of {}",
            what()
        );
    }
}
