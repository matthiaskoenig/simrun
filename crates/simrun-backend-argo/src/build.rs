//! The images of the runs, `simrun.service.argo_backend`: an image is built by
//! a Job of `buildctl`, which sends the build context (a `ConfigMap` of its
//! files, owned by the Job) to the `BuildKit` daemon of the cluster and pushes
//! the image to the registry with the credentials of the optional Secret
//! [`REGISTRY_AUTH_SECRET`]; whether the registry has an image is asked its
//! API ([`manifest_url`], [`MANIFEST_TYPES`]).

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use simrun_core::backend::BackendError;
use simrun_core::config::ClusterConfig;
use simrun_core::pyfmt::repr_str;

use crate::workflow::{WORKER_LABEL, hex};

/// The Secret of the credentials of the registry, optional.
pub const REGISTRY_AUTH_SECRET: &str = "simrun-registry-auth";
/// The bytes of a build context at most: a `ConfigMap` holds at most 1 MiB.
pub const MAX_CONTEXT_BYTES: usize = 1_000_000;
/// Seconds a build may take.
pub const BUILD_TIMEOUT_S: f64 = 3600.0;
/// Seconds between two reads of the Job of a build.
pub const BUILD_POLL_S: f64 = 2.0;
/// Seconds a finished Job of a build is kept.
pub const BUILD_TTL_S: i64 = 600;
/// The bytes of a log of a pod read at most, into the memory of the service.
pub const LOG_LIMIT_BYTES: u64 = crate::nodes::LOG_LIMIT_BYTES;
/// The media types of the manifests of an image the registry is asked for.
pub const MANIFEST_TYPES: [&str; 4] = [
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

/// The header `Accept` of the question for a manifest.
pub fn manifest_accept() -> String {
    MANIFEST_TYPES.join(", ")
}

/// The affinity of the pods of the infrastructure: off the nodes of the runs.
pub fn off_workers() -> Json {
    json!({
        "nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {
                "nodeSelectorTerms": [
                    {"matchExpressions": [{"key": WORKER_LABEL, "operator": "DoesNotExist"}]}
                ]
            }
        }
    })
}

/// The URL of the manifest of an image of the registry of the cluster.
///
/// The image is `<registry>/<repository>[:<tag>|@<digest>]`, `latest` without
/// either.
///
/// # Errors
///
/// The image is not in the registry of the cluster.
pub fn manifest_url(reference: &str, config: &ClusterConfig) -> Result<String, BackendError> {
    let (host, rest) = reference.split_once('/').unwrap_or((reference, ""));
    if host != config.registry || rest.is_empty() {
        return Err(BackendError::Invalid(format!(
            "the image {} is not in the registry {}",
            repr_str(reference),
            config.registry
        )));
    }
    let (repository, tag) = match rest.split_once('@') {
        Some(parts) => parts,
        None => rest.rsplit_once(':').unwrap_or((rest, "latest")),
    };
    let base = match config.registry_url.as_deref() {
        Some(url) if !url.is_empty() => url.to_owned(),
        _ => format!("http://{}", config.registry),
    };
    let base = base.trim_end_matches('/');
    Ok(format!("{base}/v2/{repository}/manifests/{tag}"))
}

/// The name of the Job of a build: `simrun-build-<hash of the image>-<suffix>`,
/// the suffix random, six hex digits.
pub fn build_name(reference: &str, suffix: &str) -> String {
    let digest = hex(&Sha256::digest(reference.as_bytes()));
    format!("simrun-build-{}-{suffix}", &digest[..10])
}

/// The Job which builds the image `reference` of the build context in the
/// `ConfigMap` of the same name, off the worker nodes.
pub fn build_job(name: &str, reference: &str, config: &ClusterConfig) -> Json {
    let resources = json!({"cpu": "200m", "memory": "256Mi"});
    json!({
        "metadata": {"name": name, "labels": {"app": "simrun-build"}},
        "spec": {
            "backoffLimit": 0,
            "ttlSecondsAfterFinished": BUILD_TTL_S,
            "template": {
                "metadata": {"labels": {"app": "simrun-build"}},
                "spec": {
                    "restartPolicy": "Never",
                    "affinity": off_workers(),
                    "containers": [{
                        "name": "buildctl",
                        "image": config.buildctl_image,
                        "command": [
                            "buildctl",
                            "--addr",
                            config.buildkit,
                            "build",
                            "--frontend",
                            "dockerfile.v0",
                            "--local",
                            "context=/context",
                            "--local",
                            "dockerfile=/context",
                            "--output",
                            format!("type=image,name={reference},push=true"),
                        ],
                        "env": [{"name": "DOCKER_CONFIG", "value": "/docker"}],
                        "resources": {"requests": resources, "limits": resources},
                        "volumeMounts": [
                            {"name": "context", "mountPath": "/context"},
                            {"name": "docker", "mountPath": "/docker"},
                        ],
                    }],
                    "volumes": [
                        {"name": "context", "configMap": {"name": name}},
                        {
                            "name": "docker",
                            "secret": {"secretName": REGISTRY_AUTH_SECRET, "optional": true},
                        },
                    ],
                },
            },
        },
    })
}

/// The files of a flat build context, base64 by name, in the order of their
/// names.
///
/// # Errors
///
/// The context has a directory, is larger than a `ConfigMap` holds
/// ([`MAX_CONTEXT_BYTES`] of base64) or cannot be read.
pub fn context_files(context: &Path) -> Result<IndexMap<String, String>, BackendError> {
    let failed =
        |error: std::io::Error| BackendError::Failed(format!("{}: {error}", context.display()));
    let mut paths: Vec<_> = std::fs::read_dir(context)
        .map_err(failed)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(failed)?;
    paths.sort();
    let mut files = IndexMap::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !path.is_file() {
            return Err(BackendError::Invalid(format!(
                "the build context has a directory: {name}"
            )));
        }
        let bytes = std::fs::read(&path).map_err(failed)?;
        files.insert(name, STANDARD.encode(bytes));
    }
    if files.values().map(String::len).sum::<usize>() > MAX_CONTEXT_BYTES {
        return Err(BackendError::Invalid(format!(
            "the build context {} is larger than 1 MB",
            context.display()
        )));
    }
    Ok(files)
}

/// The `ConfigMap` of a build context, owned by the Job `name` of the uid
/// `uid`, so it goes with the Job.
pub fn context_map(name: &str, uid: &str, files: &IndexMap<String, String>) -> Json {
    json!({
        "metadata": {
            "name": name,
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": name, "uid": uid}],
        },
        "binaryData": files,
    })
}
