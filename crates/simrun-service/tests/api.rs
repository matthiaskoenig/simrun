//! The routes on the real engine (the index, the controller and the submitter) on
//! the fake backend: what `tests/service/test_api.py` checks of a run from its
//! submission to its end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value as Json, json};
use simrun_core::config::ClusterConfig;
use simrun_service::api::{Service, router};
use simrun_service::engine::Engine;
use simrun_service::settings::ServiceSettings;
use simrun_service::task_types::TaskTypes;
use simrun_service::testing::FakeBackend;
use simrun_service::wiring::ControllerEngine;
use tower::ServiceExt;

struct Fixture {
    _dir: tempfile::TempDir,
    backend: Arc<FakeBackend>,
    engine: Arc<ControllerEngine>,
    app: Router,
}

fn fixture() -> Fixture {
    fixture_with(|_, _| {})
}

/// The fixture with settings and a backend changed before the service starts.
fn fixture_with(change: impl FnOnce(&mut ServiceSettings, &FakeBackend)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens.yaml");
    std::fs::write(
        &tokens,
        "t-mk: {name: mk, kind: person}\nt-alice: {name: alice, kind: person}\n",
    )
    .unwrap();
    let mut settings = ServiceSettings::new(
        dir.path().join("store"),
        dir.path().join("db/simrun.sqlite"),
        tokens,
        "mk",
        ClusterConfig::with_registry("localhost:5000"),
    );
    let backend = Arc::new(FakeBackend::default());
    change(&mut settings, &backend);
    backend.set_store(&settings.store);
    let types = TaskTypes::builtin();
    let engine = ControllerEngine::new(&settings, backend.clone(), &types).unwrap();
    let service = Service::new(settings, engine.clone(), Arc::new(types)).unwrap();
    Fixture {
        _dir: dir,
        backend,
        engine,
        app: router(Arc::new(service)),
    }
}

impl Fixture {
    async fn call(&self, method: &str, path: &str, body: Option<Json>) -> (StatusCode, Json) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", "Bearer t-mk");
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
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Json::Null))
    }

    async fn state_becomes(&self, id: &str, state: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.engine.reconcile().unwrap();
            let (_, record) = self.call("GET", &format!("/runs/{id}"), None).await;
            if record["state"] == state {
                return;
            }
            assert!(Instant::now() < deadline, "{id} is {}", record["state"]);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn squares(n: i64) -> Json {
    json!({"name": "sq", "tasks": [{"id": "squares", "type": "demo.squares", "settings": {"n": n}}]})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_from_its_submission_to_its_end() {
    let f = fixture();
    let (status, summary) = f
        .call("POST", "/runs", Some(json!({"workflow": squares(40)})))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(summary["state"], "submitting");
    let id = summary["id"].as_str().unwrap().to_owned();
    f.state_becomes(&id, "queued").await;
    let name = format!("simrun-{id}");
    assert!(f.backend.workflows().contains_key(&name));
    let (_, record) = f.call("GET", &format!("/runs/{id}"), None).await;
    assert_eq!(record["plans"]["squares"]["units"], 40);
    f.backend.start(&name);
    f.state_becomes(&id, "running").await;
    f.backend.finish(&name);
    f.state_becomes(&id, "succeeded").await;
    let (_, waited) = f
        .call("GET", &format!("/runs/{id}/wait?timeout=1"), None)
        .await;
    assert_eq!(waited["tasks"]["squares"], "done");
    let (_, listed) = f.call("GET", "/runs?state=succeeded", None).await;
    assert_eq!(listed[0]["id"], id);
    let (status, _) = f.call("POST", &format!("/runs/{id}/cancel"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_and_delete() {
    let f = fixture();
    let (_, summary) = f
        .call("POST", "/runs", Some(json!({"workflow": squares(4)})))
        .await;
    let id = summary["id"].as_str().unwrap().to_owned();
    f.state_becomes(&id, "queued").await;
    let (status, refused) = f.call("DELETE", &format!("/runs/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["detail"], format!("run {id} is queued, not ended"));
    let (status, cancelled) = f.call("POST", &format!("/runs/{id}/cancel"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["state"], "cancelled");
    let (_, again) = f.call("POST", &format!("/runs/{id}/cancel"), None).await;
    assert_eq!(again["detail"], format!("run {id} has ended: cancelled"));
    let (status, _) = f.call("POST", "/runs/nope/cancel", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, deleted) = f.call("DELETE", &format!("/runs/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["runs"], json!([id]));
    let (_, listed) = f.call("GET", "/runs", None).await;
    assert_eq!(listed, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reserved_node_must_be_free() {
    let f = fixture();
    let (status, summary) = f
        .call(
            "POST",
            "/runs",
            Some(json!({"workflow": squares(4), "reserve": "srv-02"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = summary["id"].as_str().unwrap().to_owned();
    f.state_becomes(&id, "queued").await;
    let (status, refused) = f
        .call(
            "POST",
            "/estimate",
            Some(json!({"workflow": squares(4), "reserve": "srv-02"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        refused["detail"],
        format!("node 'srv-02' is reserved by run {id}")
    );
    let (_, servers) = f.call("GET", "/servers", None).await;
    assert_eq!(servers[1]["reserved_by"], id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_a_model_project_gets_the_image_of_its_environment() {
    if !std::process::Command::new("uv")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("no uv on the PATH: the environment is not resolved");
        return;
    }
    let wheels = tempfile::tempdir().unwrap();
    let f = fixture_with(|settings, backend| {
        backend.set_runs_images(true);
        let wheel = wheels.path().join("simrun-0.4.0-py3-none-any.whl");
        let bin_wheel = wheels
            .path()
            .join("simrun_bin-0.4.0-py3-none-manylinux_2_28_x86_64.whl");
        std::fs::write(&wheel, b"wheel").unwrap();
        std::fs::write(&bin_wheel, b"binaries").unwrap();
        settings.simrun_wheel = Some(wheel);
        settings.simrun_bin_wheel = Some(bin_wheel);
        settings.harness_image = Some("localhost:5000/simrun-service:0.4.0".to_owned());
        let model = settings.store.join("snapshots/model/a");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(
            model.join("pyproject.toml"),
            "[project]\nname = \"model\"\nversion = \"0.1\"\nrequires-python = \">=3.14\"\n\
             dependencies = []\n",
        )
        .unwrap();
        std::fs::write(
            model.join("uv.lock"),
            "version = 1\nrevision = 5\nrequires-python = \">=3.14\"\n",
        )
        .unwrap();
    });
    let source = json!({
        "name": "model", "branch": "develop", "commit": "0".repeat(40), "dirty": false,
        "changed_files": [], "diff_sha256": "ab".repeat(32), "snapshot": "snapshots/model/a",
        "patch": null,
    });
    let (status, summary) = f
        .call(
            "POST",
            "/runs",
            Some(json!({"workflow": squares(4), "sources": [source]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{summary}");
    let id = summary["id"].as_str().unwrap().to_owned();
    f.state_becomes(&id, "queued").await;
    let (_, record) = f.call("GET", &format!("/runs/{id}"), None).await;
    let image = record["image"].as_str().unwrap();
    assert!(image.starts_with("localhost:5000/simrun-env:"), "{image}");
    let built: Vec<_> = f
        .backend
        .calls()
        .into_iter()
        .filter(|c| c.kind() == "build_image")
        .collect();
    assert_eq!(
        built,
        [simrun_service::testing::Call::BuildImage(
            image.to_owned(),
            vec!["Dockerfile".to_owned()]
        )]
    );
}
