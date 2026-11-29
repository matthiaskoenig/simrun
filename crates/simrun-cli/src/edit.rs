//! The command `simrun edit`, `simrun.edit`: the machine with the code behind
//! the Editor. It opens an edit session in the service, writes the saves of the
//! browser into the workflow file atomically after the check of its hash, runs
//! the workflow with fresh snapshots of the working trees, and sends the file
//! and the trees to the session when they change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use simrun_client::api::{BACKOFF_MAX_S, BACKOFF_START_S, RETRY_STATUS};
use simrun_client::{Client, Error, Options, WorkflowInput, git};
use simrun_core::workflow::{SplitMode, Workflow, load_workflow, workflow_yaml};

/// Seconds between the watches of the file and the trees, and the longest poll.
pub const EDIT_WATCH_S: f64 = 2.0;
/// How long the close of a session may take when the command stops.
pub const EDIT_CLOSE_TIMEOUT_S: f64 = 5.0;
/// The refusal of a save of a file which changed since the browser read it.
pub const CONFLICT: &str = "the file changed on disk";

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The sha256 of the bytes of a file, empty for a file which does not exist.
pub fn file_hash(path: &Path) -> String {
    std::fs::read(path)
        .map(|data| hex(&Sha256::digest(&data)))
        .unwrap_or_default()
}

/// The workflow in a file, as JSON, and the sha256 of its bytes; a missing file
/// is a new workflow named by the file stem with no tasks, and the empty hash.
fn file_state(path: &Path) -> Result<(Json, String), String> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            return Ok((
                workflow_json(&Workflow {
                    name: stem.into_owned(),
                    tasks: Vec::new(),
                    split: SplitMode::default(),
                    reserve: None,
                }),
                String::new(),
            ));
        }
        Err(e) => {
            return Err(simrun_client::py_os_error(
                &e,
                Some(&path.display().to_string()),
            ));
        }
    };
    let text = String::from_utf8_lossy(&data);
    let workflow = load_workflow(&text, &path.display().to_string()).map_err(|e| e.to_string())?;
    Ok((workflow_json(&workflow), hex(&Sha256::digest(&data))))
}

fn workflow_json(workflow: &Workflow) -> Json {
    serde_json::to_value(workflow).expect("a workflow is JSON")
}

/// One edit session of one workflow file, `Editor`.
pub struct Editor<'a> {
    client: &'a mut Client,
    path: PathBuf,
    sources: Vec<(String, PathBuf)>,
    group: Option<String>,
    /// The id of the session once it is open.
    pub session_id: String,
    sent: Option<Json>,
    last: Option<(Json, String)>,
    // the results of handled requests which are not posted yet, by request id
    results: BTreeMap<String, Json>,
    // the requests handled which the service may still list: never handled again
    handled: BTreeSet<String>,
}

impl<'a> Editor<'a> {
    /// The editor of a workflow file; the session is opened by `open`.
    pub fn new(
        client: &'a mut Client,
        path: &Path,
        sources: Vec<(String, PathBuf)>,
        group: Option<String>,
    ) -> Self {
        let expanded = crate::expand_user(path);
        let path = std::fs::canonicalize(&expanded).unwrap_or_else(|_| resolve(&expanded));
        Self {
            client,
            path,
            sources,
            group,
            session_id: String::new(),
            sent: None,
            last: None,
            results: BTreeMap::new(),
            handled: BTreeSet::new(),
        }
    }

    /// The state of the trees; the last one sent when git fails in one.
    fn trees(&self) -> Json {
        let mut trees = Vec::new();
        for (name, repo) in &self.sources {
            match git::tree_state(name, repo) {
                Ok(tree) => trees.push(tree),
                Err(error) => {
                    log::warn!("the state of the trees cannot be read: {error}");
                    return self
                        .sent
                        .as_ref()
                        .and_then(|s| s.get("tree").cloned())
                        .unwrap_or_else(|| json!([]));
                }
            }
        }
        Json::Array(trees)
    }

    /// Snapshot the sources and open the session.
    ///
    /// # Errors
    ///
    /// The file is no workflow, a source cannot be recorded or the service
    /// refuses.
    pub fn open(&mut self) -> Result<Json, Error> {
        let (workflow, digest) = file_state(&self.path).map_err(Error::Invalid)?;
        let mut provenance = Vec::new();
        for (name, repo) in &self.sources {
            provenance.push(self.client.source(repo, name)?);
        }
        let trees = self.trees();
        let host = nix::unistd::gethostname()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_default();
        let session = self.client.open_edit(&json!({
            "host": host,
            "path": self.path.display().to_string(),
            "workflow": workflow,
            "file_sha256": digest,
            "sources": provenance,
            "tree": trees,
        }))?;
        session
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .clone_into(&mut self.session_id);
        self.sent = Some(json!({"workflow": workflow, "file_sha256": digest, "tree": trees}));
        self.last = Some((workflow, digest));
        Ok(session)
    }

    fn send(&mut self, state: Json) -> Result<(), Error> {
        self.client.edit_state(&self.session_id, &state)?;
        let mut sent = state;
        if let Some(fields) = sent.as_object_mut() {
            fields.remove("sources");
        }
        self.last = Some((
            sent["workflow"].clone(),
            sent["file_sha256"].as_str().unwrap_or_default().to_owned(),
        ));
        self.sent = Some(sent);
        Ok(())
    }

    /// Poll once for requests and answer them, then watch the file and trees.
    /// A request is handled once: its result is kept until it is posted, and its
    /// id while the service lists it.
    ///
    /// # Errors
    ///
    /// The service is not reached, or refuses the poll or a post of a result
    /// with a status of `RETRY_STATUS`.
    pub fn step(&mut self, timeout: f64) -> Result<(), Error> {
        self.post_results()?;
        let poll = timeout.min(EDIT_WATCH_S);
        let requests = self.client.edit_requests(&self.session_id, poll)?;
        let ids: BTreeSet<String> = requests
            .iter()
            .filter_map(|r| r.get("id").and_then(Json::as_str).map(str::to_owned))
            .collect();
        for request in &requests {
            let id = request
                .get("id")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned();
            if self.handled.contains(&id) {
                continue;
            }
            self.handled.insert(id.clone());
            let result = self.with_heartbeat(|editor| editor.handle(request));
            self.results.insert(id, result);
            self.post_results()?;
        }
        // a handled request the service no longer lists is answered or dropped
        let keep: BTreeSet<String> = ids
            .union(&self.results.keys().cloned().collect())
            .cloned()
            .collect();
        self.handled = self.handled.intersection(&keep).cloned().collect();
        self.watch();
        Ok(())
    }

    /// Post the results not posted yet; a request gone (404) is skipped.
    fn post_results(&mut self) -> Result<(), Error> {
        let pending: Vec<(String, Json)> = self
            .results
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (request, result) in pending {
            match self.client.edit_result(&self.session_id, &request, &result) {
                Ok(()) => {}
                Err(Error::Refused { status, detail }) if RETRY_STATUS.contains(&status) => {
                    return Err(Error::Refused { status, detail });
                }
                Err(Error::Refused {
                    status: 404,
                    detail,
                }) => {
                    log::warn!("the request {request} was no longer waited for: {detail}");
                }
                Err(error @ Error::Refused { .. }) => {
                    log::warn!("the result of request {request} was refused: {error}");
                }
                Err(other) => return Err(other),
            }
            self.results.remove(&request);
        }
        Ok(())
    }

    /// Poll without waiting every `EDIT_WATCH_S` while a request is handled, so
    /// the service sees the command alive during a long run.
    fn with_heartbeat<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let done = Arc::new(AtomicBool::new(false));
        let beat = {
            let done = Arc::clone(&done);
            let url = self.client.url.clone();
            let token = self.client.token().to_owned();
            let session = self.session_id.clone();
            std::thread::spawn(move || {
                let client = Client::new(&url, &token, simrun_client::Sources::Provenance, None);
                loop {
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_secs_f64(EDIT_WATCH_S) {
                        if done.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if let Err(error) = client.edit_requests(&session, 0.0) {
                        log::warn!("the heartbeat of the session failed: {error}");
                    }
                }
            })
        };
        let result = work(self);
        done.store(true, Ordering::Relaxed);
        let _ = beat.join();
        result
    }

    /// Send the file and the trees when they changed since they were sent; a
    /// file which is not a valid workflow keeps the workflow and hash last sent.
    fn watch(&mut self) {
        let Some(last) = self.last.clone() else {
            return;
        };
        let (workflow, digest) = file_state(&self.path).unwrap_or_else(|error| {
            log::warn!("the workflow file cannot be read yet: {error}");
            last
        });
        let state = json!({"workflow": workflow, "file_sha256": digest, "tree": self.trees()});
        if Some(&state) == self.sent.as_ref() {
            return;
        }
        if let Err(error) = self.send(state) {
            match error {
                Error::Refused { .. } => log::warn!("the state could not be sent: {error}"),
                other => log::warn!("the state could not be sent: {other}"),
            }
        }
    }

    /// Do one request of the browser: save the file or run the workflow.
    fn handle(&mut self, request: &Json) -> Json {
        if request.get("kind").and_then(Json::as_str) == Some("save") {
            return self.save(request);
        }
        self.run(request)
    }

    fn save(&self, request: &Json) -> Json {
        let force = request
            .get("force")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let base = request
            .get("base")
            .and_then(Json::as_str)
            .unwrap_or_default();
        if !force && base != file_hash(&self.path) {
            return json!({"ok": false, "status": 409, "detail": CONFLICT, "file_sha256": null, "run": null});
        }
        let workflow = match Workflow::from_json(request.get("workflow").unwrap_or(&Json::Null)) {
            Ok(workflow) => workflow,
            Err(refusal) => {
                return json!({"ok": false, "status": 422, "detail": refusal.lines().join("\n"), "file_sha256": null, "run": null});
            }
        };
        let data = workflow_yaml(&workflow).into_bytes();
        match write_atomic(&self.path, &data) {
            Ok(()) => {
                json!({"ok": true, "status": 200, "detail": "", "file_sha256": hex(&Sha256::digest(&data)), "run": null})
            }
            Err(error) => {
                json!({"ok": false, "status": 422, "detail": simrun_client::py_os_error(&error, None), "file_sha256": null, "run": null})
            }
        }
    }

    fn run(&mut self, request: &Json) -> Json {
        let refused = |status: u16, detail: String| json!({"ok": false, "status": status, "detail": detail, "file_sha256": null, "run": null});
        let workflow = match Workflow::from_json(request.get("workflow").unwrap_or(&Json::Null)) {
            Ok(workflow) => workflow,
            Err(refusal) => return refused(422, refusal.lines().join("\n")),
        };
        let text = |key: &str| request.get(key).and_then(Json::as_str).map(str::to_owned);
        let group = text("group").or_else(|| self.group.clone());
        let (split, reserve) = (text("split"), text("reserve"));
        let options = Options {
            group: group.as_deref(),
            split: split.as_deref(),
            reserve: reserve.as_deref(),
            local_commands: None,
        };
        let sources = self.sources.clone();
        let summary =
            match self
                .client
                .submit(WorkflowInput::Workflow(&workflow), &sources, &options)
            {
                Ok(summary) => summary,
                Err(Error::Refused { status, detail }) => return refused(status, detail),
                Err(Error::Invalid(message) | Error::Transport(message)) => {
                    return refused(422, message);
                }
            };
        let run_id = summary
            .get("id")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned();
        let sent = self.client.status(&run_id).and_then(|record| {
            let Some((workflow, digest)) = self.last.clone() else {
                return Ok(());
            };
            let state = json!({
                "workflow": workflow,
                "file_sha256": digest,
                "tree": self.trees(),
                "sources": record.get("sources").cloned().unwrap_or_else(|| json!([])),
            });
            self.send(state)
        });
        if sent.is_err() {
            log::warn!("the sources of run {run_id} could not be sent");
        }
        json!({"ok": true, "status": 200, "detail": "", "file_sha256": null, "run": summary})
    }

    /// Close the session, best effort: a failure is logged.
    pub fn close(&self) {
        if self.session_id.is_empty() {
            return;
        }
        if let Err(error) = self
            .client
            .close_edit(&self.session_id, EDIT_CLOSE_TIMEOUT_S)
        {
            log::warn!("the session could not be closed: {error}");
        }
    }
}

/// `Path.resolve()` of a path which does not exist: absolute, its parent
/// resolved.
fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => {
            std::fs::canonicalize(parent).map_or(absolute.clone(), |p| p.join(name))
        }
        _ => absolute,
    }
}

/// Write a file atomically, with the mode of the file it replaces.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let token: String = {
        let mut buf = [0u8; 4];
        getrandom::fill(&mut buf).expect("the random source of the system");
        hex(&buf)
    };
    let tmp = path.with_file_name(format!(".{name}.{token}.tmp"));
    let written = (|| {
        std::fs::write(&tmp, data)?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Sleep, in slices, so that a stop is noticed promptly.
fn pause(seconds: f64, stop: &AtomicBool) {
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    while !stop.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
}

/// Open a session, print its link and serve it until `stop` is set, then close
/// the session, `run_edit`.
///
/// # Errors
///
/// The session cannot be opened, or the service refuses a step with a status
/// which is not retried.
pub fn run_edit(
    client: &mut Client,
    path: &Path,
    sources: Vec<(String, PathBuf)>,
    group: Option<String>,
    stop: &AtomicBool,
) -> Result<(), Error> {
    let url = client.url.clone();
    let mut editor = Editor::new(client, path, sources, group);
    let session = editor.open()?;
    let field = |key: &str| {
        session
            .get(key)
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    println!("Editing {} on {}", field("path"), field("host"));
    println!("Open {url}/ui/#/edit/{}", field("id"));
    let mut backoff = BACKOFF_START_S;
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        match editor.step(EDIT_WATCH_S) {
            Ok(()) => {
                backoff = BACKOFF_START_S;
                continue;
            }
            Err(Error::Transport(error)) => log::warn!("the service is not reachable: {error}"),
            // a proxy or a restarting service; any other refusal ends the command
            Err(error @ Error::Refused { status, .. }) if RETRY_STATUS.contains(&status) => {
                log::warn!("the service is not available: {error}");
            }
            Err(error) => break Err(error),
        }
        println!("The service is not reachable, retrying in {backoff:.0} s");
        pause(backoff, stop);
        backoff = (backoff * 2.0).min(BACKOFF_MAX_S);
    };
    editor.close();
    result
}
