//! The carrier `native`: an implementation compiled into the harness, a
//! [`Units`] whose instances see the task through a [`DirFs`].

use std::collections::BTreeMap;
use std::sync::Arc;

use simrun_unit::{Context, DirFs, Instance, Paths, Request, Response, Units};

use super::{CallError, Carrier, Dirs, HostInstance, ProgressSink};

/// The native implementations by the name of their entry.
pub fn registry() -> BTreeMap<&'static str, Arc<dyn Units>> {
    let mut entries: BTreeMap<&'static str, Arc<dyn Units>> = BTreeMap::new();
    entries.insert(
        simrun_unit_example::NAME,
        Arc::new(simrun_unit_example::Squares),
    );
    entries
}

/// A native implementation over the directories of a task.
pub struct NativeCarrier {
    units: Arc<dyn Units>,
    dirs: Dirs,
    progress: ProgressSink,
}

impl NativeCarrier {
    /// The carrier of an implementation.
    pub fn new(units: Arc<dyn Units>, dirs: Dirs, progress: ProgressSink) -> Self {
        Self {
            units,
            dirs,
            progress,
        }
    }
}

struct NativeInstance {
    units: Arc<dyn Units>,
    instance: Box<dyn Instance>,
    fs: DirFs,
    paths: Paths,
    progress: ProgressSink,
}

impl Carrier for NativeCarrier {
    fn kind(&self) -> &'static str {
        "native"
    }

    fn instance(&self, slot: usize) -> Result<Box<dyn HostInstance>, CallError> {
        let scratch = self
            .dirs
            .instance_scratch(slot)
            .map_err(|e| CallError::Broken(format!("scratch: {e}")))?;
        let fs = DirFs::new(
            self.dirs.out.clone(),
            self.dirs.inputs.clone(),
            scratch,
            self.dirs.task.clone(),
        );
        Ok(Box::new(NativeInstance {
            instance: self.units.instance(),
            units: Arc::clone(&self.units),
            fs,
            paths: Paths::guest(self.dirs.inputs.keys().map(String::as_str)),
            progress: Arc::clone(&self.progress),
        }))
    }
}

impl HostInstance for NativeInstance {
    fn paths(&self) -> Paths {
        self.paths.clone()
    }

    fn send(&mut self, request: &Request, unit: Option<u64>) -> Result<Response, CallError> {
        if *request == Request::Describe {
            return Ok(Response::Ok(
                serde_json::to_value(self.units.describe()).expect("a description is JSON"),
            ));
        }
        let progress = Arc::clone(&self.progress);
        let report = move |value: &serde_json::Value| progress(unit, value);
        let cx = Context {
            fs: &self.fs,
            progress: &report,
        };
        Ok(self.instance.call(request.clone(), &cx))
    }
}
