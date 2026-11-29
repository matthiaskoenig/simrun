//! The python bridge: a task type whose implementation is `python` (the
//! `module:function` references of a python plugin) runs in the python
//! harness of today, which replaces the Rust one in its process
//! (`SIMRUN_HARNESS=python`, so the python harness does not hand it back).

use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::env::Env;

/// The entry of the python harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// `simrun-worker`.
    Worker,
    /// `simrun-merge`.
    Merge,
    /// `simrun-exec`.
    Exec,
}

impl Entry {
    fn code(self) -> &'static str {
        match self {
            Self::Worker => "from simrun.worker import main; main()",
            Self::Merge => "from simrun.worker import merge_main; merge_main()",
            Self::Exec => "from simrun.worker import exec_main; exec_main()",
        }
    }
}

/// Replace this process with the python harness; returns the error when it
/// cannot start.
pub fn exec(entry: Entry, env: &Env, args: &[String]) -> std::io::Error {
    let python = crate::registry::python(env);
    crate::log::info(&format!("the python harness ({python}) runs the task"));
    Command::new(&python)
        .arg("-c")
        .arg(entry.code())
        .args(args)
        // the variables of the harness, its start (`SIMRUN_HARNESS_STARTED`) included
        .envs(env.vars())
        .env("SIMRUN_HARNESS", "python")
        .exec()
}
