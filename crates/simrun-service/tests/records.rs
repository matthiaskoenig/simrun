//! The rows of the index and the files of a submission of every record of the
//! goldens (`records.json` of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)) as the python service
//! writes them.

use std::path::PathBuf;

use serde_json::Value as Json;
use simrun_core::store::RunRecord;
use simrun_service::index::IndexRow;
use simrun_service::submission::{provenance_json, settings_json};

fn cases() -> Vec<Json> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../simrun-core/tests/data/parity/records.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn sql(value: &rusqlite::types::Value) -> Json {
    use rusqlite::types::Value as Sql;
    match value {
        Sql::Null => Json::Null,
        Sql::Integer(i) => Json::from(*i),
        Sql::Real(f) => Json::from(*f),
        Sql::Text(t) => Json::from(t.as_str()),
        Sql::Blob(_) => unreachable!("the index has no blobs"),
    }
}

#[test]
fn rows_and_files_as_the_python_service_writes_them() {
    let cases = cases();
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let text = case["input"].as_str().or(case["record"].as_str()).unwrap();
        let record = RunRecord::from_json(text).unwrap();
        let row: Vec<Json> = IndexRow::of(&record).values().iter().map(sql).collect();
        if Json::Array(row.clone()) != case["row"] {
            failures.push(format!("{name}: row {row:?}\nexpected {}", case["row"]));
        }
        let written = RunRecord::from_json(case["record"].as_str().unwrap()).unwrap();
        if provenance_json(&written.sources) != case["provenance"].as_str().unwrap() {
            failures.push(format!(
                "{name}: provenance {}\nexpected {}",
                provenance_json(&written.sources),
                case["provenance"]
            ));
        }
        for task in &written.workflow.tasks {
            let expected = case["settings"][&task.id].as_str().unwrap();
            if settings_json(task) != expected {
                failures.push(format!(
                    "{name}: settings of {}: {}\nexpected {expected}",
                    task.id,
                    settings_json(task)
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
