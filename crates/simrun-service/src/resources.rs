//! The store of the resources learned from the reports of workers,
//! `simrun.resources.ResourceStore`: the observations in the table `observations`
//! of a SQLite file, keyed by the text of a key (`type\x1fmodel\x1fvariant`).
//!
//! The table and its rows are the ones of the python store, so the python and the
//! Rust service learn from each other's runs; the resolution of a request from the
//! observations of its key is the pure part of `simrun_core::resources`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use rusqlite::Connection;
use simrun_core::manifest::Hint;
use simrun_core::planner::ResolvedResources;
use simrun_core::resources::{Observation, ResourceKey, WINDOW, resolve};
use simrun_core::time::Timestamp;
use simrun_core::workflow::ResourceOverride;
use simrun_exec::report::WorkerReport;

use crate::index::{BUSY_TIMEOUT, table_columns};
use crate::service_log;

/// Bytes of a GiB.
pub const GIB: f64 = 1_073_741_824.0;

/// The key of a text of the store; the parts it lacks are empty.
pub fn key_of_text(text: &str) -> ResourceKey {
    let mut parts = text.splitn(3, '\x1f');
    let mut next = || parts.next().unwrap_or_default().to_owned();
    ResourceKey {
        task_type: next(),
        model: next(),
        variant: next(),
    }
}

/// Observations of the workers of past tasks in a SQLite file on a local volume.
///
/// A connection is opened per call, so the store is safe to use from several
/// threads (and processes, the python service among them).
#[derive(Debug, Clone)]
pub struct ResourceStore {
    db: PathBuf,
    timeout: Duration,
}

impl ResourceStore {
    /// Open the store, creating the file and the table if needed; a table of an
    /// earlier version gets the column `run`.
    pub fn open(db: impl Into<PathBuf>) -> Result<Self, rusqlite::Error> {
        let store = Self {
            db: db.into(),
            timeout: BUSY_TIMEOUT,
        };
        if let Some(parent) = store.db.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        }
        let con = store.connect()?;
        con.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        con.execute(
            "CREATE TABLE IF NOT EXISTS observations (\
             key TEXT NOT NULL, per_worker_gb REAL, seconds_per_unit REAL, \
             oom INTEGER NOT NULL, created REAL NOT NULL, \
             run TEXT NOT NULL DEFAULT '')",
            [],
        )?;
        if !table_columns(&con, "observations")?
            .iter()
            .any(|c| c == "run")
        {
            con.execute(
                "ALTER TABLE observations ADD COLUMN run TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        con.execute(
            "CREATE INDEX IF NOT EXISTS observations_key ON observations (key)",
            [],
        )?;
        Ok(store)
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

    /// Record the report of a worker of a task of base memory `base_gb`.
    ///
    /// A worker killed for memory (`oom`, see `controller::is_oom`) is recorded at
    /// its memory limit, any other at its peak; the memory per process is what the
    /// worker used beyond the base. A report without a measurement of the memory
    /// and without units records nothing.
    pub fn record(
        &self,
        key: &ResourceKey,
        report: &WorkerReport,
        base_gb: f64,
        oom: bool,
        run: &str,
    ) -> Result<(), rusqlite::Error> {
        let measured = if oom {
            report.memory_limit_bytes
        } else {
            report.peak_memory_bytes
        };
        let mut per_worker = None;
        match measured {
            None if oom => service_log::warning(&format!(
                "Out of memory report of {key:?} without a memory limit"
            )),
            None => {}
            Some(bytes) => {
                let value = (bytes as f64 / GIB - base_gb) / report.processes.max(1) as f64;
                if value > 0.0 {
                    per_worker = Some(value);
                }
            }
        }
        // the time of a unit in one process, which an estimate multiplies by the
        // rounds of the units over the processes of the pods
        let seconds = (!report.units_done.is_empty())
            .then(|| report.unit_seconds / report.units_done.len() as f64);
        if per_worker.is_none() && seconds.is_none() {
            return Ok(());
        }
        self.connect()?.execute(
            "INSERT INTO observations \
             (key, per_worker_gb, seconds_per_unit, oom, created, run) \
             VALUES (?, ?, ?, ?, ?, ?)",
            rusqlite::params![
                key.text(),
                per_worker,
                seconds,
                i64::from(oom),
                Timestamp::now().secs_f64(),
                run
            ],
        )?;
        Ok(())
    }

    /// The last [`WINDOW`] observations of a key, oldest first.
    pub fn observations(&self, key: &ResourceKey) -> Result<Vec<Observation>, rusqlite::Error> {
        let con = self.connect()?;
        let mut query = con.prepare(
            "SELECT per_worker_gb, seconds_per_unit, oom, run FROM observations \
             WHERE key = ? ORDER BY rowid DESC LIMIT ?",
        )?;
        let mut rows = query
            .query_map(rusqlite::params![key.text(), WINDOW as i64], |row| {
                Ok(Observation {
                    per_worker_gb: row.get(0)?,
                    seconds_per_unit: row.get(1)?,
                    oom: row.get::<_, i64>(2)? != 0,
                    run: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// The observations of every key of a model, what the web app estimates with:
    /// the last [`WINDOW`] of every key, oldest first, by the key, sorted by its text.
    pub fn observations_of_model(
        &self,
        model: &str,
    ) -> Result<IndexMap<ResourceKey, Vec<Observation>>, rusqlite::Error> {
        let mut texts: Vec<String> = {
            let con = self.connect()?;
            let mut query = con.prepare("SELECT DISTINCT key FROM observations")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?
        };
        texts.sort();
        let mut out = IndexMap::new();
        for text in texts {
            let key = key_of_text(&text);
            if key.model == model {
                let observations = self.observations(&key)?;
                out.insert(key, observations);
            }
        }
        Ok(out)
    }

    /// The resources to request for a key, see `simrun_core::resources::resolve`;
    /// an override wins over learned values.
    pub fn resolve(
        &self,
        key: &ResourceKey,
        hint: &Hint,
        resources: Option<&ResourceOverride>,
    ) -> Result<ResolvedResources, rusqlite::Error> {
        Ok(resolve(&self.observations(key)?, hint, resources))
    }
}
