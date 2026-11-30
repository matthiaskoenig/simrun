//! The CWL v1.2 workflow of a run, `simrun.cwl`: the same run as the Argo
//! workflow, with the same commands and environment (`crate::podspec`), as one
//! CWL `Workflow` for cwltool or Toil on Slurm.
//!
//! The steps work on the run store by absolute path, the workflow input `store`
//! (a directory every step sees: a local directory, or the NFS mount on Slurm),
//! and communicate through it: the ledger and the outputs live in the store.
//! The only CWL output of a step is its standard output, which exists to order
//! the steps.
//!
//! A split task is three steps of command line tools: `<task>-w0` (worker
//! `<task>-w0`, `SIMRUN_ROLE=base`), the coordinator, which returns once the
//! ledger is complete; `<task>-extra`, scattering over the worker indices
//! `1..pods - 1` (workers `<task>-w<index>`, `SIMRUN_ROLE=extra`; left out for
//! one pod), which exit when nothing is pending, a failure tolerated by the
//! `successCodes` of the step as `continueOn` in Argo; and `<task>-merge` after
//! `<task>-w0` only. A task waits for the merge of the tasks it reads from. The
//! image is only a `DockerRequirement` hint, so `cwltool --no-container` runs
//! the commands of the environment.
//!
//! The scratch directory of a worker is `<scratch>/<run>/<task>/<worker>` below
//! the workflow input `scratch` (`<run>/<task>/merge` for a merge,
//! `<run>/<task>` for an unsplit task). The document is the one `to_cwl` of the
//! python implementation gives, which the parity test (`tests/cwl.rs`) checks
//! against the goldens of the python implementation of simrun 0.5 (its `scripts/rust_parity.py`); the python tests validate
//! those documents with cwl-utils and run them with cwltool.

use indexmap::IndexMap;
use serde_json::{Map, Value as Json, json};

use crate::manifest::{Manifest, Registry};
use crate::planner::{PodShape, TaskPlan};
use crate::podspec::{self, PodspecError};
use crate::pyfmt::repr_str;
use crate::store::RunRecord;
use crate::workflow::TaskSpec;

/// The version of CWL of the documents.
pub const CWL_VERSION: &str = "v1.2";
/// The default of the workflow input `scratch`.
pub const DEFAULT_SCRATCH: &str = "/tmp/simrun-scratch";
/// The exit codes of an extra worker which do not fail the workflow, as
/// `continueOn` tolerates them in Argo: done, analysis error, configuration
/// error, out of memory, stopped; the coordinator recomputes what it released
/// and fails itself on a deterministic error.
pub const EXTRA_SUCCESS_CODES: [i64; 5] = [0, 3, 4, 137, 143];
/// The root of the store as a step sees it, the workflow input `store`.
pub const STORE: &str = "$(inputs.store)";
/// MiB of a GiB, the unit of `ramMin`.
const MIB: i64 = 1024;

/// The environment of the harness as the `envDef` of an `EnvVarRequirement`.
fn env(
    record: &RunRecord,
    task: &TaskSpec,
    task_type: &Manifest,
    shape: &PodShape,
    scratch: &str,
    worker: &[(&str, String)],
) -> Result<Vec<Json>, PodspecError> {
    let mut values = podspec::env_values(record, task, task_type, shape, STORE, scratch)?;
    for (name, value) in worker {
        values.insert((*name).to_owned(), value.clone());
    }
    Ok(values
        .into_iter()
        .map(|(name, value)| json!({"envName": name, "envValue": value}))
        .collect())
}

/// A command line tool running `command`, with the store and the scratch as
/// its inputs.
struct Tool<'a> {
    env: Vec<Json>,
    shape: &'a PodShape,
    image: Option<String>,
    command: Vec<String>,
    after: bool,
    index: bool,
    success_codes: bool,
}

impl Tool<'_> {
    fn document(self, name: &str) -> Json {
        let mut inputs = Map::new();
        inputs.insert("store".into(), json!("string"));
        inputs.insert("scratch".into(), json!("string"));
        if self.after {
            inputs.insert("after".into(), json!("File[]"));
        }
        if self.index {
            inputs.insert("index".into(), json!("int"));
        }
        let mut tool = Map::new();
        tool.insert("class".into(), json!("CommandLineTool"));
        tool.insert(
            "requirements".into(),
            json!([
                {"class": "EnvVarRequirement", "envDef": self.env},
                {
                    "class": "ResourceRequirement",
                    "coresMin": self.shape.cores,
                    "ramMin": self.shape.memory_gb * MIB,
                },
            ]),
        );
        tool.insert("inputs".into(), Json::Object(inputs));
        tool.insert("arguments".into(), json!(self.command));
        tool.insert("stdout".into(), json!(format!("{name}.log")));
        tool.insert("outputs".into(), json!({"log": "stdout"}));
        if let Some(image) = self.image {
            // a hint, so that `--no-container` runs the commands of the environment
            tool.insert(
                "hints".into(),
                json!([{"class": "DockerRequirement", "dockerPull": image}]),
            );
        }
        if self.success_codes {
            tool.insert("successCodes".into(), json!(EXTRA_SUCCESS_CODES));
        }
        Json::Object(tool)
    }
}

/// A step of a tool, after the steps of `after`, scattered over `scatter`.
fn step(tool: Json, after: &[String], scatter: Option<&str>) -> Json {
    let mut inputs = Map::new();
    inputs.insert("store".into(), json!("store"));
    inputs.insert("scratch".into(), json!("scratch"));
    if !after.is_empty() {
        inputs.insert(
            "after".into(),
            json!({"source": after, "linkMerge": "merge_nested"}),
        );
    }
    let mut step = Map::new();
    step.insert("run".into(), tool);
    if let Some(scatter) = scatter {
        inputs.insert("index".into(), json!(scatter));
    }
    step.insert("in".into(), Json::Object(inputs));
    step.insert("out".into(), json!(["log"]));
    if scatter.is_some() {
        step.insert("scatter".into(), json!("index"));
    }
    Json::Object(step)
}

/// The type of a task.
fn type_of<'a>(types: &'a Registry, task: &TaskSpec) -> Result<&'a Manifest, PodspecError> {
    types
        .get(&task.task_type)
        .ok_or_else(|| PodspecError(format!("unknown task type {}", repr_str(&task.task_type))))
}

/// The CWL workflow of a run, `to_cwl` of the python implementation.
///
/// The settings of every task are written to `<task dir>/settings.json` before
/// the workflow runs; the workflow does not carry them. Its inputs are `store`
/// (the directory of the run store) and `scratch` (the local scratch, default
/// `scratch`); `grace_s` is the seconds a worker has to stop after SIGTERM.
///
/// # Errors
///
/// A task has no image or no command, stages a port which is no input, has an
/// unknown type or no plan, or the workflow has a cycle.
pub fn to_cwl(
    record: &RunRecord,
    plans: &IndexMap<String, TaskPlan>,
    types: &Registry,
    scratch: &str,
    grace_s: i64,
) -> Result<Json, PodspecError> {
    let workflow = &record.workflow;
    let mut split: IndexMap<&str, bool> = IndexMap::new();
    for task in &workflow.tasks {
        split.insert(&task.id, type_of(types, task)?.splittable);
    }
    let mut inputs = Map::new();
    inputs.insert("store".into(), json!("string"));
    inputs.insert(
        "scratch".into(),
        json!({"type": "string", "default": scratch}),
    );
    let mut steps = Map::new();
    let mut outputs = Map::new();
    let run_scratch = format!("$(inputs.scratch)/{}", record.id);
    let order = workflow.order().map_err(|e| PodspecError(e.0))?;
    for task in order {
        let task_type = type_of(types, task)?;
        let plan = plans
            .get(&task.id)
            .ok_or_else(|| PodspecError(format!("no plan of the task {}", repr_str(&task.id))))?;
        let shape = &plan.shape;
        let id = &task.id;
        let after: Vec<String> = task
            .dependencies()
            .into_iter()
            .map(|dep| {
                if split.get(dep).copied().unwrap_or(false) {
                    format!("{dep}-merge/log")
                } else {
                    format!("{dep}/log")
                }
            })
            .collect();
        if !split[id.as_str()] {
            let scratch = format!("{run_scratch}/{id}");
            let (image, command) =
                podspec::unsplit_command(record, task, task_type, STORE, &scratch)?;
            let tool = Tool {
                env: env(record, task, task_type, shape, &scratch, &[])?,
                shape,
                image: Some(image),
                command,
                after: !after.is_empty(),
                index: false,
                success_codes: false,
            };
            steps.insert(id.clone(), step(tool.document(id), &after, None));
            outputs.insert(
                format!("{id}_log"),
                json!({"type": "File", "outputSource": format!("{id}/log")}),
            );
            continue;
        }
        let image = podspec::image(record, task, task_type)?;
        let stale = (grace_s + podspec::STALE_MARGIN_S).to_string();
        let w0 = format!("{id}-w0");
        let tool = Tool {
            env: env(
                record,
                task,
                task_type,
                shape,
                &format!("{run_scratch}/{id}/{w0}"),
                &[
                    ("SIMRUN_WORKER", w0.clone()),
                    ("SIMRUN_ROLE", "base".to_owned()),
                    ("SIMRUN_STALE_S", stale.clone()),
                ],
            )?,
            shape,
            image: Some(image.clone()),
            command: vec![podspec::WORKER_COMMAND.to_owned()],
            after: !after.is_empty(),
            index: false,
            success_codes: false,
        };
        steps.insert(w0.clone(), step(tool.document(&w0), &after, None));
        if plan.pods > 1 {
            let extra = format!("{id}-extra");
            let indices = format!("{id}_extra_indices");
            inputs.insert(
                indices.clone(),
                json!({"type": "int[]", "default": (1..plan.pods).collect::<Vec<_>>()}),
            );
            let worker = format!("{id}-w$(inputs.index)");
            let tool = Tool {
                env: env(
                    record,
                    task,
                    task_type,
                    shape,
                    &format!("{run_scratch}/{id}/{worker}"),
                    &[
                        ("SIMRUN_WORKER", worker.clone()),
                        ("SIMRUN_ROLE", "extra".to_owned()),
                        ("SIMRUN_STALE_S", stale),
                    ],
                )?,
                shape,
                image: Some(image.clone()),
                command: vec![podspec::WORKER_COMMAND.to_owned()],
                after: !after.is_empty(),
                index: true,
                success_codes: true,
            };
            steps.insert(
                extra.clone(),
                step(tool.document(&extra), &after, Some(&indices)),
            );
        }
        let merge_shape = podspec::merge_shape(shape, task_type.hint.memory_base_gb);
        let merge = format!("{id}-merge");
        let tool = Tool {
            env: env(
                record,
                task,
                task_type,
                &merge_shape,
                &format!("{run_scratch}/{id}/merge"),
                &[],
            )?,
            shape: &merge_shape,
            image: Some(image),
            command: vec![podspec::MERGE_COMMAND.to_owned()],
            after: true,
            index: false,
            success_codes: false,
        };
        steps.insert(
            merge.clone(),
            step(tool.document(&merge), &[format!("{w0}/log")], None),
        );
        outputs.insert(
            format!("{id}_log"),
            json!({"type": "File", "outputSource": format!("{merge}/log")}),
        );
    }
    Ok(json!({
        "cwlVersion": CWL_VERSION,
        "class": "Workflow",
        "id": format!("simrun-{}", record.id),
        "requirements": [
            {"class": "ScatterFeatureRequirement"},
            {"class": "MultipleInputFeatureRequirement"},
        ],
        "inputs": inputs,
        "outputs": outputs,
        "steps": steps,
    }))
}
