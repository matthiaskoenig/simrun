//! The run store on the shared drive, `simrun.store.RunStore`: the record of a
//! run in `<store>/runs/<id>/run.json`, its tasks in `<store>/runs/<id>/tasks/<task>`.
//!
//! A record is written atomically (a temporary file in the directory of the run,
//! renamed), as pydantic writes it ([`RunRecord::to_json`]), so the python and the
//! Rust service read each other's stores.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use simrun_core::store::{RECORD_FILE, RunRecord, run_id};
use simrun_core::time::Timestamp;

/// A failure of a read of a record.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The run does not exist; `KeyError` of the python store.
    #[error("unknown run {0}")]
    NotFound(String),
    /// The record is no record; `ValueError` of the python store.
    #[error("the record of run {0} is invalid: {1}")]
    Invalid(String, serde_json::Error),
    /// The file system failed; `OSError`.
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl StoreError {
    /// Whether the run does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }
}

/// Random bytes of the system.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if read.is_err() {
        // no /dev/urandom: the time and the process keep names apart
        let seed = Timestamp::now().micros().unsigned_abs() ^ u64::from(std::process::id());
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = (seed >> ((i % 8) * 8)) as u8 ^ (i as u8).wrapping_mul(151);
        }
    }
    bytes
}

/// Random bytes as lower case hex digits, `secrets.token_hex(n)`.
pub(crate) fn token_hex<const N: usize>() -> String {
    use std::fmt::Write as _;
    random_bytes::<N>()
        .iter()
        .fold(String::with_capacity(2 * N), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Write a file atomically: a temporary file `.<name>.<hex>.tmp` beside it, renamed.
pub(crate) fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", token_hex::<4>()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The run store on the shared drive.
#[derive(Debug, Clone)]
pub struct RunStore {
    root: PathBuf,
}

impl RunStore {
    /// A store at a root directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The root directory of the store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A new run id, `YYYYMMDD-HHMMSS-<6 hex>`.
    pub fn new_run_id(&self) -> String {
        run_id(Timestamp::now(), random_bytes::<3>())
    }

    /// The directory of a run.
    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.root.join("runs").join(run_id)
    }

    /// The directory of a task of a run.
    pub fn task_dir(&self, run_id: &str, task_id: &str) -> PathBuf {
        self.run_dir(run_id).join("tasks").join(task_id)
    }

    /// Write a record atomically (a temporary file and a rename).
    pub fn write(&self, record: &RunRecord) -> io::Result<()> {
        let run_dir = self.run_dir(&record.id);
        std::fs::create_dir_all(&run_dir)?;
        write_atomic(&run_dir.join(RECORD_FILE), &record.to_json())
    }

    /// Read a record; [`StoreError::NotFound`] when the run does not exist.
    pub fn read(&self, run_id: &str) -> Result<RunRecord, StoreError> {
        let path = self.run_dir(run_id).join(RECORD_FILE);
        let text = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(run_id.to_owned()));
            }
            Err(error) => return Err(error.into()),
        };
        let text =
            String::from_utf8(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        RunRecord::from_json(&text).map_err(|e| StoreError::Invalid(run_id.to_owned(), e))
    }

    /// The names of the directories of `runs/`, sorted; none without `runs/`.
    fn names(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.root.join("runs")) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The records of all runs, ordered by id; a run without a record is left
    /// out, a record which cannot be read is an error of its own.
    pub fn iter_records(&self) -> impl Iterator<Item = Result<RunRecord, StoreError>> + '_ {
        self.names()
            .into_iter()
            .map(|name| self.read(&name))
            .filter(|r| !matches!(r, Err(StoreError::NotFound(_))))
    }

    /// The ids of the runs in the store, sorted; hidden directories are no runs.
    pub fn ids(&self) -> Vec<String> {
        self.names()
            .into_iter()
            .filter(|n| !n.starts_with('.'))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    //! `tests/test_store.py`.

    use indexmap::IndexMap;
    use simrun_core::store::{RunState, TaskState};
    use simrun_core::workflow::{Priority, SplitMode, TaskSpec, Workflow};

    use super::*;

    pub(crate) fn record(run_id: &str) -> RunRecord {
        let workflow = Workflow {
            name: "w".into(),
            tasks: vec![TaskSpec {
                id: "squares".into(),
                task_type: "demo.squares".into(),
                settings: IndexMap::from([("n".into(), simrun_core::Value::Int(3))]),
                inputs: IndexMap::new(),
                split: None,
                resources: None,
                stage: Vec::new(),
            }],
            split: SplitMode::Fastest,
            reserve: None,
        };
        RunRecord {
            id: run_id.into(),
            submitted_by: "mk".into(),
            owner: "mk".into(),
            agent: None,
            priority: Priority::Owner,
            group: None,
            workflow,
            sources: Vec::new(),
            image: Some("img:1".into()),
            reserve: None,
            state: RunState::Queued,
            tasks: IndexMap::from([("squares".into(), TaskState::Waiting)]),
            plans: IndexMap::new(),
            backend_name: None,
            created: Timestamp::now(),
            finished: None,
            message: None,
            built: None,
            oom_kills: IndexMap::new(),
            merge_pending: IndexMap::new(),
            pending_release: None,
            pending_cancel: false,
            pending_logs: false,
            local_commands: None,
            rest: IndexMap::new(),
        }
    }

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let run_id = store.new_run_id();
        store.write(&record(&run_id)).unwrap();
        let read = store.read(&run_id).unwrap();
        assert_eq!(read.workflow.tasks[0].id, "squares");
        assert_eq!(read.state, RunState::Queued);
        let ids: Vec<String> = store.iter_records().map(|r| r.unwrap().id).collect();
        assert_eq!(ids, std::slice::from_ref(&run_id));
        // no temporary file is left
        let names: Vec<String> = std::fs::read_dir(store.run_dir(&run_id))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["run.json"]);
    }

    #[test]
    fn missing_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        assert!(store.read("nope").unwrap_err().is_not_found());
        assert_eq!(store.iter_records().count(), 0);
    }

    #[test]
    fn run_ids_are_unique_and_sortable() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let ids: Vec<String> = (0..50).map(|_| store.new_run_id()).collect();
        let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        let pattern = |id: &str| {
            let parts: Vec<&str> = id.split('-').collect();
            parts.len() == 3
                && parts[0].len() == 8
                && parts[1].len() == 6
                && parts[2].len() == 6
                && parts[2].bytes().all(|b| b.is_ascii_hexdigit())
        };
        assert!(ids.iter().all(|id| pattern(id)), "{ids:?}");
    }

    #[test]
    fn iter_skips_runs_without_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        std::fs::create_dir_all(store.run_dir("empty")).unwrap();
        store.write(&record("r1")).unwrap();
        let ids: Vec<String> = store.iter_records().map(|r| r.unwrap().id).collect();
        assert_eq!(ids, ["r1"]);
    }
}
