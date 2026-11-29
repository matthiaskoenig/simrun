//! The validation of a workflow beyond its structure: the types, the settings and
//! the ports of its tasks, as `validate_workflow` and the route `/validate` of
//! the service check them.

use serde::{Deserialize, Serialize};

use crate::manifest::{Pod, Registry};
use crate::pyfmt::repr_str;
use crate::value::Value;
use crate::workflow::Workflow;

/// The answer of `/validate`: whether the workflow is valid, and its errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationResult {
    /// Whether the workflow is valid.
    pub ok: bool,
    /// The errors, one line each.
    pub errors: Vec<String>,
}

/// The errors of a workflow beyond its structure: types, settings and ports.
///
/// A setting which is no setting of its type is an error, so a misspelled one is
/// not silently dropped. An invalid setting is one error per field,
/// `task '<id>': <loc>: <msg>`, the location dotted.
pub fn validate_workflow(workflow: &Workflow, types: &Registry) -> Vec<String> {
    let mut errors = Vec::new();
    for task in &workflow.tasks {
        let id = repr_str(&task.id);
        let Some(task_type) = types.get(&task.task_type) else {
            errors.push(format!(
                "task {id}: unknown task type {}",
                repr_str(&task.task_type)
            ));
            continue;
        };
        for key in task_type.unknown_settings(task.settings.keys().map(String::as_str)) {
            errors.push(format!("task {id}: unknown setting {}", repr_str(&key)));
        }
        if let Err(invalid) = task_type.validate_settings(&task.settings_value()) {
            errors.extend(invalid.iter().map(|e| format!("task {id}: {e}")));
        }
        for port in &task.stage {
            if !task.inputs.contains_key(port) {
                errors.push(format!(
                    "task {id} stages {}, which is no input",
                    repr_str(port)
                ));
            } else if task_type.pod == Pod::Settings {
                // a command runs without the harness, which would stage it
                errors.push(format!(
                    "task {id}: a command cannot stage {}",
                    repr_str(port)
                ));
            }
        }
        for (port, reference) in &task.inputs {
            let (source, output) = reference.split_once('.').unwrap_or((reference, ""));
            let source_type = workflow
                .task(source)
                .ok()
                .and_then(|t| types.get(&t.task_type));
            if let Some(source_type) = source_type
                && !source_type.outputs.iter().any(|o| o == output)
            {
                errors.push(format!(
                    "input {} of task {id}: task {} has no output {}",
                    repr_str(port),
                    repr_str(source),
                    repr_str(output)
                ));
            }
        }
    }
    errors
}

/// Validate the body of `/validate`: the fields and the structure of the
/// workflow, then its types, settings and ports.
pub fn validate(body: &Value, types: &Registry) -> ValidationResult {
    let errors = match Workflow::from_value(body) {
        Ok(workflow) => validate_workflow(&workflow, types),
        Err(refusal) => refusal.lines(),
    };
    ValidationResult {
        ok: errors.is_empty(),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(body: &serde_json::Value) -> Vec<String> {
        validate(&Value::from_json(body), &Registry::builtin()).errors
    }

    #[test]
    fn settings_types_and_ports() {
        let errors = check(&json!({"name": "w", "tasks": [
            {"id": "a", "type": "demo.squares", "settings": {"n": "x", "nn": 1}},
            {"id": "b", "type": "nope"},
            {"id": "c", "type": "command", "settings": {"image": "i", "args": [], "cores": 1, "memory_gb": 1},
             "inputs": {"x": "a.out"}, "stage": ["x", "y"]},
        ]}));
        assert_eq!(
            errors,
            [
                "task 'a': unknown setting 'nn'",
                "task 'a': n: Input should be a valid integer, unable to parse string as an integer",
                "task 'b': unknown task type 'nope'",
                "task 'c': a command cannot stage 'x'",
                "task 'c' stages 'y', which is no input",
                "input 'x' of task 'c': task 'a' has no output 'out'",
            ]
        );
    }

    #[test]
    fn the_example_is_valid() {
        let text = include_str!("../../../examples/squares.yaml");
        let value = crate::yaml::safe_load(text).unwrap();
        assert_eq!(
            validate(&value, &Registry::builtin()),
            ValidationResult {
                ok: true,
                errors: vec![]
            }
        );
    }
}
