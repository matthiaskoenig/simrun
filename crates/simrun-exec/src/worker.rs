//! The worker of a split task and its merge, as `simrun.worker.run_worker`
//! and `run_merge`: units of the ledger computed by instances of a carrier,
//! one per thread, until none is pending (an extra worker) or the ledger is
//! complete (the coordinator, which releases the claims of workers with a
//! stale heartbeat and computes them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use simrun_core::ledger::LedgerError;
use simrun_unit::Request;

use crate::carrier::{self, CallError, Carrier, HostInstance, Interrupter, ProgressSink};
use crate::env::{ConfigurationError, MemorySource, TaskPaths};
use crate::ledger_fs::{self, FsLedger};
use crate::memory::{MemorySampler, OomKills, Throttled, cpu_seconds};
use crate::report::{PROGRESS_FILE, WorkerReport, append_progress, write_atomic, write_report};
use crate::services::Services;
use crate::{clock, log, pyjson};

/// The ledger in a task directory.
pub const UNITS_DIR: &str = "units";
/// The settings in a task directory.
pub const SETTINGS_FILE: &str = "settings.json";
/// Written to the output of a task after a successful merge.
pub const MERGED_MARKER: &str = ".simrun-merged";
/// Seconds between two looks at the units in flight.
pub const POLL_S: f64 = 0.2;
/// Seconds between two heartbeats.
pub const HEARTBEAT_S: f64 = 30.0;
/// Seconds between two samples of the memory.
pub const SAMPLE_S: f64 = 1.0;
/// Seconds the running units get after SIGTERM.
pub const GRACE_S: f64 = 60.0;
/// Seconds between two releases of stale claims by a coordinator.
pub const COORDINATOR_POLL_S: f64 = 0.5;
/// A heartbeat is stale this long after the grace of a worker.
pub const STALE_MARGIN_S: f64 = 60.0;
/// Seconds the host waits for the answers of interrupted units.
pub const SETTLE_S: f64 = 2.0;

/// How a worker ran.
#[derive(Debug, Clone)]
pub struct Options {
    /// The worker id, the same for every incarnation of a pod.
    pub worker: String,
    /// The cores.
    pub cores: u64,
    /// The memory limit in bytes.
    pub memory_bytes: Option<u64>,
    /// The memory of the task besides its instances in GiB.
    pub base_gb: f64,
    /// The memory per instance in GiB.
    pub per_worker_gb: f64,
    /// Seconds the running units get after SIGTERM.
    pub grace_s: f64,
    /// The attempt of the pod, which names its report.
    pub attempt: u64,
    /// Seconds between two heartbeats.
    pub heartbeat_s: f64,
    /// Whether the worker continues until the ledger is complete.
    pub coordinator: bool,
    /// Seconds after which the heartbeat of another worker is stale,
    /// `grace_s + 60` by default.
    pub stale_s: Option<f64>,
    /// Seconds between two releases of stale claims.
    pub poll_s: f64,
    /// Where the memory of the report is read.
    pub memory_source: MemorySource,
    /// The cgroup.
    pub cgroup: PathBuf,
    /// The server, `SIMRUN_NODE` or the host name.
    pub node: String,
    /// When the harness started, seconds since the epoch.
    pub started: Option<f64>,
}

impl Options {
    /// The options of a worker with the defaults of the python harness.
    pub fn new(worker: &str, cores: u64) -> Self {
        Self {
            worker: worker.to_owned(),
            cores,
            memory_bytes: None,
            base_gb: 0.5,
            per_worker_gb: 0.5,
            grace_s: GRACE_S,
            attempt: 0,
            heartbeat_s: HEARTBEAT_S,
            coordinator: false,
            stale_s: None,
            poll_s: COORDINATOR_POLL_S,
            memory_source: MemorySource::Process,
            cgroup: PathBuf::from(crate::cgroup::CGROUP_ROOT),
            node: node(None),
            started: None,
        }
    }
}

/// The server: `SIMRUN_NODE`, else the host name.
pub fn node(value: Option<&str>) -> String {
    value.map_or_else(
        || {
            nix::unistd::gethostname()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_default()
        },
        str::to_owned,
    )
}

/// How a worker ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// No unit is pending (the coordinator: the ledger is complete).
    Done,
    /// A unit failed (exit 3); it was released.
    UnitFailed(u64),
    /// A carrier died, e.g. killed for its memory (exit 137).
    Broken(String),
    /// Stopped on SIGTERM (exit 143).
    Terminated,
}

/// A split task: its carrier, its services, its settings and its paths.
pub struct Task {
    /// The carrier of the implementation.
    pub carrier: Arc<dyn Carrier>,
    /// The host services.
    pub services: Arc<Services>,
    /// The settings, validated.
    pub settings: Json,
    /// The locations.
    pub paths: TaskPaths,
}

fn ledger_error<E: std::fmt::Display>(error: &LedgerError<E>) -> ConfigurationError {
    ConfigurationError(error.to_string())
}

struct Finished {
    slot: usize,
    index: u64,
    result: Result<(), CallError>,
    seconds: f64,
}

/// The units of one worker.
struct Units {
    ledger: FsLedger,
    worker: String,
    progress: PathBuf,
    done: Vec<u64>,
    failed: Option<u64>,
    broken: Option<String>,
    seconds: f64,
}

impl Units {
    fn complete(&mut self, index: u64, seconds: f64) {
        if self.ledger.complete(index, &self.worker).is_err() {
            log::warning(&format!(
                "unit {index} was computed, but its claim was lost to a restarted incarnation of {}",
                self.worker
            ));
            return;
        }
        self.done.push(index);
        self.seconds += seconds;
        if let Err(e) =
            append_progress(&self.progress, &self.worker, "unit_done", Some(index), None)
        {
            log::warning(&format!("the progress of unit {index}: {e}"));
        }
    }

    fn release(&mut self, index: u64) {
        if self.ledger.release(index, &self.worker).is_err() {
            log::warning(&format!(
                "unit {index}: its claim was lost to a restarted incarnation of {}",
                self.worker
            ));
        }
    }

    fn finished(&mut self, finished: Finished) {
        match finished.result {
            Ok(()) => self.complete(finished.index, finished.seconds),
            Err(error) => {
                self.release(finished.index);
                match error {
                    CallError::Broken(message) => {
                        if self.broken.is_none() {
                            log::error(&format!("an instance died: {message}"));
                            self.broken = Some(message);
                        }
                    }
                    CallError::Interrupted => {}
                    CallError::Unit(error) => {
                        log::error(&format!("unit {} failed: {error}", finished.index));
                        if self.failed.is_none() {
                            self.failed = Some(finished.index);
                        }
                    }
                }
            }
        }
    }
}

/// The progress of the units of a worker into `progress.jsonl`: the lines
/// `progress` of the objects an implementation reports.
pub fn progress_sink(task_dir: &Path, worker: &str) -> ProgressSink {
    let path = task_dir.join(PROGRESS_FILE);
    let worker = worker.to_owned();
    Arc::new(move |unit, value| {
        if let Some(fields) = value.as_object()
            && let Err(e) = append_progress(&path, &worker, "progress", unit, Some(fields))
        {
            log::warning(&format!("progress: {e}"));
        }
    })
}

/// Heartbeat and sample the memory in a thread until `done` is set.
fn heartbeats(
    ledger: Option<FsLedger>,
    worker: String,
    heartbeat_s: f64,
    sampler: Arc<MemorySampler>,
    done: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut next_beat = Instant::now() + Duration::from_secs_f64(heartbeat_s);
        while !done.load(Ordering::SeqCst) {
            let mut timeout = Duration::from_secs_f64(SAMPLE_S);
            if ledger.is_some() {
                timeout = timeout.min(next_beat.saturating_duration_since(Instant::now()));
            }
            let wake = Instant::now() + timeout;
            while Instant::now() < wake && !done.load(Ordering::SeqCst) {
                std::thread::sleep(
                    Duration::from_millis(20).min(wake.saturating_duration_since(Instant::now())),
                );
            }
            if done.load(Ordering::SeqCst) {
                break;
            }
            sampler.sample();
            if let Some(ledger) = &ledger
                && Instant::now() >= next_beat
            {
                next_beat = Instant::now() + Duration::from_secs_f64(heartbeat_s);
                if let Err(e) = ledger.heartbeat(&worker) {
                    log::warning(&format!("heartbeat of {worker} failed: {e}"));
                }
            }
        }
    })
}

/// Sample the memory now, in a thread every second, and at the end of `f`.
pub fn sampled<T>(
    ledger: Option<FsLedger>,
    worker: &str,
    heartbeat_s: f64,
    sampler: &Arc<MemorySampler>,
    f: impl FnOnce() -> T,
) -> T {
    sampler.sample();
    let done = Arc::new(AtomicBool::new(false));
    let thread = heartbeats(
        ledger,
        worker.to_owned(),
        heartbeat_s,
        Arc::clone(sampler),
        Arc::clone(&done),
    );
    let result = f();
    done.store(true, Ordering::SeqCst);
    let _ = thread.join();
    sampler.sample();
    result
}

/// What a worker leaves: its report, how it ended and, after a normal end,
/// its instances (the coordinator merges with the first).
pub struct Outcome {
    /// The report, written.
    pub report: WorkerReport,
    /// How it ended.
    pub ended: Ended,
    /// The instances, after a normal end.
    pub instances: Vec<Box<dyn HostInstance>>,
}

/// Compute units of the ledger of a task until none is pending (see the
/// module): releases the claims of an earlier incarnation, creates the
/// ledger `task_dir/units`, keeps one unit in flight per instance (`setup`
/// before the first unit of an instance), completes a unit after it
/// answered and appends a `unit_done` line to `progress.jsonl`. On a stop
/// it stops claiming, waits for the running units up to the grace and
/// releases the rest. The report is written in every case once the ledger
/// exists.
pub fn run_worker(
    task: &Task,
    opts: &Options,
    stop: &Arc<AtomicBool>,
    interrupter: &Arc<Interrupter>,
) -> Result<Outcome, ConfigurationError> {
    let start = Instant::now();
    let work_started = clock::now();
    let n_processes = crate::env::processes(
        opts.cores,
        opts.memory_bytes,
        opts.base_gb,
        opts.per_worker_gb,
    )?;
    // the first instance counts the units; the others start with their
    // first unit, as the processes of a pool do
    let mut first = task.carrier.instance(0).map_err(|e| {
        ConfigurationError(format!("the {} implementation: {e}", task.carrier.kind()))
    })?;
    let count = Request::CountUnits {
        settings: task.settings.clone(),
    };
    let n_units = carrier::call(&mut *first, &count, &task.services)
        .and_then(|v| carrier::count(&v))
        .map_err(|e| ConfigurationError(format!("count_units: {e}")))?;
    let root = task.paths.task_dir.join(UNITS_DIR);
    let mut ledger =
        ledger_fs::create(&root, n_units).map_err(|e| ConfigurationError(e.to_string()))?;
    let released = ledger
        .release_all(&opts.worker)
        .map_err(|e| ledger_error(&e))?;
    if !released.is_empty() {
        log::info(&format!(
            "released {} units of an earlier incarnation",
            released.len()
        ));
    }
    log::info(&format!(
        "worker {}: {} instances ({}), {n_units} units",
        opts.worker,
        n_processes,
        task.carrier.kind()
    ));
    let mut units = Units {
        ledger,
        worker: opts.worker.clone(),
        progress: task.paths.task_dir.join(PROGRESS_FILE),
        done: Vec::new(),
        failed: None,
        broken: None,
        seconds: 0.0,
    };
    let sampler = Arc::new(MemorySampler::new(opts.memory_source, opts.cgroup.clone()));
    let oom_kills = OomKills::new(opts.memory_source, opts.cgroup.clone());
    let throttled = Throttled::new(opts.memory_source, opts.cgroup.clone());
    units
        .ledger
        .heartbeat(&opts.worker)
        .map_err(|e| ConfigurationError(format!("heartbeat: {e}")))?;
    let beats = ledger_fs::open(&root, n_units);
    let returned = sampled(
        Some(beats),
        &opts.worker,
        opts.heartbeat_s,
        &sampler,
        || {
            let threads = n_processes.min(n_units.max(1)) as usize;
            compute_units(task, opts, &mut units, first, threads, stop, interrupter)
        },
    );
    let report = WorkerReport {
        worker: opts.worker.clone(),
        node: opts.node.clone(),
        processes: n_processes,
        units_done: {
            let mut done = units.done.clone();
            done.sort_unstable();
            done
        },
        seconds: start.elapsed().as_secs_f64(),
        peak_memory_bytes: sampler.peak(),
        memory_limit_bytes: opts.memory_bytes,
        per_worker_gb: opts.per_worker_gb,
        oom_kills: oom_kills.since(),
        unit_seconds: units.seconds,
        failed: units.failed.is_some(),
        started: Some(opts.started.map_or(work_started, |s| s.min(work_started))),
        prepare_seconds: work_started - opts.started.map_or(work_started, |s| s.min(work_started)),
        cpu_seconds: cpu_seconds(),
        throttled_seconds: throttled.since(),
    };
    if let Err(e) = write_report(&report, &task.paths.task_dir, opts.attempt) {
        log::error(&format!("the report: {e}"));
    }
    let ended = if let Some(index) = units.failed {
        Ended::UnitFailed(index)
    } else if stop.load(Ordering::SeqCst) {
        // also when an instance died after SIGTERM: an eviction, not a lack of memory
        Ended::Terminated
    } else if let Some(message) = units.broken.clone() {
        Ended::Broken(message)
    } else {
        Ended::Done
    };
    Ok(Outcome {
        report,
        ended,
        instances: returned,
    })
}

#[allow(clippy::needless_pass_by_value)]
fn compute_units(
    task: &Task,
    opts: &Options,
    units: &mut Units,
    first: Box<dyn HostInstance>,
    threads_n: usize,
    stop: &Arc<AtomicBool>,
    interrupter: &Arc<Interrupter>,
) -> Vec<Box<dyn HostInstance>> {
    let (results_tx, results) = mpsc::channel::<Finished>();
    let mut jobs = Vec::new();
    let mut threads = Vec::new();
    let mut first = Some(first);
    for slot in 0..threads_n {
        let (job_tx, job_rx) = mpsc::channel::<u64>();
        jobs.push(job_tx);
        let results_tx = results_tx.clone();
        let settings = task.settings.clone();
        let services = Arc::clone(&task.services);
        let carrier = Arc::clone(&task.carrier);
        let mut instance: Option<Box<dyn HostInstance>> = first.take();
        threads.push(std::thread::spawn(move || {
            let mut setup = false;
            while let Ok(index) = job_rx.recv() {
                let begun = Instant::now();
                if instance.is_none() {
                    match carrier.instance(slot) {
                        Ok(made) => instance = Some(made),
                        Err(error) => {
                            let finished = Finished {
                                slot,
                                index,
                                result: Err(error),
                                seconds: begun.elapsed().as_secs_f64(),
                            };
                            if results_tx.send(finished).is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                }
                let Some(instance) = instance.as_mut() else {
                    continue;
                };
                let paths = instance.paths();
                let mut result = Ok(());
                if !setup {
                    let request = Request::Setup {
                        settings: settings.clone(),
                        paths: paths.clone(),
                    };
                    result = carrier::call(&mut **instance, &request, &services).map(|_| ());
                    setup = result.is_ok();
                }
                if result.is_ok() {
                    let request = Request::Unit {
                        settings: settings.clone(),
                        index,
                        paths: paths.clone(),
                    };
                    result = carrier::call(&mut **instance, &request, &services).map(|_| ());
                }
                let seconds = begun.elapsed().as_secs_f64();
                if results_tx
                    .send(Finished {
                        slot,
                        index,
                        result,
                        seconds,
                    })
                    .is_err()
                {
                    break;
                }
            }
            instance
        }));
    }
    drop(results_tx);
    let coordination = opts
        .coordinator
        .then(|| opts.stale_s.unwrap_or(opts.grace_s + STALE_MARGIN_S));
    let mut idle: Vec<usize> = (0..jobs.len()).rev().collect();
    let mut in_flight: BTreeMap<usize, u64> = BTreeMap::new();
    let mut deadline: Option<Instant> = None;
    let mut next_release = Instant::now();
    loop {
        let stopped = stop.load(Ordering::SeqCst);
        if stopped && deadline.is_none() {
            deadline = Some(Instant::now() + Duration::from_secs_f64(opts.grace_s));
            log::info(&format!(
                "SIGTERM: {} units running, waiting up to {} s",
                in_flight.len(),
                pyjson::number(opts.grace_s)
            ));
        }
        let claiming = !stopped && units.failed.is_none() && units.broken.is_none();
        if let Some(stale_s) = coordination
            && claiming
            && Instant::now() >= next_release
        {
            if let Err(e) = units.ledger.release_stale(stale_s, &opts.worker) {
                log::warning(&format!("the release of stale claims: {e}"));
            }
            next_release = Instant::now() + Duration::from_secs_f64(opts.poll_s);
        }
        while claiming && !idle.is_empty() {
            let index = match units.ledger.claim(&opts.worker) {
                Ok(Some(index)) => index,
                Ok(None) => break,
                Err(e) => {
                    log::error(&format!("claim: {e}"));
                    units.broken = Some(e.to_string());
                    break;
                }
            };
            let slot = idle.pop().expect("an idle slot");
            if jobs[slot].send(index).is_err() {
                units.release(index);
                units.broken = Some("an instance thread ended".to_owned());
                break;
            }
            in_flight.insert(slot, index);
        }
        if units.failed.is_some() || units.broken.is_some() {
            break;
        }
        if in_flight.is_empty() {
            let complete = units.ledger.complete_ledger().unwrap_or(false);
            if coordination.is_none() || stop.load(Ordering::SeqCst) || complete {
                break;
            }
            // other workers hold the rest: wait for them, or for their
            // heartbeat to go stale
            while Instant::now() < next_release && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(
                    Duration::from_millis(20)
                        .min(next_release.saturating_duration_since(Instant::now())),
                );
            }
            continue;
        }
        let mut timeout = Duration::from_secs_f64(POLL_S);
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            timeout = timeout.min(left);
        }
        match results.recv_timeout(timeout) {
            Ok(finished) => {
                in_flight.remove(&finished.slot);
                idle.push(finished.slot);
                units.finished(finished);
                while let Ok(more) = results.try_recv() {
                    in_flight.remove(&more.slot);
                    idle.push(more.slot);
                    units.finished(more);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                units.broken = Some("the instance threads ended".to_owned());
                break;
            }
        }
    }
    if !in_flight.is_empty() || units.broken.is_some() {
        // end the instances before their units are freed
        interrupter.interrupt();
        let settle = Instant::now() + Duration::from_secs_f64(SETTLE_S);
        while !in_flight.is_empty() {
            let left = settle.saturating_duration_since(Instant::now());
            match results.recv_timeout(left) {
                Ok(finished) => {
                    in_flight.remove(&finished.slot);
                    // an interrupted unit is released, a finished one completed
                    match finished.result {
                        Ok(()) => units.complete(finished.index, finished.seconds),
                        Err(_) => units.release(finished.index),
                    }
                }
                Err(_) => break,
            }
        }
        for index in in_flight.into_values() {
            units.release(index);
        }
        // the threads of instances which do not stop (native code) end with
        // the process
        return Vec::new();
    }
    drop(jobs);
    threads
        .into_iter()
        .filter_map(|t| t.join().ok().flatten())
        .collect()
}

fn missing_text(missing: &[u64], limit: usize) -> String {
    let mut text = missing
        .iter()
        .take(limit)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if missing.len() > limit {
        use std::fmt::Write as _;
        let _ = write!(text, ", ... ({} in all)", missing.len());
    }
    text
}

/// An error of a merge: the ledger is incomplete or the merge failed (exit 3).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct MergeError(pub String);

/// Merge the units of a task once its ledger is complete; the summary the
/// merge answers is written to `out/summary.json`.
pub fn run_merge(
    instance: &mut dyn HostInstance,
    services: &Services,
    settings: &Json,
    paths: &TaskPaths,
) -> Result<(), MergeError> {
    let count = Request::CountUnits {
        settings: settings.clone(),
    };
    let n_units = carrier::call(instance, &count, services)
        .and_then(|v| carrier::count(&v))
        .map_err(|e| MergeError(format!("count_units: {e}")))?;
    let root = paths.task_dir.join(UNITS_DIR);
    let missing = if root.exists() {
        ledger_fs::open(&root, n_units)
            .missing()
            .map_err(|e| MergeError(e.to_string()))?
    } else {
        (0..n_units).collect()
    };
    if !missing.is_empty() {
        return Err(MergeError(format!(
            "the ledger of {} is incomplete, missing units: {}",
            paths.task_dir.display(),
            missing_text(&missing, 20)
        )));
    }
    let request = Request::Merge {
        settings: settings.clone(),
        paths: instance.paths(),
    };
    let summary = carrier::call(instance, &request, services)
        .map_err(|e| MergeError(format!("merge: {e}")))?;
    write_summary(&paths.out, &summary).map_err(|e| MergeError(format!("the summary: {e}")))
}

/// Write the summary an operation answered to `out/summary.json`, as
/// python's `json.dumps` writes it; nothing for `null`.
pub fn write_summary(out: &Path, summary: &Json) -> std::io::Result<()> {
    if summary.is_null() {
        return Ok(());
    }
    std::fs::create_dir_all(out)?;
    write_atomic(&out.join("summary.json"), &pyjson::dumps(summary))
}

/// Merge and write the marker, unless a retry finds the marker.
pub fn merge_once(
    instance: &mut dyn HostInstance,
    services: &Services,
    settings: &Json,
    paths: &TaskPaths,
) -> Result<(), MergeError> {
    let marker = paths.out.join(MERGED_MARKER);
    if marker.exists() {
        log::info(&format!(
            "the merge of {} is done already",
            paths.task_dir.display()
        ));
        return Ok(());
    }
    let began = Instant::now();
    run_merge(instance, services, settings, paths)?;
    touch(&paths.out, &marker).map_err(|e| MergeError(e.to_string()))?;
    log::info(&format!(
        "merged {} in {:.1} s",
        paths
            .task_dir
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        began.elapsed().as_secs_f64()
    ));
    Ok(())
}

/// Create `out` and touch a file in it.
pub fn touch(out: &Path, file: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(out)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .map(|_| ())
}
