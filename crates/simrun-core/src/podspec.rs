//! The parts of a pod which every backend shares, `simrun.podspec`: the image,
//! the shape of a merge, the command of an unsplit task and the environment
//! `SIMRUN_*` of the harness.
//!
//! The functions are pure: they take the root of the store and the scratch
//! directory as the pod sees them and give the same texts as the python
//! implementation, which the parity test (`tests/podspec.rs`) checks against
//! the goldens of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`).

use indexmap::IndexMap;

use crate::manifest::{Implementation, Manifest};
use crate::planner::PodShape;
use crate::pyfmt::{repr_float, repr_str};
use crate::store::{PROVENANCE_FILE, RunRecord, SETTINGS_FILE};
use crate::value::Value;
use crate::workflow::TaskSpec;

/// The command of a worker of a split task.
pub const WORKER_COMMAND: &str = "simrun-worker";
/// The command of the merge of a split task.
pub const MERGE_COMMAND: &str = "simrun-merge";
/// The command which runs the command of an unsplit plugin task.
pub const EXEC_COMMAND: &str = "simrun-exec";
/// Seconds beyond the grace after which the coordinator takes a worker as gone.
pub const STALE_MARGIN_S: i64 = 60;
/// The name of the type whose settings name its image and argv.
pub const COMMAND_TYPE: &str = "command";

/// A task which cannot run as given, `ValueError` of the python implementation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PodspecError(pub String);

/// A number of GiB for the environment, e.g. `0.5`: `str(float(value))`.
pub fn number(value: f64) -> String {
    repr_float(value)
}

/// The directory of a task below the store root `store`.
pub fn task_dir(record: &RunRecord, task_id: &str, store: &str) -> String {
    format!("{store}/runs/{}/tasks/{task_id}", record.id)
}

/// The output a reference `<task>.<port>` names, relative to the store.
pub fn output(record: &RunRecord, reference: &str) -> String {
    let (task_id, port) = reference.split_once('.').unwrap_or((reference, ""));
    format!("runs/{}/tasks/{task_id}/out/{port}", record.id)
}

/// The root of the model, which a task imports from first: the snapshot of the
/// first source, else its recorded working tree, None for a run without
/// sources.
pub fn import_root(record: &RunRecord, store: &str) -> Option<String> {
    let model = record.sources.first()?;
    if model.snapshot.is_empty() {
        model.path.clone()
    } else {
        Some(format!("{store}/{}", model.snapshot))
    }
}

/// The environment of the worker harness: the variables by name in the order
/// of the python implementation, `PYTHONPATH` the root of the model
/// ([`import_root`]); the caller adds the ones of its backend.
///
/// # Errors
///
/// The task stages a port which is no input.
pub fn env_values(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
    shape: &PodShape,
    store: &str,
    scratch: &str,
) -> Result<IndexMap<String, String>, PodspecError> {
    let inputs: IndexMap<&str, String> = task
        .inputs
        .iter()
        .map(|(port, reference)| (port.as_str(), output(record, reference)))
        .collect();
    for port in &task.stage {
        if !inputs.contains_key(port.as_str()) {
            return Err(PodspecError(format!(
                "task {} stages {}, which is no input",
                repr_str(&task.id),
                repr_str(port)
            )));
        }
    }
    let directory = task_dir(record, &task.id, store);
    let mut env = IndexMap::new();
    if let Some(root) = import_root(record, store) {
        env.insert("PYTHONPATH".to_owned(), root);
    }
    let joined = |items: Vec<String>| items.join(",");
    let pairs = [
        ("SIMRUN_TASK_DIR", directory.clone()),
        ("SIMRUN_TASK_TYPE", task_type.name.clone()),
        (
            "SIMRUN_MEMORY_BASE_GB",
            number(task_type.hint.memory_base_gb),
        ),
        ("SIMRUN_MEMORY_PER_WORKER_GB", number(shape.per_worker_gb)),
        (
            "SIMRUN_INPUTS",
            joined(
                inputs
                    .iter()
                    .map(|(port, path)| format!("{port}={path}"))
                    .collect(),
            ),
        ),
        (
            "SIMRUN_STAGE",
            joined(
                task.stage
                    .iter()
                    .map(|port| format!("{}={scratch}/{port}", inputs[port.as_str()]))
                    .collect(),
            ),
        ),
        (
            "SIMRUN_EDITABLE",
            joined(
                record
                    .sources
                    .iter()
                    .filter(|s| !s.snapshot.is_empty())
                    .map(|s| format!("{store}/{}", s.snapshot))
                    .collect(),
            ),
        ),
        ("SIMRUN_SCRATCH", scratch.to_owned()),
        (
            "SIMRUN_PROVENANCE",
            format!("{directory}/{PROVENANCE_FILE}"),
        ),
    ];
    env.extend(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)));
    Ok(env)
}

/// The image of a task: the one of its type, else the one of the run.
///
/// # Errors
///
/// The type has no image and the run has none.
pub fn image(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
) -> Result<String, PodspecError> {
    if let Some(image) = &task_type.image {
        return Ok(image.clone());
    }
    record.image.clone().ok_or_else(|| {
        PodspecError(format!(
            "task {} of type {} needs the image of the run, and the run has none",
            repr_str(&task.id),
            repr_str(&task_type.name)
        ))
    })
}

/// The merge: one core and the memory of one worker process besides the base.
pub fn merge_shape(shape: &PodShape, base_gb: f64) -> PodShape {
    PodShape {
        cores: 1,
        memory_gb: (base_gb + shape.per_worker_gb).ceil() as i64,
        processes: 1,
        per_worker_gb: shape.per_worker_gb,
        retry_memory_gb: (base_gb + shape.retry_per_worker_gb).ceil() as i64,
        retry_per_worker_gb: shape.retry_per_worker_gb,
        scratch_gb: crate::planner::gib(0.0),
        gpus: 0,
    }
}

/// The settings `image` and `args` of a task of the type `command`.
fn command_settings(task: &TaskSpec) -> Result<(String, Vec<String>), PodspecError> {
    let invalid = || {
        PodspecError(format!(
            "task {}: the settings of a command need an image and args of texts",
            repr_str(&task.id)
        ))
    };
    let image = task
        .settings
        .get("image")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let Some(Value::List(args)) = task.settings.get("args") else {
        return Err(invalid());
    };
    let args = args
        .iter()
        .map(|a| a.as_str().map(str::to_owned).ok_or_else(invalid))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((image.to_owned(), args))
}

/// The command template of an unsplit plugin type: the `run` of its `command`
/// implementation, the `command` of a python type.
pub fn command_template(task_type: &Manifest) -> Option<&[String]> {
    task_type.implementations.iter().find_map(|i| match i {
        Implementation::Command { run: Some(run), .. } => Some(run.as_slice()),
        _ => None,
    })
}

/// The image and argv of an unsplit task: the image of a `command` task is the
/// one of its settings, the image of a plugin type the one of [`image`]; the
/// argv is [`unsplit_argv`].
///
/// # Errors
///
/// The type is neither splittable nor has a command, or it has no image and
/// the run has none.
pub fn unsplit_command(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
    store: &str,
    scratch: &str,
) -> Result<(String, Vec<String>), PodspecError> {
    let argv = unsplit_argv(record, task, task_type, store, scratch)?;
    if task_type.name == COMMAND_TYPE {
        return Ok((command_settings(task)?.0, argv));
    }
    Ok((image(record, task, task_type)?, argv))
}

/// The argv of an unsplit task, without its image.
///
/// The command of a plugin type runs through `simrun-exec`; a `command` task
/// runs its args. In a template `{settings}` is the path of the settings file
/// and `{out}` the output directory of the task, and a part with `{input}` is
/// repeated once per input port, sorted by port, with `{input}` replaced by
/// `<port>=<path>`, the output the port reads as the pod sees it, or
/// `<scratch>/<port>` for a staged port of a plugin type; without inputs the
/// part is dropped.
///
/// # Errors
///
/// The type is neither splittable nor has a command.
pub fn unsplit_argv(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
    store: &str,
    scratch: &str,
) -> Result<Vec<String>, PodspecError> {
    let directory = task_dir(record, &task.id, store);
    let mut ports: Vec<&String> = task.inputs.keys().collect();
    // python sorts the ports as texts, by their code points
    ports.sort();
    let stored = |port: &str| format!("{port}={store}/{}", output(record, &task.inputs[port]));
    if task_type.name == COMMAND_TYPE {
        let (_, args) = command_settings(task)?;
        let inputs: Vec<String> = ports.iter().map(|p| stored(p)).collect();
        return Ok(expand(&args, &directory, &inputs));
    }
    let Some(template) = command_template(task_type) else {
        return Err(PodspecError(format!(
            "task {}: type {} is neither splittable nor has a command",
            repr_str(&task.id),
            repr_str(&task_type.name)
        )));
    };
    let inputs: Vec<String> = ports
        .iter()
        .map(|port| {
            if task.stage.contains(port) {
                format!("{port}={scratch}/{port}")
            } else {
                stored(port)
            }
        })
        .collect();
    let mut argv = vec![EXEC_COMMAND.to_owned()];
    argv.extend(expand(template, &directory, &inputs));
    Ok(argv)
}

/// The argv of a template: `{settings}`, `{out}` and the parts with `{input}`.
fn expand(template: &[String], directory: &str, inputs: &[String]) -> Vec<String> {
    let mut argv = Vec::new();
    for part in template {
        let part = part
            .replace("{settings}", &format!("{directory}/{SETTINGS_FILE}"))
            .replace("{out}", &format!("{directory}/out"));
        if part.contains("{input}") {
            argv.extend(inputs.iter().map(|value| part.replace("{input}", value)));
        } else {
            argv.push(part);
        }
    }
    argv
}
