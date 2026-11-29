//! The conformance kit of a unit module (`simrun-abi check`): runs a
//! `wasm32-wasip1` module of `simrun.unit/1` through every operation and
//! checks what a host relies on.
//!
//! - the module loads, imports only WASI preview 1 and `simrun.progress`,
//!   exports the ABI of version 1, and `describe` answers what it provides,
//! - its manifest (with `--manifest`) declares the operations and the
//!   services the module describes and its schema takes the settings,
//! - `plan` and `count_units` are deterministic,
//! - the outputs do not depend on the split: the units in one instance in
//!   order, and in several instances in another order with a unit computed
//!   twice, give the same files byte for byte and the same summary; a merge
//!   and a unit run again change nothing,
//! - the outputs are written atomically: a unit interrupted midway (by fuel,
//!   at a quarter, half and three quarters of its work) leaves no part of an
//!   output under its final name, only files the complete unit writes, byte
//!   for byte, or hidden temporary files,
//! - a malformed request and an operation it does not provide are answered
//!   with an error, not a trap,
//! - progress is a JSON object.
//!
//! It also hosts a module as a process of the protocol (`simrun-abi
//! serve`, the carrier `serve`) and runs one operation of it
//! (`simrun-abi call`, the carrier `command`).

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value as Json, json};
use simrun_core::manifest::{Implementation, Manifest};
use simrun_unit::{ABI, Describe, OPS, Paths, Request, Response, UnitError};

use crate::carrier::wasm::{self, Metering, WasmCarrier, WasmInstance};
use crate::carrier::{self, CallError, Dirs, HostInstance, Interrupter, ProgressSink};
use crate::services::Services;
use crate::worker::write_summary;

/// The result of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// What is checked.
    pub name: String,
    /// Whether it holds.
    pub passed: bool,
    /// What was found.
    pub detail: String,
}

/// What the kit checks a module with.
pub struct Options {
    /// The module.
    pub module: PathBuf,
    /// The settings of a task.
    pub settings: Json,
    /// The inputs by port.
    pub inputs: BTreeMap<String, PathBuf>,
    /// The manifest of the type, to check against the module.
    pub manifest: Option<Manifest>,
    /// The host services.
    pub services: Services,
    /// The instances of the split run, at least 2.
    pub workers: usize,
    /// At most this many units are computed (all by default); with fewer
    /// than all, the merge is not checked.
    pub max_units: Option<u64>,
    /// Whether the units are interrupted midway (the check of atomic writes).
    pub interrupts: bool,
    /// The directory of the runs, kept; a temporary one, removed, without.
    pub dir: Option<PathBuf>,
}

struct Kit {
    carrier: WasmCarrier,
    services: Services,
    root: PathBuf,
    inputs: BTreeMap<String, PathBuf>,
    bad_progress: Arc<Mutex<Vec<String>>>,
    runs: usize,
}

type Tree = BTreeMap<String, Vec<u8>>;

/// The files of a directory which are no temporary files (no part of their
/// path starts with `.`), by relative path.
pub fn tree(dir: &Path) -> Tree {
    fn walk(base: &Path, dir: &Path, files: &mut Tree) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, files);
            } else if let Ok(bytes) = std::fs::read(&path) {
                let rel = path
                    .strip_prefix(base)
                    .unwrap_or(&path)
                    .display()
                    .to_string();
                files.insert(rel, bytes);
            }
        }
    }
    let mut files = Tree::new();
    walk(dir, dir, &mut files);
    files
}

fn differences(a: &Tree, b: &Tree) -> Vec<String> {
    let mut diff = Vec::new();
    for (path, bytes) in a {
        match b.get(path) {
            None => diff.push(format!("{path} is missing")),
            Some(other) if other != bytes => diff.push(format!("{path} differs")),
            Some(_) => {}
        }
    }
    diff.extend(
        b.keys()
            .filter(|p| !a.contains_key(*p))
            .map(|p| format!("{p} is extra")),
    );
    diff
}

fn summary(items: &[String]) -> String {
    let mut text = items.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > 5 {
        use std::fmt::Write as _;
        let _ = write!(text, ", ... ({} in all)", items.len());
    }
    text
}

impl Kit {
    fn run_dirs(&mut self, name: &str) -> Dirs {
        self.runs += 1;
        let base = self.root.join(format!("{:02}-{name}", self.runs));
        let dirs = Dirs {
            out: base.join("out"),
            inputs: self.inputs.clone(),
            scratch: base.join("scratch"),
            task: base.join("task"),
        };
        for d in [&dirs.out, &dirs.scratch, &dirs.task] {
            let _ = std::fs::create_dir_all(d);
        }
        dirs
    }

    fn instance(&self, dirs: &Dirs, slot: usize) -> Result<WasmInstance, CallError> {
        let scratch = dirs
            .instance_scratch(slot)
            .map_err(|e| CallError::Broken(e.to_string()))?;
        self.carrier.instance_in(dirs, &scratch)
    }

    fn call(&self, instance: &mut WasmInstance, request: &Request) -> Result<Json, CallError> {
        carrier::call(instance, request, &self.services)
    }

    fn setup(
        &self,
        instance: &mut WasmInstance,
        settings: &Json,
        ops: &[String],
    ) -> Result<(), CallError> {
        if ops.iter().any(|o| o == "setup") {
            let request = Request::Setup {
                settings: settings.clone(),
                paths: instance.paths(),
            };
            self.call(instance, &request)?;
        }
        Ok(())
    }

    fn unit(
        &self,
        instance: &mut WasmInstance,
        settings: &Json,
        index: u64,
    ) -> Result<Json, CallError> {
        let request = Request::Unit {
            settings: settings.clone(),
            index,
            paths: instance.paths(),
        };
        self.call(instance, &request)
    }

    fn merge(&self, instance: &mut WasmInstance, settings: &Json) -> Result<Json, CallError> {
        let request = Request::Merge {
            settings: settings.clone(),
            paths: instance.paths(),
        };
        self.call(instance, &request)
    }
}

/// The checks of the kit, collected.
#[derive(Default)]
struct Checks(Vec<Check>);

impl Checks {
    fn push(&mut self, name: &str, passed: bool, detail: impl Into<String>) -> bool {
        self.0.push(Check {
            name: name.to_owned(),
            passed,
            detail: detail.into(),
        });
        passed
    }
}

/// Check a module: the checks in order; a failed step ends the checks which
/// depend on it.
pub fn check(opts: &Options) -> Vec<Check> {
    let temporary = opts.dir.is_none();
    let root = opts.dir.clone().unwrap_or_else(tempdir);
    let _ = std::fs::create_dir_all(&root);
    let mut checks = Checks::default();
    run(opts, &root, &mut checks);
    if temporary {
        let _ = std::fs::remove_dir_all(&root);
    }
    checks.0
}

fn run(opts: &Options, root: &Path, checks: &mut Checks) {
    let Some((mut kit, mut first, describe)) = load(opts, root, checks) else {
        return;
    };
    let mut settings = opts.settings.clone();
    if let Some(manifest) = &opts.manifest {
        match manifest_check(manifest, &describe, &settings) {
            Ok(validated) => {
                settings = validated;
                checks.push(
                    "manifest",
                    true,
                    format!("{} declares the module", manifest.name),
                );
            }
            Err(e) => {
                checks.push("manifest", false, e);
                return;
            }
        }
    }
    let has = |op: &str| describe.ops.iter().any(|o| o == op);
    if has("plan") {
        let request = Request::Plan {
            settings: settings.clone(),
        };
        match (
            kit.call(&mut first, &request),
            kit.call(&mut first, &request),
        ) {
            (Ok(a), Ok(b)) if a == b && a.is_object() => {
                checks.push("plan", true, "deterministic, settings");
                settings = a;
            }
            (Ok(a), Ok(b)) => {
                checks.push(
                    "plan",
                    false,
                    format!("not deterministic or no settings: {a} then {b}"),
                );
                return;
            }
            (Err(e), _) | (_, Err(e)) => {
                checks.push("plan", false, e.to_string());
                return;
            }
        }
    }
    if has("unit") {
        if !has("count_units") || !has("merge") {
            checks.push(
                "ops",
                false,
                "a module which computes units counts them and merges them",
            );
            return;
        }
        units_check(opts, &mut kit, &mut first, &settings, &describe, checks);
    } else if has("run") {
        run_check(&mut kit, &settings, checks);
    } else {
        checks.push(
            "ops",
            false,
            "a module runs units (count_units, unit, merge) or a task (run)",
        );
        return;
    }
    errors_check(&mut first, &describe, checks);
    let bad = kit
        .bad_progress
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    checks.push(
        "progress",
        bad.is_empty(),
        if bad.is_empty() {
            "every progress report is a JSON object".to_owned()
        } else {
            format!("progress which is no JSON object: {}", summary(&bad))
        },
    );
}

fn load(opts: &Options, root: &Path, checks: &mut Checks) -> Option<(Kit, WasmInstance, Describe)> {
    let engine = match wasm::engine(Metering::Fuel) {
        Ok(e) => e,
        Err(e) => {
            checks.push("load", false, e.to_string());
            return None;
        }
    };
    let module = match wasm::load(&engine, &opts.module, None) {
        Ok(m) => m,
        Err(e) => {
            checks.push("load", false, e.message);
            return None;
        }
    };
    checks.push("load", true, opts.module.display().to_string());
    let unknown = WasmCarrier::unknown_imports(&module);
    if !checks.push(
        "imports",
        unknown.is_empty(),
        if unknown.is_empty() {
            "WASI preview 1 and simrun.progress only".to_owned()
        } else {
            format!("imports which no host provides: {}", unknown.join(", "))
        },
    ) {
        return None;
    }
    let bad_progress = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&bad_progress);
    let progress: ProgressSink = Arc::new(move |_, value: &Json| {
        if !value.is_object() {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(value.to_string());
        }
    });
    let dirs = Dirs {
        out: root.join("out"),
        inputs: opts.inputs.clone(),
        scratch: root.join("scratch"),
        task: root.join("task"),
    };
    let carrier = match WasmCarrier::new(
        engine,
        module,
        dirs,
        None,
        progress,
        &Interrupter::new(),
        Metering::Fuel,
    ) {
        Ok(c) => c,
        Err(e) => {
            checks.push("exports", false, e.to_string());
            return None;
        }
    };
    let mut kit = Kit {
        carrier,
        services: opts.services.clone(),
        root: root.to_path_buf(),
        inputs: opts.inputs.clone(),
        bad_progress,
        runs: 0,
    };
    let dirs = kit.run_dirs("describe");
    let mut first = match kit.instance(&dirs, 0) {
        Ok(i) => i,
        Err(e) => {
            checks.push("exports", false, e.to_string());
            return None;
        }
    };
    checks.push(
        "exports",
        true,
        "memory, simrun_abi() = 1, simrun_alloc, simrun_free, simrun_call",
    );
    let describe = match first.describe() {
        Ok(d) => d,
        Err(e) => {
            checks.push("describe", false, e.to_string());
            return None;
        }
    };
    let again = first.describe().ok();
    let unknown_ops: Vec<&String> = describe
        .ops
        .iter()
        .filter(|o| !OPS.contains(&o.as_str()))
        .collect();
    let described = describe.abi == ABI
        && !describe.name.is_empty()
        && unknown_ops.is_empty()
        && again.as_ref() == Some(&describe);
    if !checks.push(
        "describe",
        described,
        format!(
            "{} of {}, ops {}{}",
            describe.name,
            describe.abi,
            describe.ops.join(", "),
            if unknown_ops.is_empty() {
                String::new()
            } else {
                format!(", unknown ops {unknown_ops:?}")
            }
        ),
    ) {
        return None;
    }
    let missing: Vec<&String> = describe
        .requires
        .iter()
        .filter(|s| !kit.services.provides(s))
        .collect();
    if !checks.push(
        "services",
        missing.is_empty(),
        if missing.is_empty() {
            format!(
                "requires {}",
                if describe.requires.is_empty() {
                    "none".to_owned()
                } else {
                    describe.requires.join(", ")
                }
            )
        } else {
            format!(
                "requires {missing:?}, which this host does not provide (--service <name>=<argv>)"
            )
        },
    ) {
        return None;
    }
    Some((kit, first, describe))
}

fn units_check(
    opts: &Options,
    kit: &mut Kit,
    first: &mut WasmInstance,
    settings: &Json,
    describe: &Describe,
    checks: &mut Checks,
) {
    let count = Request::CountUnits {
        settings: settings.clone(),
    };
    let n = match (
        kit.call(first, &count).and_then(|v| carrier::count(&v)),
        kit.call(first, &count),
    ) {
        (Ok(n), Ok(again)) if again == json!(n) => n,
        (Ok(n), Ok(again)) => {
            checks.push(
                "count_units",
                false,
                format!("not deterministic: {n} then {again}"),
            );
            return;
        }
        (Err(e), _) | (_, Err(e)) => {
            checks.push("count_units", false, e.to_string());
            return;
        }
    };
    let units = opts.max_units.map_or(n, |m| m.min(n));
    let merging = units == n;
    checks.push(
        "count_units",
        true,
        format!(
            "{n} units{}",
            if merging {
                String::new()
            } else {
                format!(", {units} computed, no merge")
            }
        ),
    );
    // the reference: one instance, the units in order
    let dirs_a = kit.run_dirs("reference");
    let reference = (|| -> Result<(Tree, Json), CallError> {
        let mut instance = kit.instance(&dirs_a, 0)?;
        kit.setup(&mut instance, settings, &describe.ops)?;
        for index in 0..units {
            kit.unit(&mut instance, settings, index)?;
        }
        let summary = if merging {
            kit.merge(&mut instance, settings)?
        } else {
            Json::Null
        };
        Ok((tree(&dirs_a.out), summary))
    })();
    let (tree_a, summary_a) = match reference {
        Ok(r) => r,
        Err(e) => {
            checks.push("units", false, format!("in one instance: {e}"));
            return;
        }
    };
    checks.push(
        "units",
        true,
        format!("{units} units in one instance, {} files", tree_a.len()),
    );
    if merging {
        checks.push(
            "summary",
            summary_a.is_null() || summary_a.is_object(),
            format!("the merge answers {summary_a}"),
        );
    }
    // the split: several instances, another order, a unit twice
    let dirs_b = kit.run_dirs("split");
    let workers = opts.workers.max(2);
    let split = (|| -> Result<(Tree, Json), CallError> {
        let mut instances = Vec::new();
        for slot in 0..workers {
            let mut instance = kit.instance(&dirs_b, slot)?;
            kit.setup(&mut instance, settings, &describe.ops)?;
            instances.push(instance);
        }
        for (k, index) in (0..units).rev().enumerate() {
            kit.unit(&mut instances[k % workers], settings, index)?;
        }
        if units > 0 {
            kit.unit(&mut instances[workers - 1], settings, 0)?;
        }
        let summary = if merging {
            let mut merger = kit.instance(&dirs_b, workers)?;
            kit.merge(&mut merger, settings)?
        } else {
            Json::Null
        };
        Ok((tree(&dirs_b.out), summary))
    })();
    let (tree_b, summary_b) = match split {
        Ok(r) => r,
        Err(e) => {
            checks.push("split", false, e.to_string());
            return;
        }
    };
    let diff = differences(&tree_a, &tree_b);
    checks.push(
        "split",
        diff.is_empty() && summary_a == summary_b,
        if !diff.is_empty() {
            format!("the outputs depend on the split: {}", summary(&diff))
        } else if summary_a != summary_b {
            format!("the summary depends on the split: {summary_a} and {summary_b}")
        } else {
            format!("{workers} instances, the units in reverse and unit 0 twice: the same files and summary")
        },
    );
    if merging {
        let rerun = (|| -> Result<(Tree, Json), CallError> {
            let mut instance = kit.instance(&dirs_b, workers + 1)?;
            let summary = kit.merge(&mut instance, settings)?;
            kit.setup(&mut instance, settings, &describe.ops)?;
            if units > 0 {
                kit.unit(&mut instance, settings, units - 1)?;
            }
            Ok((tree(&dirs_b.out), summary))
        })();
        match rerun {
            Ok((tree_c, summary_c)) => {
                let diff = differences(&tree_b, &tree_c);
                checks.push(
                    "rerun",
                    diff.is_empty() && summary_c == summary_b,
                    if diff.is_empty() && summary_c == summary_b {
                        "a merge and a unit again change nothing".to_owned()
                    } else {
                        format!(
                            "a rerun changed the outputs: {} {summary_c}",
                            summary(&diff)
                        )
                    },
                );
            }
            Err(e) => {
                checks.push("rerun", false, e.to_string());
            }
        }
    }
    if opts.interrupts && units > 0 {
        atomic_check(kit, settings, describe, units, &tree_a, checks);
    }
}

fn manifest_check(
    manifest: &Manifest,
    describe: &Describe,
    settings: &Json,
) -> Result<Json, String> {
    let implementation = manifest
        .implementations
        .iter()
        .find(|i| matches!(i, Implementation::Wasm { .. }))
        .ok_or_else(|| format!("{} has no wasm implementation", manifest.name))?;
    if manifest.name != describe.name {
        return Err(format!(
            "the manifest is of {}, the module of {}",
            manifest.name, describe.name
        ));
    }
    let mut declared: Vec<String> = implementation
        .ops()
        .iter()
        .map(|o| (*o).to_owned())
        .collect();
    let mut provided = describe.ops.clone();
    declared.sort();
    provided.sort();
    if declared != provided {
        return Err(format!(
            "the manifest declares the ops {declared:?}, the module provides {provided:?}"
        ));
    }
    let mut requires = implementation.requires().to_vec();
    let mut described = describe.requires.clone();
    requires.sort();
    described.sort();
    if requires != described {
        return Err(format!(
            "the manifest requires {requires:?}, the module {described:?}"
        ));
    }
    manifest
        .validate_settings(&simrun_core::value::Value::from_json(settings))
        .map(|v| v.to_json())
        .map_err(|errors| {
            format!(
                "the settings are not valid: {}",
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        })
}

fn run_check(kit: &mut Kit, settings: &Json, checks: &mut Checks) {
    let mut outcome = Vec::new();
    for name in ["run-a", "run-b"] {
        let dirs = kit.run_dirs(name);
        let result = kit.instance(&dirs, 0).and_then(|mut i| {
            let request = Request::Run {
                settings: settings.clone(),
                paths: i.paths(),
            };
            kit.call(&mut i, &request)
        });
        match result {
            Ok(summary) => outcome.push((tree(&dirs.out), summary)),
            Err(e) => {
                checks.push("run", false, e.to_string());
                return;
            }
        }
    }
    let diff = differences(&outcome[0].0, &outcome[1].0);
    checks.push(
        "run",
        diff.is_empty() && outcome[0].1 == outcome[1].1,
        if diff.is_empty() && outcome[0].1 == outcome[1].1 {
            "two runs give the same files and summary".to_owned()
        } else {
            format!("two runs differ: {}", summary(&diff))
        },
    );
}

fn atomic_check(
    kit: &mut Kit,
    settings: &Json,
    describe: &Describe,
    units: u64,
    reference: &Tree,
    checks: &mut Checks,
) {
    let mut indices = vec![0, units / 2, units - 1];
    indices.dedup();
    let mut interrupted = 0;
    let mut problems = Vec::new();
    for index in indices {
        // the fuel of the unit after a setup
        let dirs = kit.run_dirs(&format!("fuel-{index}"));
        let used = (|| -> Result<u64, CallError> {
            let mut instance = kit.instance(&dirs, 0)?;
            kit.setup(&mut instance, settings, &describe.ops)?;
            instance
                .set_fuel(u64::MAX)
                .map_err(|e| CallError::Broken(e.to_string()))?;
            kit.unit(&mut instance, settings, index)?;
            Ok(u64::MAX - instance.fuel())
        })();
        let used = match used {
            Ok(u) => u,
            Err(e) => {
                problems.push(format!("unit {index}: {e}"));
                continue;
            }
        };
        for quarter in 1..=3u64 {
            let dirs = kit.run_dirs(&format!("interrupt-{index}-{quarter}"));
            let result = (|| -> Result<Result<Json, CallError>, CallError> {
                let mut instance = kit.instance(&dirs, 0)?;
                kit.setup(&mut instance, settings, &describe.ops)?;
                instance
                    .set_fuel(used / 4 * quarter)
                    .map_err(|e| CallError::Broken(e.to_string()))?;
                Ok(kit.unit(&mut instance, settings, index))
            })();
            match result {
                Ok(Err(CallError::Interrupted)) => interrupted += 1,
                Ok(_) => {}
                Err(e) => {
                    problems.push(format!("unit {index}: {e}"));
                    continue;
                }
            }
            for (path, bytes) in tree(&dirs.out) {
                match reference.get(&path) {
                    Some(expected) if *expected == bytes => {}
                    Some(_) => problems.push(format!(
                        "unit {index} interrupted at {quarter}/4 left a part of {path}"
                    )),
                    None => problems.push(format!(
                        "unit {index} interrupted at {quarter}/4 left {path}, which is no output"
                    )),
                }
            }
        }
    }
    checks.push(
        "atomic",
        problems.is_empty(),
        if problems.is_empty() {
            format!("{interrupted} units interrupted midway left no part of an output")
        } else {
            summary(&problems)
        },
    );
}

fn errors_check(first: &mut WasmInstance, describe: &Describe, checks: &mut Checks) {
    let mut problems = Vec::new();
    for raw in [&b"{\"op\": \"fly\"}"[..], b"not json"] {
        match first.send_raw(raw) {
            Ok(bytes) => match serde_json::from_slice::<Response>(&bytes) {
                Ok(Response::Error(_)) => {}
                Ok(other) => problems.push(format!(
                    "{} answered {other:?}",
                    String::from_utf8_lossy(raw)
                )),
                Err(e) => problems.push(format!(
                    "{} answered no response: {e}",
                    String::from_utf8_lossy(raw)
                )),
            },
            Err(e) => problems.push(format!("{}: {e}", String::from_utf8_lossy(raw))),
        }
    }
    let unsupported = ["plan", "run", "merge", "unit"]
        .into_iter()
        .find(|op| !describe.ops.iter().any(|o| o == op));
    if let Some(op) = unsupported {
        let paths = Paths::guest([]);
        let settings = json!({});
        let request = match op {
            "plan" => Request::Plan { settings },
            "run" => Request::Run { settings, paths },
            "merge" => Request::Merge { settings, paths },
            _ => Request::Unit {
                settings,
                index: 0,
                paths,
            },
        };
        match first.send(&request, None) {
            Ok(Response::Error(UnitError {
                kind: simrun_unit::ErrorKind::Unsupported,
                ..
            })) => {}
            Ok(other) => problems.push(format!(
                "{op}, which it does not provide, answered {other:?}"
            )),
            Err(e) => problems.push(format!("{op}, which it does not provide: {e}")),
        }
    }
    checks.push(
        "errors",
        problems.is_empty(),
        if problems.is_empty() {
            "a malformed request and an operation not provided are answered with an error"
                .to_owned()
        } else {
            summary(&problems)
        },
    );
}

fn tempdir() -> PathBuf {
    std::env::temp_dir().join(format!(
        "simrun-abi-{}-{:x}",
        std::process::id(),
        crate::clock::now().to_bits()
    ))
}

/// A module as a process of the protocol (`simrun-abi serve`): the messages
/// of the input are answered by an instance of the module whose preopens are
/// the directories of the first message with paths; its asks and its
/// progress go to the host on the output.
///
/// # Panics
///
/// A response which is no JSON, which does not happen.
pub fn serve(module: &Path, input: impl BufRead, mut output: impl Write) -> Result<(), String> {
    let engine = wasm::engine(Metering::Epochs).map_err(|e| e.to_string())?;
    let module = wasm::load(&engine, module, None).map_err(|e| e.message)?;
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let progress: ProgressSink = Arc::new(move |_, value: &Json| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(json!({ "progress": value }).to_string());
    });
    let bare = tempdir();
    let bare_dirs = Dirs {
        out: bare.join("out"),
        inputs: BTreeMap::new(),
        scratch: bare.join("scratch"),
        task: bare.join("task"),
    };
    let carrier = WasmCarrier::new(
        engine,
        module,
        bare_dirs.clone(),
        None,
        progress,
        &Interrupter::new(),
        Metering::Epochs,
    )
    .map_err(|e| e.to_string())?;
    let mut instance: Option<WasmInstance> = None;
    let mut bare_instance: Option<WasmInstance> = None;
    let result = (|| -> Result<(), String> {
        for line in input.lines() {
            let line = line.map_err(|e| e.to_string())?;
            if line.trim().is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Request>(&line) {
                Err(e) => Response::Error(UnitError::failed(format!("malformed request: {e}"))),
                Ok(request) => {
                    let target = if let Some(paths) = paths_of(&request) {
                        if instance.is_none() {
                            let dirs = Dirs {
                                out: PathBuf::from(&paths.out),
                                inputs: paths
                                    .inputs
                                    .iter()
                                    .map(|(k, v)| (k.clone(), PathBuf::from(v)))
                                    .collect(),
                                scratch: PathBuf::from(&paths.scratch),
                                task: PathBuf::from(&paths.task),
                            };
                            instance = Some(
                                carrier
                                    .instance_in(&dirs, &dirs.scratch)
                                    .map_err(|e| e.to_string())?,
                            );
                        }
                        instance.as_mut().expect("made")
                    } else if let Some(i) = instance.as_mut() {
                        i
                    } else {
                        if bare_instance.is_none() {
                            bare_instance = Some(
                                carrier
                                    .instance_in(&bare_dirs, &bare_dirs.scratch)
                                    .map_err(|e| e.to_string())?,
                            );
                        }
                        bare_instance.as_mut().expect("made")
                    };
                    match target.send(&guest_request(request), None) {
                        Ok(response) => response,
                        Err(CallError::Unit(e)) => Response::Error(e),
                        Err(e) => return Err(e.to_string()),
                    }
                }
            };
            for progress in lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
            {
                writeln!(output, "{progress}").map_err(|e| e.to_string())?;
            }
            writeln!(
                output,
                "{}",
                serde_json::to_string(&response).expect("a response is JSON")
            )
            .and_then(|()| output.flush())
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&bare);
    result
}

fn paths_of(request: &Request) -> Option<Paths> {
    match request {
        Request::Setup { paths, .. }
        | Request::Unit { paths, .. }
        | Request::Merge { paths, .. }
        | Request::Run { paths, .. } => Some(paths.clone()),
        _ => None,
    }
}

/// The request with the paths of the module instead of the real ones.
fn guest_request(request: Request) -> Request {
    let guest = |paths: &Paths| Paths::guest(paths.inputs.keys().map(String::as_str));
    match request {
        Request::Setup { settings, paths } => Request::Setup {
            paths: guest(&paths),
            settings,
        },
        Request::Unit {
            settings,
            index,
            paths,
        } => Request::Unit {
            paths: guest(&paths),
            settings,
            index,
        },
        Request::Merge { settings, paths } => Request::Merge {
            paths: guest(&paths),
            settings,
        },
        Request::Run { settings, paths } => Request::Run {
            paths: guest(&paths),
            settings,
        },
        other => other,
    }
}

/// One operation of a module (`simrun-abi call`) in an instance on these
/// directories, a unit after the setup of the instance; the summary of a
/// merge or a run is written to `out/summary.json`.
pub fn call(
    module: &Path,
    op: &str,
    settings: &Json,
    index: Option<u64>,
    dirs: &Dirs,
    services: &Services,
) -> Result<Json, String> {
    let engine = wasm::engine(Metering::Epochs).map_err(|e| e.to_string())?;
    let module = wasm::load(&engine, module, None).map_err(|e| e.message)?;
    let carrier = WasmCarrier::new(
        engine,
        module,
        dirs.clone(),
        None,
        carrier::no_progress(),
        &Interrupter::new(),
        Metering::Epochs,
    )
    .map_err(|e| e.to_string())?;
    let mut instance = carrier
        .instance_in(dirs, &dirs.scratch)
        .map_err(|e| e.to_string())?;
    let paths = instance.paths();
    let settings = settings.clone();
    let request = match op {
        "plan" => Request::Plan { settings },
        "count_units" => Request::CountUnits { settings },
        "setup" => Request::Setup { settings, paths },
        "unit" => {
            let describe = instance.describe().map_err(|e| e.to_string())?;
            if describe.ops.iter().any(|o| o == "setup") {
                let setup = Request::Setup {
                    settings: settings.clone(),
                    paths: paths.clone(),
                };
                carrier::call(&mut instance, &setup, services).map_err(|e| e.to_string())?;
            }
            Request::Unit {
                settings,
                index: index.ok_or("a unit needs --index")?,
                paths,
            }
        }
        "merge" => Request::Merge { settings, paths },
        "run" => Request::Run { settings, paths },
        other => return Err(format!("not an operation: {other}")),
    };
    let result = carrier::call(&mut instance, &request, services).map_err(|e| e.to_string())?;
    if matches!(op, "merge" | "run") {
        write_summary(&dirs.out, &result).map_err(|e| e.to_string())?;
    }
    Ok(result)
}
