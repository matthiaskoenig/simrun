//! The core of simrun: the model of a workflow and its validation, the manifests
//! of the task types, the planner, the learned resources and the estimate, the same code natively and in a browser
//! (`simrun-wasm`).
//!
//! It behaves as the python implementation (`simrun.workflow`,
//! `simrun.service.app.validate_workflow`, `simrun.planner`): the same
//! refusals with the same messages and the same plans, which the parity tests
//! (`tests/parity.rs`) check against the goldens the python implementation
//! writes (the python implementation of simrun 0.5 (its `scripts/rust_parity.py`)). The design is
//! `docs/superpowers/specs/2026-11-29-rust-wasm-design.md`.

pub mod admission;
pub mod backend;
pub mod config;
pub mod cwl;
pub mod error;
pub mod estimate;
pub mod ledger;
pub mod manifest;
pub mod planner;
pub mod podspec;
pub mod pyfmt;
pub mod pyjson;
pub mod resources;
pub mod schema;
pub mod store;
pub mod time;
pub mod validate;
pub mod value;
pub mod workflow;
pub mod yaml;

/// The ABI of the WebAssembly modules of task units, see the design.
pub const UNIT_ABI: &str = "simrun.unit/1";

pub use error::{FieldError, Loc};
pub use manifest::{Manifest, Registry};
pub use planner::{Node, PlanError, PodShape, ResolvedResources, TaskPlan, plan_task};
pub use validate::{ValidationResult, validate, validate_workflow};
pub use value::Value;
pub use workflow::{
    Priority, SplitMode, TaskSpec, Workflow, WorkflowError, load_workflow, workflow_yaml,
};
