//! The service of simrun in Rust: the HTTP API of `simrun.service.app`, the
//! stateless controller, the index of the runs, the learned resources and the
//! local service of a project (`.simrun/`), `simrun serve --local`.

/// The version of simrun this service is, `simrun.__version__` (bumped with it,
/// `.bumpversion.toml`): part of the identity of the images of the environments.
pub const SIMRUN_VERSION: &str = "0.5.0";

pub mod api;
pub mod auth;
pub mod cluster;
pub mod compare;
pub mod controller;
pub mod edits;
pub mod engine;
pub mod environment;
pub mod index;
pub mod local;
pub mod log_lines;
pub mod logs;
pub mod random;
pub mod resources;
pub mod service_log;
pub mod settings;
pub use simrun_client::snapshot as snapshots;
pub mod store;
pub mod submission;
pub mod task_types;
pub mod testing;
pub mod wiring;
