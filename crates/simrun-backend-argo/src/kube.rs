//! [`ArgoBackend`]: the backend of the service on a cluster of Argo Workflows and
//! Kueue, `simrun.service.argo_backend.ArgoBackend`, over the Kubernetes API with
//! kube-rs.
//!
//! The calls of the trait [`Backend`] are synchronous, kube-rs is asynchronous:
//! the backend has a runtime of its own, a call runs there and its caller waits
//! for the answer, so it can be called from any thread (the controller, the
//! blocking threads of the routes). A thread of the runtime watches the
//! workflows of the runs and calls the callbacks of `subscribe` on every event.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use indexmap::IndexMap;
use k8s_openapi::api::batch::v1::{Job, JobStatus};
use k8s_openapi::api::core::v1::{ConfigMap, Node as KubeNode, Pod};
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, LogParams, Patch,
    PatchParams, PostParams, PropagationPolicy, WatchEvent, WatchParams,
};
use serde_json::Value as Json;
use simrun_core::backend::{
    Backend, BackendError, BackendKind, BackendStatus, Callback, Placement, PodLog,
};
use simrun_core::config::ClusterConfig;
use simrun_core::manifest::Registry;
use simrun_core::planner::{Node, TaskPlan};
use simrun_core::store::RunRecord;

use crate::build::{
    BUILD_POLL_S, BUILD_TIMEOUT_S, build_job, build_name, context_files, context_map,
    manifest_accept, manifest_url,
};
use crate::nodes::{
    ACTIVE_PODS, LOG_LIMIT_BYTES, PENDING_PODS, cluster_nodes, log_pods, log_unavailable,
    placement_of,
};
use crate::reservation::{reserve_patch, unreserve_patch};
use crate::status::workflow_status;
use crate::workflow::{
    CONTAINER, GROUP, PLURAL, RUN_LABEL, VERSION, WATCH_RETRY_S, WATCH_TIMEOUT_S, WORKER_LABEL,
    WORKFLOW_LABEL, shutdown_patch, to_argo,
};
/// Seconds a call of the API may take.
pub const CALL_TIMEOUT_S: f64 = 120.0;

/// The backend of the service on a cluster of Argo Workflows and Kueue.
pub struct ArgoBackend {
    config: ClusterConfig,
    runtime: tokio::runtime::Runtime,
    client: kube::Client,
    callbacks: Arc<Mutex<Vec<Arc<Callback>>>>,
    watching: AtomicBool,
    closed: Arc<AtomicBool>,
    stop: Arc<tokio::sync::Notify>,
}

impl std::fmt::Debug for ArgoBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArgoBackend")
            .field("namespace", &self.config.namespace)
            .finish_non_exhaustive()
    }
}

/// A failure of the API: its status, if it answered one, and the message.
fn failed(error: &kube::Error) -> BackendError {
    BackendError::Failed(format!("the Kubernetes API: {error}"))
}

/// The status code of an answer of the API which refused a call.
fn status_of(error: &kube::Error) -> Option<u16> {
    match error {
        kube::Error::Api(status) => Some(status.code),
        _ => None,
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Json {
    serde_json::to_value(value).unwrap_or(Json::Null)
}

impl ArgoBackend {
    /// The backend of a cluster; the client of the service account of the pod,
    /// else of the kubeconfig of `KUBECONFIG` or `~/.kube/config`.
    ///
    /// # Errors
    ///
    /// No configuration of a cluster is found or the runtime cannot start.
    pub fn new(config: ClusterConfig) -> Result<Self, BackendError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("simrun-kube")
            .enable_all()
            .build()
            .map_err(|e| BackendError::Failed(e.to_string()))?;
        let client = runtime
            .block_on(kube::Client::try_default())
            .map_err(|e| BackendError::Failed(format!("the Kubernetes client: {e}")))?;
        Ok(Self::with_client(config, runtime, client))
    }

    /// The backend of a client made on `runtime`.
    pub fn with_client(
        config: ClusterConfig,
        runtime: tokio::runtime::Runtime,
        client: kube::Client,
    ) -> Self {
        Self {
            config,
            runtime,
            client,
            callbacks: Arc::new(Mutex::new(Vec::new())),
            watching: AtomicBool::new(false),
            closed: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Run a call on the runtime of the backend and wait for its answer.
    fn call<T: Send + 'static>(
        &self,
        f: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Result<T, BackendError> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.runtime.spawn(async move {
            let _ = sender.send(f.await);
        });
        receiver
            .recv_timeout(Duration::from_secs_f64(CALL_TIMEOUT_S))
            .map_err(|_| {
                BackendError::Failed(format!(
                    "the Kubernetes API did not answer within {CALL_TIMEOUT_S} s"
                ))
            })
    }

    fn workflows(&self) -> Api<DynamicObject> {
        let kind = GroupVersionKind::gvk(GROUP, VERSION, "Workflow");
        let resource = ApiResource::from_gvk_with_plural(&kind, PLURAL);
        Api::namespaced_with(self.client.clone(), &self.config.namespace, &resource)
    }

    fn pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    /// The pods of the namespace with the labels and fields, as JSON.
    fn list_pods(&self, labels: &str, fields: Option<&str>) -> Result<Vec<Json>, BackendError> {
        let pods = self.pods();
        let mut params = ListParams::default().labels(labels);
        if let Some(fields) = fields {
            params = params.fields(fields);
        }
        let listed = self
            .call(async move { pods.list(&params).await })?
            .map_err(|e| failed(&e))?;
        Ok(listed.items.iter().map(to_json).collect())
    }

    /// Shut a workflow down and delete its pods still pending: Argo stops the
    /// running pods, a pod waiting for its admission by Kueue never runs.
    fn shutdown(&self, name: &str, strategy: &str) -> Result<(), BackendError> {
        let workflows = self.workflows();
        let (owned, body) = (name.to_owned(), shutdown_patch(strategy));
        let patched = self.call(async move {
            workflows
                .patch(&owned, &PatchParams::default(), &Patch::Merge(&body))
                .await
        })?;
        match patched {
            Err(error) if status_of(&error) == Some(404) => {
                return Err(BackendError::Unknown(name.to_owned()));
            }
            Err(error) => return Err(failed(&error)),
            Ok(_) => {}
        }
        let pending = self.list_pods(&format!("{WORKFLOW_LABEL}={name}"), Some(PENDING_PODS))?;
        for pod in pending {
            let Some(pod_name) = pod["metadata"]["name"].as_str().map(str::to_owned) else {
                continue;
            };
            let pods = self.pods();
            let deleted =
                self.call(async move { pods.delete(&pod_name, &DeleteParams::default()).await })?;
            if let Err(error) = deleted
                && status_of(&error) != Some(404)
            {
                return Err(failed(&error));
            }
        }
        Ok(())
    }

    fn node(&self, node: &str) -> Result<Json, BackendError> {
        let nodes: Api<KubeNode> = Api::all(self.client.clone());
        let owned = node.to_owned();
        match self.call(async move { nodes.get(&owned).await })? {
            Ok(found) => Ok(to_json(&found)),
            Err(error) if status_of(&error) == Some(404) => {
                Err(BackendError::Failed(format!("unknown node {node}")))
            }
            Err(error) => Err(failed(&error)),
        }
    }

    fn patch_node(&self, node: &str, body: Json) -> Result<(), BackendError> {
        let nodes: Api<KubeNode> = Api::all(self.client.clone());
        let owned = node.to_owned();
        self.call(async move {
            nodes
                .patch(&owned, &PatchParams::default(), &Patch::Merge(&body))
                .await
        })?
        .map(|_| ())
        .map_err(|e| failed(&e))
    }

    fn notify(callbacks: &Mutex<Vec<Arc<Callback>>>) {
        let callbacks: Vec<Arc<Callback>> = callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for callback in callbacks {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())).is_err() {
                log::error!("a callback of a change of a workflow failed");
            }
        }
    }

    /// Watch the workflows of the runs until closed; start again after a failure.
    async fn watch(
        workflows: Api<DynamicObject>,
        callbacks: Arc<Mutex<Vec<Arc<Callback>>>>,
        closed: Arc<AtomicBool>,
        stop: Arc<tokio::sync::Notify>,
    ) {
        let mut version = "0".to_owned();
        while !closed.load(Ordering::SeqCst) {
            let params = WatchParams::default()
                .labels(RUN_LABEL)
                .timeout(u32::try_from(WATCH_TIMEOUT_S).unwrap_or(u32::MAX));
            let stream = match workflows.watch(&params, &version).await {
                Ok(stream) => stream,
                Err(error) => {
                    log::warn!(
                        "the watch of the workflows failed ({error}), it starts again in {WATCH_RETRY_S} s"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs_f64(WATCH_RETRY_S)) => {}
                        () = stop.notified() => {}
                    }
                    continue;
                }
            };
            let mut stream = std::pin::pin!(stream);
            loop {
                let event = tokio::select! {
                    event = stream.next() => event,
                    () = stop.notified() => None,
                };
                match event {
                    None => break,
                    Some(Ok(WatchEvent::Error(error))) => {
                        // a version which is too old: watch from now
                        if error.code == 410 {
                            "0".clone_into(&mut version);
                        }
                        log::info!("the watch of the workflows ended: {}", error.message);
                        break;
                    }
                    Some(Ok(event)) => {
                        let object = match &event {
                            WatchEvent::Added(o)
                            | WatchEvent::Modified(o)
                            | WatchEvent::Deleted(o) => Some(o),
                            WatchEvent::Bookmark(b) => {
                                version.clone_from(&b.metadata.resource_version);
                                None
                            }
                            WatchEvent::Error(_) => None,
                        };
                        if let Some(object) = object {
                            if let Some(v) = &object.metadata.resource_version {
                                version.clone_from(v);
                            }
                            let callbacks = Arc::clone(&callbacks);
                            let _ =
                                tokio::task::spawn_blocking(move || Self::notify(&callbacks)).await;
                        }
                    }
                    Some(Err(error)) => {
                        // the API server or a proxy ended the connection: watch on
                        log::info!("the watch of the workflows was cut ({error}), again");
                        break;
                    }
                }
                if closed.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    }

    /// Wait for the Job of a build: done, failed with the logs of its pod, or
    /// out of time.
    fn wait_for_build(&self, name: &str, reference: &str) -> Result<(), BackendError> {
        let deadline = Instant::now() + Duration::from_secs_f64(BUILD_TIMEOUT_S);
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.config.namespace);
        while Instant::now() < deadline {
            let (jobs, owned) = (jobs.clone(), name.to_owned());
            let job = self
                .call(async move { jobs.get(&owned).await })?
                .map_err(|e| failed(&e))?;
            let status = job.status.unwrap_or_default();
            if status.succeeded.unwrap_or(0) > 0 {
                log::info!("built {reference}");
                return Ok(());
            }
            if job_failed(&status) {
                return Err(BackendError::Failed(format!(
                    "the build of {reference} failed:\n{}",
                    self.job_logs(name)
                )));
            }
            std::thread::sleep(Duration::from_secs_f64(BUILD_POLL_S));
        }
        Err(BackendError::Failed(format!(
            "the build of {reference} took longer than {BUILD_TIMEOUT_S} s"
        )))
    }

    fn job_logs(&self, name: &str) -> String {
        let Ok(pods) = self.list_pods(&format!("job-name={name}"), None) else {
            return String::new();
        };
        let mut texts = Vec::new();
        for pod in pods {
            let Some(pod_name) = pod["metadata"]["name"].as_str().map(str::to_owned) else {
                continue;
            };
            let api = self.pods();
            let params = LogParams {
                tail_lines: Some(50),
                ..LogParams::default()
            };
            let owned = pod_name.clone();
            match self.call(async move { api.logs(&owned, &params).await }) {
                Ok(Ok(text)) => texts.push(text),
                Ok(Err(error)) => texts.push(format!("(no logs of {pod_name}: {error})")),
                Err(error) => texts.push(format!("(no logs of {pod_name}: {error})")),
            }
        }
        texts.join("\n")
    }
}

impl Backend for ArgoBackend {
    fn name(&self) -> &'static str {
        "argo"
    }

    fn kind(&self) -> BackendKind {
        BackendKind::Cluster
    }

    fn runs_images(&self) -> bool {
        true
    }

    fn extra_workers(&self) -> bool {
        true
    }

    /// Create the workflow of a run; a workflow of its name which exists is
    /// taken as submitted, so a resumed submission creates it once.
    fn submit(
        &self,
        record: &RunRecord,
        plans: &IndexMap<String, TaskPlan>,
        types: &Registry,
        cluster: &ClusterConfig,
    ) -> Result<String, BackendError> {
        let manifest = to_argo(record, plans, types, cluster)?;
        let name = manifest["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let object: DynamicObject = serde_json::from_value(manifest)
            .map_err(|e| BackendError::Invalid(format!("the workflow: {e}")))?;
        let workflows = self.workflows();
        match self.call(async move { workflows.create(&PostParams::default(), &object).await })? {
            Ok(created) => Ok(created.metadata.name.unwrap_or(name)),
            Err(error) if status_of(&error) == Some(409) => Ok(name),
            Err(error) => Err(failed(&error)),
        }
    }

    /// The first subscription starts the watch of the workflows, which every
    /// subscription shares.
    fn subscribe(&self, callback: Callback) {
        self.callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(callback));
        if !self.watching.swap(true, Ordering::SeqCst) {
            self.runtime.spawn(Self::watch(
                self.workflows(),
                Arc::clone(&self.callbacks),
                Arc::clone(&self.closed),
                Arc::clone(&self.stop),
            ));
        }
    }

    fn status(&self, name: &str) -> Result<BackendStatus, BackendError> {
        let workflows = self.workflows();
        let owned = name.to_owned();
        match self.call(async move { workflows.get(&owned).await })? {
            Ok(workflow) => workflow_status(&to_json(&workflow)),
            Err(error) if status_of(&error) == Some(404) => {
                Err(BackendError::Unknown(name.to_owned()))
            }
            Err(error) => Err(failed(&error)),
        }
    }

    fn cancel(&self, name: &str) -> Result<(), BackendError> {
        self.shutdown(name, "Terminate")
    }

    fn stop(&self, name: &str) -> Result<(), BackendError> {
        self.shutdown(name, "Stop")
    }

    /// The logs of the main containers of the pods of a task, oldest first: a
    /// log per pod which still exists, at most `LOG_LIMIT_BYTES` of each.
    fn logs(
        &self,
        name: &str,
        task_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<Vec<PodLog>, BackendError> {
        let pods = self.list_pods(&format!("{WORKFLOW_LABEL}={name}"), None)?;
        let mut found = Vec::new();
        for pod in log_pods(&pods, name, task_id)? {
            let params = LogParams {
                container: Some(CONTAINER.to_owned()),
                limit_bytes: Some(LOG_LIMIT_BYTES as i64),
                tail_lines: tail_lines.map(|n| n as i64),
                ..LogParams::default()
            };
            let (api, owned) = (self.pods(), pod.pod.clone());
            let text = match self.call(async move { api.logs(&owned, &params).await })? {
                Ok(text) => text,
                Err(kube::Error::Api(status)) => {
                    log_unavailable(status.code, Some(status.reason.as_str()))
                }
                Err(error) => format!("(no logs: {error})\n"),
            };
            found.push(PodLog {
                node: pod.node,
                pod: pod.pod,
                text,
                done: pod.done,
            });
        }
        Ok(found)
    }

    /// The worker nodes on which pods can run, with their reservations; their
    /// capacity is the allocatable one less the requests of the pods bound to
    /// them which have not terminated and are no pods of runs (Kueue counts
    /// those itself).
    fn nodes(&self) -> Vec<Node> {
        let nodes_api: Api<KubeNode> = Api::all(self.client.clone());
        let pods_api: Api<Pod> = Api::all(self.client.clone());
        let listed = self.call(async move {
            let nodes = nodes_api
                .list(&ListParams::default().labels(&format!("{WORKER_LABEL}=true")))
                .await?;
            let pods = pods_api
                .list(&ListParams::default().fields(ACTIVE_PODS))
                .await?;
            Ok::<_, kube::Error>((nodes, pods))
        });
        let (nodes, pods) = match listed {
            Ok(Ok(listed)) => listed,
            Ok(Err(error)) => {
                log::error!("the nodes of the cluster: {error}");
                return Vec::new();
            }
            Err(error) => {
                log::error!("the nodes of the cluster: {error}");
                return Vec::new();
            }
        };
        let nodes: Vec<Json> = nodes.items.iter().map(to_json).collect();
        let pods: Vec<Json> = pods.items.iter().map(to_json).collect();
        cluster_nodes(&nodes, &pods, &self.config.namespace).unwrap_or_else(|error| {
            log::error!("the nodes of the cluster: {error}");
            Vec::new()
        })
    }

    /// The pods of the runs which have not terminated, with nodes and requests.
    fn placements(&self) -> Vec<Placement> {
        match self.list_pods(WORKFLOW_LABEL, Some(ACTIVE_PODS)) {
            Ok(pods) => pods
                .iter()
                .filter_map(|pod| match placement_of(pod) {
                    Ok(placement) => placement,
                    Err(error) => {
                        log::error!("a pod of a run: {error}");
                        None
                    }
                })
                .collect(),
            Err(error) => {
                log::error!("the pods of the runs: {error}");
                Vec::new()
            }
        }
    }

    /// Taint and label a node for a run; the taint replaces a reservation the
    /// node had, the resource version guards the taints against a concurrent
    /// change.
    fn reserve(&self, node: &str, run_id: &str) -> Result<(), BackendError> {
        let current = self.node(node)?;
        self.patch_node(node, reserve_patch(&current, run_id)?)?;
        log::info!("node {node} reserved for run {run_id}");
        Ok(())
    }

    /// Remove the taint and the label of the reservation of a run.
    fn unreserve(&self, node: &str, run_id: &str) -> Result<(), BackendError> {
        let current = self.node(node)?;
        if let Some(body) = unreserve_patch(&current, run_id)? {
            self.patch_node(node, body)?;
            log::info!("node {node} released by run {run_id}");
        }
        Ok(())
    }

    /// Build the image of a flat build context with `BuildKit` (a Job of
    /// `buildctl` with the context in a `ConfigMap` it owns) and push it.
    fn build_image(&self, context: &Path, reference: &str) -> Result<(), BackendError> {
        let files = context_files(context)?;
        // six hex digits which differ between two builds of one reference
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let suffix = format!(
            "{:06x}",
            (nanos ^ std::process::id().rotate_left(16)) & 0x00ff_ffff
        );
        let name = build_name(reference, &suffix);
        let namespace = self.config.namespace.clone();
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &namespace);
        let job: Job = serde_json::from_value(build_job(&name, reference, &self.config))
            .map_err(|e| BackendError::Failed(format!("the build job: {e}")))?;
        let created = {
            let jobs = jobs.clone();
            self.call(async move { jobs.create(&PostParams::default(), &job).await })?
                .map_err(|e| failed(&e))?
        };
        // deleted in every case: its pod would wait for a context never stored
        let built = (|| {
            let uid = created.metadata.uid.clone().unwrap_or_default();
            let config_map: ConfigMap = serde_json::from_value(context_map(&name, &uid, &files))
                .map_err(|e| BackendError::Failed(format!("the build context: {e}")))?;
            let maps: Api<ConfigMap> = Api::namespaced(self.client.clone(), &namespace);
            self.call(async move { maps.create(&PostParams::default(), &config_map).await })?
                .map_err(|e| failed(&e))?;
            log::info!("building {reference} in the job {name}");
            self.wait_for_build(&name, reference)
        })();
        let owned = name.clone();
        let params = DeleteParams {
            propagation_policy: Some(PropagationPolicy::Background),
            ..DeleteParams::default()
        };
        match self.call(async move { jobs.delete(&owned, &params).await }) {
            Ok(Err(error)) if status_of(&error) != Some(404) => {
                log::warn!("deleting the build job {name} failed: {error}");
            }
            _ => {}
        }
        built
    }

    /// Whether the registry has the image, by a HEAD of its manifest.
    ///
    /// # Errors
    ///
    /// The image is not in the registry of the cluster, or the registry answered
    /// neither found nor not found.
    fn has_image(&self, reference: &str) -> Result<bool, BackendError> {
        let url = manifest_url(reference, &self.config)?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into();
        let response = agent
            .head(&url)
            .header("Accept", manifest_accept())
            .call()
            .map_err(|e| BackendError::Failed(format!("the registry at {url}: {e}")))?;
        match response.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            status => Err(BackendError::Failed(format!(
                "the registry answered {status} for {url}"
            ))),
        }
    }

    /// Stop the watch of the workflows.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
    }
}

/// Whether a Job failed: a failed pod counted, or a condition of the failure.
///
/// The Job has the condition `FailureTarget` before it counts its pod, which it
/// may never do: a pod evicted for the disk of its node stays uncounted.
fn job_failed(status: &JobStatus) -> bool {
    status.failed.unwrap_or(0) > 0
        || status
            .conditions
            .iter()
            .flatten()
            .any(|c| (c.type_ == "Failed" || c.type_ == "FailureTarget") && c.status == "True")
}

#[cfg(test)]
mod job_tests {
    use k8s_openapi::api::batch::v1::{JobCondition, JobStatus};

    fn condition(kind: &str, status: &str) -> JobCondition {
        JobCondition {
            type_: kind.to_owned(),
            status: status.to_owned(),
            ..JobCondition::default()
        }
    }

    #[test]
    fn a_job_fails_by_its_pods_or_its_conditions() {
        assert!(!super::job_failed(&JobStatus::default()));
        let counted = JobStatus {
            failed: Some(1),
            ..JobStatus::default()
        };
        assert!(super::job_failed(&counted));
        for kind in ["FailureTarget", "Failed"] {
            let status = JobStatus {
                conditions: Some(vec![condition(kind, "True")]),
                ..JobStatus::default()
            };
            assert!(super::job_failed(&status), "{kind}");
        }
        let other = JobStatus {
            conditions: Some(vec![
                condition("Failed", "False"),
                condition("Suspended", "True"),
            ]),
            ..JobStatus::default()
        };
        assert!(!super::job_failed(&other));
    }
}
