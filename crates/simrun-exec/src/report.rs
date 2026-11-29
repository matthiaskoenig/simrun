//! The report of a worker (`task_dir/workers/<worker>-<attempt>.json`) and the
//! progress of a task (`task_dir/progress.jsonl`), written as the python
//! harness writes them.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Map, Value as Json, json};

use crate::{clock, pyjson};

/// The directory of the reports in a task directory.
pub const WORKERS_DIR: &str = "workers";
/// The progress of a task.
pub const PROGRESS_FILE: &str = "progress.jsonl";

/// What a worker did, `simrun.worker.WorkerReport`, field for field.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkerReport {
    /// The worker id.
    pub worker: String,
    /// The server the worker ran on.
    pub node: String,
    /// The processes (threads, instances) of the pool.
    pub processes: u64,
    /// The units the worker completed, sorted.
    pub units_done: Vec<u64>,
    /// The duration of the worker.
    pub seconds: f64,
    /// The largest sample of the anonymous memory.
    pub peak_memory_bytes: Option<u64>,
    /// The memory limit.
    pub memory_limit_bytes: Option<u64>,
    /// The memory per process in GiB the worker was sized with.
    pub per_worker_gb: f64,
    /// The kills of the out of memory killer while it ran.
    pub oom_kills: i64,
    /// The seconds of the units it completed, each measured where it ran.
    pub unit_seconds: f64,
    /// Whether the worker failed (a unit, or the command of `simrun-exec`).
    pub failed: bool,
    /// When the harness started, seconds since the epoch.
    pub started: Option<f64>,
    /// The seconds from the start of the harness to the start of its work.
    pub prepare_seconds: f64,
    /// The user and system seconds of the harness and its children: the ones it
    /// reaped and the ones its samples saw, or the usage of its cgroup.
    pub cpu_seconds: f64,
    /// The seconds the cgroup waited for its CPU quota during the work.
    pub throttled_seconds: Option<f64>,
}

fn float(value: f64) -> Json {
    serde_json::Number::from_f64(value).map_or(Json::Null, Json::Number)
}

impl WorkerReport {
    /// The report as JSON, the fields in the order of the python dataclass.
    pub fn to_json(&self) -> Json {
        json!({
            "worker": self.worker,
            "node": self.node,
            "processes": self.processes,
            "units_done": self.units_done,
            "seconds": float(self.seconds),
            "peak_memory_bytes": self.peak_memory_bytes,
            "memory_limit_bytes": self.memory_limit_bytes,
            "per_worker_gb": float(self.per_worker_gb),
            "oom_kills": self.oom_kills,
            "unit_seconds": float(self.unit_seconds),
            "failed": self.failed,
            "started": self.started.map(float),
            "prepare_seconds": float(self.prepare_seconds),
            "cpu_seconds": float(self.cpu_seconds),
            "throttled_seconds": self.throttled_seconds.map(float),
        })
    }
}

/// A file written atomically, as the python harness names its temporary files.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = path.with_file_name(simrun_unit::fs_temporary_name(&name));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Write the report as `task_dir/workers/<worker>-<attempt>.json`.
pub fn write_report(report: &WorkerReport, task_dir: &Path, attempt: u64) -> io::Result<PathBuf> {
    let directory = task_dir.join(WORKERS_DIR);
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{}-{attempt}.json", report.worker));
    write_atomic(&path, &pyjson::dumps_indent(&report.to_json(), 2))?;
    Ok(path)
}

/// Append a line to the progress of a task, with one write of a file opened
/// with `O_APPEND`: `{"time": ..., "worker": ..., "event": ..., "unit": ...}`
/// and the fields of `extra` the line does not have.
pub fn append_progress(
    path: &Path,
    worker: &str,
    event: &str,
    unit: Option<u64>,
    extra: Option<&Map<String, Json>>,
) -> io::Result<()> {
    let mut line = Map::new();
    line.insert(
        "time".to_owned(),
        Json::String(clock::isoformat(SystemTime::now())),
    );
    line.insert("worker".to_owned(), Json::String(worker.to_owned()));
    line.insert("event".to_owned(), Json::String(event.to_owned()));
    if let Some(unit) = unit {
        line.insert("unit".to_owned(), Json::from(unit));
    }
    for (key, value) in extra.into_iter().flatten() {
        if !line.contains_key(key) {
            line.insert(key.clone(), value.clone());
        }
    }
    let text = format!("{}\n", pyjson::dumps(&Json::Object(line)));
    let mut file = OpenOptions::new().append(true).create(true).open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_as_python_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let report = WorkerReport {
            worker: "w0".to_owned(),
            node: "n".to_owned(),
            processes: 2,
            units_done: vec![0, 1],
            seconds: 1.5,
            per_worker_gb: 0.5,
            ..WorkerReport::default()
        };
        let path = write_report(&report, dir.path(), 1).unwrap();
        assert!(path.ends_with("workers/w0-1.json"));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.starts_with("{\n  \"worker\": \"w0\",\n  \"node\": \"n\",\n  \"processes\": 2,\n  \"units_done\": [\n    0,\n    1\n  ],\n  \"seconds\": 1.5,"));
        assert!(text.ends_with("\"throttled_seconds\": null\n}"));
    }

    #[test]
    fn progress_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROGRESS_FILE);
        append_progress(&path, "w0", "unit_done", Some(3), None).unwrap();
        let extra = json!({"cost": 1.5, "unit": 9})
            .as_object()
            .cloned()
            .unwrap();
        append_progress(&path, "w0", "progress", Some(4), Some(&extra)).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let lines: Vec<Json> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "unit_done");
        assert_eq!(lines[0]["unit"], 3);
        assert!(
            text.lines()
                .next()
                .unwrap()
                .contains("\", \"worker\": \"w0\", \"event\": \"unit_done\", \"unit\": 3}")
        );
        assert_eq!(lines[1]["unit"], 4);
        assert_eq!(lines[1]["cost"], 1.5);
    }
}
