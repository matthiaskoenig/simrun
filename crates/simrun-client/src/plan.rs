//! The plan of the tasks of a submission by the task types installed here,
//! `simrun.client.plan_tasks`.
//!
//! The types are the ones of the harness (`simrun_exec::registry`): the built-in
//! ones, the manifests of `SIMRUN_TASK_TYPES` and of `share/simrun/task-types/`
//! of the environment, and the python plugins of the python of the client
//! (`python -m simrun.manifest`), searched once a type is found nowhere else. A
//! task whose type has a `plan` gets the settings the plan answers: a python
//! type through `python -m simrun.unit_serve <type>` in the working tree of the
//! model, so the plan imports from it as `python -m` there does, every other
//! implementation through its carrier. A task of a type which is not installed
//! here, or which has no plan, is kept as written.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value as Json, json};
use simrun_core::manifest::{Implementation, Manifest};
use simrun_core::value::Value;
use simrun_core::workflow::{TaskSpec, Workflow};
use simrun_exec::carrier::{self, CallError, Dirs, Interrupter};
use simrun_exec::env::Env;
use simrun_exec::harness::{self, Host};
use simrun_exec::registry::{self, TaskTypes};
use simrun_exec::services::Services;
use simrun_unit::{ErrorKind, Request};

use crate::api::task_label;
use crate::snapshot::validation_message;

/// The task types installed here, which plan the tasks of a submission.
pub struct LocalTypes {
    types: TaskTypes,
    python: Option<String>,
}

impl std::fmt::Debug for LocalTypes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTypes")
            .field("python", &self.python)
            .finish_non_exhaustive()
    }
}

impl LocalTypes {
    /// The types of the environment of this process with `python` for the python
    /// plugins, none without one.
    ///
    /// # Errors
    ///
    /// A manifest of the environment cannot be read.
    pub fn discover(python: Option<&str>) -> Result<Self, String> {
        let mut env = Env::process();
        // an empty python cannot start: the registry has no python plugins then
        env.set("SIMRUN_PYTHON", python.unwrap_or_default());
        let types = TaskTypes::discover(&env).map_err(|e| e.0)?;
        Ok(Self {
            types,
            python: python.map(str::to_owned),
        })
    }

    /// The manifest of a type and the directory of its manifest, None for a type
    /// which is not installed here.
    fn get(
        &mut self,
        name: &str,
    ) -> Result<Option<(Manifest, Option<std::path::PathBuf>)>, String> {
        match self.types.get(name) {
            Ok(found) => Ok(Some(found)),
            Err(error) if error.0.starts_with("unknown task type") => Ok(None),
            Err(error) => Err(error.0),
        }
    }

    /// The workflow with the settings of its tasks planned by their types.
    ///
    /// # Errors
    ///
    /// The settings of a task are invalid for its type, or its plan failed.
    pub fn plan_tasks(
        &mut self,
        workflow: &Workflow,
        root: Option<&Path>,
    ) -> Result<Workflow, String> {
        let mut planned = workflow.clone();
        for task in &mut planned.tasks {
            let Some((manifest, dir)) = self.get(&task.task_type)? else {
                continue;
            };
            if !manifest.has_plan() {
                continue;
            }
            let settings = self.plan(task, &manifest, dir.as_deref(), root)?;
            log::debug!("task {} planned by its type {}", task.id, task.task_type);
            task.settings = settings;
        }
        Ok(planned)
    }

    fn plan(
        &self,
        task: &TaskSpec,
        manifest: &Manifest,
        dir: Option<&Path>,
        root: Option<&Path>,
    ) -> Result<indexmap::IndexMap<String, Value>, String> {
        let label = task_label(&task.id, &task.task_type);
        let given = task.settings_value().to_json();
        let implementation = registry::choose(manifest, &["plan"], &Services::builtin(), None)
            .map_err(|e| format!("{label}: {}", e.0))?;
        let answer = if matches!(implementation, Implementation::Python { .. }) {
            let python = self.python.as_deref().ok_or_else(|| {
                format!("{label}: its plan is python, and there is no python here")
            })?;
            plan_in_python(python, &manifest.name, &given, root)
        } else {
            if let Err(errors) = manifest.validate_settings(&task.settings_value()) {
                let title = settings_title(manifest);
                return Err(format!("{label}: {}", validation_message(&title, &errors)));
            }
            plan_in_carrier(manifest, implementation, dir, &given)
        };
        let planned = answer.map_err(|e| format!("{label}: {e}"))?;
        let Json::Object(fields) = planned else {
            return Err(format!("{label}: the plan answered no settings: {planned}"));
        };
        Ok(fields
            .iter()
            .map(|(k, v)| (k.clone(), Value::from_json(v)))
            .collect())
    }
}

/// The title of the settings of a type, the name of its settings model.
fn settings_title(manifest: &Manifest) -> String {
    manifest
        .settings
        .get("title")
        .and_then(Json::as_str)
        .map_or_else(|| manifest.name.clone(), str::to_owned)
}

/// The answer of a carrier: the result, or the message of its error.
fn result_of(answer: &Json) -> Result<Json, String> {
    if let Some(ok) = answer.get("ok") {
        return Ok(ok.clone());
    }
    let message = answer
        .pointer("/error/message")
        .and_then(Json::as_str)
        .map_or_else(|| answer.to_string(), str::to_owned);
    Err(message)
}

/// The plan of a python type by `python -m simrun.unit_serve <type>` in `root`:
/// the fields given or set by the plan, the defaults stay with the plugin of the
/// snapshot.
fn plan_in_python(
    python: &str,
    name: &str,
    settings: &Json,
    root: Option<&Path>,
) -> Result<Json, String> {
    let mut command = Command::new(python);
    command
        .args(["-m", "simrun.unit_serve", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(root) = root {
        command.current_dir(root);
    }
    let started = |e: &dyn std::fmt::Display| format!("{python} -m simrun.unit_serve {name}: {e}");
    let mut child = command.spawn().map_err(|e| started(&e))?;
    let request = json!({"op": "plan", "settings": settings});
    let mut stdin = child.stdin.take().ok_or_else(|| started(&"no stdin"))?;
    writeln!(stdin, "{request}").map_err(|e| started(&e))?;
    drop(stdin);
    let stdout = child.stdout.take().ok_or_else(|| started(&"no stdout"))?;
    let mut answer = None;
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|e| started(&e))?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Json = serde_json::from_str(&line).map_err(|e| started(&e))?;
        if value
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.contains_key("progress"))
        {
            continue;
        }
        answer = Some(value);
        break;
    }
    let output = child.wait_with_output().map_err(|e| started(&e))?;
    match answer {
        Some(answer) => result_of(&answer),
        None => Err(started(&format!(
            "ended without an answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// The plan of a type of another implementation in an instance of its carrier.
fn plan_in_carrier(
    manifest: &Manifest,
    implementation: &Implementation,
    dir: Option<&Path>,
    settings: &Json,
) -> Result<Json, String> {
    let task = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dirs = Dirs {
        out: task.path().join("out"),
        inputs: std::collections::BTreeMap::new(),
        scratch: task.path().join("scratch"),
        task: task.path().to_path_buf(),
    };
    for path in [&dirs.out, &dirs.scratch] {
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
    }
    let settings_file = task.path().join("settings.json");
    std::fs::write(&settings_file, simrun_core::pyjson::dumps(settings))
        .map_err(|e| e.to_string())?;
    let host = Host {
        dirs,
        settings_file,
        progress: carrier::no_progress(),
        interrupter: Interrupter::new(),
        env: std::collections::BTreeMap::new(),
        memory_limit: None,
        // a python type is planned and counted by `simrun.unit_serve` itself
        python: String::new(),
    };
    let carrier = harness::carrier(manifest, implementation, dir, host).map_err(|e| e.0)?;
    let mut instance = carrier.instance(0).map_err(|e| e.to_string())?;
    let request = Request::Plan {
        settings: settings.clone(),
    };
    carrier::call(&mut *instance, &request, &Services::builtin()).map_err(|error| match error {
        CallError::Unit(error) if error.kind == ErrorKind::Settings => error.message,
        other => other.to_string(),
    })
}
