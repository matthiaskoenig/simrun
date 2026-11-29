//! The records of the runs as the python implementation writes them: every record
//! of `records.json` (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)) is read and written again byte for
//! byte, as pydantic writes it, with its summaries.

use std::path::PathBuf;

use serde_json::Value as Json;
use simrun_core::store::{RunRecord, RunSummary};

fn cases() -> Vec<Json> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/parity/records.json");
    let text = std::fs::read_to_string(path).expect("the goldens of the records");
    serde_json::from_str(&text).expect("the goldens are JSON")
}

fn text<'a>(case: &'a Json, field: &str) -> Option<&'a str> {
    case.get(field).and_then(Json::as_str)
}

#[test]
fn every_record_is_written_as_pydantic_writes_it() {
    let cases = cases();
    assert!(cases.len() > 200, "{} cases", cases.len());
    let mut failures = Vec::new();
    for case in &cases {
        let name = text(case, "name").unwrap();
        let written = text(case, "record").unwrap();
        let input = text(case, "input").unwrap_or(written);
        let expected = text(case, "rust").unwrap_or(written);
        let record = match RunRecord::from_json(input) {
            Ok(record) => record,
            Err(error) => {
                failures.push(format!("{name}: not read: {error}"));
                continue;
            }
        };
        if record.to_json() != expected {
            failures.push(format!(
                "{name}: written\n{}\nexpected\n{expected}",
                record.to_json()
            ));
            continue;
        }
        // what pydantic wrote reads back to the same record
        let again = RunRecord::from_json(&record.to_json()).unwrap();
        assert_eq!(again, record, "{name}");
        let summary = record.summary();
        if summary.to_json_compact() != text(case, "summary").unwrap() {
            failures.push(format!(
                "{name}: summary {} expected {}",
                summary.to_json_compact(),
                text(case, "summary").unwrap()
            ));
        }
        if summary.to_json() != text(case, "summary_indent").unwrap() {
            failures.push(format!("{name}: summary with an indent"));
        }
        let read = RunSummary::from_json(text(case, "summary").unwrap()).unwrap();
        assert_eq!(read, summary, "{name}");
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
