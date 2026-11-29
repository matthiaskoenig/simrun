//! The run store: the records of the runs and the layout of a run, `simrun.store`.
//!
//! Layout: `<store>/runs/<id>/run.json` the record, `<store>/runs/<id>/tasks/<task>/`
//! a task (`settings.json`, `provenance.json`, `out/`, `units/`, `workers/`,
//! `logs/`, `progress.jsonl`). The records are the pydantic models of the python
//! implementation with their field names, order, enums and defaults; a field this
//! implementation does not know is kept in `rest` and written again after the
//! known ones, so a record of another version loses nothing on a rewrite. A record
//! is written as pydantic's `model_dump_json(indent=2)` writes it
//! ([`RunRecord::to_json`]).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::time::Timestamp;
use crate::workflow::{Priority, Workflow};

/// The file of the record of a run in its directory.
pub const RECORD_FILE: &str = "run.json";
/// The settings of a task as submitted, in its directory.
pub const SETTINGS_FILE: &str = "settings.json";
/// The sources of the run, which a task reads through `SIMRUN_PROVENANCE`.
pub const PROVENANCE_FILE: &str = "provenance.json";

/// The state of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// Accepted; its environment, image and workflow are being submitted.
    Submitting,
    /// Submitted, no task runs yet.
    Queued,
    /// A task runs.
    Running,
    /// Every task is done.
    Succeeded,
    /// A task failed.
    Failed,
    /// Cancelled.
    Cancelled,
}

impl RunState {
    /// The value as the record writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitting => "submitting",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether the run has ended.
    pub fn ended(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// The state of a task of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    /// Waits for its dependencies or its submission.
    Waiting,
    /// Submitted, not running yet.
    Queued,
    /// Runs.
    Running,
    /// A pod was evicted and waits for its retry.
    Preempted,
    /// A pod failed and waits for its retry.
    Retrying,
    /// Done.
    Done,
    /// Failed.
    Failed,
    /// Skipped, a task it reads from failed.
    Skipped,
}

impl TaskState {
    /// The value as the record writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Preempted => "preempted",
            Self::Retrying => "retrying",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// Where the files of a snapshot come from, `simrun.snapshot.SourceProvenance`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceProvenance {
    /// Name of the source.
    pub name: String,
    /// Branch of the working tree, None for a detached HEAD.
    pub branch: Option<String>,
    /// Commit of HEAD.
    pub commit: String,
    /// Whether the working tree differs from HEAD.
    pub dirty: bool,
    /// Porcelain status lines, e.g. `M src/a.py`.
    pub changed_files: Vec<String>,
    /// Hash of the snapshot tree.
    pub diff_sha256: String,
    /// Directory of the snapshot, relative to the store root; empty for a source
    /// recorded without a snapshot (the local mode).
    pub snapshot: String,
    /// Stored `git diff HEAD --binary`, relative to the store root.
    pub patch: Option<String>,
    /// The working tree of a source recorded without a snapshot.
    #[serde(default)]
    pub path: Option<String>,
    /// Fields of another version, kept on a rewrite.
    #[serde(flatten)]
    pub rest: IndexMap<String, Json>,
}

/// How the local backend runs the `command` tasks of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalCommands {
    /// Its args, directly.
    Direct,
    /// In its image with `docker run`.
    Docker,
}

/// The record of a run, `simrun.store.RunRecord`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Run id, `YYYYMMDD-HHMMSS-<6 hex>`.
    pub id: String,
    /// Submitting user.
    pub submitted_by: String,
    /// Owner of the run.
    pub owner: String,
    /// Agent which submitted the run.
    pub agent: Option<String>,
    /// Priority in the queue.
    pub priority: Priority,
    /// Group of the run.
    pub group: Option<String>,
    /// The workflow.
    pub workflow: Workflow,
    /// Provenance of the snapshots of the sources.
    pub sources: Vec<SourceProvenance>,
    /// Container image.
    pub image: Option<String>,
    /// Reservation.
    pub reserve: Option<String>,
    /// State of the run.
    pub state: RunState,
    /// State of every task.
    pub tasks: IndexMap<String, TaskState>,
    /// The task plans as `dataclasses.asdict` writes them.
    pub plans: IndexMap<String, Json>,
    /// Name of the backend workflow.
    pub backend_name: Option<String>,
    /// Time of creation.
    pub created: Timestamp,
    /// Time of the end.
    pub finished: Option<Timestamp>,
    /// A message, e.g. the failure.
    pub message: Option<String>,
    /// Time the image of the run was ready and its workflow was submitted.
    #[serde(default)]
    pub built: Option<Timestamp>,
    /// The attempts of the pods killed for memory per worker.
    #[serde(default)]
    pub oom_kills: IndexMap<String, Vec<i64>>,
    /// The time the service first saw a coordinator which merges succeed without
    /// the marker of its merge, by task id.
    #[serde(default)]
    pub merge_pending: IndexMap<String, Timestamp>,
    /// A reserved node whose release failed.
    #[serde(default)]
    pub pending_release: Option<String>,
    /// Whether the workflow must still be cancelled.
    #[serde(default)]
    pub pending_cancel: bool,
    /// Whether the logs of the pods of an ended run must still be kept.
    #[serde(default)]
    pub pending_logs: bool,
    /// How the local backend runs the `command` tasks of the run.
    #[serde(default)]
    pub local_commands: Option<LocalCommands>,
    /// Fields of another version, kept on a rewrite.
    #[serde(flatten, skip_serializing_if = "IndexMap::is_empty")]
    pub rest: IndexMap<String, Json>,
}

impl RunRecord {
    /// The record as `model_dump_json(indent=2)` writes it.
    ///
    /// # Panics
    ///
    /// Never: a record is JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a record serializes")
    }

    /// A record from its JSON text.
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// The summary of the record.
    pub fn summary(&self) -> RunSummary {
        RunSummary {
            id: self.id.clone(),
            state: self.state,
            group: self.group.clone(),
            submitted_by: self.submitted_by.clone(),
            agent: self.agent.clone(),
            priority: self.priority,
            tasks: self.tasks.clone(),
            created: self.created,
            finished: self.finished,
            message: self.message.clone(),
        }
    }
}

/// The state of a run without its workflow and plans, `simrun.store.RunSummary`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    /// Run id.
    pub id: String,
    /// State of the run.
    pub state: RunState,
    /// Group of the run.
    pub group: Option<String>,
    /// Submitting user.
    pub submitted_by: String,
    /// Agent which submitted the run.
    pub agent: Option<String>,
    /// Priority in the queue.
    pub priority: Priority,
    /// State of every task.
    pub tasks: IndexMap<String, TaskState>,
    /// Time of creation.
    pub created: Timestamp,
    /// Time of the end.
    pub finished: Option<Timestamp>,
    /// A message, e.g. the failure.
    pub message: Option<String>,
}

/// A new run id, `YYYYMMDD-HHMMSS-<6 hex>`, of a time and three random bytes.
pub fn run_id(now: Timestamp, random: [u8; 3]) -> String {
    format!(
        "{}-{:02x}{:02x}{:02x}",
        now.compact_utc(),
        random[0],
        random[1],
        random[2]
    )
}

/// The directory of a run below the root of the store, `runs/<id>`.
pub fn run_dir(run_id: &str) -> String {
    format!("runs/{run_id}")
}

/// The directory of a task of a run below the root of the store,
/// `runs/<id>/tasks/<task>`.
pub fn task_dir(run_id: &str, task_id: &str) -> String {
    format!("runs/{run_id}/tasks/{task_id}")
}
