//! The routes on the fake engine, ported from `tests/service/test_api.py`,
//! `test_web_api.py`, `test_editor_api.py`, `test_edits.py` and
//! `test_events.py` as far as they concern the local service.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value as Json, json};
use simrun_core::config::ClusterConfig;
use simrun_core::store::RunState;
use tower::ServiceExt;

use super::fake::FakeEngine;
use super::{Service, router};
use crate::engine::Engine;
use crate::settings::ServiceSettings;
use crate::task_types::TaskTypes;

const MK: &str = "token-mk";
const BOT: &str = "token-bot";
const JO: &str = "token-jo";

struct Fixture {
    dir: tempfile::TempDir,
    engine: Arc<FakeEngine>,
    app: Router,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens.yaml");
    std::fs::write(
        &tokens,
        format!("{MK}: {{name: mk, kind: person}}\n{BOT}: {{name: bot, kind: agent, owner: mk}}\n{JO}: {{name: jo, kind: person}}\n"),
    )
    .unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let mut settings = ServiceSettings::new(
        store.clone(),
        dir.path().join("db.sqlite"),
        tokens,
        "mk",
        ClusterConfig::with_registry("local"),
    );
    settings.events_poll_s = 0.05;
    settings.events_max_s = 0.3;
    let engine = Arc::new(FakeEngine::new(&store));
    let service = Service::new(settings, engine.clone(), Arc::new(TaskTypes::builtin())).unwrap();
    Fixture {
        dir,
        engine,
        app: router(Arc::new(service)),
    }
}

struct Answer {
    status: StatusCode,
    bytes: Vec<u8>,
    content_type: String,
}

impl Answer {
    fn json(&self) -> Json {
        serde_json::from_slice(&self.bytes)
            .unwrap_or_else(|_| panic!("no JSON: {}", String::from_utf8_lossy(&self.bytes)))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

impl Fixture {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Json>,
        token: Option<&str>,
    ) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(json) => {
                request = request.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&json).unwrap())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        Answer {
            status,
            bytes,
            content_type,
        }
    }

    async fn get(&self, path: &str) -> Answer {
        self.call("GET", path, None, Some(MK)).await
    }

    async fn post(&self, path: &str, body: Json) -> Answer {
        self.call("POST", path, Some(body), Some(MK)).await
    }

    async fn submit(&self, workflow: Json) -> String {
        let answer = self.post("/runs", json!({"workflow": workflow})).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text());
        answer.json()["id"].as_str().unwrap().to_owned()
    }
}

fn squares(n: i64) -> Json {
    json!({"name": "sq", "tasks": [{"id": "squares", "type": "demo.squares", "settings": {"n": n}}]})
}

#[tokio::test]
async fn every_route_needs_a_token_and_unknown_routes_are_404() {
    let f = fixture();
    let refused = f.call("GET", "/runs", None, None).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        refused.json(),
        json!({"detail": "a valid bearer token is required"})
    );
    assert_eq!(
        f.call("GET", "/me", None, Some("nope")).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(f.get("/docs").await.json(), json!({"detail": "Not Found"}));
    assert_eq!(f.get("/openapi.json").await.status, StatusCode::NOT_FOUND);
    let wrong = f.call("PUT", "/runs", None, Some(MK)).await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong.json(), json!({"detail": "Method Not Allowed"}));
    assert_eq!(
        f.get("/me").await.json(),
        json!({"name": "mk", "kind": "person", "owner": "mk"})
    );
    assert_eq!(
        f.call("GET", "/me", None, Some(BOT)).await.json(),
        json!({"name": "bot", "kind": "agent", "owner": "mk"})
    );
}

#[tokio::test]
async fn validate_types_and_settings() {
    let f = fixture();
    let ok = f.post("/validate", squares(3)).await.json();
    assert_eq!(ok, json!({"ok": true, "errors": []}));
    let bad = f
        .post("/validate", json!({"name": "w", "tasks": [{"id": "a", "type": "demo.squares", "settings": {"n": 1, "m": 2}}, {"id": "b", "type": "nope"}]}))
        .await
        .json();
    assert_eq!(
        bad,
        json!({"ok": false, "errors": ["task 'a': unknown setting 'm'", "task 'b': unknown task type 'nope'"]})
    );
    let structure = f.post("/validate", json!({"tasks": "x"})).await.json();
    assert_eq!(structure["ok"], false);
    let not_a_dict = f.post("/validate", json!([1])).await;
    assert_eq!(not_a_dict.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(not_a_dict.json()["detail"][0]["type"], "dict_type");
}

#[tokio::test]
async fn task_types_manifests_and_yaml() {
    let f = fixture();
    let views = f.get("/task-types").await.json();
    let names: Vec<&str> = views
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["command", "demo.squares"]);
    assert_eq!(views[1]["has_plan"], false);
    let manifests = f.get("/task-types/manifests").await.json();
    assert_eq!(manifests[1]["format"], "simrun.task-type/1");
    let yaml = f.post("/workflows/yaml", squares(2)).await;
    assert_eq!(yaml.content_type, "text/plain; charset=utf-8");
    assert_eq!(
        yaml.text(),
        "name: sq\ntasks:\n  - id: squares\n    type: demo.squares\n    settings:\n      n: 2\n"
    );
    let refused = f.post("/workflows/yaml", json!({"name": 1})).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused.json()["detail"][0]["loc"], json!(["body", "name"]));
}

#[tokio::test]
async fn a_submission_writes_the_record_the_settings_and_the_provenance() {
    let f = fixture();
    let id = f.submit(squares(4)).await;
    assert_eq!(
        *f.engine.submitted.lock().unwrap(),
        std::slice::from_ref(&id)
    );
    let record = f.get(&format!("/runs/{id}")).await.json();
    assert_eq!(record["state"], "queued");
    assert_eq!(record["submitted_by"], "mk");
    assert_eq!(record["priority"], "owner");
    assert_eq!(record["backend_name"], format!("simrun-{id}"));
    // the name of the backend of the service, `NullBackend`
    assert_eq!(record["backend"], "null");
    assert_eq!(record["plans"]["squares"]["pods"], 1);
    assert_eq!(record["plans"]["squares"]["units"], 4);
    let task = f
        .dir
        .path()
        .join("store/runs")
        .join(&id)
        .join("tasks/squares");
    assert_eq!(
        std::fs::read_to_string(task.join("settings.json")).unwrap(),
        "{\n  \"n\": 4\n}"
    );
    assert_eq!(
        std::fs::read_to_string(task.join("provenance.json")).unwrap(),
        "[]"
    );
    let agent = f
        .call(
            "POST",
            "/runs",
            Some(json!({"workflow": squares(1)})),
            Some(BOT),
        )
        .await
        .json();
    assert_eq!(agent["agent"], "bot");
    assert_eq!(agent["priority"], "owner");
    let other = f
        .call(
            "POST",
            "/runs",
            Some(json!({"workflow": squares(1), "group": "g"})),
            Some(JO),
        )
        .await
        .json();
    assert_eq!(other["priority"], "standard");
    let listed = f.get("/runs?group=g").await.json();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(
        f.get("/runs?state=queued")
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let bad = f.get("/runs?state=x").await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad.json()["detail"][0]["loc"], json!(["query", "state"]));
}

#[tokio::test]
async fn refusals_of_a_submission() {
    let f = fixture();
    let invalid = f
        .post(
            "/runs",
            json!({"workflow": {"name": "w", "tasks": [{"id": "a", "type": "nope"}]}}),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        invalid.json(),
        json!({"detail": "task 'a': unknown task type 'nope'"})
    );
    let units = f.post("/runs", json!({"workflow": squares(-1)})).await;
    assert_eq!(
        units.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        units.text()
    );
    let reserve = f
        .post("/runs", json!({"workflow": squares(1), "reserve": "other"}))
        .await;
    assert_eq!(
        reserve.json(),
        json!({"detail": "unknown node 'other' to reserve"})
    );
    let snapshot = f
        .post(
            "/runs",
            json!({"workflow": squares(1), "sources": [{"name": "m", "branch": null, "commit": "c", "dirty": false, "changed_files": [], "diff_sha256": "d", "snapshot": "snapshots/m/x", "patch": null}]}),
        )
        .await;
    assert_eq!(snapshot.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        snapshot.json()["detail"]
            .as_str()
            .unwrap()
            .contains("is not in the store of the service")
    );
    let escape = f
        .post(
            "/runs",
            json!({"workflow": squares(1), "sources": [{"name": "m", "branch": null, "commit": "c", "dirty": false, "changed_files": [], "diff_sha256": "d", "snapshot": "../x", "patch": null}]}),
        )
        .await;
    assert_eq!(
        escape.json(),
        json!({"detail": "source 'm': '../x' is not relative to the store"})
    );
    let body = f.post("/runs", json!({"sources": 1})).await.json();
    let locs: Vec<&Json> = body["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["loc"])
        .collect();
    assert_eq!(
        locs,
        [&json!(["body", "workflow"]), &json!(["body", "sources"])]
    );
    let decode = f.call("POST", "/runs", None, Some(MK)).await;
    assert_eq!(decode.json()["detail"][0]["type"], "missing");
    let no_token_bad_json = Request::builder()
        .method("POST")
        .uri("/runs")
        .body(Body::from("{x"))
        .unwrap();
    let response = f.app.clone().oneshot(no_token_bad_json).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn estimate_and_its_context() {
    let f = fixture();
    let estimate = f
        .post("/estimate", json!({"workflow": squares(10)}))
        .await
        .json();
    assert_eq!(estimate["squares"]["plan"]["units"], 10);
    assert_eq!(estimate["squares"]["seconds"], Json::Null);
    assert_eq!(estimate["squares"]["resources"]["source"], "plugin hint");
    let context = f.post("/estimate/context", json!({})).await.json();
    assert_eq!(context["priority"], "owner");
    assert_eq!(context["extra_workers"], false);
    assert_eq!(context["nodes"][0]["name"], "machine");
    assert_eq!(context["model"], "");
}

#[tokio::test]
async fn wait_progress_outputs_and_files() {
    let f = fixture();
    let id = f.submit(squares(3)).await;
    let started = std::time::Instant::now();
    let waited = f.get(&format!("/runs/{id}/wait?timeout=0.3")).await.json();
    assert_eq!(waited["state"], "queued");
    assert!(started.elapsed().as_secs_f64() >= 0.25);
    assert_eq!(
        f.get(&format!("/runs/{id}/wait?timeout=301")).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let task = f
        .dir
        .path()
        .join("store/runs")
        .join(&id)
        .join("tasks/squares");
    std::fs::create_dir_all(task.join("out/sub")).unwrap();
    std::fs::write(task.join("out/sub/b.txt"), "bb").unwrap();
    std::fs::write(task.join("out/a.json"), "{}").unwrap();
    std::fs::write(task.join("out/.simrun-merged"), "").unwrap();
    std::fs::write(task.join("progress.jsonl"), "{\"event\": \"unit_done\", \"worker\": \"w0\", \"unit\": 0}\n{\"event\": \"unit_done\", \"worker\": \"w0\", \"unit\": 1}\n").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", task.join("out/escape")).unwrap();
    let progress = f.get(&format!("/runs/{id}/progress")).await.json();
    assert_eq!(progress["squares"]["counts"], Json::Null);
    assert_eq!(progress["squares"]["first"]["unit"], 0);
    assert_eq!(progress["squares"]["last"]["unit"], 1);
    // a link is listed by its target, as `Path.is_file` and `stat` follow it
    let outputs = f.get(&format!("/runs/{id}/outputs/squares")).await.json();
    let listed: Vec<&str> = outputs
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    let out = format!("runs/{id}/tasks/squares/out");
    assert_eq!(
        listed,
        [
            format!("{out}/a.json"),
            format!("{out}/escape"),
            format!("{out}/sub/b.txt")
        ]
    );
    assert_eq!(outputs[0]["bytes"], 2);
    let file = f
        .get(&format!("/runs/{id}/outputs/squares/file?path=sub/b.txt"))
        .await;
    assert_eq!(
        (file.status, file.text()),
        (StatusCode::OK, "bb".to_owned())
    );
    for path in ["../settings.json", "escape", ".simrun-merged", "none"] {
        let refused = f
            .get(&format!("/runs/{id}/outputs/squares/file?path={path}"))
            .await;
        assert_eq!(
            refused.json(),
            json!({"detail": format!("no output file '{path}'")}),
            "{path}"
        );
    }
    assert_eq!(
        f.get(&format!("/runs/{id}/outputs/squares/file"))
            .await
            .json()["detail"][0]["loc"],
        json!(["query", "path"])
    );
    let archive = f.get(&format!("/runs/{id}/outputs/squares/archive")).await;
    assert_eq!(archive.content_type, "application/x-tar");
    let mut tar = tar::Archive::new(&archive.bytes[..]);
    let names: Vec<String> = tar
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["a.json", "sub/b.txt"]);
    assert_eq!(
        f.get(&format!("/runs/{id}/outputs/nope")).await.json(),
        json!({"detail": format!("run {id} has no task 'nope'")})
    );
    assert_eq!(
        f.get("/runs/nope").await.json(),
        json!({"detail": "unknown run 'nope'"})
    );
    let workers = f
        .get(&format!("/runs/{id}/tasks/squares/workers"))
        .await
        .json();
    assert_eq!(workers, json!([]));
}

#[tokio::test]
async fn logs_kept_or_of_the_backend() {
    let f = fixture();
    let id = f.submit(squares(1)).await;
    f.engine
        .backend
        .logs
        .lock()
        .unwrap()
        .push(simrun_core::backend::PodLog {
            node: "squares-w0".into(),
            pod: "pod-1".into(),
            text: "live\n".into(),
            done: false,
        });
    let live = f.get(&format!("/runs/{id}/logs/squares")).await;
    assert_eq!(live.text(), "==> squares-w0 (pod-1) <==\nlive\n");
    let task = f
        .dir
        .path()
        .join("store/runs")
        .join(&id)
        .join("tasks/squares/logs");
    std::fs::create_dir_all(&task).unwrap();
    std::fs::write(task.join("kept.log"), "kept\n").unwrap();
    assert_eq!(
        f.get(&format!("/runs/{id}/logs/squares?tail_lines=0"))
            .await
            .text(),
        "==> squares-w0 (p) <==\nkept\n"
    );
    assert_eq!(
        f.get(&format!("/runs/{id}/logs/squares?tail_lines=-1"))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    f.engine.change(&id, |r| r.backend_name = None);
    std::fs::remove_file(task.join("kept.log")).unwrap();
    assert_eq!(
        f.get(&format!("/runs/{id}/logs/squares")).await.json(),
        json!({"detail": format!("run {id} has no workflow")})
    );
}

#[tokio::test]
async fn cancel_delete_cleanup_usage_and_compare() {
    let f = fixture();
    let id = f.submit(squares(1)).await;
    let refused = f
        .call("DELETE", &format!("/runs/{id}"), None, Some(MK))
        .await;
    assert_eq!(
        refused.json(),
        json!({"detail": format!("run {id} is queued, not ended")})
    );
    assert_eq!(
        f.post(&format!("/runs/{id}/cancel"), json!({}))
            .await
            .json()["state"],
        "cancelled"
    );
    assert_eq!(
        f.post(&format!("/runs/{id}/cancel"), json!({}))
            .await
            .status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.post("/runs/nope/cancel", json!({})).await.json(),
        json!({"detail": "unknown run 'nope'"})
    );
    let summary = f
        .dir
        .path()
        .join("store/runs")
        .join(&id)
        .join("tasks/squares/out");
    std::fs::create_dir_all(&summary).unwrap();
    std::fs::write(summary.join("summary.json"), "{\"total\": 5}").unwrap();
    let table = f
        .post("/compare", json!({"runs": [id.clone()]}))
        .await
        .json();
    assert_eq!(
        table["columns"],
        json!(["run", "group", "agent", "state", "squares.total"])
    );
    assert_eq!(table["rows"][0]["squares.total"], 5);
    assert_eq!(
        f.post("/compare", json!({"runs": ["x"]})).await.json(),
        json!({"detail": "unknown run 'x'"})
    );
    let usage = f.get("/usage").await.json();
    assert!(usage["runs"][&id].as_u64().unwrap() > 0);
    assert_eq!(usage["groups"][""], usage["runs"][&id]);
    let dry = f
        .post("/cleanup", json!({"older_than_days": 0, "dry_run": true}))
        .await
        .json();
    assert_eq!(dry["runs"], json!([id.clone()]));
    assert!(f.engine.read(&id).is_ok());
    assert_eq!(
        f.post("/cleanup", json!({"older_than_days": -1}))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let deleted = f
        .call("DELETE", &format!("/runs/{id}"), None, Some(MK))
        .await
        .json();
    assert_eq!(deleted["runs"], json!([id.clone()]));
    assert!(deleted["bytes_freed"].as_u64().unwrap() > 0);
    assert_eq!(
        f.call("DELETE", &format!("/runs/{id}"), None, Some(MK))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let other = f.submit(squares(1)).await;
    f.engine.change(&other, |r| {
        r.state = RunState::Failed;
        r.finished = Some(simrun_core::time::Timestamp::now());
    });
    let cleaned = f
        .post(
            "/cleanup",
            json!({"older_than_days": 0, "failed_only": true}),
        )
        .await
        .json();
    assert_eq!(cleaned["runs"], json!([other]));
    assert_eq!(cleaned["dry_run"], false);
    assert_eq!(f.get("/runs").await.json(), json!([]));
}

#[tokio::test]
async fn servers_and_the_event_streams() {
    let f = fixture();
    let id = f.submit(squares(2)).await;
    f.engine
        .backend
        .placements
        .lock()
        .unwrap()
        .push(simrun_core::backend::Placement {
            workflow: format!("simrun-{id}"),
            dag_task: "squares-w0".into(),
            pod: "p1".into(),
            node: Some("machine".into()),
            phase: "Running".into(),
            cores: 8.0,
            memory_gb: 4.0,
            worker: Some("w0".into()),
            attempt: Some(0),
        });
    let servers = f.get("/servers").await.json();
    assert_eq!(servers[0]["pods"][0]["run_id"], id);
    assert_eq!(servers[0]["pods"][0]["task_id"], "squares");
    let workers = f
        .get(&format!("/runs/{id}/tasks/squares/workers"))
        .await
        .json();
    assert_eq!(workers[0]["state"], "running");
    assert_eq!(workers[0]["attempts"], 1);
    let events = f.get("/events").await;
    assert_eq!(events.content_type, "text/event-stream; charset=utf-8");
    let text = events.text();
    assert!(text.starts_with("event: runs\ndata: [{\"id\":"), "{text}");
    assert_eq!(
        text.matches("event: runs").count(),
        1,
        "sent once, unchanged"
    );
    assert!(text.contains("\"progress\":0.0"), "{text}");
    f.engine.change(&id, |r| {
        r.state = RunState::Succeeded;
        for state in r.tasks.values_mut() {
            *state = simrun_core::store::TaskState::Done;
        }
    });
    let run = f.get(&format!("/runs/{id}/events")).await.text();
    let names: Vec<&str> = run
        .lines()
        .filter_map(|l| l.strip_prefix("event: "))
        .collect();
    assert_eq!(names, ["run", "progress", "workers"]);
    assert_eq!(
        f.get("/runs/nope/events").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_edit_session_saves_and_runs_through_the_command() {
    let f = fixture();
    let open = f
        .post(
            "/edits",
            json!({"host": "h", "path": "/w.yaml", "workflow": squares(2), "file_sha256": "s0", "sources": [], "tree": []}),
        )
        .await;
    assert_eq!(open.status, StatusCode::CREATED);
    let session = open.json();
    let id = session["id"].as_str().unwrap().to_owned();
    assert_eq!(session["connected"], true);
    assert_eq!(f.get("/edits").await.json().as_array().unwrap().len(), 1);
    assert_eq!(
        f.call("GET", "/edits", None, Some(JO)).await.json(),
        json!([])
    );
    assert_eq!(
        f.call("GET", &format!("/edits/{id}"), None, Some(JO))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        f.call("POST", &format!("/edits/{id}/close"), None, Some(JO))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.get("/edits/nope").await.json(),
        json!({"detail": "unknown edit session nope"})
    );
    let empty = f
        .get(&format!("/edits/{id}/requests?timeout=0"))
        .await
        .json();
    assert_eq!(empty, json!([]));
    // the browser saves while the command answers
    let command = {
        let f_app = f.app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            loop {
                let request = Request::builder()
                    .uri(format!("/edits/{id}/requests?timeout=1"))
                    .header("authorization", format!("Bearer {MK}"))
                    .body(Body::empty())
                    .unwrap();
                let response = f_app.clone().oneshot(request).await.unwrap();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let requests: Json = serde_json::from_slice(&bytes).unwrap();
                if let Some(first) = requests.as_array().and_then(|r| r.first()) {
                    let rid = first["id"].as_str().unwrap();
                    assert_eq!(first["kind"], "save");
                    let result = Request::builder()
                        .method("POST")
                        .uri(format!("/edits/{id}/requests/{rid}/result"))
                        .header("authorization", format!("Bearer {MK}"))
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"ok": true, "file_sha256": "s1"}"#))
                        .unwrap();
                    let answered = f_app.clone().oneshot(result).await.unwrap();
                    assert_eq!(answered.status(), StatusCode::NO_CONTENT);
                    return;
                }
            }
        })
    };
    let saved = f
        .post(
            &format!("/edits/{id}/save"),
            json!({"workflow": squares(3), "base": "s0"}),
        )
        .await;
    command.await.unwrap();
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.text());
    assert_eq!(saved.json()["file_sha256"], "s1");
    assert_eq!(saved.json()["workflow"]["tasks"][0]["settings"]["n"], 3);
    let refusal = f
        .post(
            &format!("/edits/{id}/requests/x/result"),
            json!({"ok": false, "status": 200}),
        )
        .await;
    assert_eq!(
        refusal.json()["detail"][0]["msg"],
        "Value error, a refusal needs a 4xx or 5xx status, not 200"
    );
    assert_eq!(
        f.post(
            &format!("/edits/{id}/requests/x/result"),
            json!({"ok": true})
        )
        .await
        .json(),
        json!({"detail": "unknown request x"})
    );
    let state = f
        .call(
            "PUT",
            &format!("/edits/{id}/state"),
            Some(json!({"workflow": squares(5), "file_sha256": "s2", "tree": []})),
            Some(MK),
        )
        .await
        .json();
    assert_eq!(state["file_sha256"], "s2");
    let events = f.get(&format!("/edits/{id}/events")).await.text();
    assert!(
        events.starts_with("event: edit\ndata: {\"id\":"),
        "{events}"
    );
    let closed = f
        .post(&format!("/edits/{id}/close"), json!({}))
        .await
        .json();
    assert_eq!(closed["connected"], false);
    let run = f
        .post(&format!("/edits/{id}/run"), json!({"workflow": squares(1)}))
        .await;
    assert_eq!(run.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        run.json(),
        json!({"detail": "the machine of the session is not connected"})
    );
}

#[tokio::test]
async fn snapshots_are_uploaded() {
    use sha2::Digest;
    let f = fixture();
    let digest = crate::random::hex(&sha2::Sha256::digest(b"alpha"));
    let files = json!([{"path": "a.txt", "mode": 292, "sha256": digest, "link": null}]);
    assert_eq!(
        f.post("/snapshots/model/missing", files.clone())
            .await
            .json(),
        json!(["a.txt"])
    );
    assert_eq!(
        f.post("/snapshots/.x/missing", files.clone()).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        f.post(
            "/snapshots/model/missing",
            json!([{"path": "/a", "mode": 1, "sha256": digest, "link": null}])
        )
        .await
        .json(),
        json!({"detail": "path '/a' is not a plain relative path"})
    );
    let scan = json!({"branch": "main", "commit": "0".repeat(40), "dirty": false, "changed_files": [], "patch": "", "files": files});
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, "a.txt", &b"alpha"[..])
        .unwrap();
    let archive = builder.into_inner().unwrap();
    let boundary = "XYZ";
    let mut body = Vec::new();
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"scan\"; filename=\"scan.json\"\r\nContent-Type: application/json\r\n\r\n{scan}\r\n").as_bytes());
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"files.tar\"\r\nContent-Type: application/x-tar\r\n\r\n").as_bytes());
    body.extend(&archive);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri("/snapshots/model")
        .header("authorization", format!("Bearer {MK}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let response = f.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let provenance: Json = serde_json::from_slice(&bytes).unwrap();
    assert!(
        provenance["snapshot"]
            .as_str()
            .unwrap()
            .starts_with("snapshots/model/000000000000-")
    );
    assert_eq!(provenance["path"], Json::Null);
    assert_eq!(
        f.post("/snapshots/model/missing", files).await.json(),
        json!([])
    );
    let not_multipart = f.post("/snapshots/model", json!({})).await;
    assert_eq!(
        not_multipart.json(),
        json!({"detail": "the body is not multipart/form-data"})
    );
}

#[tokio::test]
async fn the_web_app_is_served_without_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let web = dir.path().join("web");
    std::fs::create_dir_all(web.join("assets")).unwrap();
    std::fs::write(web.join("index.html"), "<p>app</p>").unwrap();
    std::fs::write(web.join("assets/a.js"), "x").unwrap();
    let tokens = dir.path().join("tokens.yaml");
    std::fs::write(&tokens, "{}\n").unwrap();
    let mut settings = ServiceSettings::new(
        dir.path().join("store"),
        dir.path().join("db"),
        tokens,
        "mk",
        ClusterConfig::with_registry("local"),
    );
    settings.web = Some(web);
    let engine = Arc::new(FakeEngine::new(&dir.path().join("store")));
    let app = router(Arc::new(
        Service::new(settings, engine, Arc::new(TaskTypes::builtin())).unwrap(),
    ));
    let get = |path: &str| {
        let app = app.clone();
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        async move { app.oneshot(request).await.unwrap() }
    };
    let index = get("/ui/").await;
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(index.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(index.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(
        index.headers()["cross-origin-embedder-policy"],
        "require-corp"
    );
    assert_eq!(
        get("/ui/assets/a.js").await.headers()["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(get("/ui").await.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(get("/ui/none").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        get("/ui/../tokens.yaml").await.status(),
        StatusCode::NOT_FOUND
    );
}

// the browser backend: the backends, the modules of the task types, the import

const RUN: &str = "20261129-100000-abc123";

impl Fixture {
    async fn send(&self, path: &str, body: Vec<u8>, content_type: &str, token: &str) -> Answer {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        Answer {
            status,
            bytes,
            content_type: String::new(),
        }
    }

    async fn import(&self, archive: Vec<u8>) -> Answer {
        self.send("/runs/import", archive, "application/x-tar", MK)
            .await
    }

    fn runs_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("store/runs")
    }
}

/// The files of a run of `demo.squares` of three units as the browser writes
/// it.
fn browser_run(run_id: &str) -> Vec<(String, Vec<u8>)> {
    let shape = json!({"cores": 1, "memory_gb": 1, "processes": 1, "per_worker_gb": 0.5,
        "retry_memory_gb": 1, "retry_per_worker_gb": 0.5, "scratch_gb": 0, "gpus": 0});
    let record = json!({
        "id": run_id, "submitted_by": "browser", "owner": "browser", "agent": null,
        "priority": "standard", "group": "browser", "workflow": squares(3), "sources": [],
        "image": null, "reserve": null, "state": "succeeded", "tasks": {"squares": "done"},
        "plans": {"squares": {"task_id": "squares", "pods": 1, "shape": shape,
            "base_priority": "simrun-standard", "extra_priority": "simrun-standard",
            "units": 3, "coordinator_merges": true}},
        "backend_name": "browser-1", "created": "2026-11-29T10:00:00Z",
        "finished": "2026-11-29T10:00:02Z", "message": null, "built": "2026-11-29T10:00:00Z",
        "oom_kills": {}, "merge_pending": {}, "pending_release": null, "pending_cancel": false,
        "pending_logs": true, "local_commands": null, "backend": "browser", "unknown": 1,
    });
    let task = "tasks/squares";
    let mut files = vec![
        ("run.json".to_owned(), record.to_string().into_bytes()),
        (format!("{task}/settings.json"), b"{\"n\": 3}".to_vec()),
        (format!("{task}/provenance.json"), b"[]".to_vec()),
    ];
    for i in 0..3 {
        files.push((
            format!("{task}/out/squares/{i}.json"),
            json!({"i": i, "square": i * i}).to_string().into_bytes(),
        ));
    }
    files.push((
        format!("{task}/out/summary.json"),
        b"{\"sum\": 5, \"n\": 3}".to_vec(),
    ));
    files.push((format!("{task}/units/size"), b"3".to_vec()));
    for i in 0..3 {
        files.push((format!("{task}/units/done/{i}"), Vec::new()));
    }
    let report = json!({"worker": "squares-w0", "node": "browser", "processes": 1,
        "units_done": [0, 1, 2], "seconds": 0.5, "unit_seconds": 0.25});
    files.push((
        format!("{task}/workers/squares-w0-0.json"),
        report.to_string().into_bytes(),
    ));
    let index =
        json!([{"node": "squares-w0", "pod": "browser-squares-w0-0", "file": "squares-w0-0.log"}]);
    files.push((
        format!("{task}/logs/index.json"),
        index.to_string().into_bytes(),
    ));
    files.push((
        format!("{task}/logs/squares-w0-0.log"),
        b"unit 0 done\n".to_vec(),
    ));
    let mut lines = String::new();
    for i in 0..3 {
        let line = json!({"time": "2026-11-29T10:00:01+00:00", "worker": "squares-w0",
            "event": "unit_done", "unit": i});
        lines.push_str(&line.to_string());
        lines.push('\n');
    }
    files.push((format!("{task}/progress.jsonl"), lines.into_bytes()));
    files
}

/// An uncompressed tar of directories, files and symbolic links.
fn archive(dirs: &[&str], files: &[(String, Vec<u8>)], links: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for dir in dirs {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        builder
            .append_data(&mut header, dir, std::io::empty())
            .unwrap();
    }
    for (name, content) in files {
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        builder
            .append_data(&mut header, name, content.as_slice())
            .unwrap();
    }
    for (name, target) in links {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder.append_link(&mut header, name, target).unwrap();
    }
    builder.into_inner().unwrap()
}

const DIRS: &[&str] = &[
    "tasks/squares/units/pending/",
    "tasks/squares/units/claimed/",
];

fn with(files: &[(String, Vec<u8>)], name: &str, content: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut files = files.to_vec();
    files.push((name.to_owned(), content.to_vec()));
    files
}

fn changed(change: &Json) -> Vec<(String, Vec<u8>)> {
    let mut files = browser_run(RUN);
    let mut record: Json = serde_json::from_slice(&files[0].1).unwrap();
    for (k, v) in change.as_object().unwrap() {
        record[k] = v.clone();
    }
    files[0].1 = record.to_string().into_bytes();
    files
}

#[tokio::test]
async fn the_backends_of_the_service() {
    let f = fixture();
    assert_eq!(
        f.get("/backends").await.json(),
        json!([{"name": "null", "kind": "local"}])
    );
    assert_eq!(
        f.call("GET", "/backends", None, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    let fake = crate::testing::FakeBackend::default();
    assert_eq!(
        serde_json::to_value(simrun_core::backend::Backend::view(&fake)).unwrap(),
        json!({"name": "fake", "kind": "cluster"})
    );
    fake.set_kind(simrun_core::backend::BackendKind::Local);
    assert_eq!(
        simrun_core::backend::Backend::kind(&fake),
        simrun_core::backend::BackendKind::Local
    );
}

#[tokio::test]
async fn the_modules_of_the_wasm_task_types() {
    let types_dir = tempfile::tempdir().unwrap();
    let mut manifest: Json = serde_json::from_str(simrun_core::manifest::BUILTIN[1]).unwrap();
    manifest["name"] = json!("test.wasm");
    manifest["implementations"] = json!([
        {"kind": "wasm", "module": "dir/m.wasm", "abi": "simrun.unit/1", "ops": ["count_units", "setup", "unit", "merge"]},
        {"kind": "wasm", "module": "../up.wasm", "abi": "simrun.unit/1", "ops": ["count_units", "setup", "unit", "merge"]},
        {"kind": "wasm", "module": "https://example.org/m.wasm", "abi": "simrun.unit/1", "ops": ["count_units", "setup", "unit", "merge"]},
    ]);
    std::fs::write(
        types_dir.path().join("test.wasm.json"),
        manifest.to_string(),
    )
    .unwrap();
    std::fs::create_dir(types_dir.path().join("dir")).unwrap();
    std::fs::write(types_dir.path().join("dir/m.wasm"), b"\0asm\x01\0\0\0").unwrap();
    std::fs::write(types_dir.path().join("dir/other.wasm"), b"x").unwrap();
    let types = TaskTypes::discover(&[types_dir.path().to_path_buf()], None, None).unwrap();
    let mut f = fixture();
    let settings = ServiceSettings::new(
        f.dir.path().join("store"),
        f.dir.path().join("db.sqlite"),
        f.dir.path().join("tokens.yaml"),
        "mk",
        ClusterConfig::with_registry("local"),
    );
    let service = Service::new(settings, f.engine.clone(), Arc::new(types)).unwrap();
    f.app = router(Arc::new(service));
    let module = f.get("/task-types/test.wasm/modules/dir/m.wasm").await;
    assert_eq!(module.status, StatusCode::OK);
    assert_eq!(module.content_type, "application/wasm");
    assert_eq!(module.bytes, b"\0asm\x01\0\0\0");
    for (name, file) in [
        ("test.wasm", "dir/other.wasm"),
        ("test.wasm", "../up.wasm"),
        ("demo.squares", "m.wasm"),
        ("nope", "dir/m.wasm"),
    ] {
        let refused = f.get(&format!("/task-types/{name}/modules/{file}")).await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{file}");
        assert_eq!(
            refused.json(),
            json!({"detail": format!("task type '{name}' has no module '{file}'")})
        );
    }
    let url = f
        .get("/task-types/test.wasm/modules/https:%2F%2Fexample.org%2Fm.wasm")
        .await;
    assert_eq!(
        url.json(),
        json!({"detail": "task type 'test.wasm' has no module 'https://example.org/m.wasm'"})
    );
    let encoded = f.get("/task-types/test.wasm/modules/dir%2Fm.wasm").await;
    assert_eq!(encoded.status, StatusCode::OK);
    assert_eq!(
        f.call(
            "GET",
            "/task-types/test.wasm/modules/dir/m.wasm",
            None,
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );
    std::fs::remove_file(types_dir.path().join("dir/m.wasm")).unwrap();
    let gone = f.get("/task-types/test.wasm/modules/dir/m.wasm").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_run_of_the_browser_is_imported() {
    let f = fixture();
    let answer = f
        .send(
            "/runs/import",
            archive(DIRS, &browser_run(RUN), &[]),
            "application/x-tar",
            BOT,
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text());
    let summary = answer.json();
    assert_eq!(summary["id"], RUN);
    assert_eq!(summary["state"], "succeeded");
    assert_eq!(summary["submitted_by"], "bot");
    assert_eq!(summary["agent"], "bot");
    assert_eq!(summary["priority"], "owner");
    let record = f.get(&format!("/runs/{RUN}")).await.json();
    assert_eq!(record["owner"], "mk");
    assert_eq!(record["backend_name"], Json::Null);
    assert_eq!(record["backend"], "browser");
    assert_eq!(record["pending_logs"], false);
    assert_eq!(record["group"], "browser");
    assert!(record.get("unknown").is_none());
    let written: Json =
        serde_json::from_slice(&std::fs::read(f.runs_dir().join(RUN).join("run.json")).unwrap())
            .unwrap();
    assert_eq!(written, record);
    let hidden: Vec<_> = std::fs::read_dir(f.runs_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(hidden.is_empty());
    let runs = f.get("/runs").await.json();
    assert_eq!(runs[0]["id"], RUN);
    // the list marks the run as one of a browser
    assert_eq!(runs[0]["backend"], "browser");
    let outputs = f.get(&format!("/runs/{RUN}/outputs/squares")).await.json();
    assert_eq!(outputs.as_array().unwrap().len(), 4);
    assert_eq!(
        outputs[3]["path"],
        format!("runs/{RUN}/tasks/squares/out/summary.json")
    );
    let progress = f.get(&format!("/runs/{RUN}/progress")).await.json();
    assert_eq!(
        progress["squares"]["counts"],
        json!({"pending": 0, "claimed": 0, "done": 3, "total": 3})
    );
    let workers = f
        .get(&format!("/runs/{RUN}/tasks/squares/workers"))
        .await
        .json();
    assert_eq!(workers[0]["worker"], "squares-w0");
    assert_eq!(workers[0]["units_done"], 3);
    assert_eq!(f.engine.submitted.lock().unwrap().len(), 0);
    let again = f.import(archive(DIRS, &browser_run(RUN), &[])).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.json(), json!({"detail": format!("run {RUN} exists")}));
    // `import` is no run
    let get = f.get("/runs/import").await;
    assert_eq!(get.status, StatusCode::NOT_FOUND);
    assert_eq!(get.json(), json!({"detail": "unknown run 'import'"}));
}

#[tokio::test]
async fn an_import_keeps_the_backend_its_record_names() {
    let f = fixture();
    let mut files = browser_run(RUN);
    let mut record: Json = serde_json::from_slice(&files[0].1).unwrap();
    record["backend"] = json!("local");
    files[0].1 = record.to_string().into_bytes();
    let answer = f.import(archive(DIRS, &files, &[])).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text());
    let record = f.get(&format!("/runs/{RUN}")).await.json();
    assert_eq!(record["backend"], "local");
}

#[tokio::test]
async fn the_refusals_of_an_import() {
    let f = fixture();
    let files = browser_run(RUN);
    let good = archive(DIRS, &files, &[]);
    let refusal = |answer: Answer| {
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            answer.text()
        );
        assert!(!f.runs_dir().join(RUN).exists());
        let left: Vec<_> = std::fs::read_dir(f.runs_dir())
            .map(|d| d.flatten().collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
        answer.json()["detail"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        refusal(
            f.send("/runs/import", good.clone(), "application/json", MK)
                .await
        ),
        "the body is not application/x-tar"
    );
    for body in [Vec::new(), b"no tar".repeat(200), good[..1500].to_vec()] {
        assert_eq!(
            refusal(f.import(body).await),
            "the body is not a tar archive"
        );
    }
    let without: Vec<_> = files[1..].to_vec();
    assert_eq!(
        refusal(f.import(archive(DIRS, &without, &[])).await),
        "the archive has no run.json"
    );
    assert_eq!(
        refusal(
            f.import(archive(
                DIRS,
                &files,
                &[("tasks/squares/out/x", "/etc/passwd")]
            ))
            .await
        ),
        "member 'tasks/squares/out/x' is not a regular file or a directory"
    );
    for name in ["/run2.json", "tasks/../x", "tasks/squares/../../x"] {
        let mut raw = archive(&[], &[("placeholder".to_owned(), Vec::new())], &[]);
        // the builder refuses these names: written into the header itself
        raw[..100].fill(0);
        raw[..name.len()].copy_from_slice(name.as_bytes());
        let mut header = tar::Header::from_byte_slice(&raw[..512]).clone();
        header.set_cksum();
        raw[..512].copy_from_slice(header.as_bytes());
        assert_eq!(
            refusal(f.import(raw).await),
            format!("member '{name}' is not a relative path")
        );
    }
    assert_eq!(
        refusal(
            f.import(archive(
                DIRS,
                &with(&files, "tasks/squares/out/summary.json/x", b""),
                &[]
            ))
            .await
        ),
        "member 'tasks/squares/out/summary.json/x' clashes with another member"
    );
    for name in ["x.txt", "tasks/other/out/a", "tasks/x", "tasks/squares"] {
        let only = vec![files[0].clone(), (name.to_owned(), Vec::new())];
        assert_eq!(
            refusal(f.import(archive(&[], &only, &[])).await),
            format!(
                "member '{name}' is neither run.json nor in the directory of a task of the run"
            )
        );
    }
    let pid = "tasks/squares/logs/squares-w0-0.pid";
    assert_eq!(
        refusal(
            f.import(archive(DIRS, &with(&files, pid, b"{}"), &[]))
                .await
        ),
        format!("member '{pid}' is a pid file of a process")
    );
    let mut not_json = files.clone();
    not_json[0].1 = b"{".to_vec();
    assert_eq!(
        refusal(f.import(archive(DIRS, &not_json, &[])).await),
        "run.json is not JSON"
    );
    assert!(
        refusal(
            f.import(archive(DIRS, &changed(&json!({"state": "nope"})), &[]))
                .await
        )
        .starts_with("run.json is not a valid run record: state: Input should be")
    );
    let mut no_backend: Json = serde_json::from_slice(&files[0].1).unwrap();
    no_backend.as_object_mut().unwrap().remove("backend");
    let mut without_backend = files.clone();
    without_backend[0].1 = no_backend.to_string().into_bytes();
    assert_eq!(
        refusal(f.import(archive(DIRS, &without_backend, &[])).await),
        "run.json is not a valid run record: backend: Field required"
    );
    assert_eq!(
        refusal(
            f.import(archive(DIRS, &changed(&json!({"id": "r1"})), &[]))
                .await
        ),
        "run id 'r1' is not of the form YYYYMMDD-HHMMSS-<6 hex>"
    );
    for state in ["submitting", "queued", "running"] {
        assert_eq!(
            refusal(
                f.import(archive(DIRS, &changed(&json!({"state": state})), &[]))
                    .await
            ),
            format!("run {RUN} has not ended: it is {state}")
        );
    }
    assert_eq!(
        refusal(
            f.import(archive(DIRS, &changed(&json!({"tasks": {}})), &[]))
                .await
        ),
        format!("the tasks of run {RUN} are not the tasks of its workflow")
    );
}

#[tokio::test]
async fn an_import_is_bounded() {
    let mut f = fixture();
    let mut settings = ServiceSettings::new(
        f.dir.path().join("store"),
        f.dir.path().join("db.sqlite"),
        f.dir.path().join("tokens.yaml"),
        "mk",
        ClusterConfig::with_registry("local"),
    );
    settings.max_upload_bytes = 1000;
    let service = Service::new(settings, f.engine.clone(), Arc::new(TaskTypes::builtin())).unwrap();
    f.app = router(Arc::new(service));
    let answer = f.import(archive(DIRS, &browser_run(RUN), &[])).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        answer.json(),
        json!({"detail": "the body is larger than 1000 bytes"})
    );
}
