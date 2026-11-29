//! The configuration of the cluster the runs are submitted to, `simrun.config`.

use serde::{Deserialize, Serialize};

/// The base image of the images of the environments, `DEFAULT_BASE_IMAGE`.
pub const DEFAULT_BASE_IMAGE: &str = "astral-sh/uv:0.13.7-python3.14-trixie-slim@sha256:e80c05a310400cfc90af00b5b7271ef9ad24816e3265e1162af8a678e1aad099";
/// About the seconds from the creation of a pod to its first unit on the cluster.
pub const POD_START_S: f64 = 10.0;

fn namespace() -> String {
    "simrun".to_owned()
}
fn store_claim() -> String {
    "simrun-store".to_owned()
}
fn store_mount() -> String {
    "/store".to_owned()
}
fn scratch_path() -> String {
    "/scratch".to_owned()
}
fn service_account() -> String {
    "simrun-workflow".to_owned()
}
fn buildkit() -> String {
    "tcp://buildkitd.simrun:1234".to_owned()
}
fn buildctl_image() -> String {
    "moby/buildkit:v0.34.2-rootless".to_owned()
}
fn base_image() -> String {
    DEFAULT_BASE_IMAGE.to_owned()
}
fn system_packages() -> Vec<String> {
    vec!["libexpat1".to_owned()]
}
fn grace_s() -> i64 {
    60
}
fn ttl_after_finished_s() -> i64 {
    86_400
}
fn pod_start_s() -> f64 {
    POD_START_S
}
fn harness() -> String {
    "rust".to_owned()
}

/// Where and how the pods of a run are placed in the cluster, `ClusterConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterConfig {
    /// Namespace of the workflows and their pods.
    #[serde(default = "namespace")]
    pub namespace: String,
    /// Kueue `LocalQueue` of the pods.
    #[serde(default = "namespace")]
    pub local_queue: String,
    /// `PersistentVolumeClaim` of the NFS run store.
    #[serde(default = "store_claim")]
    pub store_claim: String,
    /// Path the run store is mounted at in a pod.
    #[serde(default = "store_mount")]
    pub store_mount: String,
    /// Local scratch, a hostPath on the local disk of a node.
    #[serde(default = "scratch_path")]
    pub scratch_path: String,
    /// Host of the image registry inside the network.
    pub registry: String,
    /// URL of the API of the registry as the service reaches it.
    #[serde(default)]
    pub registry_url: Option<String>,
    /// Service account of the pods of the workflows.
    #[serde(default = "service_account")]
    pub service_account: String,
    /// Address of the `BuildKit` daemon.
    #[serde(default = "buildkit")]
    pub buildkit: String,
    /// Image of the job which sends a build to `BuildKit`.
    #[serde(default = "buildctl_image")]
    pub buildctl_image: String,
    /// The base image of the images of the environments.
    #[serde(default = "base_image")]
    pub base_image: String,
    /// The Debian packages the images of the environments install.
    #[serde(default = "system_packages")]
    pub system_packages: Vec<String>,
    /// Seconds a worker has to stop after SIGTERM.
    #[serde(default = "grace_s")]
    pub grace_s: i64,
    /// Seconds a finished workflow is kept.
    #[serde(default = "ttl_after_finished_s")]
    pub ttl_after_finished_s: i64,
    /// About the seconds from the creation of a pod to its first unit.
    #[serde(default = "pod_start_s")]
    pub pod_start_s: f64,
    /// The harness of the pods: `rust` (the binaries of `simrun-bin`) or
    /// `python`, the fallback.
    #[serde(default = "harness")]
    pub harness: String,
}

impl ClusterConfig {
    /// The configuration with a registry and the defaults, e.g. `local` for the
    /// local service.
    ///
    /// # Panics
    ///
    /// Never: the defaults are a valid configuration.
    pub fn with_registry(registry: &str) -> Self {
        serde_json::from_value(serde_json::json!({ "registry": registry }))
            .expect("the defaults of a cluster configuration")
    }

    /// The base image of the environments as the builds name it, `base_image_ref`:
    /// `base_image` below `registry`, unless its first component is a registry host
    /// (it has a `.` or a `:`, or is `localhost`).
    pub fn base_image_ref(&self) -> String {
        if let Some((first, _)) = self.base_image.split_once('/')
            && (first.contains('.') || first.contains(':') || first == "localhost")
        {
            return self.base_image.clone();
        }
        format!("{}/{}", self.registry, self.base_image)
    }
}
