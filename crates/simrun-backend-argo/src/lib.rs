//! The backend of simrun on a cluster of Argo Workflows, Kueue and `BuildKit`,
//! `simrun.argo` and `simrun.service.argo_backend`.
//!
//! A run is an Argo `Workflow` ([`workflow::to_argo`]) in the namespace of the
//! cluster, whose pods Kueue admits and preempts; its status is read from the
//! nodes of its DAG ([`status::workflow_status`]). The capacity of the worker
//! nodes and the pods of the runs ([`nodes`]), the reservations of nodes (the
//! taint and the label `simrun/reserved`, [`reservation`]) and the images (the
//! registry and the Jobs of `buildctl`, [`build`]) are the answers and the
//! bodies of the Kubernetes API.
//!
//! The functions are pure: they take and give the objects of the API as JSON,
//! as the python implementation reads and writes them, which the parity tests
//! (`tests/parity.rs`) check against the goldens of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`).
//! A refusal is [`BackendError::Invalid`](simrun_core::backend::BackendError)
//! with the message of python (a `ValueError`, or a field of an object of the
//! API which python indexes and which is missing). What talks to the API
//! server is no part of them.

pub mod build;
pub mod kube;
pub mod nodes;
mod py;
pub mod quantity;
pub mod reservation;
pub mod status;
pub mod workflow;

pub use build::{build_job, build_name, context_files, context_map, manifest_url};
pub use nodes::{
    TaskPod, cluster_nodes, is_run_pod, log_pods, node_from, placement_of, pod_requests, task_node,
};
pub use reservation::{reserve_patch, unreserve_patch};
pub use status::workflow_status;
pub use workflow::{label_value, to_argo, workflow_name};
