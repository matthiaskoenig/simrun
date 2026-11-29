//! The environment of the harness, `SIMRUN_*` as `simrun.podspec` writes it
//! and `simrun.worker` reads it.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The bytes of a GiB.
pub const GIB: f64 = 1_073_741_824.0;
/// The scratch directory without `SIMRUN_SCRATCH`.
pub const DEFAULT_SCRATCH: &str = "/scratch";
/// Where the harness reads its memory.
pub const MEMORY_SOURCE_ENV: &str = "SIMRUN_MEMORY_SOURCE";
/// When the harness started, seconds since the epoch, kept across a restart.
pub const HARNESS_STARTED: &str = "SIMRUN_HARNESS_STARTED";
/// Set once the snapshots are installed.
pub const SOURCES_INSTALLED: &str = "SIMRUN_SOURCES_INSTALLED";
/// The variables of BLAS and OpenMP the harness sets to 1 for its children.
pub const THREAD_VARIABLES: &[&str] =
    &["OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS"];

/// An error of the environment or the settings: exit 4.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigurationError(pub String);

/// The environment, captured once (the tests give their own).
#[derive(Debug, Clone, Default)]
pub struct Env {
    vars: BTreeMap<String, String>,
}

impl Env {
    /// The environment of the process.
    pub fn process() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    /// An environment of these variables.
    pub fn of<'a>(vars: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            vars: vars
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    /// A variable, `None` when it is unset or empty.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    /// Set a variable.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.vars.insert(name.to_owned(), value.into());
    }

    /// The variables.
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }
}

/// The locations of a task, `simrun.plugins.TaskPaths`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPaths {
    /// The root of the run store.
    pub store: PathBuf,
    /// The directory of the run.
    pub run_dir: PathBuf,
    /// The directory of the task.
    pub task_dir: PathBuf,
    /// The output, `task_dir/out`.
    pub out: PathBuf,
    /// The input ports to the outputs they read.
    pub inputs: BTreeMap<String, PathBuf>,
    /// The local scratch directory.
    pub scratch: PathBuf,
}

/// Comma separated `a=b` pairs.
pub fn pairs(value: &str) -> Result<Vec<(String, String)>, ConfigurationError> {
    let mut result = Vec::new();
    for item in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match item.split_once('=') {
            Some((key, target)) if !key.is_empty() && !target.is_empty() => {
                result.push((key.to_owned(), target.to_owned()));
            }
            _ => {
                return Err(ConfigurationError(format!(
                    "not a pair a=b: {}",
                    simrun_core::pyfmt::repr_str(item)
                )));
            }
        }
    }
    Ok(result)
}

/// The locations of the task of the environment: `SIMRUN_TASK_DIR`
/// (`<store>/runs/<run>/tasks/<task>`), `SIMRUN_INPUTS` (`port=path`, a
/// relative path below the store) and `SIMRUN_SCRATCH` (`/scratch`).
pub fn paths_from_env(env: &Env) -> Result<TaskPaths, ConfigurationError> {
    let task_dir = PathBuf::from(
        env.get("SIMRUN_TASK_DIR")
            .ok_or_else(|| ConfigurationError("SIMRUN_TASK_DIR is not set".to_owned()))?,
    );
    let run_dir = task_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_default();
    let store = run_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_default();
    let inputs = pairs(env.get("SIMRUN_INPUTS").unwrap_or(""))?
        .into_iter()
        .map(|(port, path)| (port, store.join(path)))
        .collect();
    Ok(TaskPaths {
        out: task_dir.join("out"),
        store,
        run_dir,
        task_dir,
        inputs,
        scratch: PathBuf::from(env.get("SIMRUN_SCRATCH").unwrap_or(DEFAULT_SCRATCH)),
    })
}

/// `SIMRUN_ATTEMPT`, 0 without.
pub fn attempt(env: &Env) -> Result<u64, ConfigurationError> {
    let value = env.get("SIMRUN_ATTEMPT").unwrap_or("0");
    value.trim().parse().map_err(|_| {
        ConfigurationError(format!(
            "SIMRUN_ATTEMPT is not an integer: {}",
            simrun_core::pyfmt::repr_str(value)
        ))
    })
}

/// Whether `SIMRUN_ROLE` is `base` (the coordinator); `extra` by default.
pub fn coordinator(env: &Env) -> Result<bool, ConfigurationError> {
    match env.get("SIMRUN_ROLE").unwrap_or("extra") {
        "base" => Ok(true),
        "extra" => Ok(false),
        role => Err(ConfigurationError(format!(
            "SIMRUN_ROLE is not one of ['base', 'extra']: {}",
            simrun_core::pyfmt::repr_str(role)
        ))),
    }
}

/// A number of the environment, `default` without.
pub fn number(env: &Env, name: &str, default: f64) -> Result<f64, ConfigurationError> {
    match env.get(name) {
        None => Ok(default),
        Some(value) => value.trim().parse().map_err(|_| {
            ConfigurationError(format!(
                "{name} is not a number: {}",
                simrun_core::pyfmt::repr_str(value)
            ))
        }),
    }
}

/// `SIMRUN_STALE_S`, `None` without.
pub fn stale_s(env: &Env) -> Result<Option<f64>, ConfigurationError> {
    if env.get("SIMRUN_STALE_S").is_none() {
        return Ok(None);
    }
    number(env, "SIMRUN_STALE_S", 0.0).map(Some)
}

/// The snapshots of `SIMRUN_EDITABLE`.
pub fn editable(env: &Env) -> Vec<String> {
    env.get("SIMRUN_EDITABLE")
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Where the memory is read, `SIMRUN_MEMORY_SOURCE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemorySource {
    /// The cgroup of the worker (a pod).
    Cgroup,
    /// The process tree of the harness (the local backend).
    Process,
}

/// `SIMRUN_MEMORY_SOURCE`, `cgroup` by default.
pub fn memory_source(env: &Env) -> Result<MemorySource, ConfigurationError> {
    match env.get(MEMORY_SOURCE_ENV).unwrap_or("cgroup") {
        "cgroup" => Ok(MemorySource::Cgroup),
        "process" => Ok(MemorySource::Process),
        value => Err(ConfigurationError(format!(
            "{MEMORY_SOURCE_ENV} is neither cgroup nor process: {}",
            simrun_core::pyfmt::repr_str(value)
        ))),
    }
}

/// The cores of a worker: the quota of its cgroup, else the CPUs of the
/// process, capped by `SIMRUN_CORES`.
pub fn cores(env: &Env) -> Result<u64, ConfigurationError> {
    let available = crate::cgroup::cpu_quota(&crate::cgroup::root(env))
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u64));
    let Some(value) = env.get("SIMRUN_CORES") else {
        return Ok(available);
    };
    match value.trim().parse::<i64>() {
        Ok(cap) if cap >= 1 => Ok((cap as u64).min(available)),
        _ => Err(ConfigurationError(format!(
            "SIMRUN_CORES is not a positive integer: {}",
            simrun_core::pyfmt::repr_str(value)
        ))),
    }
}

/// The memory limit in bytes: the one of the cgroup, else (or with the
/// memory of the process tree) `SIMRUN_MEMORY_LIMIT_GB`; `None` without either.
pub fn memory_limit(env: &Env) -> Result<Option<u64>, ConfigurationError> {
    let limit = match memory_source(env)? {
        MemorySource::Cgroup => crate::cgroup::memory_limit(&crate::cgroup::root(env)),
        MemorySource::Process => None,
    };
    if limit.is_some() {
        return Ok(limit);
    }
    let value = number(env, "SIMRUN_MEMORY_LIMIT_GB", 0.0)?;
    Ok((value > 0.0).then_some((value * GIB) as u64))
}

/// The number of processes (threads, instances) the cores and the memory
/// allow: `min(cores, floor((memory - base) / per_worker))`, at least 1.
pub fn processes(
    cores: u64,
    memory_bytes: Option<u64>,
    base_gb: f64,
    per_worker_gb: f64,
) -> Result<u64, ConfigurationError> {
    let Some(memory) = memory_bytes else {
        return Ok(cores.max(1));
    };
    let fit = ((memory as f64 / GIB - base_gb) / per_worker_gb + 1e-9).floor();
    if fit < 1.0 {
        return Err(ConfigurationError(format!(
            "no process fits into {:.2} GiB with {} GiB base and {} GiB per process",
            memory as f64 / GIB,
            crate::pyjson::number(base_gb),
            crate::pyjson::number(per_worker_gb)
        )));
    }
    Ok(cores.min(fit as u64).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_the_environment() {
        let env = Env::of([
            ("SIMRUN_TASK_DIR", "/store/runs/r1/tasks/fit"),
            ("SIMRUN_INPUTS", "data=runs/r1/tasks/prep/out/data"),
            ("SIMRUN_SCRATCH", "/tmp/s"),
        ]);
        let paths = paths_from_env(&env).unwrap();
        assert_eq!(paths.store, PathBuf::from("/store"));
        assert_eq!(paths.run_dir, PathBuf::from("/store/runs/r1"));
        assert_eq!(paths.out, PathBuf::from("/store/runs/r1/tasks/fit/out"));
        assert_eq!(
            paths.inputs["data"],
            PathBuf::from("/store/runs/r1/tasks/prep/out/data")
        );
        assert_eq!(paths.scratch, PathBuf::from("/tmp/s"));
        assert_eq!(
            paths_from_env(&Env::default()).unwrap_err().0,
            "SIMRUN_TASK_DIR is not set"
        );
        assert_eq!(pairs("a").unwrap_err().0, "not a pair a=b: 'a'");
    }

    #[test]
    fn processes_as_python() {
        // tests/test_worker.py: test_processes_memory_bound, too small
        assert_eq!(processes(8, Some(4 * (1 << 30)), 0.5, 1.0).unwrap(), 3);
        assert_eq!(processes(2, Some(4 * (1 << 30)), 0.5, 1.0).unwrap(), 2);
        assert_eq!(processes(4, None, 0.5, 1.0).unwrap(), 4);
        assert_eq!(processes(40, Some(188 * (1 << 30)), 2.0, 5.1).unwrap(), 36);
        assert_eq!(processes(40, Some(188 * (1 << 30)), 2.0, 7.65).unwrap(), 24);
        assert!(processes(4, Some(4 * (1 << 30)), 2.0, 6.0).is_err());
        assert_eq!(
            processes(4, Some(1 << 30), 0.5, 1.0).unwrap_err().0,
            "no process fits into 1.00 GiB with 0.5 GiB base and 1.0 GiB per process"
        );
    }

    #[test]
    fn the_variables() {
        let env = Env::of([
            ("SIMRUN_ROLE", "boss"),
            ("SIMRUN_ATTEMPT", "x"),
            ("SIMRUN_CORES", "0"),
        ]);
        assert_eq!(
            coordinator(&env).unwrap_err().0,
            "SIMRUN_ROLE is not one of ['base', 'extra']: 'boss'"
        );
        assert_eq!(
            attempt(&env).unwrap_err().0,
            "SIMRUN_ATTEMPT is not an integer: 'x'"
        );
        assert_eq!(
            cores(&env).unwrap_err().0,
            "SIMRUN_CORES is not a positive integer: '0'"
        );
        let env = Env::of([
            ("SIMRUN_MEMORY_SOURCE", "process"),
            ("SIMRUN_MEMORY_LIMIT_GB", "2"),
        ]);
        assert_eq!(memory_limit(&env).unwrap(), Some(2 * (1 << 30)));
        assert_eq!(
            memory_source(&Env::of([("SIMRUN_MEMORY_SOURCE", "x")]))
                .unwrap_err()
                .0,
            "SIMRUN_MEMORY_SOURCE is neither cgroup nor process: 'x'"
        );
    }
}
