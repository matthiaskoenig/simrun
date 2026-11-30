//! The client of simrun in Rust, `simrun.client` and `simrun.snapshot`: the
//! calls of the API, the snapshots of the working trees of a submission (into a
//! store mounted here or uploaded), the plan of the tasks of the types
//! installed here, and the local service of a project directory, which the
//! command line (the crate `simrun-cli`, the binary `simrun`) and the MCP server (`simrun-mcp`) go through.
//!
//! The protocol of the API without I/O ([`api`]) builds without the feature
//! `native` and runs in the web app (`simrun-wasm`); everything else is
//! native. A snapshot has the content naming, manifest and provenance of the
//! python client, so runs and the links between snapshots do not depend on
//! which client made them.

pub mod api;

#[cfg(feature = "native")]
mod client;
#[cfg(feature = "native")]
pub mod git;
#[cfg(feature = "native")]
pub mod local;
#[cfg(feature = "native")]
pub mod plan;
#[cfg(feature = "native")]
mod random;
#[cfg(feature = "native")]
pub mod snapshot;

#[cfg(feature = "native")]
pub use client::{
    Client, Error, Options, Sources, WorkflowInput, provenance_json, read_workflow, workflow_value,
};

/// The message of an `OSError` of python: `[Errno <n>] <text>`, and `: <path>`
/// as `repr` writes it when there is one, e.g. `[Errno 2] No such file or
/// directory: 'wf.yaml'`; the text of an error which is no error of the system.
pub fn py_os_error(error: &std::io::Error, path: Option<&str>) -> String {
    let Some(code) = error.raw_os_error() else {
        return error.to_string();
    };
    let text = std::io::Error::from_raw_os_error(code).to_string();
    let text = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text);
    match path {
        Some(path) => format!(
            "[Errno {code}] {text}: {}",
            simrun_core::pyfmt::repr_str(path)
        ),
        None => format!("[Errno {code}] {text}"),
    }
}
