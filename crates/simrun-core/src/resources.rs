//! The resources of a task learned from the reports of its workers, the pure
//! part of `simrun.resources`: the key of the observations of a task and the
//! resolution of a request from the observations of its key.
//!
//! An observation is the memory per worker process and the seconds of a unit in
//! one process of one report of a worker. A request is resolved from the last
//! [`WINDOW`] observations of its key: the 95th percentile of the measured
//! memory per worker times [`MARGIN`], and at least [`RETRY_FACTOR`] times the
//! memory per worker of a pod killed for memory, until a later run of the key
//! succeeded. The store of the observations is the service's (SQLite).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::manifest::{Hint, Manifest};
use crate::planner::ResolvedResources;
use crate::pyfmt::json_dumps;
use crate::value::{Map, Value};
use crate::workflow::ResourceOverride;

/// The factor of the memory of a retry after a kill for memory.
pub const RETRY_FACTOR: f64 = 1.5;
/// The margin over the measured memory.
pub const MARGIN: f64 = 1.10;
/// The memory per worker without a hint or observations.
pub const DEFAULT_PER_WORKER_GB: f64 = 6.0;
/// The percentile of the measured memory.
pub const PERCENTILE: f64 = 0.95;
/// The least memory per worker of a learned request.
pub const MIN_PER_WORKER_GB: f64 = 0.1;
/// The observations of a key a request is resolved from, the most recent ones.
pub const WINDOW: usize = 20;

/// What observations of a task are grouped by, `simrun.resources.ResourceKey`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceKey {
    /// Name of the task type.
    pub task_type: String,
    /// Name of the first source, empty without.
    pub model: String,
    /// The value of the cost setting of the type, empty without one.
    pub variant: String,
}

impl ResourceKey {
    /// The key as the store keeps it.
    pub fn text(&self) -> String {
        [self.task_type.as_str(), &self.model, &self.variant].join("\x1f")
    }
}

/// The key of the observations of a task, `simrun.resources.resource_key`.
///
/// The variant is the value of the `cost_setting` of the type, the default of
/// the settings when the task does not set it, a text as is and another value as
/// `json.dumps(value, sort_keys=True)` writes it; empty for a type without one.
pub fn resource_key(
    task_type: &Manifest,
    settings: &IndexMap<String, Value>,
    model: &str,
) -> ResourceKey {
    let mut variant = String::new();
    if let Some(cost) = &task_type.cost_setting {
        let raw = || -> Map {
            settings
                .iter()
                .map(|(k, v)| (Value::Str(k.clone()), v.clone()))
                .collect()
        };
        let values = match task_type.validate_settings(&Value::Map(raw())) {
            Ok(Value::Map(dumped)) => dumped,
            _ => raw(),
        };
        variant = match values.get(cost) {
            Some(Value::Str(text)) => text.clone(),
            Some(value) => json_dumps(value, true),
            None => "null".to_owned(),
        };
    }
    ResourceKey {
        task_type: task_type.name.clone(),
        model: model.to_owned(),
        variant,
    }
}

/// An observation of a key, a row of the store of the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    /// The memory per worker process in GiB, the limit of a worker killed for
    /// memory; none when not measured.
    pub per_worker_gb: Option<f64>,
    /// The seconds of a unit in one process, none without units.
    pub seconds_per_unit: Option<f64>,
    /// Whether the worker was killed for memory.
    pub oom: bool,
    /// The id of the run of the report.
    pub run: String,
}

/// The percentile with linear interpolation of the values.
fn percentile(values: &[f64], q: f64) -> f64 {
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let pos = q * (ordered.len() - 1) as f64;
    let low = pos.floor();
    let high = pos.ceil();
    let (lo, hi) = (ordered[low as usize], ordered[high as usize]);
    lo + (hi - lo) * (pos - low)
}

/// What the work of a task took, learned from the reports of its workers,
/// `simrun.resources.LearnedWork`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LearnedWork {
    /// The median of the seconds of a worker times its processes, the cores
    /// it held; none without records.
    pub core_seconds: Option<f64>,
    /// The median seconds of a unit in one process, none without records.
    pub seconds_per_unit: Option<f64>,
}

impl LearnedWork {
    /// The medians of the core seconds and of the seconds of a unit.
    pub fn of_values(core_seconds: &[f64], seconds_per_unit: &[f64]) -> Self {
        let median = |values: &[f64]| (!values.is_empty()).then(|| percentile(values, 0.5));
        Self {
            core_seconds: median(core_seconds),
            seconds_per_unit: median(seconds_per_unit),
        }
    }

    /// The seconds of the work of a task on one core: of its units in one
    /// process for a split task (`units`), the cores its worker held for an
    /// unsplit one; none when not learned.
    pub fn of(&self, units: Option<i64>) -> Option<f64> {
        match units {
            Some(units) => self.seconds_per_unit.map(|s| s * units as f64),
            None => self.core_seconds,
        }
    }
}

/// Rounds up to 0.1, ignoring floating point noise: `ceil(round(value * 10, 9)) / 10`.
fn round_up(value: f64) -> f64 {
    // python rounds to 9 digits correctly, as the formatting of Rust does
    let rounded: f64 = format!("{:.9}", value * 10.0)
        .parse()
        .expect("a formatted float reads back");
    rounded.ceil() / 10.0
}

/// The resources to request after the observations of a key (the last
/// [`WINDOW`], oldest first), `simrun.resources.resolve_observations`; an
/// override wins over the learned values.
pub fn resolve(
    observations: &[Observation],
    hint: &Hint,
    resources: Option<&ResourceOverride>,
) -> ResolvedResources {
    let measured: Vec<f64> = observations
        .iter()
        .filter(|o| !o.oom)
        .filter_map(|o| o.per_worker_gb)
        .collect();
    let seconds: Vec<f64> = observations
        .iter()
        .filter_map(|o| o.seconds_per_unit)
        .collect();
    // a kill counts until a later run of the key succeeded
    let ooms: Vec<f64> = observations
        .iter()
        .enumerate()
        .filter(|(i, o)| {
            o.oom
                && !observations[i + 1..]
                    .iter()
                    .any(|later| !later.oom && later.run != o.run)
        })
        .filter_map(|(_, o)| o.per_worker_gb)
        .collect();
    let (mut per_worker, mut source) = if !measured.is_empty() || !ooms.is_empty() {
        let mut wanted = if measured.is_empty() {
            0.0
        } else {
            percentile(&measured, PERCENTILE) * MARGIN
        };
        if let Some(most) = ooms.iter().copied().reduce(f64::max) {
            wanted = wanted.max(most * RETRY_FACTOR);
        }
        (
            MIN_PER_WORKER_GB.max(round_up(wanted)),
            format!("learned from {} runs", measured.len() + ooms.len()),
        )
    } else if hint.memory_per_worker_gb != DEFAULT_PER_WORKER_GB {
        (hint.memory_per_worker_gb, "plugin hint".to_owned())
    } else {
        (DEFAULT_PER_WORKER_GB, "default".to_owned())
    };
    let mut scratch = hint.scratch_gb;
    let mut gpus = i64::from(hint.gpus);
    if let Some(resources) = resources {
        if let Some(memory) = resources.memory_per_worker_gb {
            per_worker = memory;
            "override".clone_into(&mut source);
        }
        if let Some(value) = resources.scratch_gb {
            scratch = value;
        }
        if let Some(value) = resources.gpus {
            gpus = value;
        }
    }
    ResolvedResources {
        memory_base_gb: hint.memory_base_gb,
        memory_per_worker_gb: per_worker,
        scratch_gb: scratch,
        gpus,
        seconds_per_unit: (!seconds.is_empty()).then(|| percentile(&seconds, 0.5)),
        samples: (measured.len() + ooms.len()) as i64,
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(per_worker: Option<f64>, oom: bool, run: &str) -> Observation {
        Observation {
            per_worker_gb: per_worker,
            seconds_per_unit: Some(2.0),
            oom,
            run: run.to_owned(),
        }
    }

    #[test]
    fn learned_with_the_margin_and_the_kills() {
        let hint = Hint::default();
        let resolved = resolve(&[], &hint, None);
        assert_eq!(
            (resolved.memory_per_worker_gb, resolved.source.as_str()),
            (6.0, "default")
        );
        let rows = vec![seen(Some(4.6), false, "a"); 12];
        let resolved = resolve(&rows, &hint, None);
        assert_eq!(resolved.memory_per_worker_gb, 5.1);
        assert_eq!(resolved.source, "learned from 12 runs");
        assert_eq!(resolved.seconds_per_unit, Some(2.0));
        let killed = [seen(Some(4.0), true, "r1"), seen(Some(4.5), false, "r1")];
        assert_eq!(resolve(&killed, &hint, None).memory_per_worker_gb, 6.0);
        let later = [
            killed[0].clone(),
            killed[1].clone(),
            seen(Some(4.5), false, "r2"),
        ];
        assert_eq!(resolve(&later, &hint, None).memory_per_worker_gb, 5.0);
    }

    #[test]
    fn rounds_up_without_the_noise() {
        assert_eq!(round_up(5.06), 5.1);
        assert_eq!(round_up(0.1 + 0.2), 0.3);
        assert_eq!(round_up(2.0), 2.0);
    }
}
