//! `simrun-core` in the browser: the validation, the estimate and the YAML of a
//! workflow as the service answers them, for the web app (`frontend/`),
//! compiled to `wasm32-unknown-unknown` with `wasm-bindgen`.
//!
//! The values cross the boundary as JSON text, so that a number keeps whether it
//! is an integer or a float as far as the text says, as a body of the service
//! does. A refusal is thrown as an `Error` with its message.
//!
//! ```js
//! import init, { Simrun } from "./simrun_wasm.js";
//! await init();
//! const simrun = new Simrun(JSON.stringify(manifests));    // of /task-types/manifests
//! JSON.parse(simrun.validate(JSON.stringify(workflow)));   // {ok, errors}, /validate
//! JSON.parse(simrun.estimate(JSON.stringify({workflow}), JSON.stringify(context)));
//! simrun.workflowYaml(JSON.stringify(workflow));           // /workflows/yaml
//! JSON.parse(simrun.plan(JSON.stringify(request)));        // {plan, warnings}
//! JSON.parse(simrun.browserTasks(JSON.stringify({workflow, services, natives})));
//! ```
//!
//! The browser backend of the web app (`frontend/packages/simrun-core/src/browser/`) asks the core
//! which implementation of a task runs in the page ([`browser`]) and writes the
//! summaries, reports and progress lines with [`python_json`], as the local
//! service writes them.

use serde::Deserialize;
use serde_json::{Value as Json, json};
use simrun_core::estimate::{EstimateContext, EstimateError, estimate};
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::{Node, POD_START_S, ResolvedResources, plan_task};
use simrun_core::value::Value;
use simrun_core::workflow::{Priority, SplitMode, Workflow, workflow_yaml};
use simrun_core::{validate, yaml};
use wasm_bindgen::prelude::*;

pub mod browser;

/// The task types the browser knows, with the functions on them.
#[wasm_bindgen]
pub struct Simrun {
    registry: Registry,
}

/// The request of a plan, the arguments of `plan_task`.
#[derive(Deserialize)]
struct PlanRequest {
    task: Json,
    resources: ResolvedResources,
    nodes: Vec<Node>,
    mode: SplitMode,
    priority: Priority,
    units: Option<i64>,
    #[serde(default = "pod_start")]
    pod_start_s: f64,
}

fn pod_start() -> f64 {
    POD_START_S
}

/// The request of an estimate, the fields of a submission `/estimate` plans with.
#[derive(Deserialize)]
struct EstimateRequest {
    workflow: Json,
    #[serde(default)]
    split: Option<SplitMode>,
    #[serde(default)]
    reserve: Option<String>,
}

impl Simrun {
    /// The manifests of a JSON list and the builtin task types they do not name,
    /// so that the manifests of a service (`/task-types/manifests`, which has
    /// the builtin ones as well) are its registry.
    ///
    /// # Errors
    ///
    /// The text is no list of manifests, a manifest is not valid or two have
    /// one name.
    pub fn with_manifests(manifests: &str) -> Result<Self, String> {
        let list: Vec<Json> = serde_json::from_str(manifests).map_err(|e| e.to_string())?;
        let mut registry = Registry::default();
        for json in list {
            let manifest = Manifest::from_json(json).map_err(|e| e.0)?;
            registry.add(manifest).map_err(|e| e.0)?;
        }
        for manifest in Registry::builtin().iter() {
            if registry.get(&manifest.name).is_none() {
                registry.add(manifest.clone()).map_err(|e| e.0)?;
            }
        }
        Ok(Self { registry })
    }

    /// The answer of `/validate` to a body, as JSON.
    ///
    /// # Errors
    ///
    /// The body is no JSON.
    pub fn validate_json(&self, body: &str) -> Result<String, String> {
        let body: Json = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let result = validate(&Value::from_json(&body), &self.registry);
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }

    /// The answer of `/validate` to the text of a workflow file, as JSON.
    ///
    /// # Errors
    ///
    /// The text is no YAML.
    pub fn validate_yaml_text(&self, text: &str) -> Result<String, String> {
        let value = yaml::safe_load(text).map_err(|e| e.0)?;
        let result = validate(&value, &self.registry);
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }

    /// The plan of a task, `{plan, warnings}` as JSON.
    ///
    /// # Errors
    ///
    /// The request is not valid, or the task fits on no node.
    pub fn plan_json(&self, request: &str) -> Result<String, String> {
        let request: PlanRequest = serde_json::from_str(request).map_err(|e| e.to_string())?;
        let workflow = Workflow::from_json(&json!({"name": "plan", "tasks": [request.task]}))
            .map_err(|refusal| refusal.lines().join("; "))?;
        let task = &workflow.tasks[0];
        let task_type = self
            .registry
            .get(&task.task_type)
            .ok_or_else(|| format!("unknown task type {}", task.task_type))?;
        let planned = plan_task(
            task,
            task_type,
            &request.resources,
            &request.nodes,
            request.mode,
            request.priority,
            request.units,
            request.pod_start_s,
        )
        .map_err(|e| e.0)?;
        serde_json::to_string(&json!({"plan": planned.plan, "warnings": planned.warnings}))
            .map_err(|e| e.to_string())
    }

    /// The estimate of a workflow with the context of `/estimate/context`, as
    /// JSON: `{"estimate": ...}` the answer of `/estimate`, `{"refused":
    /// {"status", "detail"}}` its refusal, or `{"service": why}` when only the
    /// service estimates it (a type counts its units with python).
    ///
    /// # Errors
    ///
    /// The request or the context is not valid, or the workflow is no workflow.
    pub fn estimate_json(&self, request: &str, context: &str) -> Result<String, String> {
        let request: EstimateRequest = serde_json::from_str(request).map_err(|e| e.to_string())?;
        let context: EstimateContext = serde_json::from_str(context).map_err(|e| e.to_string())?;
        let workflow =
            Workflow::from_json(&request.workflow).map_err(|refusal| refusal.lines().join("; "))?;
        let answer = match estimate(
            &workflow,
            request.split,
            request.reserve.as_deref(),
            &self.registry,
            &context,
        ) {
            Ok(planned) => json!({"estimate": planned}),
            Err(EstimateError::Refused { status, detail }) => {
                json!({"refused": {"status": status, "detail": detail}})
            }
            Err(EstimateError::NeedsService(why)) => json!({"service": why}),
        };
        serde_json::to_string(&answer).map_err(|e| e.to_string())
    }

    /// The compact YAML of a workflow, as `/workflows/yaml` answers.
    ///
    /// # Errors
    ///
    /// The body is no JSON or no workflow.
    pub fn workflow_yaml_json(&self, body: &str) -> Result<String, String> {
        let body: Json = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let workflow = Workflow::from_json(&body).map_err(|refusal| refusal.lines().join("; "))?;
        Ok(workflow_yaml(&workflow))
    }

    /// The views of the task types for the Editor, as `/task-types` answers.
    pub fn task_types_json(&self) -> String {
        Json::Array(self.registry.iter().map(Manifest::view).collect()).to_string()
    }
}

#[wasm_bindgen]
impl Simrun {
    /// The manifests of a JSON list and the builtin types they do not name.
    ///
    /// # Errors
    ///
    /// See [`Simrun::with_manifests`].
    #[wasm_bindgen(constructor)]
    pub fn new(manifests: &str) -> Result<Simrun, JsError> {
        Self::with_manifests(manifests).map_err(|e| JsError::new(&e))
    }

    /// The answer of `/validate` to a body, `{ok, errors}` as JSON.
    ///
    /// # Errors
    ///
    /// See [`Simrun::validate_json`].
    pub fn validate(&self, body: &str) -> Result<String, JsError> {
        self.validate_json(body).map_err(|e| JsError::new(&e))
    }

    /// The answer of `/validate` to the text of a workflow file.
    ///
    /// # Errors
    ///
    /// See [`Simrun::validate_yaml_text`].
    #[wasm_bindgen(js_name = validateYaml)]
    pub fn validate_yaml(&self, text: &str) -> Result<String, JsError> {
        self.validate_yaml_text(text).map_err(|e| JsError::new(&e))
    }

    /// The plan of a task, `{plan, warnings}` as JSON.
    ///
    /// # Errors
    ///
    /// See [`Simrun::plan_json`].
    pub fn plan(&self, request: &str) -> Result<String, JsError> {
        self.plan_json(request).map_err(|e| JsError::new(&e))
    }

    /// The estimate of a workflow, see [`Simrun::estimate_json`].
    ///
    /// # Errors
    ///
    /// See [`Simrun::estimate_json`].
    #[wasm_bindgen(js_name = estimate)]
    pub fn estimate_js(&self, request: &str, context: &str) -> Result<String, JsError> {
        self.estimate_json(request, context)
            .map_err(|e| JsError::new(&e))
    }

    /// The compact YAML of a workflow, as `/workflows/yaml` answers.
    ///
    /// # Errors
    ///
    /// See [`Simrun::workflow_yaml_json`].
    #[wasm_bindgen(js_name = workflowYaml)]
    pub fn workflow_yaml_js(&self, body: &str) -> Result<String, JsError> {
        self.workflow_yaml_json(body).map_err(|e| JsError::new(&e))
    }

    /// The views of the task types, as `/task-types` answers.
    #[wasm_bindgen(js_name = taskTypes)]
    pub fn task_types(&self) -> String {
        self.task_types_json()
    }

    /// The tasks of a workflow as the browser runs them, see
    /// [`browser::browser_tasks`]: the request `{workflow, services, natives}`
    /// and the answer `{ok, errors, tasks}` as JSON.
    ///
    /// # Errors
    ///
    /// The request is not valid.
    #[wasm_bindgen(js_name = browserTasks)]
    pub fn browser_tasks(&self, request: &str) -> Result<String, JsError> {
        let request: browser::BrowserRequest =
            serde_json::from_str(request).map_err(|e| JsError::new(&e.to_string()))?;
        Ok(browser::browser_tasks(&self.registry, &request).to_string())
    }

    /// The tasks of a workflow whose plans run before a submission, see
    /// [`browser::task_plans`]: the request `{workflow, services, natives}` and
    /// the answer `{ok, errors, tasks}` as JSON.
    ///
    /// # Errors
    ///
    /// The request is not valid.
    #[wasm_bindgen(js_name = taskPlans)]
    pub fn task_plans(&self, request: &str) -> Result<String, JsError> {
        let request: browser::BrowserRequest =
            serde_json::from_str(request).map_err(|e| JsError::new(&e.to_string()))?;
        Ok(browser::task_plans(&self.registry, &request).to_string())
    }
}

/// The message of a refusal of the API as the client of the command line gives
/// it (`simrun_client::api::detail`): the `detail` of the body (a list of
/// errors as `loc: msg` joined by `; `), else the body, else `reason`.
#[wasm_bindgen(js_name = errorDetail)]
pub fn error_detail(body: &str, reason: &str) -> String {
    simrun_client::api::detail(body.as_bytes(), reason)
}

/// The body of a submission (`POST /runs`) or an estimate (`POST /estimate`) of
/// the JSON text of the planned workflow and of the provenance of the sources,
/// as the client of the command line sends it.
///
/// # Errors
///
/// The workflow or the sources are no JSON.
#[wasm_bindgen(js_name = submissionBody)]
// wasm-bindgen takes an optional text by value only
#[allow(clippy::needless_pass_by_value)]
pub fn submission_body(
    workflow: &str,
    sources: &str,
    group: Option<String>,
    split: Option<String>,
    reserve: Option<String>,
) -> Result<String, JsError> {
    let parse = |text: &str| {
        serde_json::from_str::<serde_json::Value>(text).map_err(|e| JsError::new(&e.to_string()))
    };
    let sources = parse(sources)?;
    let sources = sources.as_array().cloned().unwrap_or_default();
    let body = simrun_client::api::submission_body(
        &parse(workflow)?,
        &sources,
        group.as_deref(),
        split.as_deref(),
        reserve.as_deref(),
        None,
    );
    Ok(body.to_string())
}

/// JSON text as python's `json.dumps` writes it, with an indent when given;
/// with `field`, the value of that field of the object of the text (the
/// summary in the answer `{"ok": ...}` of a merge).
///
/// # Errors
///
/// The text is no JSON, or no object with the field.
#[wasm_bindgen(js_name = pythonJson)]
// wasm-bindgen takes an optional text by value only
#[allow(clippy::needless_pass_by_value)]
pub fn python_json(
    text: &str,
    indent: Option<u32>,
    field: Option<String>,
) -> Result<String, JsError> {
    browser::python_json(text, indent.map(|i| i as usize), field.as_deref())
        .map_err(|e| JsError::new(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_protocol_of_the_client() {
        let detail = error_detail(
            r#"{"detail": [{"loc": ["body", "tasks"], "msg": "Field required"}]}"#,
            "Unprocessable Entity",
        );
        assert_eq!(detail, "body.tasks: Field required");
        assert_eq!(error_detail("", "Bad Gateway"), "Bad Gateway");
        let body: serde_json::Value = serde_json::from_str(
            &submission_body(
                r#"{"name": "w", "tasks": []}"#,
                "[]",
                Some("g".into()),
                None,
                None,
            )
            .map_err(|_| ())
            .unwrap(),
        )
        .unwrap();
        assert_eq!(body["group"], "g");
        assert_eq!(body["sources"], serde_json::json!([]));
        assert_eq!(body["local_commands"], serde_json::Value::Null);
    }

    #[test]
    fn validates_and_plans() {
        let simrun = Simrun::with_manifests("[]").unwrap();
        let result = simrun
            .validate_yaml_text(include_str!("../../../examples/squares.yaml"))
            .unwrap();
        assert_eq!(result, r#"{"ok":true,"errors":[]}"#);
        let request = json!({
            "task": {"id": "squares", "type": "demo.squares", "settings": {"n": 1000}},
            "resources": {"memory_base_gb": 0.5, "memory_per_worker_gb": 0.5, "scratch_gb": 0.0, "gpus": 0, "seconds_per_unit": null, "samples": 0, "source": "plugin hint"},
            "nodes": [{"name": "a", "cores": 8, "memory_gb": 31.0, "allocatable_cores": 8.0, "allocatable_memory_gb": 31.0}],
            "mode": "fastest",
            "priority": "standard",
            "units": 1000,
        });
        let planned: Json =
            serde_json::from_str(&simrun.plan_json(&request.to_string()).unwrap()).unwrap();
        assert_eq!(planned["plan"]["shape"]["processes"], 8);
        assert_eq!(planned["plan"]["pods"], 1);
        let types: Json = serde_json::from_str(&simrun.task_types_json()).unwrap();
        assert_eq!(types[0]["name"], "command");
        let text = simrun
            .workflow_yaml_json(&json!({"name": "w", "tasks": []}).to_string())
            .unwrap();
        assert_eq!(text, "name: w\ntasks: []\n");
        assert!(simrun.workflow_yaml_json(r#"{"name": "w"}"#).is_err());
    }

    #[test]
    fn the_manifests_of_a_service_replace_the_builtin_ones() {
        let builtin = Registry::builtin();
        let mut squares = serde_json::to_value(builtin.get("demo.squares").unwrap()).unwrap();
        squares["description"] = json!("the service's");
        let simrun = Simrun::with_manifests(&json!([squares]).to_string()).unwrap();
        let types: Json = serde_json::from_str(&simrun.task_types_json()).unwrap();
        assert_eq!(types[0]["name"], "command");
        assert_eq!(types[1]["description"], "the service's");
        assert!(Simrun::with_manifests(&json!([squares, squares]).to_string()).is_err());
    }

    #[test]
    fn estimates_or_names_the_refusal() {
        let simrun = Simrun::with_manifests("[]").unwrap();
        let context = json!({
            "priority": "standard",
            "nodes": [{"name": "a", "cores": 8, "memory_gb": 31.0, "gpus": 0, "reserved_by": null, "allocatable_cores": 8.0, "allocatable_memory_gb": 31.0}],
            "pod_start_s": 10.0,
            "extra_workers": true,
            "model": "",
            "observations": [],
        });
        let workflow = json!({"name": "w", "tasks": [{"id": "s", "type": "demo.squares", "settings": {"n": 4}}]});
        let answer: Json = serde_json::from_str(
            &simrun
                .estimate_json(
                    &json!({"workflow": workflow}).to_string(),
                    &context.to_string(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["estimate"]["s"]["plan"]["units"], 4);
        let reserved = json!({"workflow": workflow, "reserve": "b"});
        let answer: Json = serde_json::from_str(
            &simrun
                .estimate_json(&reserved.to_string(), &context.to_string())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["refused"]["status"], 422);
        assert_eq!(answer["refused"]["detail"], "unknown node 'b' to reserve");
    }
}
