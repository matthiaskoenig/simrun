//! The carriers of the unit ABI: where an implementation runs and how the
//! host exchanges the messages of `simrun.unit/1` with it.
//!
//! - [`native::NativeCarrier`]: Rust compiled into the harness ([`simrun_unit::Units`]),
//! - [`wasm::WasmCarrier`]: a `wasm32-wasip1` reactor in wasmtime,
//! - [`serve::ServeCarrier`]: a process speaking JSON lines on stdio,
//! - [`command::CommandCarrier`]: argv templates, a process per operation.
//!
//! The python implementation is a [`serve::ServeCarrier`] of
//! `python -m simrun.unit_serve <type>` ([`crate::harness::python_argv`]). An
//! instance is one "process" of the ABI: `setup`
//! once, then units one after the other; a worker runs one instance per
//! thread. [`call`] runs an operation to its end: it routes the asks of the
//! implementation to the host services and tells the answers back.

pub mod command;
pub mod native;
pub mod serve;
pub mod wasm;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value as Json;
use simrun_unit::{Describe, Paths, Request, Response, UnitError};

use crate::services::Services;

/// Why an operation did not answer a result.
#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    /// The implementation answered an error.
    Unit(UnitError),
    /// The carrier died: killed (by the out of memory killer), or a module
    /// beyond its memory; retried with more memory (exit 137).
    Broken(String),
    /// The host interrupted it (a stop, a failure of another unit).
    Interrupted,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unit(error) => write!(f, "{error}"),
            Self::Broken(message) => write!(f, "broken: {message}"),
            Self::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl std::error::Error for CallError {}

/// Report progress of an instance: the unit (`None` in a merge or a run)
/// and the JSON object of the implementation.
pub type ProgressSink = Arc<dyn Fn(Option<u64>, &Json) + Send + Sync>;

/// A sink which drops the progress.
pub fn no_progress() -> ProgressSink {
    Arc::new(|_, _| {})
}

/// The directories of a task on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// The output, `task_dir/out`.
    pub out: PathBuf,
    /// The outputs the input ports read (or their staged copies).
    pub inputs: BTreeMap<String, PathBuf>,
    /// The scratch directory of the worker; an instance gets
    /// `scratch/instance-<slot>`.
    pub scratch: PathBuf,
    /// The directory of the task.
    pub task: PathBuf,
}

impl Dirs {
    /// The scratch directory of an instance, created.
    pub fn instance_scratch(&self, slot: usize) -> std::io::Result<PathBuf> {
        let dir = self.scratch.join(format!("instance-{slot}"));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// The real paths, as a process sees them.
    pub fn real_paths(&self, scratch: &std::path::Path) -> Paths {
        Paths {
            out: self.out.display().to_string(),
            inputs: self
                .inputs
                .iter()
                .map(|(port, path)| (port.clone(), path.display().to_string()))
                .collect(),
            scratch: scratch.display().to_string(),
            task: self.task.display().to_string(),
        }
    }
}

/// Interrupts the instances of a worker: kills the processes of the
/// carriers and the modules (an epoch of the engine).
#[derive(Default)]
pub struct Interrupter {
    pids: Mutex<BTreeSet<i32>>,
    engines: Mutex<Vec<wasmtime::Engine>>,
    interrupted: AtomicBool,
}

impl Interrupter {
    /// A new one, shared by the instances of a worker.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Track a process of an instance.
    pub fn add_pid(&self, pid: u32) {
        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid as i32);
    }

    /// Forget a process which ended.
    pub fn remove_pid(&self, pid: u32) {
        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(pid as i32));
    }

    /// Track the engine of modules.
    pub fn add_engine(&self, engine: &wasmtime::Engine) {
        self.engines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(engine.clone());
    }

    /// Whether the instances were interrupted.
    pub fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Kill the processes (SIGKILL) and trap the modules.
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
        for pid in self
            .pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            let _ = kill(Pid::from_raw(*pid), Signal::SIGKILL);
        }
        for engine in self
            .engines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            engine.increment_epoch();
        }
    }
}

/// A carrier of an implementation.
pub trait Carrier: Send + Sync {
    /// The kind of the implementation, as the manifest names it.
    fn kind(&self) -> &'static str;

    /// A new instance for the slot `slot` (a thread of a worker).
    fn instance(&self, slot: usize) -> Result<Box<dyn HostInstance>, CallError>;
}

/// An instance of a carrier.
pub trait HostInstance: Send {
    /// The paths of the task as the implementation sees them.
    fn paths(&self) -> Paths;

    /// Send one message and get the answer.
    fn send(&mut self, request: &Request, unit: Option<u64>) -> Result<Response, CallError>;

    /// What the implementation is.
    fn describe(&mut self) -> Result<Describe, CallError> {
        match self.send(&Request::Describe, None)? {
            Response::Ok(value) => serde_json::from_value(value)
                .map_err(|e| CallError::Unit(UnitError::failed(format!("not a description: {e}")))),
            Response::Error(error) => Err(CallError::Unit(error)),
            Response::Ask(_) => Err(CallError::Unit(UnitError::failed(
                "describe asked the host",
            ))),
        }
    }
}

/// Run an operation to its end: the result, routing every ask of the
/// implementation to the services and telling it the answers (or the error
/// of the host) until it answers a result or an error.
pub fn call(
    instance: &mut dyn HostInstance,
    request: &Request,
    services: &Services,
) -> Result<Json, CallError> {
    let unit = match request {
        Request::Unit { index, .. } => Some(*index),
        _ => None,
    };
    let mut response = instance.send(request, unit)?;
    loop {
        match response {
            Response::Ok(value) => return Ok(value),
            Response::Error(error) => return Err(CallError::Unit(error)),
            Response::Ask(ask) => {
                if !request.may_ask() {
                    return Err(CallError::Unit(UnitError::failed(format!(
                        "the operation {} asked the host, which it may not",
                        request.op()
                    ))));
                }
                let tell = match services.answer(&ask) {
                    Ok(answers) => Request::Tell {
                        answers: Some(answers),
                        error: None,
                    },
                    Err(error) => Request::Tell {
                        answers: None,
                        error: Some(error),
                    },
                };
                response = instance.send(&tell, unit)?;
            }
        }
    }
}

/// The result of an operation which answers a number (`count_units`).
pub fn count(value: &Json) -> Result<u64, CallError> {
    value.as_u64().ok_or_else(|| {
        CallError::Unit(UnitError::failed(format!(
            "count_units answered no number of units: {value}"
        )))
    })
}
