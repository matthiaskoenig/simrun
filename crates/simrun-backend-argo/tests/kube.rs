//! The kube runtime of the Argo backend against an API server in memory: the
//! requests it sends and how it reads the answers.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use http::{Request, Response, StatusCode};
use serde_json::{Value as Json, json};
use simrun_backend_argo::kube::ArgoBackend;
use simrun_core::backend::{Backend, BackendError};
use simrun_core::config::ClusterConfig;

/// A request the fake API server got: method, path with query, body.
type Seen = Arc<Mutex<Vec<(String, String, Json)>>>;

/// The answers of the fake API server by method and path (without the query).
fn backend(answers: Vec<(&'static str, &'static str, u16, Json)>) -> (ArgoBackend, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let recorded = Arc::clone(&seen);
    let answers = Arc::new(answers);
    let service = tower::service_fn(move |request: Request<kube::client::Body>| {
        let (recorded, answers) = (Arc::clone(&recorded), Arc::clone(&answers));
        async move {
            let (parts, body) = request.into_parts();
            let bytes = http_body_util::BodyExt::collect(body)
                .await
                .map(http_body_util::Collected::to_bytes)
                .unwrap_or_default();
            let body: Json = serde_json::from_slice(&bytes).unwrap_or(Json::Null);
            let method = parts.method.to_string();
            let path = parts.uri.path().to_owned();
            let query = parts
                .uri
                .path_and_query()
                .map(ToString::to_string)
                .unwrap_or_default();
            recorded.lock().unwrap().push((method.clone(), query, body));
            let (status, answer) = answers
                .iter()
                .find(|(m, p, _, _)| *m == method && *p == path)
                .map_or((404, json!({"kind": "Status", "code": 404, "reason": "NotFound", "message": "not found", "status": "Failure"})), |(_, _, s, a)| (*s, a.clone()));
            let text = match &answer {
                Json::String(text) => text.clone(),
                other => other.to_string(),
            };
            Ok::<_, Infallible>(
                Response::builder()
                    .status(StatusCode::from_u16(status).unwrap())
                    .header("content-type", "application/json")
                    .body(kube::client::Body::from(text.into_bytes()))
                    .unwrap(),
            )
        }
    });
    let client = {
        let _entered = runtime.enter();
        kube::Client::new(service, "simrun")
    };
    let config = ClusterConfig::with_registry("localhost:5000");
    (ArgoBackend::with_client(config, runtime, client), seen)
}

fn status(code: u16, reason: &str) -> Json {
    json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": code, "reason": reason, "message": reason})
}

const WORKFLOW: &str = "/apis/argoproj.io/v1alpha1/namespaces/simrun/workflows/simrun-r1";

#[test]
fn an_unknown_workflow_is_unknown() {
    let (backend, _) = backend(vec![]);
    assert_eq!(
        backend.status("simrun-r1"),
        Err(BackendError::Unknown("simrun-r1".to_owned()))
    );
    assert_eq!(
        backend.cancel("simrun-r1"),
        Err(BackendError::Unknown("simrun-r1".to_owned()))
    );
}

#[test]
fn the_status_of_a_workflow_and_its_shutdown() {
    let workflow = json!({
        "apiVersion": "argoproj.io/v1alpha1", "kind": "Workflow",
        "metadata": {"name": "simrun-r1", "namespace": "simrun"},
        "status": {"phase": "Running", "nodes": {}},
    });
    let (backend, seen) = backend(vec![
        ("GET", WORKFLOW, 200, workflow.clone()),
        ("PATCH", WORKFLOW, 200, workflow),
        (
            "GET",
            "/api/v1/namespaces/simrun/pods",
            200,
            json!({"kind": "PodList", "apiVersion": "v1", "metadata": {}, "items": [
                {"metadata": {"name": "p1", "namespace": "simrun"}, "status": {"phase": "Pending"}}
            ]}),
        ),
        (
            "DELETE",
            "/api/v1/namespaces/simrun/pods/p1",
            200,
            status(200, "Deleted"),
        ),
    ]);
    assert_eq!(backend.status("simrun-r1").unwrap().phase, "Running");
    backend.stop("simrun-r1").unwrap();
    let seen = seen.lock().unwrap();
    let patch = seen.iter().find(|(m, _, _)| m == "PATCH").unwrap();
    assert_eq!(patch.2, json!({"spec": {"shutdown": "Stop"}}));
    // the pods of the workflow which wait for their admission are deleted
    assert!(seen.iter().any(|(m, q, _)| m == "GET"
        && q.contains("labelSelector=workflows.argoproj.io%2Fworkflow%3Dsimrun-r1")
        && q.contains("fieldSelector=status.phase%3DPending")));
    assert!(
        seen.iter()
            .any(|(m, q, _)| m == "DELETE" && q.contains("/pods/p1")),
        "{seen:?}"
    );
}

#[test]
fn a_node_is_reserved_with_its_resource_version() {
    let node = json!({"kind": "Node", "apiVersion": "v1", "metadata": {"name": "n1", "resourceVersion": "7", "labels": {}}, "spec": {"taints": [{"key": "other", "effect": "NoSchedule"}]}});
    let (backend, seen) = backend(vec![
        ("GET", "/api/v1/nodes/n1", 200, node.clone()),
        ("PATCH", "/api/v1/nodes/n1", 200, node),
    ]);
    backend.reserve("n1", "r1").unwrap();
    let seen = seen.lock().unwrap();
    let patch = &seen.iter().find(|(m, _, _)| m == "PATCH").unwrap().2;
    assert_eq!(patch["metadata"]["resourceVersion"], "7");
    assert_eq!(patch["metadata"]["labels"]["simrun/reserved"], "r1");
    assert_eq!(
        patch["spec"]["taints"],
        json!([{"key": "other", "effect": "NoSchedule"}, {"key": "simrun/reserved", "value": "r1", "effect": "NoExecute"}])
    );
}

#[test]
fn the_log_of_a_pod_which_has_not_started() {
    let pods = json!({"kind": "PodList", "apiVersion": "v1", "metadata": {}, "items": [{
        "metadata": {"name": "simrun-r1-squares-w0-1", "namespace": "simrun", "creationTimestamp": "2026-11-29T12:00:00Z",
                     "labels": {"workflows.argoproj.io/workflow": "simrun-r1"},
                     "annotations": {"workflows.argoproj.io/node-name": "simrun-r1.squares-w0(0)"}},
        "status": {"phase": "Pending"},
    }]});
    let (backend, _) = backend(vec![
        ("GET", "/api/v1/namespaces/simrun/pods", 200, pods),
        (
            "GET",
            "/api/v1/namespaces/simrun/pods/simrun-r1-squares-w0-1/log",
            400,
            status(400, "BadRequest"),
        ),
    ]);
    let logs = backend.logs("simrun-r1", "squares", Some(10)).unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].text, "(the pod has not started)\n");
    assert!(!logs[0].done);
}
