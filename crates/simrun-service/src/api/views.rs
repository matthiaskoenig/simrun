//! The read models of the routes and how they are computed from a record and the
//! files of its tasks: the progress of a task and of a run, the workers of a
//! task, the outputs, the servers, the usage of the store.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value as Json;
use simrun_core::backend::Placement;
use simrun_core::store::{RunRecord, RunSummary, TaskState};

/// The progress of every task.
pub const PROGRESS_FILE: &str = "progress.jsonl";
/// The ledger of a split task.
pub const UNITS_DIR: &str = "units";
/// The reports of the workers of a task.
pub const WORKERS_DIR: &str = "workers";
/// The marker of the merge in the output of a split task.
pub const MERGED_MARKER: &str = ".simrun-merged";
/// The bytes read from the end of a progress file for its last line.
pub const PROGRESS_TAIL_BYTES: u64 = 8192;
/// The most a task which is not over counts towards the progress of its run.
pub const UNFINISHED_TASK_MAX: f64 = 0.99;

/// The number of units per state of a ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LedgerCounts {
    /// Pending units.
    pub pending: u64,
    /// Claimed units.
    pub claimed: u64,
    /// Done units.
    pub done: u64,
    /// All units.
    pub total: u64,
}

/// The progress of a task: its ledger and the first and last lines of its
/// progress file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskProgress {
    /// The counts of its ledger, None without one.
    pub counts: Option<LedgerCounts>,
    /// The first line, the first unit done.
    pub first: Option<Json>,
    /// The last line.
    pub last: Option<Json>,
}

/// A run of the list of runs: its summary with its owner and workflow name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunItem {
    /// The summary.
    #[serde(flatten)]
    pub summary: RunSummary,
    /// The owner of the run, of an agent the person it acts for.
    pub owner: String,
    /// The name of the workflow.
    pub workflow: String,
    /// The progress of an active run from 0 to 1, None for a run which ended.
    pub progress: Option<f64>,
}

/// A pod of a run on a server.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PodUsage {
    /// The run of the pod, None when the pod belongs to no known run.
    pub run_id: Option<String>,
    /// The task of the pod.
    pub task_id: String,
    /// The name of the pod.
    pub pod: String,
    /// The phase of the pod.
    pub phase: String,
    /// The cores it requests.
    pub cores: f64,
    /// The GiB of memory it requests.
    pub memory_gb: f64,
}

/// A server with the pods of runs on it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServerUsage {
    /// The name of the server.
    pub name: String,
    /// The cores the scheduler gives the pods of the runs.
    pub cores: f64,
    /// The GiB of memory the scheduler gives the pods of the runs.
    pub memory_gb: f64,
    /// The GPUs of the server.
    pub gpus: i64,
    /// The run which reserved the server, None if free.
    pub reserved_by: Option<String>,
    /// The pods of runs on the server.
    pub pods: Vec<PodUsage>,
}

/// A worker of a task, from its reports, its pod and its claims.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkerView {
    /// The worker id.
    pub worker: String,
    /// The server of the attempt shown.
    pub node: Option<String>,
    /// `running`, `done` or `failed`.
    pub state: &'static str,
    /// The attempts of the worker.
    pub attempts: i64,
    /// The processes of its pool, None before a report.
    pub processes: Option<i64>,
    /// The distinct units its `unit_done` lines name.
    pub units_done: usize,
    /// The units it holds claimed now.
    pub units_claimed: usize,
    /// The peak memory of the last report.
    pub peak_memory_gb: Option<f64>,
    /// The memory limit of the last report.
    pub memory_limit_gb: Option<f64>,
    /// Whether the attempt of the last report was killed for memory.
    pub oom_killed: bool,
}

/// A file of the output of a task, its path relative to the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputFile {
    /// The path relative to the store.
    pub path: String,
    /// The size.
    pub bytes: u64,
}

/// What a cleanup or a deletion removed, paths relative to the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanupResult {
    /// The runs.
    pub runs: Vec<String>,
    /// The snapshots.
    pub snapshots: Vec<String>,
    /// The bytes freed.
    pub bytes_freed: u64,
    /// Whether nothing was removed.
    pub dry_run: bool,
}

/// Bytes of the run store per run and per group (`""` without a group).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// By run.
    pub runs: IndexMap<String, u64>,
    /// By group.
    pub groups: IndexMap<String, u64>,
}

/// The task id of a DAG task: `<task>-w0`, `<task>-extra`, `<task>-merge`.
pub fn task_of(dag_task: &str) -> &str {
    for suffix in ["-w0", "-extra", "-merge"] {
        if let Some(task) = dag_task.strip_suffix(suffix) {
            return task;
        }
    }
    dag_task
}

/// The name of the workflow of a run, `simrun.argo.workflow_name`.
pub fn workflow_name(run_id: &str) -> String {
    format!("simrun-{run_id}")
}

/// The progress of a run from 0 to 1, as the web app counts it: a task which is
/// over counts whole, a task with a ledger the share of its units done (at most
/// [`UNFINISHED_TASK_MAX`]), any other nothing.
pub fn run_progress(
    tasks: &IndexMap<String, TaskState>,
    counts: &HashMap<String, Option<LedgerCounts>, impl std::hash::BuildHasher>,
) -> f64 {
    if tasks.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for (task_id, state) in tasks {
        if matches!(state, TaskState::Done | TaskState::Skipped) {
            total += 1.0;
        } else if let Some(Some(found)) = counts.get(task_id)
            && found.total > 0
        {
            total += (found.done as f64 / found.total as f64).min(UNFINISHED_TASK_MAX);
        }
    }
    total / tasks.len() as f64
}

/// The ledger counts of a task, None for a task without a ledger (or one which
/// cannot be read).
pub fn counts(record: &RunRecord, task_dir: &Path, task_id: &str) -> Option<LedgerCounts> {
    let units = record.plans.get(task_id)?.get("units")?.as_u64()?;
    let root = task_dir.join(UNITS_DIR);
    if !root.is_dir() {
        return None;
    }
    let ledger = simrun_exec::ledger_fs::open(&root, units);
    match ledger.counts() {
        Ok(c) => Some(LedgerCounts {
            pending: c.pending,
            claimed: c.claimed,
            done: c.done,
            total: c.total,
        }),
        Err(e) => {
            crate::service_log::warning(&format!("the ledger of {}/{task_id}: {e}", record.id));
            None
        }
    }
}

fn claims(record: &RunRecord, task_dir: &Path, task_id: &str) -> BTreeMap<String, Vec<u64>> {
    let Some(units) = record
        .plans
        .get(task_id)
        .and_then(|p| p.get("units"))
        .and_then(Json::as_u64)
    else {
        return BTreeMap::new();
    };
    let root = task_dir.join(UNITS_DIR);
    if !root.is_dir() {
        return BTreeMap::new();
    }
    simrun_exec::ledger_fs::open(&root, units)
        .claims()
        .unwrap_or_default()
}

fn json_object(line: &[u8]) -> Option<Json> {
    match serde_json::from_slice::<Json>(line) {
        Ok(value @ Json::Object(_)) => Some(value),
        _ => None,
    }
}

fn is_blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

/// The first line of a JSON lines file, None without one.
pub fn first_line(path: &Path) -> Option<Json> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; PROGRESS_TAIL_BYTES as usize];
    let mut read = 0;
    while read < buffer.len() {
        let n = file.read(&mut buffer[read..]).ok()?;
        if n == 0 {
            break;
        }
        read += n;
        if buffer[..read].contains(&b'\n') {
            break;
        }
    }
    let line = &buffer[..read];
    let line = match line.iter().position(|b| *b == b'\n') {
        Some(end) => &line[..=end],
        None => line,
    };
    if is_blank(line) {
        None
    } else {
        json_object(line)
    }
}

/// The last line of a JSON lines file, None without one.
pub fn last_line(path: &Path) -> Option<Json> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.seek(SeekFrom::End(0)).ok()?;
    file.seek(SeekFrom::Start(size.saturating_sub(PROGRESS_TAIL_BYTES)))
        .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    // `splitlines` of bytes: \n, \r and \r\n
    let lines = tail.split(|b| *b == b'\n' || *b == b'\r');
    let last = lines.rev().find(|l| !is_blank(l))?;
    json_object(last)
}

/// The distinct units of the `unit_done` lines of a progress file, per worker.
fn units_by_worker(path: &Path) -> HashMap<String, BTreeSet<i64>> {
    let mut units: HashMap<String, BTreeSet<i64>> = HashMap::new();
    let Ok(text) = std::fs::read(path) else {
        return units;
    };
    for line in text.split(|b| *b == b'\n') {
        let Ok(Json::Object(value)) = serde_json::from_slice::<Json>(line) else {
            continue;
        };
        if value.get("event").and_then(Json::as_str) == Some("unit_done")
            && let (Some(Json::String(worker)), Some(Json::Number(unit))) =
                (value.get("worker"), value.get("unit"))
            && let Some(unit) = unit.as_i64().filter(|_| !unit.is_f64())
        {
            units.entry(worker.clone()).or_default().insert(unit);
        }
    }
    units
}

/// The progress of every task of a run.
pub fn progress(record: &RunRecord, run_dir: &Path) -> IndexMap<String, TaskProgress> {
    record
        .tasks
        .keys()
        .map(|task_id| {
            let task_dir = run_dir.join("tasks").join(task_id);
            let path = task_dir.join(PROGRESS_FILE);
            let progress = TaskProgress {
                counts: counts(record, &task_dir, task_id),
                first: first_line(&path),
                last: last_line(&path),
            };
            (task_id.clone(), progress)
        })
        .collect()
}

/// The attempt of a report file `<worker>-<attempt>.json`, 0 without one.
pub fn attempt_of(name: &str) -> i64 {
    let stem = name.strip_suffix(".json").unwrap_or(name);
    stem.rsplit_once('-')
        .and_then(|(_, a)| a.parse().ok())
        .unwrap_or(0)
}

struct Report {
    worker: String,
    node: String,
    processes: i64,
    peak_memory_bytes: Option<i64>,
    memory_limit_bytes: Option<i64>,
    oom_kills: i64,
    failed: bool,
}

fn report_of(text: &str) -> Result<Report, String> {
    let value: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let field = |k: &str| value.get(k).ok_or_else(|| format!("missing {k}"));
    let int_or_none = |k: &str| value.get(k).and_then(Json::as_i64);
    Ok(Report {
        worker: field("worker")?.as_str().ok_or("worker")?.to_owned(),
        node: field("node")?.as_str().unwrap_or_default().to_owned(),
        processes: field("processes")?.as_i64().ok_or("processes")?,
        peak_memory_bytes: int_or_none("peak_memory_bytes"),
        memory_limit_bytes: int_or_none("memory_limit_bytes"),
        oom_kills: int_or_none("oom_kills").unwrap_or_default(),
        failed: value
            .get("failed")
            .and_then(Json::as_bool)
            .unwrap_or_default(),
    })
}

fn gib(value: Option<i64>) -> Option<f64> {
    value.map(|v| v as f64 / (1u64 << 30) as f64)
}

/// Whether a pod is of a later attempt; a pod of no known attempt is newest.
fn newer(pod: &Placement, than: &Placement) -> bool {
    match (pod.attempt, than.attempt) {
        (Some(a), Some(b)) => a > b,
        _ => than.attempt.is_some(),
    }
}

/// The workers of a task, sorted by id, from its reports, the live pods of the
/// run and its claims.
pub fn workers(
    record: &RunRecord,
    task_dir: &Path,
    task_id: &str,
    pods: &[Placement],
) -> Vec<WorkerView> {
    let mut reports: BTreeMap<String, BTreeMap<i64, Report>> = BTreeMap::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(task_dir.join(WORKERS_DIR))
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    for path in files {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| report_of(&t))
        {
            Ok(report) => {
                reports
                    .entry(report.worker.clone())
                    .or_default()
                    .insert(attempt_of(&name), report);
            }
            Err(error) => {
                crate::service_log::warning(&format!(
                    "report {name} of run {}: {error}",
                    record.id
                ));
            }
        }
    }
    let mut live: HashMap<String, &Placement> = HashMap::new();
    for pod in pods {
        let Some(worker) = &pod.worker else {
            continue;
        };
        if task_of(&pod.dag_task) != task_id {
            continue;
        }
        if live.get(worker).is_none_or(|seen| newer(pod, seen)) {
            live.insert(worker.clone(), pod);
        }
    }
    let claims = claims(record, task_dir, task_id);
    let done = units_by_worker(&task_dir.join(PROGRESS_FILE));
    let names: BTreeSet<&String> = reports.keys().chain(live.keys()).collect();
    let mut views = Vec::new();
    for worker in names {
        let empty = BTreeMap::new();
        let attempts = reports.get(worker).unwrap_or(&empty);
        let reported = attempts.keys().max().copied().unwrap_or(-1);
        let last = attempts.get(&reported);
        let oom = last.is_some_and(|r| {
            r.oom_kills > 0
                || record
                    .oom_kills
                    .get(&r.worker)
                    .is_some_and(|k| k.contains(&reported))
        });
        let pod = live.get(worker);
        let (state, node, current) = match pod {
            Some(pod) if !pod.attempt.is_some_and(|a| attempts.contains_key(&a)) => (
                "running",
                pod.node.clone(),
                pod.attempt.unwrap_or(reported + 1),
            ),
            _ => (
                if oom || last.is_some_and(|r| r.failed) {
                    "failed"
                } else {
                    "done"
                },
                last.filter(|r| !r.node.is_empty()).map(|r| r.node.clone()),
                reported,
            ),
        };
        views.push(WorkerView {
            worker: worker.clone(),
            node,
            state,
            attempts: current.max(reported) + 1,
            processes: last.map(|r| r.processes),
            units_done: done.get(worker).map_or(0, BTreeSet::len),
            units_claimed: claims.get(worker).map_or(0, Vec::len),
            peak_memory_gb: gib(last.and_then(|r| r.peak_memory_bytes)),
            memory_limit_gb: gib(last.and_then(|r| r.memory_limit_bytes)),
            oom_killed: oom,
        });
    }
    views
}

fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                out.push(path.clone());
                walk_files(&path, out);
            }
            Ok(_) => out.push(path),
            Err(_) => {}
        }
    }
}

/// Every path below a directory, as `rglob("*")` finds them, sorted.
pub fn rglob(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_files(root, &mut out);
    out.sort();
    out
}

/// The files of the output of a task, relative to the store.
pub fn outputs(store: &Path, task_dir: &Path) -> Vec<OutputFile> {
    let out = task_dir.join("out");
    rglob(&out)
        .into_iter()
        .filter(|p| p.is_file() && p.file_name().is_some_and(|n| n != MERGED_MARKER))
        .filter_map(|p| {
            let bytes = std::fs::metadata(&p).ok()?.len();
            let path = p.strip_prefix(store).ok()?.to_string_lossy().into_owned();
            Some(OutputFile { path, bytes })
        })
        .collect()
}

/// The stats of every file below `root`, or of `root` itself, links not followed.
fn file_stats(root: &Path) -> Vec<std::fs::Metadata> {
    fn walk(dir: &Path, stats: &mut Vec<std::fs::Metadata>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                walk(&entry.path(), stats);
            } else {
                stats.push(meta);
            }
        }
    }
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return Vec::new();
    };
    if !meta.is_dir() {
        return vec![meta];
    }
    let mut stats = Vec::new();
    walk(root, &mut stats);
    stats
}

/// The bytes removing `paths` frees: files of which no hard link stays.
pub fn freed_bytes(paths: &[PathBuf]) -> u64 {
    let mut seen: HashMap<(u64, u64), (u64, u64, u64)> = HashMap::new();
    for path in paths {
        for st in file_stats(path) {
            let entry = seen
                .entry((st.dev(), st.ino()))
                .or_insert((st.size(), st.nlink(), 0));
            entry.2 += 1;
        }
    }
    seen.values()
        .filter(|(_, links, count)| count >= links)
        .map(|(size, _, _)| size)
        .sum()
}

/// The bytes of the files below `path`, every hard linked file once.
pub fn disk_usage(path: &Path) -> u64 {
    let sizes: HashMap<(u64, u64), u64> = file_stats(path)
        .into_iter()
        .map(|st| ((st.dev(), st.ino()), st.size()))
        .collect();
    sizes.values().sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_of_a_progress_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROGRESS_FILE);
        assert_eq!(first_line(&path), None);
        std::fs::write(&path, "{\"event\": \"unit_done\", \"worker\": \"w0\", \"unit\": 1}\n{\"event\": \"unit_done\", \"worker\": \"w0\", \"unit\": 1}\n{\"event\": \"unit_done\", \"worker\": \"w1\", \"unit\": 2}\n{\"half\n").unwrap();
        assert_eq!(first_line(&path).unwrap()["unit"], 1);
        assert_eq!(last_line(&path), None); // a line being written
        let units = units_by_worker(&path);
        assert_eq!(units["w0"].len(), 1);
        assert_eq!(units["w1"].len(), 1);
    }

    #[test]
    fn the_progress_of_a_run() {
        let mut tasks = IndexMap::new();
        tasks.insert("a".to_owned(), TaskState::Done);
        tasks.insert("b".to_owned(), TaskState::Running);
        tasks.insert("c".to_owned(), TaskState::Waiting);
        let mut counts = HashMap::new();
        counts.insert(
            "b".to_owned(),
            Some(LedgerCounts {
                pending: 0,
                claimed: 0,
                done: 4,
                total: 4,
            }),
        );
        assert_eq!(run_progress(&tasks, &counts), (1.0 + 0.99) / 3.0);
        assert_eq!(run_progress(&IndexMap::new(), &counts), 0.0);
        assert_eq!(attempt_of("w0-2.json"), 2);
        assert_eq!(attempt_of("w0.json"), 0);
        assert_eq!(task_of("squares-w0"), "squares");
        assert_eq!(
            workflow_name("20261129-120000-abcdef"),
            "simrun-20261129-120000-abcdef"
        );
    }

    #[test]
    fn hard_links_count_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::create_dir(&a).unwrap();
        std::fs::write(a.join("f"), b"12345").unwrap();
        std::fs::hard_link(a.join("f"), dir.path().join("g")).unwrap();
        assert_eq!(disk_usage(dir.path()), 5);
        assert_eq!(freed_bytes(std::slice::from_ref(&a)), 0);
        assert_eq!(freed_bytes(&[a, dir.path().join("g")]), 5);
    }
}
