//! The client of the service, `simrun.client.Client`: snapshots the working
//! trees, plans the tasks of the types installed here, then calls the API.
//!
//! A snapshot is written into the store when it is mounted here (`SIMRUN_STORE`),
//! else uploaded: the client asks the service which contents the store lacks and
//! sends a tar of only those files. The answers of the service are kept as the
//! JSON it sent, so a command prints them as the python client prints them.

use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};
use simrun_core::pyfmt::repr_float;
use simrun_core::workflow::{Workflow, load_workflow};
use ureq::http;

use crate::api::{self, EventParser, Live};
use crate::git;
use crate::plan::LocalTypes;

/// How the client sends a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sources {
    /// A snapshot copied into the store as mounted here.
    Store(PathBuf),
    /// The files the store of the service lacks, which writes the snapshot.
    Upload,
    /// Its provenance only: the local service runs the tasks with the
    /// environment of the command.
    Provenance,
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The service refused, `ClientError`.
    #[error("{status}: {detail}")]
    Refused {
        /// The HTTP status.
        status: u16,
        /// The message of the service.
        detail: String,
    },
    /// The service was not reached, `httpx.TransportError`.
    #[error("{0}")]
    Transport(String),
    /// The request was not made: a workflow, a source or a plan which is not
    /// valid, or a file which cannot be read (`ValueError`, `RuntimeError`,
    /// `OSError` of python).
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    fn refused(status: u16, detail: impl Into<String>) -> Self {
        Self::Refused {
            status,
            detail: detail.into(),
        }
    }

    /// The status of a refusal.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Refused { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl From<git::SourceError> for Error {
    fn from(error: git::SourceError) -> Self {
        Self::Invalid(error.0)
    }
}

fn transport(error: &ureq::Error) -> Error {
    Error::Transport(error.to_string())
}

fn seconds(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

/// A workflow to submit: its YAML file or the workflow itself.
#[derive(Debug, Clone, Copy)]
pub enum WorkflowInput<'a> {
    /// The file.
    File(&'a Path),
    /// The workflow.
    Workflow(&'a Workflow),
}

/// Read a workflow file, as `load_workflow` does.
///
/// # Errors
///
/// The file cannot be read or is no valid workflow.
pub fn read_workflow(path: &Path) -> Result<Workflow, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Invalid(crate::py_os_error(&e, Some(&path.display().to_string()))))?;
    load_workflow(&text, &path.display().to_string()).map_err(|e| Error::Invalid(e.to_string()))
}

/// A body of a request.
enum Body<'a> {
    Empty,
    Json(&'a Json),
    File(std::fs::File, String),
}

/// The timeouts of a request, as httpx's of the python client.
#[derive(Clone, Copy)]
struct Timeouts {
    read: f64,
    other: f64,
}

impl Timeouts {
    const DEFAULT: Self = Self {
        read: api::REQUEST_TIMEOUT_S,
        other: api::REQUEST_TIMEOUT_S,
    };

    fn all(seconds: f64) -> Self {
        Self {
            read: seconds,
            other: seconds,
        }
    }
}

/// A client of the service of one user or agent.
pub struct Client {
    /// The base URL of the service, without a trailing slash.
    pub url: String,
    token: String,
    /// How a source is sent.
    pub sources: Sources,
    agent: ureq::Agent,
    python: Option<String>,
    types: Option<LocalTypes>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("url", &self.url)
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// The client of a service; `python` is the one of the python plugins which
    /// plan tasks, None for none.
    pub fn new(url: &str, token: &str, sources: Sources, python: Option<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self {
            url: url.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
            sources,
            agent,
            python,
            types: None,
        }
    }

    /// The client of `SIMRUN_URL`, `SIMRUN_TOKEN` and `SIMRUN_STORE`: with the
    /// store as mounted here snapshots are written into it, else uploaded.
    ///
    /// # Errors
    ///
    /// `SIMRUN_URL` or `SIMRUN_TOKEN` is not set.
    pub fn from_env(python: Option<String>) -> Result<Self, Error> {
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Error::Invalid(format!("{name} is not set")))
        };
        let url = var(api::URL_ENV)?;
        let token = var(api::TOKEN_ENV)?;
        let sources = match std::env::var(api::STORE_ENV) {
            Ok(store) if !store.is_empty() => Sources::Store(PathBuf::from(store)),
            _ => Sources::Upload,
        };
        Ok(Self::new(&url, &token, sources, python))
    }

    /// The bearer token.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The store as mounted here, None for a client which writes no snapshots.
    pub fn store(&self) -> Option<&Path> {
        match &self.sources {
            Sources::Store(store) => Some(store),
            _ => None,
        }
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: Body<'_>,
        timeouts: Timeouts,
    ) -> Result<http::Response<ureq::Body>, Error> {
        let mut uri = format!("{}{path}", self.url);
        if !query.is_empty() {
            let pairs: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
                .collect();
            uri.push('?');
            uri.push_str(&pairs.join("&"));
        }
        let builder = http::Request::builder()
            .method(method)
            .uri(&uri)
            .header("Authorization", format!("Bearer {}", self.token));
        let invalid = |e: http::Error| Error::Invalid(e.to_string());
        let response = match body {
            Body::Empty => self.run(builder.body(()).map_err(invalid)?, timeouts),
            Body::Json(value) => self.run(
                builder
                    .header("Content-Type", "application/json")
                    .body(serde_json::to_vec(value).expect("JSON"))
                    .map_err(invalid)?,
                timeouts,
            ),
            Body::File(file, content_type) => self.run(
                builder
                    .header("Content-Type", content_type)
                    .body(file)
                    .map_err(invalid)?,
                timeouts,
            ),
        };
        response.map_err(|e| transport(&e))
    }

    /// Run a request with the timeouts of httpx: connect, write and read each.
    fn run<S: ureq::AsSendBody>(
        &self,
        request: http::Request<S>,
        timeouts: Timeouts,
    ) -> Result<http::Response<ureq::Body>, ureq::Error> {
        let request = self
            .agent
            .configure_request(request)
            .timeout_connect(Some(seconds(timeouts.other)))
            .timeout_per_write(Some(seconds(timeouts.other)))
            .timeout_per_read(Some(seconds(timeouts.read)))
            .build();
        self.agent.run(request)
    }

    /// A request whose refusal is an [`Error::Refused`].
    fn call(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: Body<'_>,
        timeouts: Timeouts,
    ) -> Result<http::Response<ureq::Body>, Error> {
        let response = self.send(method, path, query, body, timeouts)?;
        if response.status().as_u16() >= 400 {
            return Err(refusal(response));
        }
        Ok(response)
    }

    fn json(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Json>,
    ) -> Result<Json, Error> {
        let body = body.map_or(Body::Empty, Body::Json);
        let response = self.call(method, path, query, body, Timeouts::DEFAULT)?;
        read_json(response)
    }

    /// The provenance of a source, its snapshot written to the store first.
    ///
    /// # Errors
    ///
    /// git fails, the tree is no source, or the service refuses an upload.
    pub fn source(&self, repo: &Path, name: &str) -> Result<Json, Error> {
        let provenance = match &self.sources {
            Sources::Provenance => git::provenance(repo, name)?,
            Sources::Upload => return self.upload(repo, name),
            Sources::Store(store) => git::snapshot(repo, store, name)?,
        };
        Ok(provenance_json(&provenance))
    }

    /// Upload a snapshot: the scan, and a tar of the files the store lacks. Sent
    /// again with a new scan when the store lost a content meanwhile (409), and
    /// once when a file changed between the scan and the tar (422).
    fn upload(&self, repo: &Path, name: &str) -> Result<Json, Error> {
        let mut changed = false;
        for attempt in 1..=api::UPLOAD_ATTEMPTS {
            let found = git::scan(repo)?;
            let files: Vec<Json> = found.files.iter().map(git::file_entry_json).collect();
            let lacking = self.missing(name, &Json::Array(files))?;
            let lacking: Vec<String> = lacking
                .as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|p| p.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let (body, content_type) = multipart(repo, &git::scan_json(&found), &lacking)
                .map_err(|e| Error::Invalid(crate::py_os_error(&e, None)))?;
            let timeouts = Timeouts {
                read: api::UPLOAD_READ_TIMEOUT_S,
                other: api::REQUEST_TIMEOUT_S,
            };
            let path = format!("/snapshots/{name}");
            match self.call("POST", &path, &[], Body::File(body, content_type), timeouts) {
                Ok(response) => return read_json(response),
                Err(Error::Refused { status, detail }) => {
                    let lost = status == 409;
                    let again =
                        status == 422 && detail.contains(api::CHANGED_DURING_UPLOAD) && !changed;
                    if !(lost || again) || attempt == api::UPLOAD_ATTEMPTS {
                        return Err(Error::refused(status, detail));
                    }
                    changed = changed || again;
                    log::info!("upload of {name} again: {detail}");
                }
                Err(other) => return Err(other),
            }
        }
        unreachable!("the last attempt returns")
    }

    /// The files of a scan the store lacks; a service without the route of the
    /// uploads (simrun 0.1.0) named as such.
    fn missing(&self, name: &str, files: &Json) -> Result<Json, Error> {
        match self.json(
            "POST",
            &format!("/snapshots/{name}/missing"),
            &[],
            Some(files),
        ) {
            Err(Error::Refused { status, detail })
                if (status == 404 || status == 405) && api::NO_ROUTE.contains(&detail.as_str()) =>
            {
                Err(Error::refused(
                    status,
                    format!(
                        "the service is too old for uploads of snapshots; set {} to the store as mounted here",
                        api::STORE_ENV
                    ),
                ))
            }
            other => other,
        }
    }

    /// The task types installed here, discovered once.
    fn types(&mut self) -> Result<&mut LocalTypes, Error> {
        if self.types.is_none() {
            self.types =
                Some(LocalTypes::discover(self.python.as_deref()).map_err(Error::Invalid)?);
        }
        Ok(self.types.as_mut().expect("discovered"))
    }

    /// The workflow with its tasks planned by the types installed here.
    ///
    /// # Errors
    ///
    /// The settings of a task are invalid for its type, or its plan failed.
    pub fn plan_tasks(
        &mut self,
        workflow: &Workflow,
        root: Option<&Path>,
    ) -> Result<Workflow, Error> {
        self.types()?
            .plan_tasks(workflow, root)
            .map_err(Error::Invalid)
    }

    fn request_body(
        &mut self,
        workflow: WorkflowInput<'_>,
        sources: &[(String, PathBuf)],
        options: &Options<'_>,
    ) -> Result<Json, Error> {
        let workflow = match workflow {
            WorkflowInput::File(path) => read_workflow(path)?,
            WorkflowInput::Workflow(workflow) => workflow.clone(),
        };
        let model = sources.first().map(|(_, path)| path.as_path());
        let planned = self.plan_tasks(&workflow, model)?;
        let mut recorded = Vec::new();
        for (name, path) in sources {
            recorded.push(self.source(path, name)?);
        }
        Ok(api::submission_body(
            &workflow_value(&planned),
            &recorded,
            options.group,
            options.split,
            options.reserve,
            options.local_commands,
        ))
    }

    /// Plan the tasks, snapshot the sources and submit a workflow; the summary
    /// of the run, `submitting` while the service resolves its environment.
    ///
    /// # Errors
    ///
    /// The workflow, a source or a plan is not valid, or the service refuses.
    pub fn submit(
        &mut self,
        workflow: WorkflowInput<'_>,
        sources: &[(String, PathBuf)],
        options: &Options<'_>,
    ) -> Result<Json, Error> {
        let body = self.request_body(workflow, sources, options)?;
        self.json("POST", "/runs", &[], Some(&body))
    }

    /// The resources, plans and durations of the tasks of a submission.
    ///
    /// # Errors
    ///
    /// As [`Client::submit`].
    pub fn estimate(
        &mut self,
        workflow: WorkflowInput<'_>,
        sources: &[(String, PathBuf)],
        options: &Options<'_>,
    ) -> Result<Json, Error> {
        let body = self.request_body(workflow, sources, options)?;
        self.json("POST", "/estimate", &[], Some(&body))
    }

    /// Validate a workflow with its tasks planned, as `submit` submits it.
    ///
    /// # Errors
    ///
    /// The workflow cannot be read or planned, or the service refuses.
    pub fn validate(&mut self, workflow: WorkflowInput<'_>) -> Result<Json, Error> {
        let workflow = match workflow {
            WorkflowInput::File(path) => read_workflow(path)?,
            WorkflowInput::Workflow(workflow) => workflow.clone(),
        };
        let planned = self.plan_tasks(&workflow, None)?;
        self.json("POST", "/validate", &[], Some(&workflow_value(&planned)))
    }

    /// Open an edit session for the workflow file of this machine.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn open_edit(&self, body: &Json) -> Result<Json, Error> {
        self.json("POST", "/edits", &[], Some(body))
    }

    /// Send what was read from disk to an edit session.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn edit_state(&self, session: &str, state: &Json) -> Result<Json, Error> {
        self.json("PUT", &format!("/edits/{session}/state"), &[], Some(state))
    }

    /// Long poll the open requests of the browser, for up to `timeout` s.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn edit_requests(&self, session: &str, timeout: f64) -> Result<Vec<Json>, Error> {
        let answer = self.json(
            "GET",
            &format!("/edits/{session}/requests"),
            &[("timeout", repr_float(timeout))],
            None,
        )?;
        Ok(answer.as_array().cloned().unwrap_or_default())
    }

    /// Answer a request of the browser.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn edit_result(&self, session: &str, request: &str, result: &Json) -> Result<(), Error> {
        let path = format!("/edits/{session}/requests/{request}/result");
        self.call("POST", &path, &[], Body::Json(result), Timeouts::DEFAULT)
            .map(|_| ())
    }

    /// Close an edit session, the command stopped, waiting up to `timeout` s.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn close_edit(&self, session: &str, timeout: f64) -> Result<(), Error> {
        self.call(
            "POST",
            &format!("/edits/{session}/close"),
            &[],
            Body::Empty,
            Timeouts::all(timeout),
        )
        .map(|_| ())
    }

    /// Wait for a run to end, or for `timeout_s` seconds (None: forever): its
    /// summary, not ended when the timeout passed. A dropped connection or a
    /// restarting service is retried with a backoff of 1 s doubling to 10 s;
    /// when the timeout passes during an outage, the last summary obtained.
    ///
    /// # Errors
    ///
    /// An unknown run, another refusal, or a service never reached before the
    /// timeout.
    pub fn wait(&self, run_id: &str, timeout_s: Option<f64>) -> Result<Json, Error> {
        let mut last: Option<Json> = None;
        let deadline = timeout_s.map(|t| Instant::now() + seconds(t));
        let left = || deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs_f64());
        let mut backoff = api::BACKOFF_START_S;
        loop {
            let poll = left().map_or(api::POLL_S, |r| api::POLL_S.min(r.max(0.0)));
            let answer = self.send(
                "GET",
                &format!("/runs/{run_id}/wait"),
                &[("timeout", repr_float(poll))],
                Body::Empty,
                Timeouts::DEFAULT,
            );
            let response = match answer {
                Ok(response) if !api::RETRY_STATUS.contains(&response.status().as_u16()) => {
                    response
                }
                outcome => {
                    let error = match outcome {
                        Ok(response) => format!("status {}", response.status().as_u16()),
                        Err(error) => error.to_string(),
                    };
                    let remaining = left();
                    if remaining.is_some_and(|r| r <= 0.0) {
                        return last.ok_or(Error::Transport(error));
                    }
                    log::warn!("wait for {run_id}: {error}, retrying in {backoff:.0} s");
                    std::thread::sleep(seconds(remaining.map_or(backoff, |r| backoff.min(r))));
                    backoff = (backoff * 2.0).min(api::BACKOFF_MAX_S);
                    continue;
                }
            };
            backoff = api::BACKOFF_START_S;
            if response.status().as_u16() >= 400 {
                return Err(refusal(response));
            }
            let summary = read_json(response)?;
            last = Some(summary.clone());
            if summary
                .get("state")
                .and_then(Json::as_str)
                .is_some_and(api::terminal)
            {
                return Ok(summary);
            }
            if left().is_some_and(|r| r <= 0.0) {
                return Ok(summary);
            }
        }
    }

    /// Follow a run through its event stream until it ended, calling `on_update`
    /// whenever its record or progress changed. The stream ends when the run
    /// ended and every `events_max_s` of the service; it is opened again then. A
    /// dropped connection or a restarting service is retried with a backoff.
    ///
    /// # Errors
    ///
    /// An unknown run, another refusal, or a service never reached before the
    /// timeout.
    pub fn wait_live(
        &self,
        run_id: &str,
        on_update: &mut dyn FnMut(&Live),
        timeout_s: Option<f64>,
    ) -> Result<Live, Error> {
        let mut current = Live::default();
        let deadline = timeout_s.map(|t| Instant::now() + seconds(t));
        let left = || deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs_f64());
        let mut backoff = api::BACKOFF_START_S;
        loop {
            let remaining = left();
            if remaining.is_some_and(|r| r <= 0.0) {
                if current.run.is_some() {
                    return Ok(current);
                }
                return self.update(run_id);
            }
            match self.follow(run_id, &mut current, on_update, remaining) {
                Ok(()) => backoff = api::BACKOFF_START_S,
                Err(Error::Transport(error)) => {
                    let remaining = left();
                    if remaining.is_some_and(|r| r <= 0.0) {
                        return if current.run.is_some() {
                            Ok(current)
                        } else {
                            Err(Error::Transport(error))
                        };
                    }
                    log::warn!("follow {run_id}: {error}, retrying in {backoff:.0} s");
                    std::thread::sleep(seconds(remaining.map_or(backoff, |r| backoff.min(r))));
                    backoff = (backoff * 2.0).min(api::BACKOFF_MAX_S);
                    continue;
                }
                Err(other) => return Err(other),
            }
            if current.ended() {
                return Ok(current);
            }
            // a stream which ends at once does not spin
            std::thread::sleep(seconds(api::REFOLLOW_S));
        }
    }

    fn update(&self, run_id: &str) -> Result<Live, Error> {
        let run = self.status(run_id)?;
        let record = simrun_core::store::RunRecord::from_json(&run.to_string()).ok();
        let progress = self.progress(run_id)?.as_object().cloned();
        Ok(Live {
            run: Some(run),
            record,
            progress,
        })
    }

    /// Read one event stream into `current` until it ends.
    fn follow(
        &self,
        run_id: &str,
        current: &mut Live,
        on_update: &mut dyn FnMut(&Live),
        remaining: Option<f64>,
    ) -> Result<(), Error> {
        let read = remaining.map_or(api::POLL_S * 2.0, |r| (api::POLL_S * 2.0).min(r + 0.5));
        let timeouts = Timeouts {
            read,
            other: api::REQUEST_TIMEOUT_S,
        };
        let response = self.send(
            "GET",
            &format!("/runs/{run_id}/events"),
            &[],
            Body::Empty,
            timeouts,
        )?;
        let status = response.status().as_u16();
        if api::RETRY_STATUS.contains(&status) {
            return Err(Error::Transport(format!("status {status}")));
        }
        if status >= 400 {
            return Err(refusal(response));
        }
        let reader = BufReader::new(response.into_body().into_reader());
        let mut parser = EventParser::default();
        for line in split_lines(reader) {
            let line = match line {
                Ok(line) => line,
                // the read timed out: with a deadline the follow ends there
                Err(e) if is_timeout(&e) && remaining.is_some() => return Ok(()),
                Err(e) => return Err(Error::Transport(e.to_string())),
            };
            if let Some(event) = parser.line(&line)
                && current.apply(&event)
            {
                on_update(current);
            }
        }
        Ok(())
    }

    /// The record of a run.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn status(&self, run_id: &str) -> Result<Json, Error> {
        self.json("GET", &format!("/runs/{run_id}"), &[], None)
    }

    /// The manifests of the task types of the service, `GET /task-types/manifests`.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn task_type_manifests(&self) -> Result<Json, Error> {
        self.json("GET", "/task-types/manifests", &[], None)
    }

    /// The progress of the tasks of a run.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn progress(&self, run_id: &str) -> Result<Json, Error> {
        self.json("GET", &format!("/runs/{run_id}/progress"), &[], None)
    }

    /// The runs, filtered by group, agent, state and owner.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn list_runs(
        &self,
        group: Option<&str>,
        agent: Option<&str>,
        state: Option<&str>,
        owner: Option<&str>,
    ) -> Result<Json, Error> {
        let query: Vec<(&str, String)> = api::runs_query(group, agent, state, owner)
            .into_iter()
            .map(|(k, v)| (k, v.to_owned()))
            .collect();
        self.json("GET", "/runs", &query, None)
    }

    /// Provenance and summaries of runs side by side.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn compare(&self, run_ids: &[String]) -> Result<Json, Error> {
        self.json("POST", "/compare", &[], Some(&json!({"runs": run_ids})))
    }

    /// Cancel a run.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn cancel(&self, run_id: &str) -> Result<Json, Error> {
        self.json("POST", &format!("/runs/{run_id}/cancel"), &[], None)
    }

    /// The logs of the pods of a task, the last `tail_lines` of each (0: all).
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn logs(&self, run_id: &str, task_id: &str, tail_lines: i64) -> Result<String, Error> {
        let response = self.call(
            "GET",
            &format!("/runs/{run_id}/logs/{task_id}"),
            &[("tail_lines", tail_lines.to_string())],
            Body::Empty,
            Timeouts::DEFAULT,
        )?;
        let bytes = read_bytes(response)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The output files of a task, paths relative to the store.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn outputs(&self, run_id: &str, task_id: &str) -> Result<Json, Error> {
        self.json(
            "GET",
            &format!("/runs/{run_id}/outputs/{task_id}"),
            &[],
            None,
        )
    }

    /// The bytes of a file of the output of a task, `path` relative to it.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn output_file(&self, run_id: &str, task_id: &str, path: &str) -> Result<Vec<u8>, Error> {
        let response = self.call(
            "GET",
            &format!("/runs/{run_id}/outputs/{task_id}/file"),
            &[("path", path.to_owned())],
            Body::Empty,
            Timeouts::DEFAULT,
        )?;
        read_bytes(response)
    }

    /// Extract the output of a task into the directory `to`: the extracted
    /// files, sorted.
    ///
    /// # Errors
    ///
    /// The service refuses, is not reached, or the files cannot be written.
    pub fn output_archive(
        &self,
        run_id: &str,
        task_id: &str,
        to: &Path,
    ) -> Result<Vec<PathBuf>, Error> {
        let os = |e: std::io::Error| Error::Invalid(crate::py_os_error(&e, None));
        std::fs::create_dir_all(to).map_err(os)?;
        let response = self.call(
            "GET",
            &format!("/runs/{run_id}/outputs/{task_id}/archive"),
            &[],
            Body::Empty,
            Timeouts::DEFAULT,
        )?;
        let mut spool = tempfile::tempfile().map_err(os)?;
        std::io::copy(&mut response.into_body().into_reader(), &mut spool)
            .map_err(|e| Error::Transport(e.to_string()))?;
        spool.rewind().map_err(os)?;
        let mut names = extract(spool, to).map_err(os)?;
        names.sort();
        Ok(names)
    }

    /// Delete an ended run.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn delete(&self, run_id: &str) -> Result<Json, Error> {
        self.json("DELETE", &format!("/runs/{run_id}"), &[], None)
    }

    /// Remove ended runs and the snapshots nothing refers to any more.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn cleanup(
        &self,
        older_than_days: f64,
        group: Option<&str>,
        failed_only: bool,
        dry_run: bool,
    ) -> Result<Json, Error> {
        self.json(
            "POST",
            "/cleanup",
            &[],
            Some(&api::cleanup_body(
                older_than_days,
                group,
                failed_only,
                dry_run,
            )),
        )
    }

    /// Bytes of the store per run and group.
    ///
    /// # Errors
    ///
    /// The service refuses or is not reached.
    pub fn usage(&self) -> Result<Json, Error> {
        self.json("GET", "/usage", &[], None)
    }
}

/// The options of a submission.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options<'a> {
    /// Group of the run.
    pub group: Option<&'a str>,
    /// Split mode of every task, `single-server`.
    pub split: Option<&'a str>,
    /// A node to reserve.
    pub reserve: Option<&'a str>,
    /// With the local service, `docker` runs a `command` task in its image.
    pub local_commands: Option<&'a str>,
}

/// The JSON of a provenance, as `SourceProvenance.model_dump(mode="json")`.
pub fn provenance_json(provenance: &simrun_core::store::SourceProvenance) -> Json {
    serde_json::to_value(provenance).unwrap_or(Json::Null)
}

/// The JSON of a workflow, as `Workflow.model_dump(mode="json")`.
pub fn workflow_value(workflow: &Workflow) -> Json {
    serde_json::to_value(workflow).unwrap_or(Json::Null)
}

/// Percent-encode a part of a query as httpx does.
fn encode(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn read_bytes(response: http::Response<ureq::Body>) -> Result<Vec<u8>, Error> {
    response
        .into_body()
        .into_with_config()
        .limit(u64::MAX)
        .read_to_vec()
        .map_err(|e| transport(&e))
}

fn read_json(response: http::Response<ureq::Body>) -> Result<Json, Error> {
    let bytes = read_bytes(response)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Transport(format!("the service answered no JSON: {e}")))
}

/// The refusal of an answer of an error status.
fn refusal(response: http::Response<ureq::Body>) -> Error {
    let status = response.status().as_u16();
    let reason = response
        .status()
        .canonical_reason()
        .unwrap_or_else(|| api::reason_phrase(status));
    let body = read_bytes(response).unwrap_or_default();
    Error::refused(status, api::detail(&body, reason))
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || error.to_string().contains("timeout")
}

/// The lines of a stream as httpx's `iter_lines` splits them: at `\n`, `\r\n`
/// and `\r`.
fn split_lines(mut reader: impl BufRead) -> impl Iterator<Item = std::io::Result<String>> {
    let mut pending_cr = false;
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        loop {
            let buffer = match reader.fill_buf() {
                Ok(buffer) => buffer,
                Err(e) => return Some(Err(e)),
            };
            if buffer.is_empty() {
                return (!line.is_empty()).then(|| Ok(String::from_utf8_lossy(&line).into_owned()));
            }
            let mut used = 0;
            let mut done = false;
            for &byte in buffer {
                used += 1;
                if pending_cr {
                    pending_cr = false;
                    if byte == b'\n' {
                        continue;
                    }
                }
                match byte {
                    b'\n' => {
                        done = true;
                        break;
                    }
                    b'\r' => {
                        pending_cr = true;
                        done = true;
                        break;
                    }
                    other => line.push(other),
                }
            }
            reader.consume(used);
            if done {
                return Some(Ok(String::from_utf8_lossy(&line).into_owned()));
            }
        }
    })
}

/// The multipart body of an upload, in a temporary file: the scan and a tar of
/// the files the store lacks; a file which is gone is left out (the service
/// answers 409 and the client scans again).
fn multipart(
    repo: &Path,
    scan: &str,
    lacking: &[String],
) -> std::io::Result<(std::fs::File, String)> {
    let boundary = crate::random::token_hex(16);
    let mut file = tempfile::tempfile()?;
    write!(
        file,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"scan\"; filename=\"scan.json\"\r\nContent-Type: application/json\r\n\r\n{scan}\r\n"
    )?;
    write!(
        file,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"files.tar\"\r\nContent-Type: application/x-tar\r\n\r\n"
    )?;
    let mut tar = tar::Builder::new(file);
    tar.follow_symlinks(false);
    // a file with holes as a regular member, which every service takes (a GNU
    // sparse member is refused by the services before 0.5.0)
    tar.sparse(false);
    for path in lacking {
        match tar.append_path_with_name(repo.join(path), path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut file = tar.into_inner()?;
    write!(file, "\r\n--{boundary}--\r\n")?;
    file.rewind()?;
    Ok((file, format!("multipart/form-data; boundary={boundary}")))
}

/// Extract the regular files and directories of a tar into `to`, as
/// `extractall(..., filter="data")` keeps them: no path outside `to`, no links,
/// devices or special mode bits; the names of the files.
fn extract(archive: impl Read, to: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut names = Vec::new();
    let mut tar = tar::Archive::new(archive);
    tar.set_preserve_permissions(false);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            continue;
        }
        let path = entry.path()?.into_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(std::io::Error::other(format!(
                "{} is outside the destination",
                path.display()
            )));
        }
        if entry.unpack_in(to)? && kind.is_file() {
            names.push(to.join(&path));
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    #[test]
    fn a_file_with_holes_is_a_regular_member_of_an_upload() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("holes.bin")).unwrap();
        file.set_len(1 << 20).unwrap();
        std::os::unix::fs::FileExt::write_at(&file, b"end", (1 << 20) - 3).unwrap();
        drop(file);
        let (mut body, _) = super::multipart(dir.path(), "{}", &["holes.bin".to_owned()]).unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        let start = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let start = start
            + 4
            + bytes[start + 4..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .unwrap()
            + 4;
        let mut archive = tar::Archive::new(&bytes[start..]);
        let mut members = archive.entries().unwrap();
        let mut member = members.next().unwrap().unwrap();
        assert_eq!(member.header().entry_type(), tar::EntryType::Regular);
        let mut data = Vec::new();
        member.read_to_end(&mut data).unwrap();
        assert_eq!(data.len(), 1 << 20);
        assert!(data.ends_with(b"end"));
    }
}
