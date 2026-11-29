//! `simrun-core` in the browser: the validation of a workflow and the planner of
//! the service, for the web app (`frontend/`), compiled to
//! `wasm32-unknown-unknown` with `wasm-bindgen`.
//!
//! The values cross the boundary as JSON text, so that a number keeps whether it
//! is an integer or a float as far as the text says, as a body of the service
//! does. A refusal is thrown as an `Error` with its message.
//!
//! ```js
//! import init, { Simrun } from "./simrun_wasm.js";
//! await init();
//! const simrun = new Simrun("[]");          // the builtin types and these manifests
//! JSON.parse(simrun.validate(JSON.stringify(workflow)));   // {ok, errors}
//! JSON.parse(simrun.plan(JSON.stringify(request)));        // {plan, warnings}
//! ```

use serde::Deserialize;
use serde_json::{Value as Json, json};
use simrun_core::manifest::{Manifest, Registry};
use simrun_core::planner::{Node, POD_START_S, ResolvedResources, plan_task};
use simrun_core::value::Value;
use simrun_core::workflow::{Priority, SplitMode, Workflow};
use simrun_core::{validate, yaml};
use wasm_bindgen::prelude::*;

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

impl Simrun {
    /// The builtin task types and the manifests of a JSON list.
    ///
    /// # Errors
    ///
    /// The text is no list of manifests, or a manifest is not valid.
    pub fn with_manifests(manifests: &str) -> Result<Self, String> {
        let list: Vec<Json> = serde_json::from_str(manifests).map_err(|e| e.to_string())?;
        let mut registry = Registry::builtin();
        for json in list {
            let manifest = Manifest::from_json(json).map_err(|e| e.0)?;
            registry.add(manifest).map_err(|e| e.0)?;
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

    /// The views of the task types for the Editor, as `/task-types` answers.
    pub fn task_types_json(&self) -> String {
        Json::Array(self.registry.iter().map(Manifest::view).collect()).to_string()
    }
}

#[wasm_bindgen]
impl Simrun {
    /// The builtin task types and the manifests of a JSON list.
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

    /// The views of the task types, as `/task-types` answers.
    #[wasm_bindgen(js_name = taskTypes)]
    pub fn task_types(&self) -> String {
        self.task_types_json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
