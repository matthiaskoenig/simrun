//! The contract of the HTTP API: the exchanges of the python service, recorded by
//! the python service of simrun 0.5 (its `scripts/exchanges.py`) into `tests/data/exchanges/`, replayed against the Rust
//! service.
//!
//! Every recording names the service of its scenario (the owner, the tokens, the
//! default image, the nodes of the backend with their reservations, the task
//! types), which the replay builds as the router of [`simrun_service::api`] over
//! the real engine on the [`FakeBackend`]. It sends every request, applies the
//! changes of the backend and of the store between them, and compares the status,
//! the headers of the contract and the body, normalized as the recorder normalizes
//! them (the ids of runs, sessions and requests by their order, the times, the
//! directory of the service). Every answer is checked against the response schema
//! of `frontend/src/api/openapi.json` for its route and status, and the routes of
//! the router are the paths and methods of the document.
//!
//! Where the Rust service answers differently by design, [`by_design`] says how
//! the recorded answer is read; nothing else differs.

#![allow(missing_docs)]

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response};
use base64::Engine as _;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value as Json, json};
use simrun_core::backend::{BackendKind, Placement};
use simrun_core::config::ClusterConfig;
use simrun_core::planner::Node;
use simrun_service::api::{Service, route_table, router};
use simrun_service::engine::Engine;
use simrun_service::settings::ServiceSettings;
use simrun_service::task_types::TaskTypes;
use simrun_service::testing::FakeBackend;
use simrun_service::wiring::ControllerEngine;
use tokio::task::JoinHandle;
use tower::ServiceExt;

/// The response headers of the contract, besides the status and the body.
const HEADERS: [&str; 3] = ["content-type", "content-disposition", "www-authenticate"];

static PYDANTIC_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+ validation errors? for ").unwrap());
static PYDANTIC_INPUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r", input_value=.*?, input_type=\w+\]").unwrap());
static PYDANTIC_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n    For further information visit https://errors\.pydantic\.dev/\S+").unwrap()
});

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/exchanges")
}

fn openapi() -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../frontend/src/api/openapi.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// How the Rust service answers differently from the python one by design
/// (`docs/local.md`, "What differs from the python service"), applied to the
/// recorded answer before the comparison:
///
/// - an error of the validation of a body or a parameter has no `ctx` (the
///   context of the error of pydantic, e.g. the bound of a number), only `type`,
///   `loc`, `msg` and `input`;
/// - a refusal whose detail is the text of a validation error of pydantic (the
///   file list or the scan of an upload of a snapshot) has its count, title,
///   locations, messages and types, without the `input_value` and `input_type`
///   of an error and the link to the documentation of the release of pydantic.
fn by_design(value: &Json) -> Json {
    match value {
        Json::String(text) if PYDANTIC_TEXT.is_match(text) => {
            let text = PYDANTIC_INPUT.replace_all(text, "]");
            Json::String(PYDANTIC_LINK.replace_all(&text, "").into_owned())
        }
        Json::Object(map) => {
            let error = map.contains_key("loc") && map.contains_key("msg");
            Json::Object(
                map.iter()
                    .filter(|(k, _)| !(error && k.as_str() == "ctx"))
                    .map(|(k, v)| (k.clone(), by_design(v)))
                    .collect(),
            )
        }
        Json::Array(items) => Json::Array(items.iter().map(by_design).collect()),
        other => other.clone(),
    }
}

/// The normalization of the recorder: the ids by their order, the times and the
/// directory of the service replaced.
struct Normalizer {
    root: String,
    run: Regex,
    request: Regex,
    edit: Regex,
    time: Regex,
    /// The placeholder of every id of this service, in the order they appeared.
    ids: IndexMap<String, String>,
}

impl Normalizer {
    fn new(root: &Path) -> Self {
        Self {
            root: root.display().to_string(),
            run: Regex::new(r"\b\d{8}-\d{6}-[0-9a-f]{6}\b").unwrap(),
            request: Regex::new(r"\b[0-9a-f]{32}\b").unwrap(),
            edit: Regex::new(r"\b[0-9a-f]{12}\b").unwrap(),
            time: Regex::new(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)?").unwrap(),
            ids: IndexMap::new(),
        }
    }

    fn name(&mut self, found: &str, prefix: &str) -> String {
        if let Some(name) = self.ids.get(found) {
            return name.clone();
        }
        let tag = format!("<{prefix}-");
        let count = self.ids.values().filter(|n| n.starts_with(&tag)).count();
        let name = format!("<{prefix}-{count}>");
        self.ids.insert(found.to_owned(), name.clone());
        name
    }

    fn replace(&mut self, text: &str, which: fn(&Self) -> &Regex, prefix: &str) -> String {
        let regex = which(self).clone();
        let mut out = String::new();
        let mut last = 0;
        for found in regex.find_iter(text) {
            out.push_str(&text[last..found.start()]);
            out.push_str(&self.name(found.as_str(), prefix));
            last = found.end();
        }
        out.push_str(&text[last..]);
        out
    }

    fn text(&mut self, text: &str) -> String {
        let text = text.replace(&self.root, "<root>");
        let text = self.time.replace_all(&text, "<time>").into_owned();
        let text = self.replace(&text, |n| &n.run, "run");
        let text = self.replace(&text, |n| &n.request, "request");
        self.replace(&text, |n| &n.edit, "edit")
    }

    fn json(&mut self, value: &Json) -> Json {
        match value {
            Json::Object(map) => Json::Object(
                map.iter()
                    .map(|(k, v)| (self.text(k), self.json(v)))
                    .collect(),
            ),
            Json::Array(items) => Json::Array(items.iter().map(|v| self.json(v)).collect()),
            Json::String(text) => Json::String(self.text(text)),
            other => other.clone(),
        }
    }

    /// A text with the placeholders replaced by the ids of this service.
    fn real(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (id, name) in &self.ids {
            out = out.replace(name, id);
        }
        out
    }
}

/// The service of a scenario and what the replay found.
struct Replay {
    _dir: tempfile::TempDir,
    store: PathBuf,
    backend: Arc<FakeBackend>,
    engine: Arc<ControllerEngine>,
    app: Router,
    normalizer: Normalizer,
    background: HashMap<String, (usize, JoinHandle<Response<Body>>)>,
    last_second: u64,
}

fn now_second() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

impl Replay {
    fn new(service: &Json) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let tokens = root.join("tokens.yaml");
        std::fs::write(&tokens, serde_json::to_string(&service["tokens"]).unwrap()).unwrap();
        let mut settings = ServiceSettings::new(
            root.join("store"),
            root.join("db").join("resources.sqlite"),
            tokens,
            service["owner"].as_str().unwrap(),
            ClusterConfig::with_registry(service["registry"].as_str().unwrap()),
        );
        settings.poll_s = 3600.0;
        settings.events_poll_s = service["events_poll_s"].as_f64().unwrap();
        settings.events_max_s = service["events_max_s"].as_f64().unwrap();
        settings.default_image = service["default_image"].as_str().map(str::to_owned);
        let spec = &service["backend"];
        let nodes: Vec<Node> = serde_json::from_value(spec["nodes"].clone()).unwrap();
        let backend = Arc::new(FakeBackend::new(nodes));
        backend.set_store(&settings.store);
        backend.set_kind(match spec["kind"].as_str() {
            Some("local") => BackendKind::Local,
            _ => BackendKind::Cluster,
        });
        backend.set_extra_workers(spec["extra_workers"].as_bool().unwrap());
        backend.set_runs_images(spec["runs_images"].as_bool().unwrap());
        let mut types = TaskTypes::builtin();
        for manifest in service["task_types"].as_array().unwrap() {
            types.add_manifest(manifest.clone()).unwrap();
        }
        let engine = ControllerEngine::new(&settings, backend.clone(), &types).unwrap();
        engine.recover().unwrap();
        engine.reconcile().unwrap();
        let store = settings.store.clone();
        let app = router(Arc::new(
            Service::new(settings, engine.clone(), Arc::new(types)).unwrap(),
        ));
        Self {
            normalizer: Normalizer::new(&root),
            _dir: dir,
            store,
            backend,
            engine,
            app,
            background: HashMap::new(),
            last_second: 0,
        }
    }

    fn request(&self, sent: &Json) -> Request<Body> {
        let path = self.normalizer.real(sent["path"].as_str().unwrap());
        let mut request = Request::builder()
            .method(sent["method"].as_str().unwrap())
            .uri(path);
        if let Some(token) = sent["token"].as_str() {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(headers) = sent["headers"].as_object() {
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str().unwrap());
            }
        }
        let body = if let Some(json) = sent.get("json") {
            if sent["headers"].get("Content-Type").is_none() {
                request = request.header("content-type", "application/json");
            }
            let text = python_json(json);
            Body::from(self.normalizer.real(&text))
        } else if let Some(raw) = sent["body_base64"].as_str() {
            Body::from(
                base64::engine::general_purpose::STANDARD
                    .decode(raw)
                    .unwrap(),
            )
        } else {
            Body::empty()
        };
        request.body(body).unwrap()
    }

    /// Wait until no submission of a run is in flight.
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let runs: Vec<&String> = self
            .normalizer
            .ids
            .iter()
            .filter(|(_, n)| n.starts_with("<run-"))
            .map(|(id, _)| id)
            .collect();
        while runs.iter().any(|r| self.engine.controller().in_flight(r)) {
            assert!(Instant::now() < deadline, "a submission did not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait for a second without a submission, as the recorder does: the runs are
    /// listed by their ids, which begin with the second of their submission.
    async fn new_second(&mut self) {
        while now_second() == self.last_second {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.last_second = now_second();
    }

    async fn answer(&mut self, response: Response<Body>) -> Json {
        let status = response.status().as_u16();
        let mut answer = json!({"status": status});
        let mut headers = serde_json::Map::new();
        for name in HEADERS {
            if let Some(value) = response.headers().get(name) {
                let text = self.normalizer.text(value.to_str().unwrap());
                headers.insert(name.to_owned(), Json::String(text));
            }
        }
        if !headers.is_empty() {
            answer["headers"] = Json::Object(headers);
        }
        let kind = response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        if bytes.is_empty() {
        } else if kind.starts_with("application/json") {
            let value: Json = serde_json::from_slice(&bytes).unwrap();
            answer["json"] = self.normalizer.json(&value);
        } else if kind.starts_with("text/event-stream") {
            answer["events"] = self.events(std::str::from_utf8(&bytes).unwrap());
        } else if kind.starts_with("application/x-tar") {
            answer["archive"] = members(&bytes);
        } else {
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            answer["text"] = Json::String(self.normalizer.text(&text));
        }
        answer
    }

    fn events(&mut self, text: &str) -> Json {
        let mut events = Vec::new();
        for block in text.split("\n\n") {
            let fields: HashMap<&str, &str> = block
                .lines()
                .filter_map(|line| line.split_once(": "))
                .collect();
            if let Some(event) = fields.get("event") {
                let data: Json = serde_json::from_str(fields["data"]).unwrap();
                events.push(json!({"event": event, "data": self.normalizer.json(&data)}));
            }
        }
        Json::Array(events)
    }

    fn act(&self, step: &Json) {
        let workflow = step["run"]
            .as_str()
            .map(|run| format!("simrun-{}", self.normalizer.real(run)))
            .unwrap_or_default();
        let text = |key: &str| step[key].as_str().unwrap();
        match text("action") {
            "start" => self.backend.start(&workflow),
            "finish" => self.backend.finish(&workflow),
            "fail" => self.backend.fail(&workflow, text("node")),
            "set_node" => self
                .backend
                .set_node(&workflow, text("node"), text("phase")),
            "fail_attempt" => self.backend.fail_attempt(
                &workflow,
                text("worker"),
                step["exit_code"].as_i64(),
                step["oom_killed"].as_bool().unwrap_or(false),
            ),
            "add_log" => self.backend.add_log(
                &workflow,
                text("task"),
                text("node"),
                text("text"),
                step["done"].as_bool().unwrap_or(true),
            ),
            "place" => {
                let mut placement = step["placement"].clone();
                placement["workflow"] = Json::String(workflow);
                let placement: Placement = serde_json::from_value(placement).unwrap();
                self.backend.place(placement);
            }
            "write" => {
                let base = self.store.join(self.normalizer.real(text("dir")));
                for (rel, content) in step["files"].as_object().unwrap() {
                    let path = base.join(rel);
                    if rel.ends_with('/') {
                        std::fs::create_dir_all(&path).unwrap();
                        continue;
                    }
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, content.as_str().unwrap()).unwrap();
                }
            }
            "reconcile" => self.engine.reconcile().unwrap(),
            other => panic!("unknown action {other}"),
        }
    }
}

/// The JSON text of a body as the recorder sends it, `json.dumps` of python:
/// `", "` and `": "` between the items.
fn python_json(value: &Json) -> String {
    match value {
        Json::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", Json::String(k.clone()), python_json(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(python_json).collect();
            format!("[{}]", items.join(", "))
        }
        other => other.to_string(),
    }
}

/// Where two values differ: the path and the two values of every difference.
fn differences(at: &str, python: &Json, rust: &Json, found: &mut Vec<String>) {
    match (python, rust) {
        (Json::Object(a), Json::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                let (x, y) = (a.get(key), b.get(key));
                match (x, y) {
                    (Some(x), Some(y)) => differences(&format!("{at}/{key}"), x, y, found),
                    _ => found.push(format!("{at}/{key}: python {x:?}, rust {y:?}")),
                }
            }
        }
        (Json::Array(a), Json::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                differences(&format!("{at}/{i}"), x, y, found);
            }
        }
        (a, b) if a != b => found.push(format!("{at}: python {a}, rust {b}")),
        _ => {}
    }
}

/// The members of a tar: name, type and the text of a file.
fn members(bytes: &[u8]) -> Json {
    let mut archive = tar::Archive::new(bytes);
    let mut members = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().display().to_string();
        let mut member = json!({"name": name});
        if entry.header().entry_type().is_dir() {
            member["type"] = "dir".into();
        } else {
            member["type"] = "file".into();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
            member["text"] = text.into();
        }
        members.push(member);
    }
    Json::Array(members)
}

/// The operation of the document a request is answered by, as `FastAPI` routes
/// it: the paths in their order, a literal segment before a parameter, the last
/// parameter `{file}` of a module taking the rest of the path.
fn operation<'a>(document: &'a Json, method: &str, path: &str) -> Option<(&'a str, &'a Json)> {
    let segments: Vec<&str> = path
        .split('?')
        .next()?
        .trim_matches('/')
        .split('/')
        .collect();
    let mut best: Option<(usize, &str, &Json)> = None;
    for (template, operations) in document["paths"].as_object()? {
        let Some(op) = operations.get(method.to_lowercase()) else {
            continue;
        };
        let parts: Vec<&str> = template.trim_matches('/').split('/').collect();
        let rest = parts.last() == Some(&"{file}");
        let fits = if rest {
            segments.len() >= parts.len()
        } else {
            segments.len() == parts.len()
        };
        if !fits {
            continue;
        }
        let mut literal = 0;
        let matched = parts.iter().zip(&segments).all(|(p, s)| {
            if p.starts_with('{') {
                true
            } else {
                literal += 1;
                p == s
            }
        });
        if matched && best.is_none_or(|(l, _, _)| literal > l) {
            best = Some((literal, template.as_str(), op));
        }
    }
    best.map(|(_, t, op)| (t, op))
}

/// The schema of a refusal of the service, `{"detail": <text>}` of an
/// `HTTPException`, which the document does not list (its 422 is the one of a
/// refusal of the validation of `FastAPI`).
fn refusal_schema() -> Json {
    json!({
        "type": "object",
        "properties": {"detail": {"type": "string"}},
        "required": ["detail"],
        "additionalProperties": false
    })
}

/// The errors of an answer against the response schema of the document for its
/// route and status.
fn schema_errors(document: &Json, method: &str, path: &str, answer: &Json) -> Vec<String> {
    let Some((template, op)) = operation(document, method, path) else {
        return Vec::new(); // a route of no operation: 404 or 405, checked as recorded
    };
    let status = answer["status"].as_u64().unwrap().to_string();
    let response = &op["responses"][&status];
    let refusal = answer["json"]["detail"].is_string();
    let schema = if refusal && (status == "422" || response.is_null()) {
        refusal_schema()
    } else if response.is_null() {
        if answer["status"].as_u64().unwrap() == 401 {
            refusal_schema()
        } else {
            return vec![format!(
                "{method} {template}: status {status} is not in the document"
            )];
        }
    } else {
        let content = &response["content"];
        let Some((kind, media)) = content.as_object().and_then(|c| c.iter().next()) else {
            return if answer.get("json").is_some() || answer.get("text").is_some() {
                vec![format!(
                    "{method} {template} {status}: a body the document has none of"
                )]
            } else {
                Vec::new()
            };
        };
        let actual = answer["headers"]["content-type"].as_str().unwrap_or("");
        if !actual.starts_with(kind.as_str()) && kind != "application/json" {
            return vec![format!(
                "{method} {template} {status}: {actual}, the document has {kind}"
            )];
        }
        media["schema"].clone()
    };
    let body = if let Some(json) = answer.get("json") {
        json.clone()
    } else if let Some(text) = answer.get("text") {
        text.clone()
    } else {
        return Vec::new(); // an event stream, an archive or an empty body
    };
    let mut root = json!({"components": document["components"].clone()});
    root["allOf"] = json!([schema]);
    let validator = jsonschema::draft202012::new(&root)
        .unwrap_or_else(|e| panic!("{method} {template}: the schema is invalid: {e}"));
    validator
        .iter_errors(&body)
        .map(|e| format!("{method} {template} {status}: {e} at {}", e.instance_path()))
        .collect()
}

/// Replay a recording; the differences and the schema errors, empty when none.
async fn replay(recording: &Json, document: &Json) -> (Vec<String>, usize) {
    let mut replay = Replay::new(&recording["service"]);
    let mut problems = Vec::new();
    let steps = recording["steps"].as_array().unwrap();
    let mut answers: Vec<Option<Json>> = vec![None; steps.len()];
    let mut exchanges = 0;
    for (index, step) in steps.iter().enumerate() {
        if step.get("action").is_some() {
            replay.act(step);
            continue;
        }
        if let Some(name) = step["join"].as_str() {
            let (at, handle) = replay.background.remove(name).unwrap();
            let response = handle.await.unwrap();
            answers[at] = Some(replay.answer(response).await);
            replay.settle();
            continue;
        }
        let sent = &step["request"];
        if sent["method"] == "POST" && sent["path"] == "/runs" {
            replay.new_second().await;
        }
        let request = replay.request(sent);
        let app = replay.app.clone();
        if let Some(name) = step["background"].as_str() {
            let handle = tokio::spawn(async move { app.oneshot(request).await.unwrap() });
            replay.background.insert(name.to_owned(), (index, handle));
            // the request reaches the service before the next one
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        let response = app.oneshot(request).await.unwrap();
        answers[index] = Some(replay.answer(response).await);
        replay.settle();
    }
    for (index, step) in steps.iter().enumerate() {
        let Some(answer) = &answers[index] else {
            continue;
        };
        exchanges += 1;
        let sent = &step["request"];
        let (method, path) = (
            sent["method"].as_str().unwrap(),
            sent["path"].as_str().unwrap(),
        );
        let mut expected = serde_json::Map::new();
        for key in ["status", "headers", "json", "text", "events", "archive"] {
            if let Some(value) = step.get(key) {
                expected.insert(key.to_owned(), by_design(value));
            }
        }
        let expected = Json::Object(expected);
        if &expected != answer {
            let mut found = Vec::new();
            differences("", &expected, answer, &mut found);
            let mut text = format!(
                "{} step {index}: {method} {path}\n  {}",
                recording["scenario"].as_str().unwrap(),
                found.join("\n  ")
            );
            text.truncate(4000);
            problems.push(text);
        }
        for error in schema_errors(document, method, path, answer) {
            problems.push(format!(
                "{} step {index}: {error}",
                recording["scenario"].as_str().unwrap()
            ));
        }
    }
    (problems, exchanges)
}

fn recordings() -> Vec<Json> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(data())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "no recordings: the recordings of the python service of simrun 0.5 are fixtures"
    );
    files
        .iter()
        .map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rust_service_answers_the_exchanges_of_the_python_service() {
    let document = openapi();
    let mut problems = Vec::new();
    let mut exchanges = 0;
    for recording in recordings() {
        let (found, count) = replay(&recording, &document).await;
        problems.extend(found);
        exchanges += count;
    }
    let mut report = String::new();
    for problem in problems.iter().take(40) {
        let _ = writeln!(report, "{problem}\n");
    }
    assert!(
        problems.is_empty(),
        "{} of {exchanges} exchanges differ:\n{report}",
        problems.len()
    );
}

#[test]
fn the_routes_are_the_paths_and_methods_of_the_document() {
    let document = openapi();
    let documented: BTreeSet<(String, String)> = document["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, ops)| {
            ops.as_object()
                .unwrap()
                .keys()
                .map(|m| (path.clone(), m.to_uppercase()))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut served = BTreeSet::new();
    for (path, method) in route_table() {
        if documented.contains(&(path.clone(), method.to_owned())) {
            served.insert((path, method.to_owned()));
            continue;
        }
        // a literal path the document serves with a template, as `/runs/import`
        // of a GET serves `/runs/{run_id}`
        let (template, _) = operation(&document, method, &path)
            .unwrap_or_else(|| panic!("{method} {path} is not in the document"));
        assert_ne!(template, path);
        served.insert((template.to_owned(), method.to_owned()));
    }
    let missing: Vec<_> = documented.difference(&served).collect();
    assert!(missing.is_empty(), "the router does not serve {missing:?}");
}

/// The operations the python service never answers with a success: no python
/// task type has a module of a `wasm` implementation (the tests of `api/tests.rs`
/// serve one).
const NO_SUCCESS: [(&str, &str); 1] = [("GET", "/task-types/{name}/modules/{file}")];

#[test]
fn every_operation_of_the_document_is_recorded() {
    let document = openapi();
    let mut recorded = BTreeSet::new();
    for recording in recordings() {
        for step in recording["steps"].as_array().unwrap() {
            let sent = &step["request"];
            let (Some(method), Some(path)) = (sent["method"].as_str(), sent["path"].as_str())
            else {
                continue;
            };
            let status = step["status"].as_u64().unwrap();
            if let Some((template, _)) = operation(&document, method, path) {
                recorded.insert((template.to_owned(), method.to_owned(), status < 300));
            }
        }
    }
    for (path, ops) in document["paths"].as_object().unwrap() {
        for method in ops.as_object().unwrap().keys() {
            let method = method.to_uppercase();
            for success in [true, false] {
                if success && NO_SUCCESS.contains(&(method.as_str(), path.as_str())) {
                    continue;
                }
                assert!(
                    recorded.contains(&(path.clone(), method.clone(), success)),
                    "no {} of {method} {path} is recorded",
                    if success { "success" } else { "refusal" }
                );
            }
        }
    }
}

#[test]
fn the_schemas_of_the_document_refuse_a_wrong_answer() {
    let document = openapi();
    let summary = |state: &str| {
        json!({"status": 200, "headers": {"content-type": "application/json"}, "json": {
            "id": "r", "state": state, "group": null, "submitted_by": "mk", "agent": null,
            "priority": "owner", "tasks": {}, "created": "2026-11-29T10:00:00Z",
            "finished": null, "message": null}})
    };
    assert_eq!(
        schema_errors(&document, "GET", "/runs/r/wait", &summary("queued")),
        Vec::<String>::new()
    );
    let wrong = schema_errors(&document, "GET", "/runs/r/wait?timeout=1", &summary("nope"));
    assert_eq!(wrong.len(), 1, "{wrong:?}");
    assert!(
        wrong[0].contains("GET /runs/{run_id}/wait 200"),
        "{wrong:?}"
    );
    let refusal = json!({"status": 404, "json": {"detail": "unknown run 'r'"}});
    assert_eq!(
        schema_errors(&document, "GET", "/runs/r", &refusal),
        Vec::<String>::new()
    );
    let undocumented = json!({"status": 418, "json": {"x": 1}});
    assert_eq!(
        schema_errors(&document, "GET", "/runs/r", &undocumented).len(),
        1
    );
    let (template, _) = operation(&document, "GET", "/task-types/a/modules/b/c.wasm").unwrap();
    assert_eq!(template, "/task-types/{name}/modules/{file}");
    assert_eq!(
        operation(&document, "GET", "/runs/import").unwrap().0,
        "/runs/{run_id}"
    );
    assert_eq!(
        operation(&document, "POST", "/runs/import").unwrap().0,
        "/runs/import"
    );
}
