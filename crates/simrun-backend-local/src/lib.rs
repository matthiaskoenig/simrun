//! The local backend of simrun, `simrun.service.local_backend`: the tasks of a
//! run as processes on this machine, cores shared across runs.
//!
//! [`LocalBackend`] runs the DAG of a run without a cluster: a split task as its
//! coordinator (`simrun-worker` with `SIMRUN_ROLE=base` and `SIMRUN_MERGE=1`,
//! which merges itself, so one process per split task), the command of an
//! unsplit plugin type through `simrun-exec`, and a `command` task with its args
//! directly or in its image with `docker run` (a container named after the run,
//! the node and the attempt, killed with `docker kill` on a cancel). The harness
//! is the Rust one of `simrun-exec` (native and wasm units on threads, the
//! implementation chosen native > wasm > serve > command > python); a type
//! whose implementation is `python` runs in the python harness, which the Rust
//! harness replaces itself with (its bridge). The nodes and phases of a status
//! are the ones of the Argo workflow of the run, so the controller decides the
//! states of the tasks as on the cluster.
//!
//! Every process runs in its own process group with its output in
//! `<task dir>/logs/<node>-<attempt>.log`; while it runs, `<node>-<attempt>.pid`
//! beside the log names it, so a service which starts after one which died
//! without ending its processes kills them ([`LocalBackend::kill_orphans`]). A
//! run with snapshots gets a venv of its own ([`env`]), created when its first
//! process starts and removed at its end.

pub mod backend;
pub mod env;
pub mod process;

pub use backend::{Learned, LearnedFn, LocalBackend, Options, View};
