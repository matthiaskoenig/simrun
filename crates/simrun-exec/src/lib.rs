//! The harness of simrun in Rust: the carriers of the unit ABI
//! `simrun.unit/1` (native, wasm, serve, command, and the python bridge),
//! the ledger on a filesystem, the host services, the commands of a pod
//! (`simrun-worker`, `simrun-merge`, `simrun-exec`) and the conformance kit
//! of a unit module (`simrun-abi`).
//!
//! It behaves as the python harness (`simrun.worker`, `simrun.ledger`,
//! `simrun.cgroup`): the same environment (`SIMRUN_*` of `simrun.podspec`),
//! exit codes, ledger, reports and progress lines, which the parity tests
//! (`tests/test_rust_harness.py`) check by running the same task with both.
//! It is the default harness with the binaries of the wheel `simrun-bin`
//! (`crates/simrun-bin`); `SIMRUN_HARNESS=python` hands a task to the python
//! one (`docs/unit-abi.md`).

pub mod bridge;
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
