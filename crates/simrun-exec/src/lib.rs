//! The harness of simrun in Rust: the carriers of the unit ABI
//! `simrun.unit/1` (native, wasm, serve, command, and python, a python plugin
//! as the carrier `serve` of `python -m simrun.unit_serve`), the ledger on a
//! filesystem, the host services, the commands of a pod (`simrun-worker`,
//! `simrun-merge`, `simrun-exec`) and the conformance kit of a unit module
//! (`simrun-abi`).
//!
//! It keeps the environment (`SIMRUN_*` of `simrun_core::podspec`), the exit
//! codes, the ledger, the reports and the progress lines of the python harness
//! of simrun 0.5, which the goldens of its tests fix (`docs/unit-abi.md`).

pub mod carrier;
pub mod cgroup;
pub mod clock;
#[cfg(target_os = "macos")]
pub mod darwin;
pub mod env;
pub mod harness;
pub mod kit;
pub mod ledger_fs;
pub mod log;
pub mod memory;
/// JSON as python's `json.dumps` writes it, `simrun_core::pyjson`.
pub use simrun_core::pyjson;
pub mod registry;
pub mod report;
pub mod services;
pub mod sources;
pub mod worker;
