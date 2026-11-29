//! The service of simrun in Rust: the HTTP API of `simrun.service.app`, the
//! stateless controller, the index of the runs, the learned resources and the
//! local service of a project (`.simrun/`), `simrun serve --local`.

pub mod api;
pub mod auth;
pub mod compare;
pub mod edits;
pub mod engine;
pub mod local;
pub mod random;
pub mod service_log;
pub mod settings;
pub mod snapshots;
pub mod task_types;
