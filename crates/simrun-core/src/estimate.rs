//! The estimate of a workflow, `/estimate` of the service: the resources, the
//! plan and the expected duration of every task, in the order of the workflow.
//!
//! The service plans with its registry, its nodes, the learned resources of its
//! store and the priority of the caller; the web app estimates in the browser
//! with the same code and the [`EstimateContext`] the service answers at
//! `/estimate/context`, so an edit is estimated without a round trip. The
//! service stays the authority: a submission is planned there again.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::manifest::{CountUnits, Implementation, Manifest, Registry};
use crate::planner::{Node, ResolvedResources, TaskPlan, plan_task};
use crate::pyfmt::repr_str;
use crate::resources::{Observation, ResourceKey, resolve, resource_key};
use crate::validate::validate_workflow;
use crate::value::Value;
use crate::workflow::{Priority, SplitMode, TaskSpec, Workflow};

/// The observations of a key of the model of an estimate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyObservations {
    /// The task type of the key.
    pub task_type: String,
    /// The variant of the key.
    pub variant: String,
    /// The last observations of the key, oldest first.
    pub observations: Vec<Observation>,
}

/// What the service plans a workflow with besides the workflow, the answer of
/// `/estimate/context`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EstimateContext {
    /// The priority of the caller.
    pub priority: Priority,
    /// The nodes of the cluster with their reservations.
    pub nodes: Vec<Node>,
    /// The seconds a pod takes to start.
    pub pod_start_s: f64,
    /// Whether the backend runs extra workers of a split task; without, every
    /// task is planned on one server.
    pub extra_workers: bool,
    /// The name of the model, the first source, empty without.
    pub model: String,
    /// The learned resources of every key of the model.
    pub observations: Vec<KeyObservations>,
}

impl EstimateContext {
    fn observations(&self, key: &ResourceKey) -> &[Observation] {
        self.observations
            .iter()
            .find(|k| k.task_type == key.task_type && k.variant == key.variant)
            .map_or(&[], |k| &k.observations)
    }
}

/// The resources, the plan and the expected duration of a task, `TaskEstimate`
/// of the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskEstimate {
    /// The resolved resources.
    pub resources: ResolvedResources,
    /// The plan of the pods.
    pub plan: TaskPlan,
    /// The expected seconds of a split task: the median seconds of a unit times
    /// the rounds of its units over the processes of its pods, none without
    /// past runs.
    pub seconds: Option<f64>,
}

impl TaskEstimate {
    /// The estimate of a task of its resources and its plan: the seconds of its
    /// units over the processes of its pods, and the plan as the model of the
    /// answer has it, whose scratch is a float (the record of a run keeps the
    /// number of the plan, the `0` of a command without the setting).
    pub fn new(resources: ResolvedResources, mut plan: TaskPlan) -> Self {
        plan.shape.scratch_gb = crate::planner::gib(plan.shape.scratch_gb.as_f64().unwrap_or(0.0));
        let seconds = match (resources.seconds_per_unit, plan.units) {
            (Some(seconds), Some(units)) => {
                let slots = plan.pods * plan.shape.processes;
                let rounds = if slots == 0 {
                    0
                } else {
                    (units + slots - 1).div_euclid(slots)
                };
                Some(seconds * rounds as f64)
            }
            _ => None,
        };
        Self {
            resources,
            plan,
            seconds,
        }
    }
}

/// Why a workflow is not estimated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EstimateError {
    /// The service refuses it with this status and detail, e.g. 422 for an
    /// invalid workflow or a task which fits no node, 409 for a reserved node.
    #[error("{detail}")]
    Refused {
        /// The status of the answer of the service.
        status: u16,
        /// The detail of the answer.
        detail: String,
    },
    /// Only the service estimates it: a task type counts its units with code
    /// the core does not run (python or a command).
    #[error("{0}")]
    NeedsService(String),
}

fn refused(status: u16, detail: String) -> EstimateError {
    EstimateError::Refused { status, detail }
}

/// The nodes a run is planned on: all, or the one it reserves, which must be
/// free (`_nodes` of the service).
fn nodes_of(nodes: &[Node], reserve: Option<&str>) -> Result<Vec<Node>, EstimateError> {
    let Some(name) = reserve else {
        return Ok(nodes.to_vec());
    };
    let node = nodes
        .iter()
        .find(|n| n.name == name)
        .ok_or_else(|| refused(422, format!("unknown node {} to reserve", repr_str(name))))?;
    if let Some(run) = &node.reserved_by {
        return Err(refused(
            409,
            format!("node {} is reserved by run {run}", repr_str(name)),
        ));
    }
    Ok(vec![Node {
        reserved_by: None,
        ..node.clone()
    }])
}

/// The units of a task of a splittable type.
fn units_of(task: &TaskSpec, task_type: &Manifest) -> Result<i64, EstimateError> {
    let count = task_type.implementations.iter().find_map(|i| match i {
        Implementation::Command { count_units, .. }
        | Implementation::Python { count_units, .. } => count_units.as_ref(),
        _ => None,
    });
    let Some(CountUnits::Setting { setting }) = count else {
        return Err(EstimateError::NeedsService(format!(
            "task {}: {} counts its units with code which only the service runs",
            repr_str(&task.id),
            task_type.name
        )));
    };
    let value = match task_type.validate_settings(&task.settings_value()) {
        Ok(Value::Map(settings)) => settings.get(setting).cloned(),
        _ => None,
    };
    match value {
        Some(Value::Int(units)) => i64::try_from(units)
            .map_err(|_| refused(422, format!("task {}: too many units", repr_str(&task.id)))),
        value => Err(refused(
            422,
            format!(
                "task {}: the units of {} are counted by the setting {}, which is {}",
                repr_str(&task.id),
                task_type.name,
                repr_str(setting),
                value.map_or_else(|| "None".to_owned(), |v| crate::pyfmt::repr(&v))
            ),
        )),
    }
}

/// The estimate of a workflow, the answer of `/estimate` of the service: the
/// tasks in the order of the workflow.
///
/// `split` and `reserve` are those of the submission, which win over the ones
/// of the workflow.
///
/// # Errors
///
/// The refusal of the service, or [`EstimateError::NeedsService`] for a task
/// whose units only the service counts.
pub fn estimate(
    workflow: &Workflow,
    split: Option<SplitMode>,
    reserve: Option<&str>,
    registry: &Registry,
    context: &EstimateContext,
) -> Result<IndexMap<String, TaskEstimate>, EstimateError> {
    let errors = validate_workflow(workflow, registry);
    if !errors.is_empty() {
        return Err(refused(422, errors.join("; ")));
    }
    let nodes = nodes_of(&context.nodes, reserve.or(workflow.reserve.as_deref()))?;
    let order = workflow.order().map_err(|e| refused(422, e.to_string()))?;
    let mut planned = IndexMap::new();
    for task in order {
        let task_type = registry.get(&task.task_type).ok_or_else(|| {
            refused(
                422,
                format!("unknown task type {}", repr_str(&task.task_type)),
            )
        })?;
        let units = if task_type.splittable {
            Some(units_of(task, task_type)?)
        } else {
            None
        };
        let key = resource_key(task_type, &task.settings, &context.model);
        let resources = resolve(
            context.observations(&key),
            &task_type.hint,
            task.resources.as_ref(),
        );
        let mut mode = split.or(task.split).unwrap_or(workflow.split);
        if !context.extra_workers {
            mode = SplitMode::SingleServer;
        }
        let plan = plan_task(
            task,
            task_type,
            &resources,
            &nodes,
            mode,
            context.priority,
            units,
            context.pod_start_s,
        )
        .map_err(|e| refused(422, format!("task {}: {e}", repr_str(&task.id))))?
        .plan;
        planned.insert(task.id.clone(), TaskEstimate::new(resources, plan));
    }
    Ok(planned)
}
