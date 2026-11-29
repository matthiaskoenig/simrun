//! The commands of the harness of a pod: `simrun-worker`, `simrun-merge` and
//! `simrun-exec`, with the environment, the exit codes and the reports of
//! the python harness (`simrun.worker`).
//!
//! Exit codes: 0 done, 3 a unit (or the merge, or the command) failed, 4 a
//! configuration error, 137 an instance died (killed for its memory, retried
//! with more memory), 143 stopped on SIGTERM (retried).

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value as Json;
use simrun_core::manifest::{Implementation, Manifest};
use simrun_core::value::Value;

use crate::bridge::{self, Entry};
use crate::carrier::command::{CommandCarrier, Templates};
use crate::carrier::native::{self, NativeCarrier};
use crate::carrier::serve::ServeCarrier;
use crate::carrier::wasm::{self, Metering, WasmCarrier};
use crate::carrier::{Carrier, Dirs, Interrupter, ProgressSink};
use crate::env::{
    self, ConfigurationError, Env, HARNESS_STARTED, SOURCES_INSTALLED, THREAD_VARIABLES, TaskPaths,
};
use crate::memory::{MemorySampler, OomKills, Throttled, cpu_seconds};
use crate::registry::{self, TaskTypes};
use crate::report::{WorkerReport, write_report};
use crate::services::Services;
use crate::sources;
use crate::worker::{self, Ended, Options, SETTINGS_FILE, Task};
use crate::{clock, log};

/// Done.
pub const EXIT_DONE: i32 = 0;
/// A unit, the merge or the command failed.
pub const EXIT_ANALYSIS: i32 = 3;
/// A configuration error.
pub const EXIT_CONFIGURATION: i32 = 4;
/// An instance died, as the out of memory killer of the cgroup kills.
pub const EXIT_POOL_BROKEN: i32 = 137;
/// Stopped on SIGTERM.
pub const EXIT_TERMINATED: i32 = 143;

/// The flag of SIGTERM, registered at the start of a command.
pub fn stop_on_sigterm() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    if let Err(e) = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&stop)) {
        log::warning(&format!("SIGTERM is not handled: {e}"));
    }
    stop
}

/// When the harness started: `SIMRUN_HARNESS_STARTED` (kept across the
/// python bridge), else now.
pub fn harness_started(env: &mut Env) -> f64 {
    if let Some(value) = env.get(HARNESS_STARTED).and_then(|v| v.parse::<f64>().ok()) {
        return value;
    }
    let now = clock::now();
    env.set(HARNESS_STARTED, pyjson_repr(now));
    now
}

fn pyjson_repr(value: f64) -> String {
    crate::pyjson::number(value)
}

/// The environment of the processes of the harness: the thread variables of
/// BLAS and OpenMP at 1 and the start of the harness.
pub fn child_env(env: &Env) -> BTreeMap<String, String> {
    let mut vars: BTreeMap<String, String> = THREAD_VARIABLES
        .iter()
        .map(|n| ((*n).to_owned(), "1".to_owned()))
        .collect();
    if let Some(started) = env.get(HARNESS_STARTED) {
        vars.insert(HARNESS_STARTED.to_owned(), started.to_owned());
    }
    vars
}

/// The settings of a task, `task_dir/settings.json`, validated by the schema
/// of its type, with the defaults set.
pub fn read_settings(manifest: &Manifest, task_dir: &Path) -> Result<Json, ConfigurationError> {
    let file = task_dir.join(SETTINGS_FILE);
    let text = std::fs::read_to_string(&file)
        .map_err(|e| ConfigurationError(format!("{}: {e}", file.display())))?;
    let json: Json = serde_json::from_str(&text)
        .map_err(|e| ConfigurationError(format!("{}: {e}", file.display())))?;
    match manifest.validate_settings(&Value::from_json(&json)) {
        Ok(value) => Ok(value.to_json()),
        Err(errors) => Err(ConfigurationError(format!(
            "the settings of {} are not valid: {}",
            manifest.name,
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ))),
    }
}

/// The directories of a task: a staged input port reads its copy in the
/// scratch directory.
pub fn dirs(paths: &TaskPaths, stage: &[(String, String)]) -> Dirs {
    let mut inputs = paths.inputs.clone();
    for (source, destination) in stage {
        let staged = paths.scratch.join(destination);
        for path in inputs.values_mut() {
            if *path == paths.store.join(source) {
                path.clone_from(&staged);
            }
        }
    }
    Dirs {
        out: paths.out.clone(),
        inputs,
        scratch: paths.scratch.clone(),
        task: paths.task_dir.clone(),
    }
}

/// What a carrier needs besides its implementation.
pub struct Host {
    /// The directories of the task.
    pub dirs: Dirs,
    /// The settings file, `{settings}` of a command.
    pub settings_file: PathBuf,
    /// The progress of the units.
    pub progress: ProgressSink,
    /// Interrupts the instances.
    pub interrupter: Arc<Interrupter>,
    /// The environment of processes.
    pub env: BTreeMap<String, String>,
    /// The memory of an instance in bytes.
    pub memory_limit: Option<usize>,
}

/// The carrier of an implementation (not `python`, see [`bridge`]).
pub fn carrier(
    manifest: &Manifest,
    implementation: &Implementation,
    manifest_dir: Option<&Path>,
    host: Host,
) -> Result<Box<dyn Carrier>, ConfigurationError> {
    let config =
        |e: &dyn std::fmt::Display| ConfigurationError(format!("task type {}: {e}", manifest.name));
    Ok(match implementation {
        Implementation::Native { entry, .. } => {
            let units = native::registry()
                .remove(entry.as_str())
                .ok_or_else(|| config(&format!("no native entry {entry}")))?;
            Box::new(NativeCarrier::new(units, host.dirs, host.progress))
        }
        Implementation::Wasm { module, sha256, .. } => {
            if module.contains("://") {
                return Err(config(&format!(
                    "a module of a URL is not fetched by the harness: {module}"
                )));
            }
            let path = manifest_dir.map_or_else(|| PathBuf::from(module), |d| d.join(module));
            let engine = wasm::engine(Metering::Epochs).map_err(|e| config(&e))?;
            let module = wasm::load(&engine, &path, sha256.as_deref()).map_err(|e| config(&e))?;
            Box::new(
                WasmCarrier::new(
                    engine,
                    module,
                    host.dirs,
                    host.memory_limit,
                    host.progress,
                    &host.interrupter,
                    Metering::Epochs,
                )
                .map_err(|e| config(&e))?,
            )
        }
        Implementation::Serve { argv, .. } => Box::new(ServeCarrier::new(
            argv.clone(),
            host.env,
            host.dirs,
            host.progress,
            host.interrupter,
        )),
        Implementation::Command {
            plan,
            count_units,
            unit,
            merge,
            run,
            ..
        } => Box::new(CommandCarrier::new(
            &manifest.name,
            Templates {
                plan: plan.clone(),
                count_units: count_units.clone(),
                unit: unit.clone(),
                merge: merge.clone(),
                run: run.clone(),
            },
            host.env,
            host.dirs,
            host.settings_file,
            host.interrupter,
        )),
        Implementation::Python { .. } => {
            return Err(config(
                &"the python implementation runs in the python harness",
            ));
        }
    })
}

/// Install the snapshots of `SIMRUN_EDITABLE` for an implementation which
/// runs python processes (`serve`, `command`), unless they are installed.
fn install_sources(env: &Env, implementation: &Implementation) -> Result<(), ConfigurationError> {
    if env.get(SOURCES_INSTALLED).is_some()
        || !matches!(
            implementation,
            Implementation::Serve { .. } | Implementation::Command { .. }
        )
    {
        return Ok(());
    }
    install_snapshots(env)
}

/// Install the snapshots of `SIMRUN_EDITABLE` editable with the python of the
/// harness.
fn install_snapshots(env: &Env) -> Result<(), ConfigurationError> {
    let snapshots = env::editable(env);
    let began = Instant::now();
    let root = std::env::temp_dir().join(sources::SOURCES_DIR);
    sources::install_editable(&snapshots, &registry::python(env), &root)
        .map_err(|e| ConfigurationError(format!("the install of the sources: {e}")))?;
    if !snapshots.is_empty() {
        log::info(&format!(
            "installed {} sources in {:.1} s",
            snapshots.len(),
            began.elapsed().as_secs_f64()
        ));
    }
    Ok(())
}

/// A split task, prepared.
struct Prepared {
    manifest: Manifest,
    manifest_dir: Option<PathBuf>,
    implementation: Implementation,
    services: Arc<Services>,
    paths: TaskPaths,
}

/// The task of the environment and the implementation which runs `ops`.
///
/// A type which none of the installed packages has may be a type of the model
/// or of a library of the run (a python plugin or a manifest of its package):
/// their snapshots (`SIMRUN_EDITABLE`) are installed then, as the python
/// harness installs them before it loads the types, and the types found again;
/// `SIMRUN_SOURCES_INSTALLED` tells the python harness of the bridge that they
/// are.
fn prepare(env: &mut Env, ops: &[&str]) -> Result<Prepared, ConfigurationError> {
    let paths = env::paths_from_env(env)?;
    let name = env
        .get("SIMRUN_TASK_TYPE")
        .ok_or_else(|| ConfigurationError("SIMRUN_TASK_TYPE is not set".to_owned()))?
        .to_owned();
    let mut types = TaskTypes::discover(env)?;
    let (manifest, manifest_dir) = match types.get(&name) {
        Ok(found) => found,
        Err(unknown) if env.get(SOURCES_INSTALLED).is_none() && !env::editable(env).is_empty() => {
            install_snapshots(env)?;
            env.set(SOURCES_INSTALLED, "1");
            types = TaskTypes::discover(env)?;
            types.get(&name).map_err(|_| unknown)?
        }
        Err(unknown) => return Err(unknown),
    };
    let services = Services::discover(env, &registry::prefixes(env))?;
    let implementation =
        registry::choose(&manifest, ops, &services, env.get("SIMRUN_IMPLEMENTATION"))?.clone();
    Ok(Prepared {
        manifest,
        manifest_dir,
        implementation,
        services: Arc::new(services),
        paths,
    })
}

/// The variable which chooses the harness of a pod: `rust` (the default, this
/// one) or `python` (the python harness, `simrun.worker`, which replaces this
/// process), the fallback of `docs/unit-abi.md`.
pub const HARNESS: &str = "SIMRUN_HARNESS";

/// The python harness when `SIMRUN_HARNESS=python` asks for it: the exit code
/// of a failed start or of a value which is neither `rust` nor `python`, None
/// when this harness runs the task.
fn requested(entry: Entry, env: &Env, args: &[String]) -> Option<i32> {
    match env.get(HARNESS) {
        None | Some("rust") => None,
        Some("python") => Some(bridged(entry, env, args)),
        Some(other) => {
            log::error(&format!(
                "configuration error: {HARNESS}={other} is neither rust nor python"
            ));
            Some(EXIT_CONFIGURATION)
        }
    }
}

fn bridged(entry: Entry, env: &Env, args: &[String]) -> i32 {
    let error = bridge::exec(entry, env, args);
    log::error(&format!(
        "configuration error: the python harness cannot start: {error}"
    ));
    EXIT_CONFIGURATION
}

/// `simrun-worker`: compute units of the ledger of a split task; the
/// coordinator (`SIMRUN_ROLE=base`) merges once the ledger is complete with
/// `SIMRUN_MERGE=1`.
pub fn worker_main(mut env: Env, stop: &Arc<AtomicBool>) -> i32 {
    let started = harness_started(&mut env);
    if let Some(code) = requested(Entry::Worker, &env, &[]) {
        return code;
    }
    let prepared = match prepare(&mut env, &["count_units", "unit", "merge"]) {
        Ok(p) => p,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    if matches!(prepared.implementation, Implementation::Python { .. }) {
        return bridged(Entry::Worker, &env, &[]);
    }
    let setup = (|| -> Result<_, ConfigurationError> {
        install_sources(&env, &prepared.implementation)?;
        let settings = read_settings(&prepared.manifest, &prepared.paths.task_dir)?;
        let worker = env
            .get("SIMRUN_WORKER")
            .ok_or_else(|| ConfigurationError("SIMRUN_WORKER is not set".to_owned()))?
            .to_owned();
        simrun_core::ledger::check_worker::<std::io::Error>(&worker)
            .map_err(|e| ConfigurationError(e.to_string()))?;
        let stage = env::pairs(env.get("SIMRUN_STAGE").unwrap_or(""))?;
        sources::stage(&stage, &prepared.paths.store, &prepared.paths.scratch)
            .map_err(|e| ConfigurationError(format!("staging: {e}")))?;
        let hint = prepared.manifest.hint;
        let opts = Options {
            worker: worker.clone(),
            cores: env::cores(&env)?,
            memory_bytes: env::memory_limit(&env)?,
            base_gb: env::number(&env, "SIMRUN_MEMORY_BASE_GB", hint.memory_base_gb)?,
            per_worker_gb: env::number(
                &env,
                "SIMRUN_MEMORY_PER_WORKER_GB",
                hint.memory_per_worker_gb,
            )?,
            grace_s: env::number(&env, "SIMRUN_GRACE_S", worker::GRACE_S)?,
            attempt: env::attempt(&env)?,
            heartbeat_s: worker::HEARTBEAT_S,
            coordinator: env::coordinator(&env)?,
            stale_s: env::stale_s(&env)?,
            poll_s: worker::COORDINATOR_POLL_S,
            memory_source: env::memory_source(&env)?,
            cgroup: crate::cgroup::root(&env),
            node: worker::node(env.get("SIMRUN_NODE")),
            started: Some(started),
        };
        Ok((settings, stage, opts))
    })();
    let (settings, stage, opts) = match setup {
        Ok(s) => s,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    if stop.load(Ordering::SeqCst) {
        log::info("stopped on SIGTERM before the first claim");
        return EXIT_TERMINATED;
    }
    let interrupter = Interrupter::new();
    let host = Host {
        dirs: dirs(&prepared.paths, &stage),
        settings_file: prepared.paths.task_dir.join(SETTINGS_FILE),
        progress: worker::progress_sink(&prepared.paths.task_dir, &opts.worker),
        interrupter: Arc::clone(&interrupter),
        env: child_env(&env),
        memory_limit: Some((opts.per_worker_gb * env::GIB) as usize),
    };
    let carrier: Arc<dyn Carrier> = match carrier(
        &prepared.manifest,
        &prepared.implementation,
        prepared.manifest_dir.as_deref(),
        host,
    ) {
        Ok(c) => Arc::from(c),
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    let task = Task {
        carrier: Arc::clone(&carrier),
        services: Arc::clone(&prepared.services),
        settings: settings.clone(),
        paths: prepared.paths.clone(),
    };
    let outcome = match worker::run_worker(&task, &opts, stop, &interrupter) {
        Ok(outcome) => outcome,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    match outcome.ended {
        Ended::UnitFailed(_) => return EXIT_ANALYSIS,
        Ended::Broken(_) => return EXIT_POOL_BROKEN,
        Ended::Terminated => {
            log::info(&format!("worker {} stopped on SIGTERM", opts.worker));
            return EXIT_TERMINATED;
        }
        Ended::Done => {}
    }
    if opts.coordinator && env.get("SIMRUN_MERGE") == Some("1") {
        let mut instances = outcome.instances;
        let result = match instances.first_mut() {
            Some(instance) => worker::merge_once(
                &mut **instance,
                &prepared.services,
                &settings,
                &prepared.paths,
            ),
            None => carrier
                .instance(0)
                .map_err(|e| worker::MergeError(e.to_string()))
                .and_then(|mut i| {
                    worker::merge_once(&mut *i, &prepared.services, &settings, &prepared.paths)
                }),
        };
        if let Err(error) = result {
            log::error(&format!(
                "the merge of {} failed: {error}",
                prepared.paths.task_dir.display()
            ));
            return EXIT_ANALYSIS;
        }
    }
    EXIT_DONE
}

/// `simrun-merge`: merge the units of a split task once its ledger is
/// complete and write `out/.simrun-merged`.
pub fn merge_main(mut env: Env, stop: &Arc<AtomicBool>) -> i32 {
    harness_started(&mut env);
    if let Some(code) = requested(Entry::Merge, &env, &[]) {
        return code;
    }
    let prepared = match prepare(&mut env, &["count_units", "merge"]) {
        Ok(p) => p,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    if matches!(prepared.implementation, Implementation::Python { .. }) {
        return bridged(Entry::Merge, &env, &[]);
    }
    let setup = (|| -> Result<_, ConfigurationError> {
        install_sources(&env, &prepared.implementation)?;
        let settings = read_settings(&prepared.manifest, &prepared.paths.task_dir)?;
        let host = Host {
            dirs: dirs(&prepared.paths, &[]),
            settings_file: prepared.paths.task_dir.join(SETTINGS_FILE),
            progress: worker::progress_sink(&prepared.paths.task_dir, "merge"),
            interrupter: Interrupter::new(),
            env: child_env(&env),
            memory_limit: None,
        };
        let carrier = carrier(
            &prepared.manifest,
            &prepared.implementation,
            prepared.manifest_dir.as_deref(),
            host,
        )?;
        let instance = carrier.instance(0).map_err(|e| {
            ConfigurationError(format!("the {} implementation: {e}", carrier.kind()))
        })?;
        Ok((settings, carrier, instance))
    })();
    let (settings, _carrier, mut instance) = match setup {
        Ok(s) => s,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    if stop.load(Ordering::SeqCst) {
        log::info("stopped on SIGTERM before the merge");
        return EXIT_TERMINATED;
    }
    let result = worker::run_merge(
        &mut *instance,
        &prepared.services,
        &settings,
        &prepared.paths,
    )
    .and_then(|()| {
        worker::touch(
            &prepared.paths.out,
            &prepared.paths.out.join(worker::MERGED_MARKER),
        )
        .map_err(|e| worker::MergeError(e.to_string()))
    });
    if let Err(error) = result {
        log::error(&format!(
            "the merge of {} failed: {error}",
            prepared.paths.task_dir.display()
        ));
        return EXIT_ANALYSIS;
    }
    EXIT_DONE
}

/// `simrun-exec <command...>`: run the command of an unsplit plugin task,
/// pass a SIGTERM on to it (killed after the grace) and write a report.
pub fn exec_main(mut env: Env, argv: &[String], stop: &Arc<AtomicBool>) -> i32 {
    let started = harness_started(&mut env);
    if let Some(code) = requested(Entry::Exec, &env, argv) {
        return code;
    }
    let argv: Vec<String> = if argv.first().is_some_and(|a| a == "--") {
        argv[1..].to_vec()
    } else {
        argv.to_vec()
    };
    let setup = (|| -> Result<_, ConfigurationError> {
        if argv.is_empty() {
            return Err(ConfigurationError("simrun-exec needs a command".to_owned()));
        }
        if env.get(SOURCES_INSTALLED).is_none() {
            let snapshots = env::editable(&env);
            let root = std::env::temp_dir().join(sources::SOURCES_DIR);
            sources::install_editable(&snapshots, &registry::python(&env), &root)
                .map_err(|e| ConfigurationError(format!("the install of the sources: {e}")))?;
        }
        let paths = env::paths_from_env(&env)?;
        let attempt = env::attempt(&env)?;
        let stage = env::pairs(env.get("SIMRUN_STAGE").unwrap_or(""))?;
        sources::stage(&stage, &paths.store, &paths.scratch)
            .map_err(|e| ConfigurationError(format!("staging: {e}")))?;
        let per_worker_gb = env::number(&env, "SIMRUN_MEMORY_PER_WORKER_GB", 0.0)?;
        let grace_s = env::number(&env, "SIMRUN_GRACE_S", worker::GRACE_S)?;
        Ok((
            grace_s,
            paths,
            attempt,
            per_worker_gb,
            env::cores(&env)?,
            env::memory_limit(&env)?,
            env::memory_source(&env)?,
        ))
    })();
    let (grace_s, paths, attempt, per_worker_gb, cores, memory, source) = match setup {
        Ok(s) => s,
        Err(error) => {
            log::error(&format!("configuration error: {error}"));
            return EXIT_CONFIGURATION;
        }
    };
    if stop.load(Ordering::SeqCst) {
        log::info("stopped on SIGTERM before the command");
        return EXIT_TERMINATED;
    }
    let worker = env.get("SIMRUN_WORKER").map_or_else(
        || {
            paths
                .task_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        },
        str::to_owned,
    );
    let start = Instant::now();
    let work_started = clock::now();
    let cgroup = crate::cgroup::root(&env);
    let oom_kills = OomKills::new(source, cgroup.clone());
    let throttled = Throttled::new(source, cgroup.clone());
    let mut process = match Command::new(&argv[0])
        .args(&argv[1..])
        .envs(child_env(&env))
        .spawn()
    {
        Ok(p) => p,
        Err(error) => {
            log::error(&format!(
                "configuration error: the command cannot start: {error}"
            ));
            return EXIT_CONFIGURATION;
        }
    };
    let sampler = Arc::new(MemorySampler::new(source, cgroup));
    let status = worker::sampled(None, &worker, worker::HEARTBEAT_S, &sampler, || {
        wait_for(&mut process, stop, grace_s)
    });
    // python's returncode: the code, or minus the signal
    let returncode = status.map(|s| s.code().unwrap_or_else(|| -s.signal().unwrap_or(0)));
    let stopped = stop.load(Ordering::SeqCst);
    let report = WorkerReport {
        worker,
        node: worker::node(env.get("SIMRUN_NODE")),
        processes: cores,
        units_done: Vec::new(),
        seconds: start.elapsed().as_secs_f64(),
        peak_memory_bytes: sampler.peak(),
        memory_limit_bytes: memory,
        per_worker_gb,
        oom_kills: oom_kills.since(),
        unit_seconds: 0.0,
        // an error of the command; a stop and a kill (137) are retried instead
        failed: !matches!(returncode, None | Some(0 | -9 | 137)) && !stopped,
        started: Some(started.min(work_started)),
        prepare_seconds: work_started - started.min(work_started),
        cpu_seconds: cpu_seconds(),
        throttled_seconds: throttled.since(),
    };
    if let Err(e) = write_report(&report, &paths.task_dir, attempt) {
        log::error(&format!("the report: {e}"));
    }
    match returncode {
        _ if stopped => {
            log::info(&format!(
                "stopped on SIGTERM, the command exited {}",
                returncode.unwrap_or(0)
            ));
            EXIT_TERMINATED
        }
        Some(0) => EXIT_DONE,
        Some(code @ (-9 | 137)) => {
            log::error(&format!("the command was killed (exit {code})"));
            EXIT_POOL_BROKEN
        }
        Some(code) => {
            log::error(&format!("the command failed with exit code {code}"));
            EXIT_ANALYSIS
        }
        None => EXIT_ANALYSIS,
    }
}

/// Wait for a command; on a stop send it SIGTERM, after the grace SIGKILL.
fn wait_for(
    process: &mut std::process::Child,
    stop: &AtomicBool,
    grace_s: f64,
) -> Option<std::process::ExitStatus> {
    let mut deadline: Option<Instant> = None;
    loop {
        match process.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        std::thread::sleep(Duration::from_secs_f64(worker::POLL_S / 4.0));
        if stop.load(Ordering::SeqCst) && deadline.is_none() {
            log::info(&format!(
                "SIGTERM: passed on to the command, waiting {} s",
                crate::pyjson::number(grace_s)
            ));
            let _ = kill(Pid::from_raw(process.id() as i32), Signal::SIGTERM);
            deadline = Some(Instant::now() + Duration::from_secs_f64(grace_s));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            log::warning(&format!(
                "the command did not stop within {} s: killed",
                crate::pyjson::number(grace_s)
            ));
            let _ = process.kill();
        }
    }
}
