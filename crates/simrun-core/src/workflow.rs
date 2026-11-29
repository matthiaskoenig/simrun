//! The model of a workflow: tasks, the references between them and their order,
//! as `simrun.workflow` defines it.
//!
//! A workflow is validated in two steps, as pydantic validates the python model:
//! its fields against the schema of `Workflow` (`schemas/workflow.schema.json`,
//! the JSON Schema of the python model, which a test keeps equal to it), then,
//! when they are valid, its structure: unique task ids, inputs `<task>.<port>`
//! of known tasks and no cycle.

use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::FieldError;
use crate::pyfmt::repr_str;
use crate::schema::Schema;
use crate::value::{Map, Value};

/// The JSON Schema of the python model `simrun.workflow.Workflow`.
pub const WORKFLOW_SCHEMA: &str = include_str!("../schemas/workflow.schema.json");

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    let json = serde_json::from_str(WORKFLOW_SCHEMA).expect("the schema of a workflow is JSON");
    Schema::parse(&json).expect("the schema of a workflow is of the supported subset")
});

/// How the pieces of a task are placed on the nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SplitMode {
    /// As many pods as help, on any nodes.
    #[default]
    #[serde(rename = "fastest")]
    Fastest,
    /// One pod.
    #[serde(rename = "single-server")]
    SingleServer,
}

impl SplitMode {
    /// The value as a workflow writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fastest => "fastest",
            Self::SingleServer => "single-server",
        }
    }

    fn of(text: &str) -> Self {
        if text == "single-server" {
            Self::SingleServer
        } else {
            Self::Fastest
        }
    }
}

/// The priority of a run in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// The owner of the cluster.
    Owner,
    /// A person.
    Standard,
    /// An agent.
    Agent,
}

impl Priority {
    /// The value as the workflow and the priority classes write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Standard => "standard",
            Self::Agent => "agent",
        }
    }
}

/// Resources of a task which replace the learned or default ones.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceOverride {
    /// The number of workers.
    pub workers: Option<i64>,
    /// Memory per worker in GiB.
    pub memory_per_worker_gb: Option<f64>,
    /// Local scratch in GiB.
    pub scratch_gb: Option<f64>,
    /// Number of GPUs.
    pub gpus: Option<i64>,
}

/// A task of a workflow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Identifier of the task within the workflow.
    pub id: String,
    /// Name of the task type.
    #[serde(rename = "type")]
    pub task_type: String,
    /// Settings handed to the task type.
    #[serde(default)]
    pub settings: IndexMap<String, Value>,
    /// Input port to the output of another task, `<task>.<port>`.
    #[serde(default)]
    pub inputs: IndexMap<String, String>,
    /// Split mode of the task, the one of the workflow by default.
    pub split: Option<SplitMode>,
    /// Resources replacing the learned or default ones.
    pub resources: Option<ResourceOverride>,
    /// Input ports copied to local scratch.
    #[serde(default)]
    pub stage: Vec<String>,
}

impl TaskSpec {
    /// Ids of the tasks this task reads from, in input order, without repeats.
    pub fn dependencies(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for reference in self.inputs.values() {
            let source = reference
                .split_once('.')
                .map_or(reference.as_str(), |(s, _)| s);
            if !out.contains(&source) {
                out.push(source);
            }
        }
        out
    }

    /// The task as the json dump of the python model without its defaults.
    pub fn compact(&self) -> Value {
        let mut map = Map::new();
        map.insert_str("id", Value::Str(self.id.clone()));
        map.insert_str("type", Value::Str(self.task_type.clone()));
        if !self.settings.is_empty() {
            map.insert_str("settings", self.settings_value());
        }
        if !self.inputs.is_empty() {
            let inputs = self
                .inputs
                .iter()
                .map(|(k, v)| (Value::Str(k.clone()), Value::Str(v.clone())))
                .collect();
            map.insert_str("inputs", Value::Map(inputs));
        }
        if let Some(split) = self.split {
            map.insert_str("split", Value::Str(split.as_str().to_owned()));
        }
        if let Some(resources) = &self.resources {
            let mut fields = Map::new();
            if let Some(workers) = resources.workers {
                fields.insert_str("workers", Value::Int(i128::from(workers)));
            }
            if let Some(memory) = resources.memory_per_worker_gb {
                fields.insert_str("memory_per_worker_gb", Value::Float(memory));
            }
            if let Some(scratch) = resources.scratch_gb {
                fields.insert_str("scratch_gb", Value::Float(scratch));
            }
            if let Some(gpus) = resources.gpus {
                fields.insert_str("gpus", Value::Int(i128::from(gpus)));
            }
            map.insert_str("resources", Value::Map(fields));
        }
        if !self.stage.is_empty() {
            let stage = self.stage.iter().map(|s| Value::Str(s.clone())).collect();
            map.insert_str("stage", Value::List(stage));
        }
        Value::Map(map)
    }

    /// The settings as a mapping.
    pub fn settings_value(&self) -> Value {
        Value::Map(
            self.settings
                .iter()
                .map(|(k, v)| (Value::Str(k.clone()), v.clone()))
                .collect(),
        )
    }
}

/// A workflow: tasks which read the outputs of each other.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    /// The name of the workflow.
    pub name: String,
    /// The tasks, in file order.
    pub tasks: Vec<TaskSpec>,
    /// The split mode of the tasks without one of their own.
    #[serde(default)]
    pub split: SplitMode,
    /// A node reserved for the run.
    pub reserve: Option<String>,
}

/// A workflow whose structure is not valid, `simrun.workflow.WorkflowError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkflowError(pub String);

/// The compact YAML of a workflow, `simrun.workflow.workflow_yaml`: the fields
/// which differ from the defaults, `name` and `tasks` always, a sequence indented
/// below its key.
pub fn workflow_yaml(workflow: &Workflow) -> String {
    crate::yaml::dump(&workflow.compact())
}

/// Why a value is no workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Fields which are not valid, the errors of pydantic.
    Fields(Vec<FieldError>),
    /// A structure which is not valid: ids, references or a cycle.
    Structure(WorkflowError),
}

impl Refusal {
    /// The refusal as the lines of `/validate` of the service: an error per field,
    /// or the structure as pydantic reports the error of a model validator.
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::Fields(errors) => errors.iter().map(ToString::to_string).collect(),
            Self::Structure(error) => vec![format!("Value error, {error}")],
        }
    }
}

fn str_of(map: &Map, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt_str(map: &Map, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn opt_int(map: &Map, key: &str) -> Option<i64> {
    match map.get(key) {
        Some(Value::Int(i)) => i64::try_from(*i).ok(),
        _ => None,
    }
}

fn opt_float(map: &Map, key: &str) -> Option<f64> {
    match map.get(key) {
        Some(Value::Float(f)) => Some(*f),
        Some(Value::Int(i)) => Some(*i as f64),
        _ => None,
    }
}

fn str_map(value: Option<&Value>) -> IndexMap<String, String> {
    value
        .and_then(Value::as_map)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.py_str(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn task_of(value: &Value) -> TaskSpec {
    let map = value.as_map().cloned().unwrap_or_default();
    TaskSpec {
        id: str_of(&map, "id"),
        task_type: str_of(&map, "type"),
        settings: map
            .get("settings")
            .and_then(Value::as_map)
            .map_or_else(IndexMap::new, |m| {
                m.iter().map(|(k, v)| (k.py_str(), v.clone())).collect()
            }),
        inputs: str_map(map.get("inputs")),
        split: opt_str(&map, "split").map(|s| SplitMode::of(&s)),
        resources: map
            .get("resources")
            .and_then(Value::as_map)
            .map(|r| ResourceOverride {
                workers: opt_int(r, "workers"),
                memory_per_worker_gb: opt_float(r, "memory_per_worker_gb"),
                scratch_gb: opt_float(r, "scratch_gb"),
                gpus: opt_int(r, "gpus"),
            }),
        stage: match map.get("stage") {
            Some(Value::List(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        },
    }
}

impl Workflow {
    /// Validate a workflow as `Workflow.model_validate` of the python model does.
    ///
    /// # Errors
    ///
    /// The errors of the fields, or, when they are valid, of the structure.
    pub fn from_value(value: &Value) -> Result<Self, Refusal> {
        let valid = SCHEMA.validate(value).map_err(Refusal::Fields)?;
        let map = valid.as_map().cloned().unwrap_or_default();
        let workflow = Self {
            name: str_of(&map, "name"),
            tasks: match map.get("tasks") {
                Some(Value::List(items)) => items.iter().map(task_of).collect(),
                _ => Vec::new(),
            },
            split: SplitMode::of(
                map.get("split")
                    .and_then(Value::as_str)
                    .unwrap_or("fastest"),
            ),
            reserve: opt_str(&map, "reserve"),
        };
        workflow.check().map_err(Refusal::Structure)?;
        Ok(workflow)
    }

    /// Validate a workflow of a JSON document.
    ///
    /// # Errors
    ///
    /// See [`Workflow::from_value`].
    pub fn from_json(json: &serde_json::Value) -> Result<Self, Refusal> {
        Self::from_value(&Value::from_json(json))
    }

    /// The workflow as `model_dump(mode="json", exclude_defaults=True)` of the
    /// python model dumps it, with `name` and `tasks` first, as `workflow_yaml`
    /// writes them: the fields which differ from their defaults.
    pub fn compact(&self) -> Value {
        let mut map = Map::new();
        map.insert_str("name", Value::Str(self.name.clone()));
        map.insert_str(
            "tasks",
            Value::List(self.tasks.iter().map(TaskSpec::compact).collect()),
        );
        if self.split != SplitMode::Fastest {
            map.insert_str("split", Value::Str(self.split.as_str().to_owned()));
        }
        if let Some(reserve) = &self.reserve {
            map.insert_str("reserve", Value::Str(reserve.clone()));
        }
        Value::Map(map)
    }

    fn check(&self) -> Result<(), WorkflowError> {
        let ids: Vec<&str> = self.tasks.iter().map(|t| t.id.as_str()).collect();
        let mut duplicates: Vec<&str> = ids
            .iter()
            .filter(|id| ids.iter().filter(|other| other == id).count() > 1)
            .copied()
            .collect();
        duplicates.sort_unstable();
        duplicates.dedup();
        if !duplicates.is_empty() {
            return Err(WorkflowError(format!(
                "duplicate task ids: {}",
                duplicates.join(", ")
            )));
        }
        for task in &self.tasks {
            for (port, reference) in &task.inputs {
                let (source, output) = reference.split_once('.').unwrap_or((reference, ""));
                if !reference.contains('.') || output.is_empty() {
                    return Err(WorkflowError(format!(
                        "input {} of task {} must be '<task>.<port>', got {}",
                        repr_str(port),
                        repr_str(&task.id),
                        repr_str(reference)
                    )));
                }
                if !ids.contains(&source) {
                    return Err(WorkflowError(format!(
                        "input {} of task {} refers to unknown task {}",
                        repr_str(port),
                        repr_str(&task.id),
                        repr_str(source)
                    )));
                }
            }
        }
        self.order().map(|_| ())
    }

    /// The task with the given id.
    ///
    /// # Errors
    ///
    /// There is no such task.
    pub fn task(&self, id: &str) -> Result<&TaskSpec, WorkflowError> {
        self.tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| WorkflowError(format!("unknown task {}", repr_str(id))))
    }

    /// The tasks in topological order, stable in file order.
    ///
    /// # Errors
    ///
    /// The references form a cycle.
    pub fn order(&self) -> Result<Vec<&TaskSpec>, WorkflowError> {
        let mut remaining: IndexMap<&str, Vec<&str>> = self
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.dependencies()))
            .collect();
        let mut done: Vec<&str> = Vec::new();
        let mut ordered = Vec::with_capacity(self.tasks.len());
        while !remaining.is_empty() {
            let ready = self.tasks.iter().find(|t| {
                remaining
                    .get(t.id.as_str())
                    .is_some_and(|deps| deps.iter().all(|d| done.contains(d)))
            });
            let Some(ready) = ready else {
                let mut ids: Vec<&str> = remaining.keys().copied().collect();
                ids.sort_unstable();
                return Err(WorkflowError(format!(
                    "cycle among tasks: {}",
                    ids.join(", ")
                )));
            };
            ordered.push(ready);
            done.push(ready.id.as_str());
            remaining.shift_remove(ready.id.as_str());
        }
        Ok(ordered)
    }
}

/// A workflow file which cannot be read, `simrun.workflow.load_workflow`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// The file is no YAML.
    #[error("{path}: {message}")]
    Yaml {
        /// The path of the file.
        path: String,
        /// The error of the parser.
        message: String,
    },
    /// The document is no mapping.
    #[error("{path}: not a mapping")]
    NotAMapping {
        /// The path of the file.
        path: String,
    },
    /// A key of the document is no string.
    #[error("{path}: keywords must be strings")]
    Keywords {
        /// The path of the file.
        path: String,
    },
    /// Fields which are not valid.
    #[error("{path}: {count} validation error{plural} for Workflow\n{lines}", count = errors.len(), plural = if errors.len() == 1 { "" } else { "s" }, lines = render(errors))]
    Fields {
        /// The path of the file.
        path: String,
        /// The errors of the fields.
        errors: Vec<FieldError>,
    },
    /// A structure which is not valid; the python implementation names no path.
    #[error("{0}")]
    Structure(WorkflowError),
}

fn render(errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(|e| {
            let loc: Vec<String> = e.loc.iter().map(ToString::to_string).collect();
            format!("{}\n  {} [type={}]", loc.join("."), e.msg, e.kind)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read a workflow of the text of a YAML file, as `load_workflow` does.
///
/// # Errors
///
/// The text is no YAML, no mapping or no valid workflow.
pub fn load_workflow(text: &str, path: &str) -> Result<Workflow, LoadError> {
    let data = crate::yaml::safe_load(text).map_err(|e| LoadError::Yaml {
        path: path.to_owned(),
        message: e.0,
    })?;
    load_document(&data, path)
}

/// Read a workflow of a document read from a file, as `load_workflow` does
/// after `yaml.safe_load`.
///
/// # Errors
///
/// The document is no mapping or no valid workflow.
pub fn load_document(data: &Value, path: &str) -> Result<Workflow, LoadError> {
    let Value::Map(map) = data else {
        return Err(LoadError::NotAMapping {
            path: path.to_owned(),
        });
    };
    if map.iter().any(|(k, _)| !matches!(k, Value::Str(_))) {
        return Err(LoadError::Keywords {
            path: path.to_owned(),
        });
    }
    Workflow::from_value(data).map_err(|refusal| match refusal {
        Refusal::Fields(errors) => LoadError::Fields {
            path: path.to_owned(),
            errors,
        },
        Refusal::Structure(error) => LoadError::Structure(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn workflow(tasks: &serde_json::Value) -> Result<Workflow, Refusal> {
        Workflow::from_json(&json!({"name": "w", "tasks": tasks}))
    }

    #[test]
    fn order_is_topological() {
        let wf = workflow(&json!([
            {"id": "report", "type": "r", "inputs": {"in": "fit.result"}},
            {"id": "fit", "type": "f", "inputs": {"in": "model.package"}},
            {"id": "model", "type": "m"},
        ]))
        .unwrap();
        let ids: Vec<&str> = wf.order().unwrap().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["model", "fit", "report"]);
        assert_eq!(wf.task("fit").unwrap().task_type, "f");
    }

    #[test]
    fn structural_refusals() {
        let cycle = workflow(&json!([
            {"id": "a", "type": "x", "inputs": {"i": "b.x"}},
            {"id": "b", "type": "x", "inputs": {"i": "a.y"}},
        ]));
        assert_eq!(
            cycle.unwrap_err().lines(),
            ["Value error, cycle among tasks: a, b"]
        );
        let unknown = workflow(&json!([{"id": "a", "type": "x", "inputs": {"i": "missing.out"}}]));
        assert_eq!(
            unknown.unwrap_err(),
            Refusal::Structure(WorkflowError(
                "input 'i' of task 'a' refers to unknown task 'missing'".into()
            ))
        );
    }

    #[test]
    fn field_refusals() {
        let refusal = workflow(&json!([{"id": "Fit", "type": "x"}])).unwrap_err();
        assert_eq!(
            refusal.lines(),
            ["tasks.0.id: String should match pattern '^[a-z][a-z0-9-]*$'"]
        );
    }

    #[test]
    fn load_names_the_path() {
        let err = load_workflow("- a\n", "w.yaml").unwrap_err();
        assert_eq!(err.to_string(), "w.yaml: not a mapping");
        let err = load_workflow("1: 2\nname: w\ntasks: []\n", "w.yaml").unwrap_err();
        assert_eq!(err.to_string(), "w.yaml: keywords must be strings");
    }
}
