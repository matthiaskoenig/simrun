//! The Argo workflow of a run, `simrun.argo`: one DAG, a scatter of workers per
//! split task.
//!
//! A split task of `pods` pods is the DAG tasks `<task>-w0`, the coordinator
//! (`SIMRUN_ROLE=base`, the base priority), and `<task>-extra` over
//! `withSequence: {start: 1, count: pods - 1}` (`SIMRUN_ROLE=extra`, the extra
//! priority, left out for one pod, continuing on failure) of one worker
//! template running `simrun-worker`; a coordinator which merges
//! (`TaskPlan::coordinator_merges`, `SIMRUN_MERGE=1`) has no node
//! `<task>-merge` running `simrun-merge`. An unsplit task is one pod running
//! its command. A task waits for the tasks it reads from, a split one for
//! their merge (its `<task>-w0` when that merges).
//!
//! Every pod carries the Kueue labels of the `LocalQueue` and of the priority,
//! the `priorityClassName`, the annotation of one node per pod, requests equal
//! to limits, the mounts of the run directory and of the snapshots, a scratch
//! directory of its own, the environment of the harness
//! (`simrun_core::podspec`), the retry strategy of a stopped pod and the
//! `podSpecPatch` of the retry memory after an exit 137. The manifest is the
//! one Hera writes (`Workflow.to_dict()`), as JSON.

use std::fmt::Write as _;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};
use simrun_core::backend::BackendError;
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::{PodShape, TaskPlan};
use simrun_core::podspec;
use simrun_core::pyfmt::{repr_float, repr_str};
use simrun_core::pyjson;
use simrun_core::store::RunRecord;
use simrun_core::workflow::TaskSpec;

/// The API group of the Argo workflows.
pub const GROUP: &str = "argoproj.io";
/// The version of the API of the Argo workflows.
pub const VERSION: &str = "v1alpha1";
/// The plural of the resource of the Argo workflows.
pub const PLURAL: &str = "workflows";
/// The label Argo gives the pods of a workflow, its name.
pub const WORKFLOW_LABEL: &str = "workflows.argoproj.io/workflow";
/// The annotation Argo gives a pod, the name of its node in the workflow.
pub const NODE_ANNOTATION: &str = "workflows.argoproj.io/node-name";
/// The label of the nodes the pods of the runs run on, the nodes of the
/// `ResourceFlavor` of Kueue.
pub const WORKER_LABEL: &str = "simrun/worker";
/// Seconds after which the API server ends a request of the watch of the
/// workflows; the watch continues from the last version it saw.
pub const WATCH_TIMEOUT_S: u64 = 300;
/// Seconds before a watch which failed is started again.
pub const WATCH_RETRY_S: f64 = 5.0;
/// The label of the Kueue `LocalQueue` of a pod.
pub const QUEUE_LABEL: &str = "kueue.x-k8s.io/queue-name";
/// The label of the `WorkloadPriorityClass` of a pod.
pub const PRIORITY_LABEL: &str = "kueue.x-k8s.io/priority-class";
/// The annotation of the topology a pod requires.
pub const TOPOLOGY_ANNOTATION: &str = "kueue.x-k8s.io/podset-required-topology";
/// The level of the topology: one node per pod.
pub const TOPOLOGY_LEVEL: &str = "kubernetes.io/hostname";
/// The key of the taint and the label of a node reserved for a run.
pub const RESERVED_KEY: &str = "simrun/reserved";
/// The label of the workflow of a run, its id.
pub const RUN_LABEL: &str = "simrun/run";
/// The label (a valid label value) and the annotation (as given) of the group.
pub const GROUP_LABEL: &str = "simrun/group";
/// The resource of the GPUs of a node.
pub const GPU_RESOURCE: &str = "nvidia.com/gpu";
/// The longest label value.
pub const LABEL_MAX: usize = 63;
/// The characters of the hash at the end of a label value which was changed.
pub const LABEL_HASH: usize = 8;
/// The exit code of a pool of workers which broke, e.g. a kill for memory.
pub const EXIT_POOL_BROKEN: i64 = 137;
/// The exit code of a worker stopped on SIGTERM.
pub const EXIT_TERMINATED: i64 = 143;
/// The retries of a pod; an eviction by Kueue counts as one.
pub const RETRY_LIMIT: i64 = 100;
/// The exits which are retried: no exit code, killed, stopped on SIGTERM.
pub const RETRY_EXIT_CODES: [&str; 3] = ["-1", "137", "143"];
/// The expression of the retry strategy over [`RETRY_EXIT_CODES`].
pub const RETRY_EXPRESSION: &str =
    "lastRetry.exitCode == '-1' || lastRetry.exitCode == '137' || lastRetry.exitCode == '143'";
/// Seconds a pod gets beyond the grace of the worker, for the executor to finish.
pub const GRACE_MARGIN_S: i64 = 30;
/// The input parameters of the worker template, in their order.
pub const WORKER_PARAMETERS: [&str; 4] = ["worker", "priority", "task", "role"];
/// The template of the DAG.
pub const ENTRYPOINT: &str = "dag";
/// The name of the container of a pod.
pub const CONTAINER: &str = "main";
/// The volume of the store.
pub const STORE_VOLUME: &str = "store";
/// The volume of the scratch directories.
pub const SCRATCH_VOLUME: &str = "scratch";

/// The name of the workflow of a run.
pub fn workflow_name(run_id: &str) -> String {
    format!("simrun-{run_id}")
}

/// A quantity of GiB, e.g. `3Gi` or `2.5Gi`.
fn gi(value: f64) -> String {
    if value == value.trunc() && value.is_finite() {
        // `int(value)`: every digit, and no sign of a zero
        format!("{:.0}Gi", value + 0.0)
    } else {
        format!("{}Gi", repr_float(value))
    }
}

/// An expression of an attempt: `retry` after an out of memory exit, else `first`.
fn on_oom(retry: &str, first: &str) -> String {
    format!("{{{{=lastRetry.exitCode == '{EXIT_POOL_BROKEN}' ? '{retry}' : '{first}'}}}}")
}

/// A valid label value for free text.
///
/// Lowercase, every character but `[a-z0-9-_.]` replaced by `-`, starting and
/// ending alphanumeric, at most 63 characters; a value which had to be changed
/// ends in a hash of the text, so different texts keep different values.
pub fn label_value(text: &str) -> String {
    let lowered: String = text
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let edges = |c: char| matches!(c, '-' | '_' | '.');
    let value = lowered.trim_matches(edges);
    if value == text && value.len() <= LABEL_MAX {
        return value.to_owned();
    }
    let digest = hex(&Sha256::digest(text.as_bytes()));
    let stem = value[..value.len().min(LABEL_MAX - LABEL_HASH - 1)].trim_end_matches(edges);
    if stem.is_empty() {
        digest[..LABEL_HASH].to_owned()
    } else {
        format!("{stem}-{}", &digest[..LABEL_HASH])
    }
}

/// The lowercase hex digits of bytes.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The refusal of a run which cannot run as given.
fn invalid(error: podspec::PodspecError) -> BackendError {
    BackendError::Invalid(error.0)
}

/// The reference to an input parameter of a template.
fn parameter(name: &str) -> String {
    format!("{{{{inputs.parameters.{name}}}}}")
}

/// The arguments of the worker template, in the order of [`WORKER_PARAMETERS`].
fn worker_arguments(worker: &str, priority: &str, task: &str, role: &str) -> Json {
    let parameters: Vec<Json> = WORKER_PARAMETERS
        .iter()
        .zip([worker, priority, task, role])
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    json!({ "parameters": parameters })
}

/// The requests and limits of a pod, equal.
fn resources(shape: &PodShape) -> Json {
    let mut amounts = Map::new();
    amounts.insert("cpu".to_owned(), json!(shape.cores.to_string()));
    amounts.insert("memory".to_owned(), json!(format!("{}Gi", shape.memory_gb)));
    if shape.gpus > 0 {
        amounts.insert(GPU_RESOURCE.to_owned(), json!(shape.gpus.to_string()));
    }
    if shape.scratch_gb > 0.0 {
        amounts.insert("ephemeral-storage".to_owned(), json!(gi(shape.scratch_gb)));
    }
    json!({"limits": amounts.clone(), "requests": amounts})
}

/// The patch of an attempt: the retry memory after an exit 137, and the grace.
fn pod_spec_patch(shape: &PodShape, config: &ClusterConfig) -> String {
    let memory = on_oom(
        &format!("{}Gi", shape.retry_memory_gb),
        &format!("{}Gi", shape.memory_gb),
    );
    let per_worker = on_oom(
        &podspec::number(shape.retry_per_worker_gb),
        &podspec::number(shape.per_worker_gb),
    );
    let patch = json!({
        "terminationGracePeriodSeconds": config.grace_s + GRACE_MARGIN_S,
        "containers": [{
            "name": CONTAINER,
            "resources": {"requests": {"memory": memory}, "limits": {"memory": memory}},
            "env": [{"name": "SIMRUN_MEMORY_PER_WORKER_GB", "value": per_worker}],
        }],
    });
    pyjson::dumps(&patch)
}

/// The plan of a task.
fn plan_of<'a>(
    plans: &'a IndexMap<String, TaskPlan>,
    task_id: &str,
) -> Result<&'a TaskPlan, BackendError> {
    plans
        .get(task_id)
        .ok_or_else(|| BackendError::Invalid(format!("no plan of the task {}", repr_str(task_id))))
}

/// The type of a task.
fn type_of<'a>(types: &'a Registry, task: &TaskSpec) -> Result<&'a Manifest, BackendError> {
    types.get(&task.task_type).ok_or_else(|| {
        BackendError::Invalid(format!("unknown task type {}", repr_str(&task.task_type)))
    })
}

/// The DAG node whose success a dependant of a task waits for.
fn last_node(
    task_id: &str,
    split: &IndexMap<&str, bool>,
    plans: &IndexMap<String, TaskPlan>,
) -> Result<String, BackendError> {
    if !split.get(task_id).copied().unwrap_or(false) {
        return Ok(task_id.to_owned());
    }
    Ok(if plan_of(plans, task_id)?.coordinator_merges {
        format!("{task_id}-w0")
    } else {
        format!("{task_id}-merge")
    })
}

/// The environment of a pod; `worker` holds the variables of a worker pod.
fn env(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
    shape: &PodShape,
    config: &ClusterConfig,
    worker: &[(&str, String)],
) -> Result<Json, BackendError> {
    let mut values = podspec::env_values(
        record,
        task,
        task_type,
        shape,
        &config.store_mount,
        &config.scratch_path,
    )
    .map_err(invalid)?;
    values.insert("SIMRUN_ATTEMPT".to_owned(), "{{retries}}".to_owned());
    // the Rust harness is the default of the images, the python one on request
    if config.harness == "python" {
        values.insert("SIMRUN_HARNESS".to_owned(), "python".to_owned());
    }
    for (name, value) in worker {
        values.insert((*name).to_owned(), value.clone());
    }
    let mut env: Vec<Json> = values
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    env.push(json!({
        "name": "SIMRUN_NODE",
        "valueFrom": {"fieldRef": {"fieldPath": "spec.nodeName"}},
    }));
    Ok(Json::Array(env))
}

/// The mounts of a pod; `scratch` is its directory below the scratch path.
fn mounts(record: &RunRecord, scratch: &str, config: &ClusterConfig) -> Json {
    let run = format!("runs/{}", record.id);
    let store = &config.store_mount;
    json!([
        {"mountPath": format!("{store}/{run}"), "name": STORE_VOLUME, "subPath": run},
        {
            "mountPath": format!("{store}/snapshots"),
            "name": STORE_VOLUME,
            "readOnly": true,
            "subPath": "snapshots",
        },
        {"mountPath": config.scratch_path, "name": SCRATCH_VOLUME, "subPath": scratch},
    ])
}

/// A pod template of the workflow.
struct Pod<'a> {
    name: String,
    image: String,
    command: Vec<String>,
    env: Json,
    mounts: Json,
    shape: &'a PodShape,
    priority: String,
    inputs: bool,
}

impl Pod<'_> {
    /// The template with its Kueue metadata, resources and retries.
    fn template(self, config: &ClusterConfig) -> Json {
        let mut container = Map::new();
        if !self.command.is_empty() {
            container.insert("command".to_owned(), json!(self.command));
        }
        container.insert("env".to_owned(), self.env);
        container.insert("image".to_owned(), json!(self.image));
        container.insert("name".to_owned(), json!(CONTAINER));
        container.insert("resources".to_owned(), resources(self.shape));
        container.insert("volumeMounts".to_owned(), self.mounts);
        let mut template = Map::new();
        template.insert("container".to_owned(), Json::Object(container));
        if self.inputs {
            let parameters: Vec<Json> = WORKER_PARAMETERS
                .iter()
                .map(|p| json!({ "name": p }))
                .collect();
            template.insert("inputs".to_owned(), json!({ "parameters": parameters }));
        }
        template.insert(
            "metadata".to_owned(),
            json!({
                "annotations": {TOPOLOGY_ANNOTATION: TOPOLOGY_LEVEL},
                "labels": {QUEUE_LABEL: config.local_queue, PRIORITY_LABEL: self.priority},
            }),
        );
        template.insert("name".to_owned(), json!(self.name));
        template.insert(
            "podSpecPatch".to_owned(),
            json!(pod_spec_patch(self.shape, config)),
        );
        template.insert("priorityClassName".to_owned(), json!(self.priority));
        template.insert(
            "retryStrategy".to_owned(),
            json!({
                "expression": RETRY_EXPRESSION,
                "limit": RETRY_LIMIT,
                "retryPolicy": "Always",
            }),
        );
        Json::Object(template)
    }
}

/// A task of the DAG.
fn dag_task(
    name: &str,
    template: &str,
    dependencies: &[String],
    extra: &Map<String, Json>,
) -> Json {
    let mut task = Map::new();
    if let Some(arguments) = extra.get("arguments") {
        task.insert("arguments".to_owned(), arguments.clone());
    }
    if let Some(continue_on) = extra.get("continueOn") {
        task.insert("continueOn".to_owned(), continue_on.clone());
    }
    if !dependencies.is_empty() {
        task.insert("dependencies".to_owned(), json!(dependencies));
    }
    task.insert("name".to_owned(), json!(name));
    task.insert("template".to_owned(), json!(template));
    if let Some(sequence) = extra.get("withSequence") {
        task.insert("withSequence".to_owned(), sequence.clone());
    }
    Json::Object(task)
}

/// The Argo workflow of a run, the manifest `simrun.argo.to_argo` writes.
///
/// The settings of every task are written to `<task dir>/settings.json` before
/// the workflow is submitted; the manifest does not carry them.
///
/// # Errors
///
/// A task has no image or no command, or stages a port which is no input,
/// with the messages of python; a task has no type or no plan.
pub fn to_argo(
    record: &RunRecord,
    plans: &IndexMap<String, TaskPlan>,
    types: &Registry,
    config: &ClusterConfig,
) -> Result<Json, BackendError> {
    let workflow = &record.workflow;
    let mut split: IndexMap<&str, bool> = IndexMap::new();
    for task in &workflow.tasks {
        split.insert(&task.id, type_of(types, task)?.splittable);
    }
    let mut templates: Vec<Json> = Vec::new();
    let mut tasks: Vec<Json> = Vec::new();
    let order = workflow.order().map_err(|e| BackendError::Invalid(e.0))?;
    for task in order {
        let task_type = type_of(types, task)?;
        let plan = plan_of(plans, &task.id)?;
        let shape = &plan.shape;
        let dependencies = task
            .dependencies()
            .into_iter()
            .map(|dep| last_node(dep, &split, plans))
            .collect::<Result<Vec<_>, _>>()?;
        let id = &task.id;
        if !split[id.as_str()] {
            let (image, command) = podspec::unsplit_command(
                record,
                task,
                task_type,
                &config.store_mount,
                &config.scratch_path,
            )
            .map_err(invalid)?;
            let name = format!("{id}-run");
            let pod = Pod {
                env: env(record, task, task_type, shape, config, &[])?,
                name: name.clone(),
                image,
                command,
                mounts: mounts(record, &format!("{}/{id}", record.id), config),
                shape,
                priority: plan.base_priority.clone(),
                inputs: false,
            };
            templates.push(pod.template(config));
            tasks.push(dag_task(id, &name, &dependencies, &Map::new()));
            continue;
        }
        let image = podspec::image(record, task, task_type).map_err(invalid)?;
        let worker = parameter("worker");
        let mut variables = vec![
            ("SIMRUN_WORKER", worker.clone()),
            ("SIMRUN_ROLE", parameter("role")),
            (
                "SIMRUN_STALE_S",
                (config.grace_s + podspec::STALE_MARGIN_S).to_string(),
            ),
        ];
        if plan.coordinator_merges {
            variables.push(("SIMRUN_MERGE", "1".to_owned()));
        }
        let template = format!("{id}-worker");
        let pod = Pod {
            env: env(record, task, task_type, shape, config, &variables)?,
            name: template.clone(),
            image: image.clone(),
            command: vec![podspec::WORKER_COMMAND.to_owned()],
            mounts: mounts(record, &format!("{}/{id}/{worker}", record.id), config),
            shape,
            priority: parameter("priority"),
            inputs: true,
        };
        templates.push(pod.template(config));
        let mut base = Map::new();
        base.insert(
            "arguments".to_owned(),
            worker_arguments(&format!("{id}-w0"), &plan.base_priority, id, "base"),
        );
        tasks.push(dag_task(
            &format!("{id}-w0"),
            &template,
            &dependencies,
            &base,
        ));
        if plan.pods > 1 {
            let mut extra = Map::new();
            extra.insert(
                "arguments".to_owned(),
                worker_arguments(
                    &format!("{id}-w{{{{item}}}}"),
                    &plan.extra_priority,
                    id,
                    "extra",
                ),
            );
            extra.insert(
                "continueOn".to_owned(),
                json!({"error": true, "failed": true}),
            );
            extra.insert(
                "withSequence".to_owned(),
                json!({"count": (plan.pods - 1).to_string(), "start": "1"}),
            );
            tasks.push(dag_task(
                &format!("{id}-extra"),
                &template,
                &dependencies,
                &extra,
            ));
        }
        if plan.coordinator_merges {
            continue;
        }
        let merge_shape = podspec::merge_shape(shape, task_type.hint.memory_base_gb);
        let merge = format!("{id}-merge");
        let pod = Pod {
            env: env(record, task, task_type, &merge_shape, config, &[])?,
            name: merge.clone(),
            image,
            command: vec![podspec::MERGE_COMMAND.to_owned()],
            mounts: mounts(record, &format!("{}/{id}/merge", record.id), config),
            shape: &merge_shape,
            priority: plan.base_priority.clone(),
            inputs: false,
        };
        templates.push(pod.template(config));
        tasks.push(dag_task(&merge, &merge, &[format!("{id}-w0")], &Map::new()));
    }
    templates.insert(0, json!({"dag": {"tasks": tasks}, "name": ENTRYPOINT}));

    let mut metadata = Map::new();
    let mut labels = Map::new();
    labels.insert(RUN_LABEL.to_owned(), json!(record.id));
    if let Some(group) = &record.group {
        labels.insert(GROUP_LABEL.to_owned(), json!(label_value(group)));
        metadata.insert("annotations".to_owned(), json!({ GROUP_LABEL: group }));
    }
    metadata.insert("labels".to_owned(), Json::Object(labels));
    metadata.insert("name".to_owned(), json!(workflow_name(&record.id)));
    metadata.insert("namespace".to_owned(), json!(config.namespace));
    let mut spec = Map::new();
    spec.insert("entrypoint".to_owned(), json!(ENTRYPOINT));
    if record.reserve.is_some() {
        spec.insert(
            "nodeSelector".to_owned(),
            json!({ RESERVED_KEY: record.id }),
        );
    }
    spec.insert(
        "serviceAccountName".to_owned(),
        json!(config.service_account),
    );
    spec.insert("templates".to_owned(), Json::Array(templates));
    if record.reserve.is_some() {
        // no effect: tolerates the taint of the reservation whatever its effect
        spec.insert(
            "tolerations".to_owned(),
            json!([{"key": RESERVED_KEY, "operator": "Equal", "value": record.id}]),
        );
    }
    spec.insert(
        "ttlStrategy".to_owned(),
        json!({"secondsAfterCompletion": config.ttl_after_finished_s}),
    );
    spec.insert(
        "volumes".to_owned(),
        json!([
            {"name": STORE_VOLUME, "persistentVolumeClaim": {"claimName": config.store_claim}},
            {
                "hostPath": {"path": config.scratch_path, "type": "DirectoryOrCreate"},
                "name": SCRATCH_VOLUME,
            },
        ]),
    );
    Ok(json!({
        "apiVersion": format!("{GROUP}/{VERSION}"),
        "kind": "Workflow",
        "metadata": metadata,
        "spec": spec,
    }))
}

/// The patch of a workflow which shuts it down: `Terminate` (a cancel) or
/// `Stop` (a run which is decided); Argo stops the running pods, the pods
/// still pending ([`PENDING_PODS`](crate::nodes::PENDING_PODS)) are deleted.
pub fn shutdown_patch(strategy: &str) -> Json {
    json!({"spec": {"shutdown": strategy}})
}

/// Whether a text is a valid label value, `([a-z0-9]([a-z0-9._-]*[a-z0-9])?)?`.
pub fn is_label_value(text: &str) -> bool {
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^([a-z0-9]([a-z0-9._-]*[a-z0-9])?)?$").expect("a valid pattern")
    });
    text.len() <= LABEL_MAX && PATTERN.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_of_gib() {
        assert_eq!(gi(2.0), "2Gi");
        assert_eq!(gi(-0.0), "0Gi");
        assert_eq!(gi(0.5), "0.5Gi");
        assert_eq!(gi(1e-05), "1e-05Gi");
        assert_eq!(gi(1.25e16), "12500000000000000Gi");
    }

    #[test]
    fn label_values() {
        assert_eq!(label_value("g1"), "g1");
        let label = label_value(&format!("Team A/{}", "x".repeat(80)));
        assert!(is_label_value(&label), "{label}");
        assert!(label.starts_with("team-a-xxx"));
        assert_eq!(label_value("").len(), 0);
        assert_eq!(label_value("...").len(), LABEL_HASH);
    }
}
