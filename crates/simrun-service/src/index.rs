//! The index of the runs in SQLite beside the run store, `simrun.service.index`.
//!
//! The store stays the source of truth: the index is rebuilt from the records at
//! the start of the service and updated after every record the service writes
//! ([`IndexedRunStore::write`]), the record first. It holds what the controller and
//! the lists need without reading the records over NFS: the id, the owner, the
//! agent, the group, the name of the workflow, the state, the times of creation and
//! end, the pending release, cancellation and logs, the snapshots and the summary
//! of every run. The controller follows only the live runs (not ended, or with a
//! release, a cancellation or the logs pending).
//!
//! The table and its rows are the ones of the python index (the same columns, the
//! times as `datetime.isoformat()` writes them, the summary as pydantic writes it),
//! so the python and the Rust service read each other's files; the file is shared
//! with the learned resources (`simrun.sqlite` of the local service).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params_from_iter};
use simrun_core::pyfmt::json_dumps;
use simrun_core::store::{RunRecord, RunState, RunSummary};
use simrun_core::value::Value;

use crate::service_log;
use crate::store::{RunStore, StoreError};

/// The states of a run which has ended.
pub const TERMINAL: [RunState; 3] = [RunState::Succeeded, RunState::Failed, RunState::Cancelled];
const COLUMNS: &str = "id, owner, agent, grp, workflow, state, created, finished, \
    pending_release, pending_cancel, pending_logs, snapshots, summary";
/// The time a call waits for a lock of the file, `sqlite3.connect(timeout=30)`.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// A failure of the index.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    /// SQLite failed, e.g. the file is locked.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// The directory of the file cannot be created.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A summary of a row is no summary.
    #[error("a summary of the index is invalid: {0}")]
    Summary(#[from] serde_json::Error),
}

/// A run as the index has it, `simrun.service.index.IndexedRun`.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedRun {
    /// Its summary.
    pub summary: RunSummary,
    /// Its owner.
    pub owner: String,
    /// The name of its workflow.
    pub workflow: String,
    /// Whether a release of its node or a cancellation of its workflow is pending.
    pub pending: bool,
    /// The snapshots of its sources, relative to the store.
    pub snapshots: Vec<String>,
}

/// The row of a record in the index, the values in the order of the columns.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexRow {
    /// The id.
    pub id: String,
    /// The owner.
    pub owner: String,
    /// The agent.
    pub agent: Option<String>,
    /// The group.
    pub group: Option<String>,
    /// The name of the workflow.
    pub workflow: String,
    /// The state.
    pub state: String,
    /// The creation, as `datetime.isoformat()` writes it.
    pub created: String,
    /// The end, as `datetime.isoformat()` writes it.
    pub finished: Option<String>,
    /// The node to release.
    pub pending_release: Option<String>,
    /// Whether the cancellation is pending, 0 or 1.
    pub pending_cancel: i64,
    /// Whether the logs are pending, 0 or 1.
    pub pending_logs: i64,
    /// The snapshots, `json.dumps` of their list.
    pub snapshots: String,
    /// The summary, `model_dump_json()`.
    pub summary: String,
}

impl IndexRow {
    /// The row of a record, `simrun.service.index._row`.
    pub fn of(record: &RunRecord) -> Self {
        let snapshots = Value::List(
            record
                .sources
                .iter()
                .map(|s| Value::Str(s.snapshot.clone()))
                .collect(),
        );
        Self {
            id: record.id.clone(),
            owner: record.owner.clone(),
            agent: record.agent.clone(),
            group: record.group.clone(),
            workflow: record.workflow.name.clone(),
            state: record.state.as_str().to_owned(),
            created: record.created.python_isoformat(),
            finished: record
                .finished
                .map(simrun_core::time::Timestamp::python_isoformat),
            pending_release: record.pending_release.clone(),
            pending_cancel: i64::from(record.pending_cancel),
            pending_logs: i64::from(record.pending_logs),
            snapshots: json_dumps(&snapshots, false),
            summary: record.summary().to_json_compact(),
        }
    }

    /// The values as SQLite binds them.
    pub fn values(&self) -> Vec<rusqlite::types::Value> {
        use rusqlite::types::Value as Sql;
        let text = |s: &Option<String>| s.clone().map_or(Sql::Null, Sql::Text);
        vec![
            Sql::Text(self.id.clone()),
            Sql::Text(self.owner.clone()),
            text(&self.agent),
            text(&self.group),
            Sql::Text(self.workflow.clone()),
            Sql::Text(self.state.clone()),
            Sql::Text(self.created.clone()),
            text(&self.finished),
            text(&self.pending_release),
            Sql::Integer(self.pending_cancel),
            Sql::Integer(self.pending_logs),
            Sql::Text(self.snapshots.clone()),
            Sql::Text(self.summary.clone()),
        ]
    }
}

/// The filters of [`RunIndex::runs`]; a field left out does not filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFilter {
    /// The group.
    pub group: Option<String>,
    /// The owner.
    pub owner: Option<String>,
    /// The agent.
    pub agent: Option<String>,
    /// The state.
    pub state: Option<RunState>,
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(", ")
}

fn terminal_values() -> Vec<String> {
    TERMINAL.iter().map(|s| s.as_str().to_owned()).collect()
}

/// The index of the runs in a SQLite file on a local volume.
///
/// A connection is opened per call, so the index is safe to use from several
/// threads (and processes, the python service among them).
#[derive(Debug, Clone)]
pub struct RunIndex {
    db: PathBuf,
    timeout: Duration,
}

impl RunIndex {
    /// Open the index, creating the file and the table if needed; the table of an
    /// earlier version (without `pending_logs`) is dropped, it is rebuilt at the
    /// start.
    pub fn open(db: impl Into<PathBuf>) -> Result<Self, IndexError> {
        Self::with_timeout(db, BUSY_TIMEOUT)
    }

    /// [`RunIndex::open`] with the time a call waits for a lock of the file.
    pub fn with_timeout(db: impl Into<PathBuf>, timeout: Duration) -> Result<Self, IndexError> {
        let index = Self {
            db: db.into(),
            timeout,
        };
        if let Some(parent) = index.db.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let con = index.connect()?;
        con.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        let columns = table_columns(&con, "runs")?;
        if !columns.is_empty() && !columns.iter().any(|c| c == "pending_logs") {
            con.execute("DROP TABLE runs", [])?;
        }
        con.execute(
            "CREATE TABLE IF NOT EXISTS runs (\
             id TEXT PRIMARY KEY, owner TEXT NOT NULL, agent TEXT, grp TEXT, \
             workflow TEXT NOT NULL, state TEXT NOT NULL, created TEXT NOT NULL, \
             finished TEXT, pending_release TEXT, pending_cancel INTEGER NOT NULL, \
             pending_logs INTEGER NOT NULL DEFAULT 0, \
             snapshots TEXT NOT NULL, summary TEXT NOT NULL)",
            [],
        )?;
        con.execute("CREATE INDEX IF NOT EXISTS runs_state ON runs (state)", [])?;
        Ok(index)
    }

    /// The SQLite file.
    pub fn db(&self) -> &Path {
        &self.db
    }

    fn connect(&self) -> Result<Connection, rusqlite::Error> {
        let con = Connection::open(&self.db)?;
        con.busy_timeout(self.timeout)?;
        Ok(con)
    }

    /// Replace the index by the runs of `records`.
    pub fn rebuild<'a>(
        &self,
        records: impl IntoIterator<Item = &'a RunRecord>,
    ) -> Result<(), IndexError> {
        let rows: Vec<IndexRow> = records.into_iter().map(IndexRow::of).collect();
        let mut con = self.connect()?;
        let tx = con.transaction()?;
        tx.execute("DELETE FROM runs", [])?;
        {
            let mut insert = tx.prepare(&format!(
                "INSERT INTO runs ({COLUMNS}) VALUES ({})",
                marks(13)
            ))?;
            for row in &rows {
                insert.execute(params_from_iter(row.values()))?;
            }
        }
        tx.commit()?;
        service_log::info(&format!(
            "the index of the runs was rebuilt: {} runs",
            rows.len()
        ));
        Ok(())
    }

    /// Add or update a run.
    pub fn put(&self, record: &RunRecord) -> Result<(), IndexError> {
        let con = self.connect()?;
        con.execute(
            &format!(
                "INSERT OR REPLACE INTO runs ({COLUMNS}) VALUES ({})",
                marks(13)
            ),
            params_from_iter(IndexRow::of(record).values()),
        )?;
        Ok(())
    }

    /// Remove a run.
    pub fn remove(&self, run_id: &str) -> Result<(), IndexError> {
        self.connect()?
            .execute("DELETE FROM runs WHERE id = ?", [run_id])?;
        Ok(())
    }

    /// Whether a run has not ended, without reading its row.
    pub fn any_unended(&self) -> Result<bool, IndexError> {
        let con = self.connect()?;
        let found = con
            .query_row(
                &format!(
                    "SELECT 1 FROM runs WHERE state NOT IN ({}) LIMIT 1",
                    marks(TERMINAL.len())
                ),
                params_from_iter(terminal_values()),
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// The ids of the runs the controller follows, sorted: the runs which have not
    /// ended, and ended runs with a release of their node, a cancellation of their
    /// workflow or the logs of their pods pending.
    pub fn live_ids(&self) -> Result<Vec<String>, IndexError> {
        let con = self.connect()?;
        let mut query = con.prepare(&format!(
            "SELECT id FROM runs WHERE state NOT IN ({}) \
             OR pending_release IS NOT NULL OR pending_cancel OR pending_logs ORDER BY id",
            marks(TERMINAL.len())
        ))?;
        let ids = query
            .query_map(params_from_iter(terminal_values()), |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(ids)
    }

    /// The runs with the group, owner, agent and state of the filter, sorted by id.
    pub fn runs(&self, filter: &RunFilter) -> Result<Vec<IndexedRun>, IndexError> {
        let mut clauses = Vec::new();
        let mut values: Vec<String> = Vec::new();
        for (column, value) in [
            ("grp", &filter.group),
            ("owner", &filter.owner),
            ("agent", &filter.agent),
        ] {
            if let Some(value) = value {
                clauses.push(format!("{column} = ?"));
                values.push(value.clone());
            }
        }
        if let Some(state) = filter.state {
            clauses.push("state = ?".to_owned());
            values.push(state.as_str().to_owned());
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let con = self.connect()?;
        let mut query = con.prepare(&format!(
            "SELECT summary, owner, workflow, pending_release, pending_cancel, snapshots \
             FROM runs {filter} ORDER BY id"
        ))?;
        let rows = query
            .query_map(params_from_iter(values), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(summary, owner, workflow, release, cancel, snapshots)| {
                Ok(IndexedRun {
                    summary: RunSummary::from_json(&summary)?,
                    owner,
                    workflow,
                    pending: release.is_some() || cancel != 0,
                    snapshots: serde_json::from_str(&snapshots)?,
                })
            })
            .collect()
    }
}

/// The columns of a table, none when it does not exist.
pub(crate) fn table_columns(con: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut query = con.prepare(&format!("PRAGMA table_info({table})"))?;
    query
        .query_map([], |row| row.get::<_, String>(1))?
        .collect()
}

/// The run store of the service: every record it writes is indexed too,
/// `simrun.service.index.IndexedRunStore`.
///
/// A record whose index row could not be written (the index failed after the
/// record was written) and a record which could not be read when the index was
/// rebuilt are kept aside and indexed again at every [`IndexedRunStore::reindex`],
/// which the controller calls at every poll; the ones which still cannot be read
/// are logged then.
#[derive(Debug)]
pub struct IndexedRunStore {
    store: RunStore,
    index: RunIndex,
    unindexed: Mutex<BTreeSet<String>>,
}

impl IndexedRunStore {
    /// The store at `root` with the index in the SQLite file `db`.
    pub fn new(root: impl Into<PathBuf>, db: impl Into<PathBuf>) -> Result<Self, IndexError> {
        Ok(Self::with_index(root, RunIndex::open(db)?))
    }

    /// The store at `root` with an index.
    pub fn with_index(root: impl Into<PathBuf>, index: RunIndex) -> Self {
        Self {
            store: RunStore::new(root),
            index,
            unindexed: Mutex::new(BTreeSet::new()),
        }
    }

    /// The index.
    pub fn index(&self) -> &RunIndex {
        &self.index
    }

    /// The store without its index.
    pub fn plain(&self) -> &RunStore {
        &self.store
    }

    /// The root directory of the store.
    pub fn root(&self) -> &Path {
        self.store.root()
    }

    /// A new run id, `YYYYMMDD-HHMMSS-<6 hex>`.
    pub fn new_run_id(&self) -> String {
        self.store.new_run_id()
    }

    /// The directory of a run.
    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.store.run_dir(run_id)
    }

    /// The directory of a task of a run.
    pub fn task_dir(&self, run_id: &str, task_id: &str) -> PathBuf {
        self.store.task_dir(run_id, task_id)
    }

    /// Read a record.
    pub fn read(&self, run_id: &str) -> Result<RunRecord, StoreError> {
        self.store.read(run_id)
    }

    /// The records of all runs, ordered by id.
    pub fn iter_records(&self) -> impl Iterator<Item = Result<RunRecord, StoreError>> + '_ {
        self.store.iter_records()
    }

    /// The ids of the runs in the store, sorted; hidden directories are no runs.
    pub fn ids(&self) -> Vec<String> {
        self.store.ids()
    }

    fn unindexed(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.unindexed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Write a record, then index it.
    ///
    /// A failure of the index is logged and the run indexed at the next
    /// [`IndexedRunStore::reindex`]: the record is written, so the caller goes on.
    pub fn write(&self, record: &RunRecord) -> std::io::Result<()> {
        self.store.write(record)?;
        match self.index.put(record) {
            Ok(()) => {
                self.unindexed().remove(&record.id);
            }
            Err(error) => {
                service_log::error(&format!(
                    "indexing run {} failed, retried later: {error}",
                    record.id
                ));
                self.unindexed().insert(record.id.clone());
            }
        }
        Ok(())
    }

    /// Remove a run from the index, once it was moved out of the runs.
    pub fn forget(&self, run_id: &str) -> Result<(), IndexError> {
        self.unindexed().remove(run_id);
        self.index.remove(run_id)
    }

    /// Rebuild the index from the records.
    ///
    /// A record which cannot be read is logged, left out and tried again at every
    /// [`IndexedRunStore::reindex`].
    pub fn rebuild(&self) -> Result<(), IndexError> {
        let mut records = Vec::new();
        let mut unreadable = BTreeSet::new();
        for run_id in self.ids() {
            match self.read(&run_id) {
                Ok(record) => records.push(record),
                Err(StoreError::NotFound(_)) => {}
                Err(error) => {
                    service_log::warning(&format!(
                        "the record of run {run_id} cannot be read: {error}"
                    ));
                    unreadable.insert(run_id);
                }
            }
        }
        self.index.rebuild(&records)?;
        *self.unindexed() = unreadable;
        Ok(())
    }

    /// Index the runs whose index row is missing, from their records.
    ///
    /// A record which cannot be read is logged at every call, so a run the
    /// controller cannot follow is never silent. Only the index row is written,
    /// never the record file, so the caller holds the lock of the record writes
    /// around the call: a record is read and indexed without a write in between.
    ///
    /// Returns the runs whose records were read but whose index rows still cannot
    /// be written, which the controller follows besides the live runs.
    pub fn reindex(&self) -> Vec<String> {
        let pending: Vec<String> = self.unindexed().iter().cloned().collect();
        let mut unindexed = Vec::new();
        for run_id in pending {
            let record = match self.read(&run_id) {
                Ok(record) => record,
                Err(StoreError::NotFound(_)) => {
                    self.unindexed().remove(&run_id);
                    continue;
                }
                Err(error) => {
                    service_log::warning(&format!(
                        "the record of run {run_id} cannot be read, the run is not followed: {error}"
                    ));
                    continue;
                }
            };
            match self.index.put(&record) {
                Ok(()) => {
                    self.unindexed().remove(&run_id);
                }
                Err(error) => {
                    service_log::error(&format!(
                        "indexing run {run_id} failed, retried later: {error}"
                    ));
                    unindexed.push(run_id);
                }
            }
        }
        unindexed
    }

    /// Mark a run as missing from the index, as after a failed write of its row.
    pub fn mark_unindexed(&self, run_id: &str) {
        self.unindexed().insert(run_id.to_owned());
    }
}
