//! What the browser backend of the web app asks the core: which implementation
//! of a task type runs in the browser (or why none does), with the settings,
//! inputs and resources of its tasks, and JSON as python's `json.dumps` writes
//! it (the summaries, reports and progress lines of a run as the local service
//! writes them, a float as its `repr`).
//!
//! The executor itself (web workers, the WASI host of the unit modules, the
//! ledger in memory, the store in OPFS) is the TypeScript of
//! `frontend/packages/simrun-core/src/browser/`; the choice of the implementations and the formats
//! of the numbers are here, so that they are those of the other backends.

use serde::Deserialize;
use serde_json::{Value as Json, json};
use simrun_core::UNIT_ABI;
use simrun_core::manifest::{Implementation, Manifest, Pod, Registry};
use simrun_core::pyfmt::repr_str;
use simrun_core::resources::resolve;
use simrun_core::value::Value;
use simrun_core::workflow::Workflow;
use simrun_core::{pyjson, validate};

/// The kinds of implementations the browser runs, in the order it prefers them.
pub const BROWSER_PREFERENCE: &[&str] = &["native", "wasm"];

/// The operations a split task needs of an implementation, as the harness.
pub const SPLIT_OPS: &[&str] = &["count_units", "unit", "merge"];
/// The operations a task which is not split needs.
pub const RUN_OPS: &[&str] = &["run"];

/// What the browser provides: its host services and the native entries it has
/// a module for (`demo.squares`, the example module bundled with the app).
#[derive(Debug, Clone, Deserialize)]
pub struct BrowserRequest {
    /// The workflow.
    pub workflow: Json,
    /// The host services registered in the page (`simrun.echo/1` at least).
    #[serde(default)]
    pub services: Vec<String>,
    /// The native entries the browser runs as modules of its own.
    #[serde(default)]
    pub natives: Vec<String>,
}

/// Why an implementation does not run in the browser, None when it does.
pub fn why_not(
    implementation: &Implementation,
    ops: &[&str],
    services: &[String],
    natives: &[String],
) -> Option<String> {
    let kind = implementation.kind();
    let provided = implementation.ops();
    let missing: Vec<&str> = ops
        .iter()
        .copied()
        .filter(|op| !provided.contains(op))
        .collect();
    if !missing.is_empty() && BROWSER_PREFERENCE.contains(&kind) {
        return Some(format!("{kind}: provides no {}", missing.join(" and ")));
    }
    match implementation {
        Implementation::Native { entry, .. } => (!natives.iter().any(|n| n == entry)).then(|| {
            format!(
                "native: {} is not compiled into the browser",
                repr_str(entry)
            )
        }),
        Implementation::Wasm { abi, requires, .. } => {
            if abi != UNIT_ABI {
                return Some(format!("wasm: the ABI {} is not {UNIT_ABI}", repr_str(abi)));
            }
            let absent: Vec<&str> = requires
                .iter()
                .filter(|s| !services.contains(s))
                .map(String::as_str)
                .collect();
            (!absent.is_empty()).then(|| {
                format!(
                    "wasm: requires {}, which the browser does not provide",
                    absent.join(", ")
                )
            })
        }
        Implementation::Command { .. } => Some("command: runs processes".to_owned()),
        Implementation::Serve { .. } => Some("serve: runs a process".to_owned()),
        Implementation::Python { .. } => {
            Some("python: runs where its python plugin is installed".to_owned())
        }
    }
}

/// The implementation of a type the browser runs for `ops`, else the reasons
/// of every implementation.
pub fn choose<'a>(
    manifest: &'a Manifest,
    ops: &[&str],
    services: &[String],
    natives: &[String],
) -> Result<&'a Implementation, Vec<String>> {
    if manifest.pod == Pod::Settings {
        return Err(vec!["runs the image of its settings".to_owned()]);
    }
    for kind in BROWSER_PREFERENCE {
        if let Some(found) = manifest
            .implementations
            .iter()
            .find(|i| i.kind() == *kind && why_not(i, ops, services, natives).is_none())
        {
            return Ok(found);
        }
    }
    Err(manifest
        .implementations
        .iter()
        .filter_map(|i| why_not(i, ops, services, natives))
        .collect())
}

/// The tasks of a workflow as the browser runs them, in the order of their
/// inputs: `{ok, errors, tasks}`, `errors` those of `/validate` and of the
/// tasks which do not run in the browser (`task 'r': t has no implementation
/// which runs in the browser`), every task with its implementation or the
/// reasons (`why`), its settings as written and as a unit gets them (with the
/// defaults of its type) as JSON text, so that a float stays a float, its
/// inputs (`port` to `[task, port]`), whether it is split, its split mode and
/// its resources; `workflow` the workflow as a run record writes it (JSON
/// text).
pub fn browser_tasks(registry: &Registry, request: &BrowserRequest) -> Json {
    let result = validate(&Value::from_json(&request.workflow), registry);
    if !result.ok {
        return json!({"ok": false, "errors": result.errors, "tasks": []});
    }
    let workflow = match Workflow::from_json(&request.workflow) {
        Ok(workflow) => workflow,
        Err(refusal) => return json!({"ok": false, "errors": refusal.lines(), "tasks": []}),
    };
    let ordered = match workflow.order() {
        Ok(ordered) => ordered,
        Err(error) => return json!({"ok": false, "errors": [error.0], "tasks": []}),
    };
    let mut errors = Vec::new();
    let mut tasks = Vec::new();
    for task in ordered {
        let Some(manifest) = registry.get(&task.task_type) else {
            errors.push(format!("task {}: unknown task type", repr_str(&task.id)));
            continue;
        };
        let split = manifest.splittable;
        let ops = if split { SPLIT_OPS } else { RUN_OPS };
        let chosen = choose(manifest, ops, &request.services, &request.natives);
        let (implementation, why) = match chosen {
            Ok(found) => (
                serde_json::to_value(found).unwrap_or(Json::Null),
                Vec::new(),
            ),
            Err(why) => {
                errors.push(format!(
                    "task {}: {} has no implementation which runs in the browser",
                    repr_str(&task.id),
                    task.task_type
                ));
                (Json::Null, why)
            }
        };
        let given = task.settings_value();
        let settings = manifest
            .validate_settings(&given)
            .map_or_else(|_| given.to_json(), |v| v.to_json());
        let inputs: serde_json::Map<String, Json> = task
            .inputs
            .iter()
            .map(|(port, reference)| {
                let (from, out) = reference.split_once('.').unwrap_or((reference, ""));
                (port.clone(), json!([from, out]))
            })
            .collect();
        tasks.push(json!({
            "id": task.id,
            "type": task.task_type,
            "settings": given.to_json().to_string(),
            "unit_settings": settings.to_string(),
            "inputs": inputs,
            "outputs": manifest.outputs,
            "split": split,
            "mode": task.split.unwrap_or(workflow.split),
            "resources": resolve(&[], &manifest.hint, task.resources.as_ref()),
            "workers": task.resources.as_ref().and_then(|r| r.workers),
            "implementation": implementation,
            "why": why,
            "task": task.compact().to_json(),
        }));
    }
    let record = serde_json::to_string(&workflow).unwrap_or_default();
    json!({"ok": errors.is_empty(), "errors": errors, "tasks": tasks, "workflow": record})
}

/// The tasks of a workflow whose types have a plan, as the browser plans them
/// before a submission (`simrun.client.plan_tasks`): every such task with its
/// settings as written and the implementation whose `plan` runs in the browser
/// (`implementation`), or the reasons none does (`why`), e.g. a plan of python,
/// which runs where its type is installed (`simrun edit`). A task of a type
/// without a plan, or unknown, is submitted as written and not listed.
pub fn task_plans(registry: &Registry, request: &BrowserRequest) -> Json {
    let workflow = match Workflow::from_json(&request.workflow) {
        Ok(workflow) => workflow,
        Err(refusal) => return json!({"ok": false, "errors": refusal.lines(), "tasks": []}),
    };
    let mut errors = Vec::new();
    let mut tasks = Vec::new();
    for task in &workflow.tasks {
        let Some(manifest) = registry.get(&task.task_type).filter(|m| m.has_plan()) else {
            continue;
        };
        let (implementation, why) =
            match choose(manifest, &["plan"], &request.services, &request.natives) {
                Ok(found) => (
                    serde_json::to_value(found).unwrap_or(Json::Null),
                    Vec::new(),
                ),
                Err(why) => {
                    errors.push(format!(
                    "{}: the plan of its type runs where the type is installed, not in the browser",
                    simrun_client::api::task_label(&task.id, &task.task_type)
                ));
                    (Json::Null, why)
                }
            };
        tasks.push(json!({
            "id": task.id,
            "type": task.task_type,
            "settings": task.settings_value().to_json(),
            "implementation": implementation,
            "why": why,
        }));
    }
    json!({"ok": errors.is_empty(), "errors": errors, "tasks": tasks})
}

/// A value of JSON text as python's `json.dumps` writes it, with `indent`;
/// with `field`, the value of that field of an object.
///
/// # Errors
///
/// The text is no JSON, or no object with the field.
pub fn python_json(
    text: &str,
    indent: Option<usize>,
    field: Option<&str>,
) -> Result<String, String> {
    let mut value: Json = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if let Some(field) = field {
        value = value
            .get_mut(field)
            .map(Json::take)
            .ok_or_else(|| format!("no field {}", repr_str(field)))?;
    }
    Ok(match indent {
        Some(width) => pyjson::dumps_indent(&value, width),
        None => pyjson::dumps(&value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(workflow: Json) -> BrowserRequest {
        BrowserRequest {
            workflow,
            services: vec!["simrun.echo/1".to_owned()],
            natives: vec!["demo.squares".to_owned()],
        }
    }

    fn wasm_type(requires: &[&str]) -> Json {
        json!({
            "format": "simrun.task-type/1",
            "name": "test.wasm",
            "settings": {"properties": {"n": {"type": "integer"}}, "required": ["n"], "type": "object"},
            "outputs": ["squares"],
            "splittable": true,
            "implementations": [
                {"kind": "wasm", "module": "squares.wasm", "abi": "simrun.unit/1", "ops": ["count_units", "setup", "unit", "merge"], "requires": requires},
                {"kind": "python", "count_units": {"setting": "n"}, "unit": "m:unit"},
            ],
        })
    }

    #[test]
    fn the_plans_of_a_workflow_run_where_their_implementation_runs() {
        let mut registry = Registry::builtin();
        let mut planned = wasm_type(&["simrun.echo/1"]);
        planned["name"] = json!("test.planned");
        planned["implementations"][0]["ops"] =
            json!(["plan", "count_units", "setup", "unit", "merge"]);
        registry.add(Manifest::from_json(planned).unwrap()).unwrap();
        let mut python = wasm_type(&[]);
        python["name"] = json!("test.python");
        python["implementations"] = json!([{"kind": "python", "plan": "m:plan", "count_units": {"setting": "n"}, "unit": "m:unit", "merge": "m:merge"}]);
        registry.add(Manifest::from_json(python).unwrap()).unwrap();
        let workflow = json!({"name": "w", "tasks": [
            {"id": "a", "type": "demo.squares", "settings": {"n": 3}},
            {"id": "b", "type": "test.planned", "settings": {"n": 2}},
            {"id": "c", "type": "test.python", "settings": {"n": 1}},
        ]});
        let answer = task_plans(&registry, &request(workflow));
        // a type without a plan is submitted as written
        let ids: Vec<&str> = answer["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "c"]);
        assert_eq!(
            answer["tasks"][0]["implementation"]["module"],
            "squares.wasm"
        );
        assert_eq!(answer["tasks"][0]["settings"], json!({"n": 2}));
        assert_eq!(answer["tasks"][1]["implementation"], Json::Null);
        assert_eq!(
            answer["tasks"][1]["why"],
            json!(["python: runs where its python plugin is installed"])
        );
        assert_eq!(answer["ok"], false);
        assert_eq!(
            answer["errors"],
            json!([
                "task 'c' of type 'test.python': the plan of its type runs where the type is installed, not in the browser"
            ])
        );
    }

    #[test]
    fn the_browser_runs_the_native_squares_and_a_module() {
        let mut registry = Registry::builtin();
        registry
            .add(Manifest::from_json(wasm_type(&["simrun.echo/1"])).unwrap())
            .unwrap();
        let workflow = json!({"name": "w", "tasks": [
            {"id": "b", "type": "test.wasm", "settings": {"n": 2}, "inputs": {"data": "a.squares"}},
            {"id": "a", "type": "demo.squares", "settings": {"n": 3}},
        ]});
        let answer = browser_tasks(&registry, &request(workflow));
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["tasks"][0]["id"], "a");
        assert_eq!(answer["tasks"][0]["implementation"]["kind"], "native");
        assert_eq!(answer["tasks"][0]["settings"], r#"{"n":3}"#);
        let unit: Json =
            serde_json::from_str(answer["tasks"][0]["unit_settings"].as_str().unwrap()).unwrap();
        assert_eq!(unit["sleep_s"], 0.0);
        assert!(
            answer["tasks"][0]["unit_settings"]
                .as_str()
                .unwrap()
                .contains("0.0")
        );
        assert_eq!(answer["tasks"][0]["split"], true);
        assert_eq!(answer["tasks"][0]["mode"], "fastest");
        assert_eq!(answer["tasks"][1]["implementation"]["kind"], "wasm");
        assert_eq!(
            answer["tasks"][1]["inputs"]["data"],
            json!(["a", "squares"])
        );
        let record: Json = serde_json::from_str(answer["workflow"].as_str().unwrap()).unwrap();
        assert_eq!(record["tasks"][0]["stage"], json!([]));
        assert_eq!(record["split"], "fastest");
    }

    #[test]
    fn a_task_which_does_not_run_in_the_browser_says_why() {
        let mut registry = Registry::builtin();
        registry
            .add(Manifest::from_json(wasm_type(&["sbmlsim.simulation/1"])).unwrap())
            .unwrap();
        let workflow = json!({"name": "w", "tasks": [
            {"id": "c", "type": "command", "settings": {"image": "busybox", "cores": 1, "memory_gb": 1, "args": ["true"]}},
            {"id": "t", "type": "test.wasm", "settings": {"n": 2}},
        ]});
        let answer = browser_tasks(&registry, &request(workflow));
        assert_eq!(answer["ok"], false);
        assert_eq!(
            answer["errors"],
            json!([
                "task 'c': command has no implementation which runs in the browser",
                "task 't': test.wasm has no implementation which runs in the browser",
            ])
        );
        assert_eq!(
            answer["tasks"][0]["why"],
            json!(["runs the image of its settings"])
        );
        assert_eq!(
            answer["tasks"][1]["why"],
            json!([
                "wasm: requires sbmlsim.simulation/1, which the browser does not provide",
                "python: runs where its python plugin is installed",
            ])
        );
        let invalid = browser_tasks(
            &registry,
            &request(json!({"name": "w", "tasks": [{"id": "t", "type": "nope"}]})),
        );
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["tasks"], json!([]));
    }

    #[test]
    fn without_its_module_a_native_entry_does_not_run() {
        let registry = Registry::builtin();
        let mut asked = request(
            json!({"name": "w", "tasks": [{"id": "a", "type": "demo.squares", "settings": {"n": 3}}]}),
        );
        asked.natives.clear();
        let answer = browser_tasks(&registry, &asked);
        assert_eq!(
            answer["tasks"][0]["why"],
            json!([
                "native: 'demo.squares' is not compiled into the browser",
                "python: runs where its python plugin is installed",
            ])
        );
    }

    #[test]
    fn the_files_as_the_local_service_writes_them() {
        assert_eq!(
            python_json(r#"{"sum":30,"n":5}"#, None, None).unwrap(),
            r#"{"sum": 30, "n": 5}"#
        );
        assert_eq!(
            python_json(r#"{"n":5}"#, Some(2), None).unwrap(),
            "{\n  \"n\": 5\n}"
        );
        assert_eq!(python_json("[]", Some(2), None).unwrap(), "[]");
        assert_eq!(
            python_json(r#"{"ok":{"x":1.0,"y":1e16}}"#, None, Some("ok")).unwrap(),
            r#"{"x": 1.0, "y": 1e+16}"#
        );
        assert!(python_json(r#"{"error":{}}"#, None, Some("ok")).is_err());
        assert!(python_json("{", None, None).is_err());
    }
}
