//! Edit sessions: how the browser asks the machine with the code to save and run,
//! `simrun.service.edits`.
//!
//! A session lives in the store under `edits/<id>/`: `session.json`, and in
//! `requests/` the `<rid>.json` of a request of the browser and the
//! `<rid>.result.json` with the answer of the command `simrun edit`. Every file is
//! written atomically and as the python service writes it, so either service
//! reads the sessions of the other; the service keeps nothing in memory.

use std::fs::File;
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use simrun_core::store::{RunSummary, SourceProvenance};
use simrun_core::time::Timestamp;
use simrun_core::workflow::{SplitMode, Workflow};

use crate::auth::Identity;
use crate::random::{token_hex, uuid4_hex};

/// Seconds after the last poll of the command in which a session is connected.
pub const EDIT_CONNECTED_S: f64 = 30.0;
/// How long a save or a run of the browser waits for the answer of the command; a
/// request older than this is no longer waited for.
pub const EDIT_WAIT_S: f64 = 60.0;
const SESSION_FILE: &str = "session.json";
const LOCK_FILE: &str = ".lock";
const REQUESTS_DIR: &str = "requests";
const RESULT_SUFFIX: &str = ".result.json";

/// The live state of the working tree of a source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeState {
    /// Name of the source.
    pub name: String,
    /// The branch, none when detached.
    pub branch: Option<String>,
    /// The commit.
    pub commit: String,
    /// The files which differ from the commit.
    pub changed_files: Vec<String>,
}

/// An edit session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditSession {
    /// Id of the session.
    pub id: String,
    /// The user of the token which opened it.
    pub owner: String,
    /// The machine of the command.
    pub host: String,
    /// The absolute path of the workflow file there.
    pub path: String,
    /// The workflow as in the file.
    pub workflow: Workflow,
    /// Hash of the file content, empty for a file which does not exist.
    pub file_sha256: String,
    /// The provenance of the last snapshots.
    pub sources: Vec<SourceProvenance>,
    /// Per source the state of the working tree.
    pub tree: Vec<TreeState>,
    /// When the session was opened.
    pub created: Timestamp,
    /// The last poll of the command.
    pub seen: Timestamp,
    /// The command stopped.
    #[serde(default)]
    pub closed: bool,
    /// Not closed and seen lately; computed when read.
    #[serde(default)]
    pub connected: bool,
}

/// The body which opens a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenEdit {
    /// The machine of the command.
    pub host: String,
    /// The absolute path of the workflow file there.
    pub path: String,
    /// The workflow as in the file.
    pub workflow: Workflow,
    /// Hash of the file content.
    pub file_sha256: String,
    /// The provenance of the snapshots.
    pub sources: Vec<SourceProvenance>,
    /// Per source the state of the working tree.
    pub tree: Vec<TreeState>,
}

/// What the command read from disk, sent when it changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditState {
    /// The workflow as in the file.
    pub workflow: Workflow,
    /// Hash of the file content.
    pub file_sha256: String,
    /// Per source the state of the working tree.
    pub tree: Vec<TreeState>,
    /// The provenance of new snapshots, none to keep the ones of the session.
    #[serde(default)]
    pub sources: Option<Vec<SourceProvenance>>,
}

/// The kind of a request of the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestKind {
    /// Write the file.
    Save,
    /// Submit the workflow.
    Run,
}

/// A request of the browser to the command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditRequest {
    /// Id of the request.
    pub id: String,
    /// `save` writes the file, `run` submits the workflow.
    pub kind: RequestKind,
    /// The workflow of the draft.
    pub workflow: Workflow,
    /// For a save, the hash of the file the draft started from.
    pub base: String,
    /// Save although the file changed on disk.
    #[serde(default)]
    pub force: bool,
    /// Group of the run.
    #[serde(default)]
    pub group: Option<String>,
    /// Split mode of the run.
    #[serde(default)]
    pub split: Option<SplitMode>,
    /// Node reserved for the run.
    #[serde(default)]
    pub reserve: Option<String>,
    /// When the request was made.
    pub created: Timestamp,
}

/// The answer of the command to a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditResult {
    /// Whether the request was done.
    pub ok: bool,
    /// The status of a refusal, 4xx or 5xx: 409 conflict, 422 refused.
    #[serde(default = "ok_status")]
    pub status: i64,
    /// The reason of a refusal.
    #[serde(default)]
    pub detail: String,
    /// For a save, the hash of the written file.
    #[serde(default)]
    pub file_sha256: Option<String>,
    /// For a run, the submitted run.
    #[serde(default)]
    pub run: Option<RunSummary>,
}

fn ok_status() -> i64 {
    200
}

/// The body of a save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SaveBody {
    /// The workflow of the draft.
    pub workflow: Workflow,
    /// The hash of the file the draft started from.
    pub base: String,
    /// Save although the file changed on disk.
    #[serde(default)]
    pub force: bool,
}

/// The body of a run, with the options of a submission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunBody {
    /// The workflow of the draft.
    pub workflow: Workflow,
    /// Group of the run.
    #[serde(default)]
    pub group: Option<String>,
    /// Split mode of the run.
    #[serde(default)]
    pub split: Option<SplitMode>,
    /// Node reserved for the run.
    #[serde(default)]
    pub reserve: Option<String>,
}

/// The options of a request besides its kind and workflow.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    /// For a save, the hash of the file the draft started from.
    pub base: String,
    /// Save although the file changed on disk.
    pub force: bool,
    /// Group of the run.
    pub group: Option<String>,
    /// Split mode of the run.
    pub split: Option<SplitMode>,
    /// Node reserved for the run.
    pub reserve: Option<String>,
}

/// A failure of the store of the sessions.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// No such session or request.
    #[error("unknown {0}")]
    Unknown(String),
    /// A file cannot be read or written.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// A file is no session or request.
    #[error("{0}")]
    Invalid(#[from] serde_json::Error),
}

/// Write a file atomically (a temporary file in the directory, renamed).
fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = parent.join(format!(".{name}.{}.tmp", token_hex(4)));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn dump_session(session: &EditSession) -> String {
    let mut value = serde_json::to_value(session).expect("a session serializes");
    if let Some(map) = value.as_object_mut() {
        map.shift_remove("connected");
    }
    serde_json::to_string_pretty(&value).expect("a session serializes")
}

/// The edit sessions under `<store>/edits`.
#[derive(Debug, Clone)]
pub struct EditStore {
    root: PathBuf,
}

impl EditStore {
    /// The sessions of a store.
    pub fn new(store: &Path) -> Self {
        Self {
            root: store.join("edits"),
        }
    }

    fn dir(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id)
    }

    fn requests_dir(&self, session_id: &str) -> PathBuf {
        self.dir(session_id).join(REQUESTS_DIR)
    }

    fn valid_id(session_id: &str) -> bool {
        !session_id.is_empty()
            && !session_id.contains('/')
            && session_id != "."
            && session_id != ".."
    }

    fn load(&self, session_id: &str) -> Result<EditSession, EditError> {
        if !Self::valid_id(session_id) {
            return Err(EditError::Unknown(session_id.to_owned()));
        }
        let text = match std::fs::read_to_string(self.dir(session_id).join(SESSION_FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(EditError::Unknown(session_id.to_owned()));
            }
            Err(e) => return Err(e.into()),
        };
        Ok(serde_json::from_str(&text)?)
    }

    fn connected(mut session: EditSession) -> EditSession {
        let age = Timestamp::now().seconds_since(session.seen);
        session.connected = !session.closed && age <= EDIT_CONNECTED_S;
        session
    }

    fn mutate(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut EditSession),
    ) -> Result<EditSession, EditError> {
        let directory = self.dir(session_id);
        if !Self::valid_id(session_id) || !directory.join(SESSION_FILE).is_file() {
            return Err(EditError::Unknown(session_id.to_owned()));
        }
        let file = File::options()
            .create(true)
            .append(true)
            .open(directory.join(LOCK_FILE))?;
        let _lock =
            Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, e)| std::io::Error::from(e))?;
        let mut session = self.load(session_id)?;
        change(&mut session);
        write(&directory.join(SESSION_FILE), &dump_session(&session))?;
        Ok(Self::connected(session))
    }

    /// Open a session owned by the owner of the identity.
    pub fn open(&self, identity: &Identity, body: OpenEdit) -> Result<EditSession, EditError> {
        let now = Timestamp::now();
        let session = EditSession {
            id: uuid4_hex()[..12].to_owned(),
            owner: identity.owner.clone(),
            host: body.host,
            path: body.path,
            workflow: body.workflow,
            file_sha256: body.file_sha256,
            sources: body.sources,
            tree: body.tree,
            created: now,
            seen: now,
            closed: false,
            connected: false,
        };
        write(
            &self.dir(&session.id).join(SESSION_FILE),
            &dump_session(&session),
        )?;
        Ok(Self::connected(session))
    }

    /// Read a session, with `connected` computed.
    pub fn read(&self, session_id: &str) -> Result<EditSession, EditError> {
        self.load(session_id).map(Self::connected)
    }

    /// The sessions of an owner, connected first, newest first.
    pub fn list(&self, owner: &str) -> Vec<EditSession> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return found;
        };
        for entry in entries.flatten() {
            if !entry.path().join(SESSION_FILE).is_file() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            match self.read(&id) {
                Ok(session) if session.owner == owner => found.push(session),
                Ok(_) => {}
                Err(_) => {
                    crate::service_log::warning(&format!("the edit session {id} cannot be read"));
                }
            }
        }
        found.sort_by_key(|s| std::cmp::Reverse(s.created));
        found.sort_by_key(|s| !s.connected);
        found
    }

    /// Store what the command read from disk.
    pub fn update(&self, session_id: &str, state: EditState) -> Result<EditSession, EditError> {
        self.mutate(session_id, |session| {
            session.workflow = state.workflow;
            session.file_sha256 = state.file_sha256;
            session.tree = state.tree;
            if let Some(sources) = state.sources {
                session.sources = sources;
            }
        })
    }

    /// Record a poll of the command.
    pub fn seen(&self, session_id: &str) -> Result<EditSession, EditError> {
        self.mutate(session_id, |session| session.seen = Timestamp::now())
    }

    /// Close a session, the command stopped.
    pub fn close(&self, session_id: &str) -> Result<EditSession, EditError> {
        self.mutate(session_id, |session| session.closed = true)
    }

    /// Record a save: the workflow, and the hash when the result carried one.
    pub fn saved(
        &self,
        session_id: &str,
        workflow: Workflow,
        sha256: Option<String>,
    ) -> Result<EditSession, EditError> {
        self.mutate(session_id, |session| {
            session.workflow = workflow;
            if let Some(sha256) = sha256 {
                session.file_sha256 = sha256;
            }
        })
    }

    /// Write a request for the command to answer.
    pub fn add_request(
        &self,
        session_id: &str,
        kind: RequestKind,
        workflow: Workflow,
        options: RequestOptions,
    ) -> Result<EditRequest, EditError> {
        self.load(session_id)?;
        let request = EditRequest {
            id: uuid4_hex(),
            kind,
            workflow,
            base: options.base,
            force: options.force,
            group: options.group,
            split: options.split,
            reserve: options.reserve,
            created: Timestamp::now(),
        };
        let text = serde_json::to_string_pretty(&request)?;
        write(
            &self
                .requests_dir(session_id)
                .join(format!("{}.json", request.id)),
            &text,
        )?;
        Ok(request)
    }

    /// The requests without an answer, oldest first.
    ///
    /// A request older than [`EDIT_WAIT_S`] by the clock of the service is no
    /// longer waited for, e.g. one left by a service which stopped while it
    /// waited: it is dropped instead of returned, so that the command does not do
    /// it late.
    pub fn requests(&self, session_id: &str) -> Vec<EditRequest> {
        let directory = self.requests_dir(session_id);
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return found;
        };
        let now = Timestamp::now();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            if name.ends_with(RESULT_SUFFIX) || name.starts_with('.') {
                continue;
            }
            if directory.join(format!("{stem}{RESULT_SUFFIX}")).exists() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue; // dropped meanwhile
            };
            let Ok(request) = serde_json::from_str::<EditRequest>(&text) else {
                continue; // half gone meanwhile
            };
            if now.seconds_since(request.created) > EDIT_WAIT_S {
                self.drop_request(session_id, &request.id);
                continue;
            }
            found.push(request);
        }
        found.sort_by_key(|r| r.created);
        found
    }

    /// Store the answer of the command.
    pub fn answer(
        &self,
        session_id: &str,
        request_id: &str,
        result: &EditResult,
    ) -> Result<(), EditError> {
        let directory = self.requests_dir(session_id);
        if !Self::valid_id(request_id) || !directory.join(format!("{request_id}.json")).is_file() {
            return Err(EditError::Unknown(request_id.to_owned()));
        }
        write(
            &directory.join(format!("{request_id}{RESULT_SUFFIX}")),
            &serde_json::to_string(result)?,
        )?;
        Ok(())
    }

    /// The answer to a request, none while there is none.
    pub fn result(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<EditResult>, EditError> {
        let path = self
            .requests_dir(session_id)
            .join(format!("{request_id}{RESULT_SUFFIX}"));
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Delete a request and its answer.
    pub fn drop_request(&self, session_id: &str, request_id: &str) {
        let directory = self.requests_dir(session_id);
        for name in [
            format!("{request_id}.json"),
            format!("{request_id}{RESULT_SUFFIX}"),
        ] {
            let _ = std::fs::remove_file(directory.join(name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::IdentityKind;

    fn workflow() -> Workflow {
        Workflow::from_json(&serde_json::json!({"name": "w", "tasks": [{"id": "a", "type": "demo.squares", "settings": {"n": 2}}]})).unwrap()
    }

    fn person(name: &str) -> Identity {
        Identity {
            name: name.to_owned(),
            kind: IdentityKind::Person,
            owner: name.to_owned(),
        }
    }

    fn open(store: &EditStore, owner: &str) -> EditSession {
        let body = OpenEdit {
            host: "h".into(),
            path: "/w.yaml".into(),
            workflow: workflow(),
            file_sha256: "s".into(),
            sources: vec![],
            tree: vec![],
        };
        store.open(&person(owner), body).unwrap()
    }

    #[test]
    fn a_session_is_connected_while_polled_and_kept_without_connected() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new(dir.path());
        let session = open(&store, "mk");
        assert!(session.connected);
        assert_eq!(session.id.len(), 12);
        let text = std::fs::read_to_string(
            dir.path()
                .join("edits")
                .join(&session.id)
                .join(SESSION_FILE),
        )
        .unwrap();
        assert!(!text.contains("connected"));
        assert!(text.contains("\n  \"owner\": \"mk\""));
        let closed = store.close(&session.id).unwrap();
        assert!(closed.closed && !closed.connected);
        assert!(matches!(store.read("nope"), Err(EditError::Unknown(_))));
        assert!(matches!(store.seen("../x"), Err(EditError::Unknown(_))));
    }

    #[test]
    fn requests_are_answered_and_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new(dir.path());
        let session = open(&store, "mk");
        let request = store
            .add_request(
                &session.id,
                RequestKind::Save,
                workflow(),
                RequestOptions::default(),
            )
            .unwrap();
        assert_eq!(store.requests(&session.id), vec![request.clone()]);
        assert!(store.result(&session.id, &request.id).unwrap().is_none());
        let result = EditResult {
            ok: true,
            status: 200,
            detail: String::new(),
            file_sha256: Some("x".into()),
            run: None,
        };
        store.answer(&session.id, &request.id, &result).unwrap();
        assert_eq!(store.requests(&session.id), []);
        assert_eq!(
            store.result(&session.id, &request.id).unwrap(),
            Some(result.clone())
        );
        store.drop_request(&session.id, &request.id);
        assert!(matches!(
            store.answer(&session.id, &request.id, &result),
            Err(EditError::Unknown(_))
        ));
    }

    #[test]
    fn the_sessions_of_an_owner_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = EditStore::new(dir.path());
        let first = open(&store, "mk");
        let second = open(&store, "mk");
        open(&store, "jo");
        store.close(&second.id).unwrap();
        let ids: Vec<String> = store.list("mk").into_iter().map(|s| s.id).collect();
        assert_eq!(ids, [first.id, second.id]);
    }
}
