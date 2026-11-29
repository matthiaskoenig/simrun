//! The task types of the harness and the implementation it runs.
//!
//! The registry is the built-in types (`command`, `demo.squares`) and the
//! manifests of the directories of `SIMRUN_TASK_TYPES` (a path list), of
//! `share/simrun/task-types/` of the prefixes of the environment and, for a
//! type found nowhere else, of the python plugins (`python -m
//! simrun.manifest`), in this order; the first of a name wins.
//!
//! An implementation is picked in the order native, wasm, serve, command,
//! python, among those which provide the operations of the task and whose
//! required services the host provides; `SIMRUN_IMPLEMENTATION` names the
//! kind to run instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value as Json;
use simrun_core::manifest::{Format, Implementation, Manifest, Registry};

use crate::carrier::native;
use crate::env::{ConfigurationError, Env};
use crate::services::Services;

/// The order in which the harness prefers the kinds of implementations.
pub const PREFERENCE: &[&str] = &["native", "wasm", "serve", "command", "python"];

/// The registry of the harness with the directories of the manifests.
#[derive(Debug, Clone)]
pub struct TaskTypes {
    registry: Registry,
    dirs: BTreeMap<String, PathBuf>,
    python: String,
    searched_python: bool,
}

/// The prefixes of the environment: `VIRTUAL_ENV` and the prefix of
/// `SIMRUN_PYTHON`.
pub fn prefixes(env: &Env) -> Vec<PathBuf> {
    let mut prefixes = Vec::new();
    if let Some(venv) = env.get("VIRTUAL_ENV") {
        prefixes.push(PathBuf::from(venv));
    }
    if let Some(prefix) = env
        .get("SIMRUN_PYTHON")
        .map(PathBuf::from)
        .and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf))
        && !prefixes.contains(&prefix)
    {
        prefixes.push(prefix);
    }
    prefixes
}

/// The interpreter of the python plugins and of the bridge: `SIMRUN_PYTHON`,
/// else `python3`.
pub fn python(env: &Env) -> String {
    env.get("SIMRUN_PYTHON").unwrap_or("python3").to_owned()
}

fn read_manifest(path: &Path) -> Result<Manifest, ConfigurationError> {
    let at = |m: &dyn std::fmt::Display| ConfigurationError(format!("{}: {m}", path.display()));
    let text = std::fs::read_to_string(path).map_err(|e| at(&e))?;
    let format = if path.extension().is_some_and(|x| x == "toml") {
        Format::Toml
    } else {
        Format::Json
    };
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    Manifest::parse(&text, format, |file| {
        std::fs::read_to_string(dir.join(file)).map_err(|e| e.to_string())
    })
    .map_err(|e| at(&e))
}

impl TaskTypes {
    /// The built-in types and the manifests of the directories.
    pub fn discover(env: &Env) -> Result<Self, ConfigurationError> {
        let mut types = Self {
            registry: Registry::builtin(),
            dirs: BTreeMap::new(),
            python: python(env),
            searched_python: false,
        };
        let mut dirs: Vec<PathBuf> =
            std::env::split_paths(env.get("SIMRUN_TASK_TYPES").unwrap_or("")).collect();
        dirs.extend(
            prefixes(env)
                .iter()
                .map(|p| p.join("share/simrun/task-types")),
        );
        for dir in dirs.iter().filter(|d| d.is_dir()) {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
                .map_err(|e| ConfigurationError(format!("{}: {e}", dir.display())))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json" || x == "toml"))
                .collect();
            files.sort();
            for file in files {
                let manifest = read_manifest(&file)?;
                types.add(manifest, file.parent().map(Path::to_path_buf));
            }
        }
        Ok(types)
    }

    /// Add a type unless its name is taken.
    pub fn add(&mut self, manifest: Manifest, dir: Option<PathBuf>) {
        let name = manifest.name.clone();
        if self.registry.add(manifest).is_ok()
            && let Some(dir) = dir
        {
            self.dirs.insert(name, dir);
        }
    }

    /// The type of a name, searched among the python plugins when it is
    /// found nowhere else.
    pub fn get(&mut self, name: &str) -> Result<(Manifest, Option<PathBuf>), ConfigurationError> {
        if self.registry.get(name).is_none() && !self.searched_python {
            self.searched_python = true;
            self.add_python()?;
        }
        let manifest = self.registry.get(name).ok_or_else(|| {
            ConfigurationError(format!(
                "unknown task type {}",
                simrun_core::pyfmt::repr_str(name)
            ))
        })?;
        Ok((manifest.clone(), self.dirs.get(name).cloned()))
    }

    fn add_python(&mut self) -> Result<(), ConfigurationError> {
        let output = Command::new(&self.python)
            .args(["-m", "simrun.manifest"])
            .output();
        let Ok(output) = output else {
            return Ok(()); // no python: no python plugins
        };
        if !output.status.success() {
            return Err(ConfigurationError(format!(
                "python -m simrun.manifest failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let manifests: Vec<Json> = serde_json::from_slice(&output.stdout)
            .map_err(|e| ConfigurationError(format!("python -m simrun.manifest: {e}")))?;
        for json in manifests {
            let manifest = Manifest::from_json(json)
                .map_err(|e| ConfigurationError(format!("python -m simrun.manifest: {e}")))?;
            self.add(manifest, None);
        }
        Ok(())
    }
}

/// Whether an implementation can run here: it provides the operations, its
/// services are provided and (native) it is compiled in.
pub fn runs(implementation: &Implementation, ops: &[&str], services: &Services) -> bool {
    let provided = implementation.ops();
    if !ops.iter().all(|op| provided.contains(op)) {
        return false;
    }
    if !implementation
        .requires()
        .iter()
        .all(|s| services.provides(s))
    {
        return false;
    }
    match implementation {
        Implementation::Native { entry, .. } => native::registry().contains_key(entry.as_str()),
        _ => true,
    }
}

/// The implementation the harness runs for the operations `ops`: the first
/// in the order of [`PREFERENCE`] which runs here, or the kind `forced`.
pub fn choose<'a>(
    manifest: &'a Manifest,
    ops: &[&str],
    services: &Services,
    forced: Option<&str>,
) -> Result<&'a Implementation, ConfigurationError> {
    let kinds: Vec<&str> = match forced {
        Some(kind) if PREFERENCE.contains(&kind) => vec![kind],
        Some(kind) => {
            return Err(ConfigurationError(format!(
                "SIMRUN_IMPLEMENTATION is not one of {}: {}",
                PREFERENCE.join(", "),
                simrun_core::pyfmt::repr_str(kind)
            )));
        }
        None => PREFERENCE.to_vec(),
    };
    for kind in kinds {
        if let Some(implementation) = manifest
            .implementations
            .iter()
            .find(|i| i.kind() == kind && runs(i, ops, services))
        {
            return Ok(implementation);
        }
    }
    Err(ConfigurationError(format!(
        "task type {}: no implementation{} provides {} here",
        simrun_core::pyfmt::repr_str(&manifest.name),
        forced
            .map(|k| format!(" of the kind {k}"))
            .unwrap_or_default(),
        ops.join(" and ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest(implementations: &Json) -> Manifest {
        Manifest::from_json(json!({
            "format": "simrun.task-type/1",
            "name": "t",
            "settings": {"properties": {"n": {"type": "integer"}}, "type": "object"},
            "splittable": true,
            "implementations": implementations,
        }))
        .unwrap()
    }

    #[test]
    fn the_order_of_preference() {
        let m = manifest(&json!([
            {"kind": "python", "count_units": "m:c", "unit": "m:u", "merge": "m:m"},
            {"kind": "wasm", "module": "t.wasm", "abi": "simrun.unit/1", "ops": ["count_units", "unit", "merge"], "requires": ["x.sim/1"]},
            {"kind": "serve", "argv": ["t", "serve"], "ops": ["count_units", "unit", "merge"]},
            {"kind": "native", "entry": "nowhere", "ops": ["count_units", "unit", "merge"]},
        ]));
        let ops = ["count_units", "unit", "merge"];
        let services = Services::builtin();
        // the native entry is not compiled in, the module needs a service
        assert_eq!(choose(&m, &ops, &services, None).unwrap().kind(), "serve");
        let mut more = Services::builtin();
        more.register("x.sim/1", std::sync::Arc::new(crate::services::Echo));
        assert_eq!(choose(&m, &ops, &more, None).unwrap().kind(), "wasm");
        assert_eq!(
            choose(&m, &ops, &services, Some("python")).unwrap().kind(),
            "python"
        );
        assert!(choose(&m, &ops, &services, Some("command")).is_err());
        assert!(choose(&m, &["run"], &services, None).is_err());
    }

    #[test]
    fn the_builtin_squares_are_native() {
        let mut types = TaskTypes::discover(&Env::default()).unwrap();
        let (m, _) = types.get("demo.squares").unwrap();
        let ops = ["count_units", "unit", "merge"];
        assert_eq!(
            choose(&m, &ops, &Services::builtin(), None).unwrap().kind(),
            "native"
        );
    }
}
