//! The comparison of runs: provenance and the summaries of their tasks side by
//! side, `simrun.service.compare`.

use std::path::Path;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use simrun_core::store::RunRecord;

/// The summary a merge writes into the output of a task.
pub const SUMMARY_FILE: &str = "summary.json";

/// A table of runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareTable {
    /// The columns in order: `run`, `group`, `agent`, `state`, then per source
    /// `<source>.changed_files` and `<source>.diff_sha256`, then every key of
    /// `out/summary.json` of every task as `<task>.<key>`.
    pub columns: Vec<String>,
    /// One row per run, with every column (null where a run has no value).
    pub rows: Vec<IndexMap<String, Json>>,
}

fn summary(store: &Path, run_id: &str, task_id: &str) -> IndexMap<String, Json> {
    let path = store
        .join(simrun_core::store::task_dir(run_id, task_id))
        .join("out")
        .join(SUMMARY_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return IndexMap::new();
    };
    match serde_json::from_str::<Json>(&text) {
        Ok(Json::Object(map)) => map.into_iter().collect(),
        Ok(_) => {
            crate::service_log::warning(&format!("summary {} is no JSON object", path.display()));
            IndexMap::new()
        }
        Err(error) => {
            crate::service_log::warning(&format!("summary {} is no JSON: {error}", path.display()));
            IndexMap::new()
        }
    }
}

/// Compare runs by their provenance and the summaries their merges wrote.
///
/// # Errors
///
/// The id of a run which does not exist.
pub fn compare_runs(
    store: &Path,
    read: impl Fn(&str) -> Option<RunRecord>,
    run_ids: &[String],
) -> Result<CompareTable, String> {
    let mut rows: Vec<IndexMap<String, Json>> = Vec::new();
    for run_id in run_ids {
        let record = read(run_id).ok_or_else(|| run_id.clone())?;
        let mut row = IndexMap::new();
        row.insert("run".to_owned(), Json::from(record.id.clone()));
        row.insert(
            "group".to_owned(),
            record.group.clone().map_or(Json::Null, Json::from),
        );
        row.insert(
            "agent".to_owned(),
            record.agent.clone().map_or(Json::Null, Json::from),
        );
        row.insert("state".to_owned(), Json::from(record.state.as_str()));
        for source in &record.sources {
            row.insert(
                format!("{}.changed_files", source.name),
                Json::from(source.changed_files.len()),
            );
            row.insert(
                format!("{}.diff_sha256", source.name),
                Json::from(source.diff_sha256.clone()),
            );
        }
        for task in &record.workflow.tasks {
            for (key, value) in summary(store, run_id, &task.id) {
                row.insert(format!("{}.{key}", task.id), value);
            }
        }
        rows.push(row);
    }
    let mut columns: Vec<String> = Vec::new();
    for row in &rows {
        for key in row.keys() {
            if !columns.contains(key) {
                columns.push(key.clone());
            }
        }
    }
    let rows = rows
        .into_iter()
        .map(|row| {
            columns
                .iter()
                .map(|c| (c.clone(), row.get(c).cloned().unwrap_or(Json::Null)))
                .collect()
        })
        .collect();
    Ok(CompareTable { columns, rows })
}
