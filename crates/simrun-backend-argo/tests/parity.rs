//! The Argo backend against the goldens of the python implementation
//! (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`), `tests/data/`): the manifests of `to_argo` (the
//! ones Hera writes) and its refusals, the label values, the statuses of
//! workflows, the requests of pods, the nodes of the planner of a node and of
//! a cluster, the placements of pods, the pods of the logs of a task, the
//! patches of reservations, the URLs of manifests, the Jobs and `ConfigMaps`
//! of builds and the constants.

use std::path::Path;

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_backend_argo::{build, nodes, reservation, status, workflow, workflow::RESERVED_KEY};
use simrun_core::backend::BackendError;
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::TaskPlan;
use simrun_core::store::RunRecord;

fn golden(name: &str) -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn cases(name: &str) -> Vec<Json> {
    match golden(name) {
        Json::Array(cases) => cases,
        Json::Object(mut file) => match file.remove("cases") {
            Some(Json::Array(cases)) => cases,
            _ => panic!("{name} has no cases"),
        },
        _ => panic!("{name} is no list of cases"),
    }
}

fn answer<T: serde::Serialize>(result: Result<T, BackendError>) -> Json {
    match result {
        Ok(value) => serde_json::to_value(value).unwrap(),
        Err(BackendError::Invalid(message)) => json!({ "error": message }),
        Err(other) => panic!("not a refusal of python: {other}"),
    }
}

fn config(value: &Json) -> ClusterConfig {
    serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn the_workflows_are_the_ones_hera_writes() {
    let file = golden("workflows.json");
    let manifests = file["types"].as_object().unwrap();
    let cases = cases("workflows.json");
    assert!(cases.len() > 80);
    let mut refused = 0;
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let record = RunRecord::from_json(&case["record"].to_string()).unwrap();
        let plans: IndexMap<String, TaskPlan> =
            serde_json::from_value(case["plans"].clone()).unwrap();
        let mut types = Registry::default();
        for type_name in case["types"].as_array().unwrap() {
            let manifest = &manifests[type_name.as_str().unwrap()];
            types
                .add(Manifest::from_json(manifest.clone()).unwrap())
                .unwrap();
        }
        let cluster = config(&case["config"]);
        assert_eq!(
            workflow::workflow_name(&record.id),
            case["workflow_name"].as_str().unwrap()
        );
        match workflow::to_argo(&record, &plans, &types, &cluster) {
            Ok(manifest) => assert_eq!(manifest, case["manifest"], "{name}"),
            Err(BackendError::Invalid(message)) => {
                refused += 1;
                assert_eq!(
                    message,
                    case["error"].as_str().unwrap_or("(none)"),
                    "{name}"
                );
            }
            Err(other) => panic!("{name}: {other}"),
        }
    }
    assert!(refused > 0 && refused < cases.len() / 2);
}

#[test]
fn the_label_values_are_the_ones_of_python() {
    for case in cases("labels.json") {
        let text = case["text"].as_str().unwrap();
        let value = workflow::label_value(text);
        assert_eq!(value, case["value"].as_str().unwrap(), "{text:?}");
        assert!(workflow::is_label_value(&value), "{value:?}");
    }
}

#[test]
fn the_statuses_are_the_ones_of_python() {
    let cases = cases("status.json");
    assert!(cases.len() > 200);
    for case in &cases {
        let status = status::workflow_status(&case["workflow"]).unwrap();
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            case["status"],
            "{}",
            case["workflow"]
        );
    }
}

#[test]
fn the_requests_of_pods_are_the_ones_of_python() {
    for case in cases("requests.json") {
        let requests = nodes::pod_requests(&case["pod"]).map(|(c, m)| [c, m]);
        assert_eq!(answer(requests), case["requests"], "{}", case["pod"]);
    }
}

#[test]
fn the_nodes_are_the_ones_of_python() {
    for case in cases("nodes.json") {
        let used: (f64, f64) = serde_json::from_value(case["used"].clone()).unwrap();
        let node = nodes::node_from(&case["node"], used);
        assert_eq!(answer(node), case["result"], "{} {used:?}", case["node"]);
    }
    for case in cases("cluster-nodes.json") {
        let found = nodes::cluster_nodes(
            case["nodes"].as_array().unwrap(),
            case["pods"].as_array().unwrap(),
            case["namespace"].as_str().unwrap(),
        );
        assert_eq!(answer(found), case["result"], "{case}");
    }
}

#[test]
fn the_placements_are_the_ones_of_python() {
    for case in cases("placements.json") {
        let placement = nodes::placement_of(&case["pod"]);
        assert_eq!(answer(placement), case["placement"], "{}", case["pod"]);
    }
}

#[test]
fn the_pods_of_the_logs_are_the_ones_of_python() {
    for case in cases("logs.json") {
        let pods = nodes::log_pods(
            case["pods"].as_array().unwrap(),
            case["workflow"].as_str().unwrap(),
            case["task"].as_str().unwrap(),
        )
        .unwrap();
        let found: Vec<Json> = pods
            .iter()
            .map(|p| json!({"node": p.node, "pod": p.pod, "done": p.done}))
            .collect();
        assert_eq!(Json::Array(found), case["logs"], "{case}");
    }
}

#[test]
fn the_reservations_are_the_ones_of_python() {
    for case in cases("reservations.json") {
        let run = case["run"].as_str().unwrap();
        let node = &case["node"];
        assert_eq!(
            reservation::reserve_patch(node, run).unwrap(),
            case["reserve"],
            "{node}"
        );
        assert_eq!(
            reservation::unreserve_patch(node, run)
                .unwrap()
                .unwrap_or(Json::Null),
            case["unreserve"],
            "{node}"
        );
    }
}

/// Write the files of a build context of a case into a directory.
fn write_context(dir: &Path, files: &[Json]) {
    for file in files {
        let path = dir.join(file["name"].as_str().unwrap());
        if file["directory"].as_bool() == Some(true) {
            std::fs::create_dir(&path).unwrap();
        } else if let Some(text) = file["text"].as_str() {
            std::fs::write(&path, text).unwrap();
        } else {
            // the fill is latin-1, one byte per character
            let fill: Vec<u8> = file["fill"]
                .as_str()
                .unwrap()
                .chars()
                .map(|c| c as u8)
                .collect();
            let size = file["size"].as_u64().unwrap() as usize;
            let bytes: Vec<u8> = fill.iter().copied().cycle().take(size).collect();
            std::fs::write(&path, bytes).unwrap();
        }
    }
}

#[test]
fn the_images_are_the_ones_of_python() {
    let mut builds = 0;
    for case in cases("images.json") {
        let cluster = config(&case["config"]);
        let reference = case["ref"].as_str().unwrap();
        if case["kind"] == "manifest_url" {
            let url = build::manifest_url(reference, &cluster);
            assert_eq!(answer(url), case["url"], "{reference}");
            continue;
        }
        builds += 1;
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context");
        std::fs::create_dir(&context).unwrap();
        write_context(&context, case["files"].as_array().unwrap());
        let files = match build::context_files(&context) {
            Ok(files) => files,
            Err(BackendError::Invalid(message)) => {
                let message = message.replace(&context.display().to_string(), "{context}");
                assert_eq!(message, case["error"].as_str().unwrap());
                continue;
            }
            Err(other) => panic!("{other}"),
        };
        let name = build::build_name(reference, case["suffix"].as_str().unwrap());
        let job = build::build_job(&name, reference, &cluster);
        assert_eq!(job, case["job"], "{reference}");
        assert_eq!(build::context_map(&name, "u-1", &files), case["config_map"]);
    }
    assert!(builds > 4);
}

#[test]
fn the_constants_are_the_ones_of_python() {
    let constants = golden("constants.json");
    let texts = [
        ("QUEUE_LABEL", workflow::QUEUE_LABEL),
        ("PRIORITY_LABEL", workflow::PRIORITY_LABEL),
        ("TOPOLOGY_ANNOTATION", workflow::TOPOLOGY_ANNOTATION),
        ("TOPOLOGY_LEVEL", workflow::TOPOLOGY_LEVEL),
        ("RESERVED_KEY", RESERVED_KEY),
        ("RUN_LABEL", workflow::RUN_LABEL),
        ("GROUP_LABEL", workflow::GROUP_LABEL),
        ("GPU_RESOURCE", workflow::GPU_RESOURCE),
        ("RETRY_EXPRESSION", workflow::RETRY_EXPRESSION),
        ("ENTRYPOINT", workflow::ENTRYPOINT),
        ("CONTAINER", workflow::CONTAINER),
        ("STORE_VOLUME", workflow::STORE_VOLUME),
        ("SCRATCH_VOLUME", workflow::SCRATCH_VOLUME),
        ("GROUP", workflow::GROUP),
        ("VERSION", workflow::VERSION),
        ("PLURAL", workflow::PLURAL),
        ("WORKFLOW_LABEL", workflow::WORKFLOW_LABEL),
        ("NODE_ANNOTATION", workflow::NODE_ANNOTATION),
        ("WORKER_LABEL", workflow::WORKER_LABEL),
        ("OOM_REASON", status::OOM_REASON),
        ("REGISTRY_AUTH_SECRET", build::REGISTRY_AUTH_SECRET),
    ];
    for (name, value) in texts {
        assert_eq!(constants[name], json!(value), "{name}");
    }
    let values = [
        ("LABEL_MAX", json!(workflow::LABEL_MAX)),
        ("LABEL_HASH", json!(workflow::LABEL_HASH)),
        ("RETRY_LIMIT", json!(workflow::RETRY_LIMIT)),
        ("RETRY_EXIT_CODES", json!(workflow::RETRY_EXIT_CODES)),
        ("GRACE_MARGIN_S", json!(workflow::GRACE_MARGIN_S)),
        ("WORKER_PARAMETERS", json!(workflow::WORKER_PARAMETERS)),
        ("WATCH_TIMEOUT_S", json!(workflow::WATCH_TIMEOUT_S)),
        ("WATCH_RETRY_S", json!(workflow::WATCH_RETRY_S)),
        ("OFF_WORKERS", build::off_workers()),
        ("EXECUTOR_CPU", json!(nodes::EXECUTOR_CPU)),
        ("EXECUTOR_MEMORY_GB", json!(nodes::EXECUTOR_MEMORY_GB)),
        ("GIB", json!(nodes::GIB)),
        ("EXECUTOR_CONTAINERS", json!(status::EXECUTOR_CONTAINERS)),
        ("MAX_CONTEXT_BYTES", json!(build::MAX_CONTEXT_BYTES)),
        ("BUILD_TIMEOUT_S", json!(build::BUILD_TIMEOUT_S)),
        ("BUILD_POLL_S", json!(build::BUILD_POLL_S)),
        ("BUILD_TTL_S", json!(build::BUILD_TTL_S)),
        ("LOG_LIMIT_BYTES", json!(build::LOG_LIMIT_BYTES)),
        ("MANIFEST_TYPES", json!(build::MANIFEST_TYPES)),
    ];
    for (name, value) in values {
        assert_eq!(constants[name], value, "{name}");
    }
    let mut group_types = status::GROUP_TYPES.to_vec();
    group_types.sort_unstable();
    assert_eq!(constants["GROUP_TYPES"], json!(group_types));
    let mut failed = status::FAILED_PHASES.to_vec();
    failed.sort_unstable();
    assert_eq!(constants["FAILED_PHASES"], json!(failed));
    for failure in constants["log_failures"].as_array().unwrap() {
        let status = failure["status"].as_u64().unwrap() as u16;
        assert_eq!(
            nodes::log_unavailable(status, failure["reason"].as_str()),
            failure["text"].as_str().unwrap()
        );
    }
}
