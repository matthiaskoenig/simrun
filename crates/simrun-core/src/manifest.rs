//! The manifest of a task type: what a task of the type takes, gives and needs,
//! and the implementations which run it.
//!
//! A manifest is data (JSON, or TOML with the schema of the settings in a JSON
//! file of its own), so that any language can provide a task type and every
//! execution backend reads the same declaration. The format is
//! `simrun.task-type/1`:
//!
//! ```json
//! {
//!   "format": "simrun.task-type/1",
//!   "name": "demo.squares",
//!   "description": "Squares of numbers, split over servers",
//!   "settings": {"properties": {"n": {"title": "Units", "type": "integer"}}, "required": ["n"], "title": "SquaresSettings", "type": "object"},
//!   "inputs": [],
//!   "outputs": ["squares"],
//!   "hint": {"memory_base_gb": 0.5, "memory_per_worker_gb": 0.5, "scratch_gb": 0.0, "gpus": 0},
//!   "checkpoints": false,
//!   "uses_cores": false,
//!   "cost_setting": "sleep_s",
//!   "image": null,
//!   "pod": "harness",
//!   "splittable": true,
//!   "implementations": [
//!     {"kind": "python", "count_units": "simrun.demo:count_units", "setup": "simrun.demo:setup", "unit": "simrun.demo:compute_unit", "merge": "simrun.demo:merge"}
//!   ]
//! }
//! ```
//!
//! `settings` is the JSON Schema of the settings (see [`crate::schema`]).
//! `pod` is `harness` for a task which runs in simrun's harness, sized by the
//! hint and the learned resources, or `settings` for a task whose settings name
//! its image, its argv and its resources (the type `command`), which runs
//! without the harness and has no implementation. A splittable type runs as
//! units and a merge, any other as one run. Every implementation provides some
//! of the operations `plan`, `count_units`, `setup`, `unit`, `merge` and `run`;
//! an execution backend picks the implementation it runs best (see the design,
//! `docs/superpowers/specs/2026-11-29-rust-wasm-design.md`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::pyfmt::repr_str;
use crate::schema::{Schema, SchemaError, Validated};
use crate::value::Value;

/// The format of a manifest.
pub const FORMAT: &str = "simrun.task-type/1";

/// The manifests of the task types of simrun itself.
pub const BUILTIN: &[&str] = &[
    include_str!("../manifests/command.json"),
    include_str!("../manifests/demo.squares.json"),
];

/// A manifest which is not valid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ManifestError(pub String);

/// The default resources of a task type, `simrun.plugins.ResourceHint`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hint {
    /// Base memory of a task in GiB.
    #[serde(default = "default_base")]
    pub memory_base_gb: f64,
    /// Memory per worker in GiB.
    #[serde(default = "default_per_worker")]
    pub memory_per_worker_gb: f64,
    /// Local scratch in GiB.
    #[serde(default)]
    pub scratch_gb: f64,
    /// Number of GPUs.
    #[serde(default)]
    pub gpus: u32,
}

fn default_base() -> f64 {
    2.0
}

fn default_per_worker() -> f64 {
    6.0
}

impl Default for Hint {
    fn default() -> Self {
        Self {
            memory_base_gb: default_base(),
            memory_per_worker_gb: default_per_worker(),
            scratch_gb: 0.0,
            gpus: 0,
        }
    }
}

/// What the pod of a task runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pod {
    /// simrun's harness, which runs an implementation of the type.
    #[default]
    Harness,
    /// The image and the argv of the settings, sized by the settings `cores`,
    /// `memory_gb`, `gpus` and `scratch_gb`, without the harness.
    Settings,
}

/// How an implementation counts the units of a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CountUnits {
    /// The value of a setting of the planned settings, e.g. `units` of sbmlsim.
    Setting {
        /// The name of the setting.
        setting: String,
    },
    /// An argv whose output is the number (a command implementation).
    Argv(Vec<String>),
    /// A `module:function` reference (a python implementation).
    Reference(String),
}

/// An implementation of a task type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Implementation {
    /// Argv templates of processes, with `{settings}` (the file of the settings),
    /// `{out}` (the output directory of the task), `{index}` (the index of a
    /// unit), `{scratch}` and a part with `{input}`, repeated per input port,
    /// sorted by port, as `<port>=<path>`.
    Command {
        /// The image the processes run in, the environment image of the run
        /// without.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// Writes the planned settings as JSON to its standard output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<Vec<String>>,
        /// Counts the units of planned settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_units: Option<CountUnits>,
        /// Computes one unit into the output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<Vec<String>>,
        /// Merges the units.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge: Option<Vec<String>>,
        /// Runs a task which is not split.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<Vec<String>>,
    },
    /// A WebAssembly module of the unit ABI (`simrun.unit/1`), which runs in a
    /// browser, in the harness and on the nodes alike.
    Wasm {
        /// The module, a path relative to the manifest or a URL.
        module: String,
        /// The SHA-256 of the module, checked before it is instantiated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        /// The ABI of the module.
        abi: String,
        /// The operations the module provides.
        ops: Vec<String>,
        /// The host services its operations ask (`<name>/<version>`): a
        /// backend runs the module only when it provides every one of them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
    /// A process which speaks the unit ABI on its standard input and output,
    /// one JSON message per line: a long lived worker which pays its start
    /// once instead of per unit.
    Serve {
        /// The image the process runs in, the environment image of the run
        /// without.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        /// The argv of the process.
        argv: Vec<String>,
        /// The operations the process provides.
        ops: Vec<String>,
        /// The host services its operations ask (`<name>/<version>`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
    /// An implementation compiled into simrun (Rust), by the name of its entry.
    Native {
        /// The name of the entry.
        entry: String,
        /// The operations the entry provides.
        ops: Vec<String>,
    },
    /// `module:function` references run by the python harness of simrun
    /// (`simrun-worker`), the implementations of the python plugins of today.
    Python {
        /// Completes the settings before a submission.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
        /// Counts the units: a `module:function` reference, or the setting
        /// which is the number of units (`units_setting` of the python type).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_units: Option<CountUnits>,
        /// Prepares a process.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup: Option<String>,
        /// Computes one unit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
        /// Merges the units.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge: Option<String>,
    },
}

/// The operations of the unit ABI.
pub const OPS: &[&str] = &["plan", "count_units", "setup", "unit", "merge", "run"];

impl Implementation {
    /// The operations the implementation provides, in the order of [`OPS`].
    pub fn ops(&self) -> Vec<&'static str> {
        let given: Vec<String> = match self {
            Self::Command {
                plan,
                count_units,
                unit,
                merge,
                run,
                ..
            } => [
                ("plan", plan.is_some()),
                ("count_units", count_units.is_some()),
                ("unit", unit.is_some()),
                ("merge", merge.is_some()),
                ("run", run.is_some()),
            ]
            .iter()
            .filter(|(_, on)| *on)
            .map(|(op, _)| (*op).to_owned())
            .collect(),
            Self::Wasm { ops, .. } | Self::Serve { ops, .. } | Self::Native { ops, .. } => {
                ops.clone()
            }
            Self::Python {
                plan,
                count_units,
                setup,
                unit,
                merge,
            } => [
                ("plan", plan.is_some()),
                ("count_units", count_units.is_some()),
                ("setup", setup.is_some()),
                ("unit", unit.is_some()),
                ("merge", merge.is_some()),
            ]
            .iter()
            .filter(|(_, on)| *on)
            .map(|(op, _)| (*op).to_owned())
            .collect(),
        };
        OPS.iter()
            .copied()
            .filter(|op| given.iter().any(|g| g == op))
            .collect()
    }

    /// The host services the implementation asks, none but for a module or a
    /// process.
    pub fn requires(&self) -> &[String] {
        match self {
            Self::Wasm { requires, .. } | Self::Serve { requires, .. } => requires,
            _ => &[],
        }
    }

    /// The kind, as the manifest writes it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Command { .. } => "command",
            Self::Wasm { .. } => "wasm",
            Self::Serve { .. } => "serve",
            Self::Native { .. } => "native",
            Self::Python { .. } => "python",
        }
    }
}

/// Whether a service is named `<name>/<version>`: a name of letters, digits,
/// `.`, `_` and `-`, a version of digits.
pub fn is_service_name(service: &str) -> bool {
    service.split_once('/').is_some_and(|(name, version)| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !version.is_empty()
            && version.chars().all(|c| c.is_ascii_digit())
    })
}

/// The manifest of a task type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// The format, [`FORMAT`].
    pub format: String,
    /// The name of the type, as a workflow names it.
    pub name: String,
    /// What a task of the type does in a few words, the subtitle of the type in
    /// the palette of the Editor.
    #[serde(default)]
    pub description: String,
    /// The JSON Schema of the settings.
    pub settings: Json,
    /// The names of the input ports.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// The names of the output ports.
    #[serde(default = "default_outputs")]
    pub outputs: Vec<String>,
    /// The default resources.
    #[serde(default)]
    pub hint: Hint,
    /// Whether a task resumes from checkpoints.
    #[serde(default)]
    pub checkpoints: bool,
    /// Whether the run of a task which is not split uses the cores of its pod
    /// (a pool of processes); else the pod is sized for one process.
    #[serde(default)]
    pub uses_cores: bool,
    /// The setting which changes the cost of a task; the resources are learned
    /// per value of it.
    #[serde(default)]
    pub cost_setting: Option<String>,
    /// The image of a task, the environment image of the run without.
    #[serde(default)]
    pub image: Option<String>,
    /// What the pod of a task runs.
    #[serde(default)]
    pub pod: Pod,
    /// Whether a task runs as units and a merge.
    #[serde(default)]
    pub splittable: bool,
    /// The implementations, in the order of preference of the author.
    #[serde(default)]
    pub implementations: Vec<Implementation>,
    #[serde(skip)]
    schema: Option<Schema>,
}

fn default_outputs() -> Vec<String> {
    vec!["out".to_owned()]
}

/// The format of the text of a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// JSON.
    Json,
    /// TOML; its `settings` names a JSON file, since TOML has no `null`.
    Toml,
}

impl Manifest {
    /// Parse and check a manifest. A `settings` which is a string names the file
    /// of the schema, which `read` reads (relative to the manifest).
    ///
    /// # Errors
    ///
    /// The text is no manifest of [`FORMAT`] or its declarations contradict each
    /// other.
    pub fn parse(
        text: &str,
        format: Format,
        read: impl Fn(&str) -> Result<String, String>,
    ) -> Result<Self, ManifestError> {
        let mut json: Json = match format {
            Format::Json => serde_json::from_str(text).map_err(|e| ManifestError(e.to_string()))?,
            Format::Toml => toml::from_str(text).map_err(|e| ManifestError(e.to_string()))?,
        };
        if let Some(Json::String(file)) = json.get("settings") {
            let schema = read(file).map_err(|e| ManifestError(format!("settings {file}: {e}")))?;
            let schema: Json = serde_json::from_str(&schema)
                .map_err(|e| ManifestError(format!("settings {file}: {e}")))?;
            json["settings"] = schema;
        }
        Self::from_json(json)
    }

    /// A manifest of JSON whose `settings` is the schema itself.
    ///
    /// # Errors
    ///
    /// See [`Manifest::parse`].
    pub fn from_json(json: Json) -> Result<Self, ManifestError> {
        let mut manifest: Self =
            serde_json::from_value(json).map_err(|e| ManifestError(e.to_string()))?;
        manifest.check()?;
        Ok(manifest)
    }

    fn check(&mut self) -> Result<(), ManifestError> {
        let at = |msg: String| ManifestError(format!("task type {}: {msg}", repr_str(&self.name)));
        if self.format != FORMAT {
            return Err(at(format!("the format is {FORMAT}, not {}", self.format)));
        }
        if self.name.is_empty() || self.name.chars().any(char::is_whitespace) {
            return Err(at("a name is a word".to_owned()));
        }
        let schema =
            Schema::parse(&self.settings).map_err(|SchemaError(e)| at(format!("settings: {e}")))?;
        if !is_model(&self.settings) {
            return Err(at("the settings are an object with properties".to_owned()));
        }
        if let Some(cost) = &self.cost_setting
            && schema.field_type(cost).is_none()
        {
            return Err(at(format!("the cost setting {cost} is no setting")));
        }
        if self.pod == Pod::Settings {
            for (field, kind) in [
                ("cores", "integer"),
                ("memory_gb", "number"),
                ("gpus", "integer"),
                ("scratch_gb", "number"),
            ] {
                if schema.field_type(field) != Some(kind) {
                    return Err(at(format!(
                        "a pod of the settings needs the {kind} setting {field}"
                    )));
                }
            }
            if !self.implementations.is_empty() {
                return Err(at("a pod of the settings runs no implementation".to_owned()));
            }
        } else {
            let needed: &[&str] = if self.splittable {
                &["unit", "merge"]
            } else {
                &["run"]
            };
            let runs = self
                .implementations
                .iter()
                .any(|i| needed.iter().all(|op| i.ops().contains(op)));
            if !runs {
                return Err(at(format!(
                    "no implementation provides {}",
                    needed.join(" and ")
                )));
            }
        }
        for implementation in &self.implementations {
            let ops: Vec<String> = match implementation {
                Implementation::Wasm { ops, abi, .. } => {
                    if abi != crate::UNIT_ABI {
                        return Err(at(format!(
                            "the ABI of a module is {}, not {abi}",
                            crate::UNIT_ABI
                        )));
                    }
                    ops.clone()
                }
                Implementation::Native { ops, .. } => ops.clone(),
                Implementation::Serve { ops, argv, .. } => {
                    if argv.is_empty() {
                        return Err(at("the argv of a serve implementation is empty".to_owned()));
                    }
                    ops.clone()
                }
                _ => Vec::new(),
            };
            if let Some(op) = ops.iter().find(|op| !OPS.contains(&op.as_str())) {
                return Err(at(format!("unknown operation {op}")));
            }
            if let Some(service) = implementation
                .requires()
                .iter()
                .find(|s| !is_service_name(s))
            {
                return Err(at(format!(
                    "a required service is named <name>/<version>, not {service}"
                )));
            }
            if self.splittable {
                let provided = implementation.ops();
                if provided.contains(&"unit") && !provided.contains(&"count_units") {
                    return Err(at(format!(
                        "the {} implementation computes units but counts none",
                        implementation.kind()
                    )));
                }
            }
        }
        self.schema = Some(schema);
        Ok(())
    }

    fn schema(&self) -> &Schema {
        self.schema
            .as_ref()
            .expect("a manifest is checked when it is made")
    }

    /// Validate settings as the settings model of the python type validates them.
    ///
    /// # Errors
    ///
    /// The errors of the settings.
    pub fn validate_settings(&self, settings: &Value) -> Validated {
        self.schema().validate(settings)
    }

    /// The keys of settings which are no setting of the type, sorted; none for a
    /// type which keeps every key.
    pub fn unknown_settings<'a>(&self, keys: impl Iterator<Item = &'a str>) -> Vec<String> {
        let Some(known) = self.schema().known_keys() else {
            return Vec::new();
        };
        let mut unknown: Vec<String> = keys
            .filter(|k| !known.contains(k))
            .map(str::to_owned)
            .collect();
        unknown.sort_unstable();
        unknown.dedup();
        unknown
    }

    /// Whether any implementation completes the settings before a submission.
    pub fn has_plan(&self) -> bool {
        self.implementations
            .iter()
            .any(|i| i.ops().contains(&"plan"))
    }

    /// The view of the type for the Editor, `TaskTypeView` of the service.
    pub fn view(&self) -> Json {
        serde_json::json!({
            "name": self.name,
            "settings_schema": self.settings,
            "inputs": self.inputs,
            "outputs": self.outputs,
            "splittable": self.splittable,
            "uses_cores": self.uses_cores,
            "has_plan": self.has_plan(),
            "cost_setting": self.cost_setting,
            "hint": {
                "memory_base_gb": self.hint.memory_base_gb,
                "memory_per_worker_gb": self.hint.memory_per_worker_gb,
                "scratch_gb": self.hint.scratch_gb,
                "gpus": self.hint.gpus,
            },
            "description": self.description,
        })
    }
}

fn is_model(schema: &Json) -> bool {
    schema.get("properties").is_some_and(Json::is_object)
}

/// The task types by name.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    types: BTreeMap<String, Manifest>,
}

static BUILTIN_REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let mut registry = Registry::default();
    for text in BUILTIN {
        let manifest = Manifest::parse(text, Format::Json, |_| Err("no files".to_owned()))
            .expect("a builtin manifest is valid");
        registry
            .add(manifest)
            .expect("the builtin names are distinct");
    }
    registry
});

impl Registry {
    /// The task types of simrun itself, `command` and `demo.squares`.
    pub fn builtin() -> Self {
        BUILTIN_REGISTRY.clone()
    }

    /// Add a task type.
    ///
    /// # Errors
    ///
    /// The name is taken.
    pub fn add(&mut self, manifest: Manifest) -> Result<(), ManifestError> {
        if self.types.contains_key(&manifest.name) {
            return Err(ManifestError(format!(
                "duplicate task type {}",
                repr_str(&manifest.name)
            )));
        }
        self.types.insert(manifest.name.clone(), manifest);
        Ok(())
    }

    /// The type of a name.
    pub fn get(&self, name: &str) -> Option<&Manifest> {
        self.types.get(name)
    }

    /// The types, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = &Manifest> {
        self.types.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_types() {
        let registry = Registry::builtin();
        let names: Vec<&str> = registry.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["command", "demo.squares"]);
        assert_eq!(registry.get("command").unwrap().pod, Pod::Settings);
        assert!(registry.get("demo.squares").unwrap().splittable);
    }

    #[test]
    fn a_manifest_must_be_runnable() {
        let mut json: Json = serde_json::from_str(BUILTIN[1]).unwrap();
        json["implementations"] = serde_json::json!([]);
        let err = Manifest::from_json(json).unwrap_err();
        assert!(
            err.0.contains("no implementation provides unit and merge"),
            "{err}"
        );
    }

    #[test]
    fn toml_names_the_file_of_the_settings() {
        let text = r#"
format = "simrun.task-type/1"
name = "x.report"
settings = "report.schema.json"
[[implementations]]
kind = "command"
run = ["report", "{settings}", "--out", "{out}"]
"#;
        let manifest = Manifest::parse(text, Format::Toml, |file| {
            assert_eq!(file, "report.schema.json");
            Ok(r#"{"properties": {"a": {"default": null, "type": "null"}}, "title": "R", "type": "object"}"#.to_owned())
        })
        .unwrap();
        assert_eq!(manifest.outputs, ["out"]);
        assert!(!manifest.has_plan());
    }
}
