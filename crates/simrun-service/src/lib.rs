//! The service of simrun in Rust: the HTTP API of `simrun.service.app`, the
//! stateless controller, the index of the runs, the learned resources and the
//! local service of a project (`.simrun/`), `simrun serve --local`.

pub mod controller;
pub mod index;
pub mod logs;
pub mod resources;
pub mod service_log;
pub mod store;
pub mod submission;
pub mod testing;
