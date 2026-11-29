//! The task types of the service: the registry it validates and plans with, the
//! manifests it serves to the web app, and the units of a split task.
//!
//! The registry is, in this order, the built-in types (`command`,
//! `demo.squares`), the manifests of the directories of `SIMRUN_TASK_TYPES` (a
//! path list) and of `share/simrun/task-types/` of the prefix of the python of
//! the service, and the manifests of the python plugins of that python
//! (`python -m simrun.manifest`, the bridge of phase 1); the first of a name
//! wins, as in the Rust harness which runs the tasks (`simrun_exec::registry`).
//! The manifests are served as their sources wrote them, so `/task-types/manifests`
//! answers what `manifest_of` of the python service answers.
//!
//! The units of a split task are counted as the python type counts them
//! (`TaskType.units`): by a setting (`count_units: {"setting": ...}`), else by
//! the code of the type in a long lived process of the unit ABI, the carrier
//! `serve` of the harness (`python -m simrun.unit_serve <type>` for a python
//! type, the argv of a `serve` implementation), which pays the import of the
//! plugin once per service instead of once per submission, else by the argv of
//! a `command` implementation.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use serde_json::Value as Json;
use simrun_core::manifest::{BUILTIN, CountUnits, Format, Implementation, Manifest, Registry};
use simrun_core::pyfmt::{repr, repr_str};
use simrun_core::value::Value;
use simrun_core::workflow::TaskSpec;
use simrun_exec::carrier::{self, CallError, Dirs, Interrupter};
use simrun_exec::harness::{self, Host};
use simrun_exec::services::Services;
use simrun_unit::{ErrorKind, Request};

/// The variable of the directories of manifests, a path list.
pub const TASK_TYPES_ENV: &str = "SIMRUN_TASK_TYPES";
/// The directory of the manifests below a prefix of an environment.
pub const SHARE_DIR: &str = "share/simrun/task-types";

/// Why the units of a task are not counted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnitsError {
    /// The settings give no count, `UnitsError` of the python type: a 422.
    #[error("{0}")]
    Refused(String),
    /// The code of the type failed: a 500, as an exception of the python service.
    #[error("{0}")]
    Failed(String),
}

/// A process of the unit ABI which counts the units of a type.
struct Counter {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Counter {
    fn start(argv: &[String], cwd: Option<&Path>) -> std::io::Result<Self> {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("no stdout"))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    /// The response to a request; progress lines are skipped.
    fn call(&mut self, request: &Json) -> std::io::Result<Json> {
        let mut line = serde_json::to_string(request).map_err(std::io::Error::other)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.flush()?;
        loop {
            let mut answer = String::new();
            if self.stdout.read_line(&mut answer)? == 0 {
                return Err(std::io::Error::other("the process of the type ended"));
            }
            if answer.trim().is_empty() {
                continue;
            }
            let value: Json = serde_json::from_str(&answer).map_err(std::io::Error::other)?;
            if value.get("progress").is_some() && value.as_object().is_some_and(|o| o.len() == 1) {
                continue;
            }
            return Ok(value);
        }
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A type of the registry with the manifest as its source wrote it.
#[derive(Debug, Clone)]
struct Entry {
    source: Json,
    /// The directory of its manifest file, which a relative module is in.
    dir: Option<PathBuf>,
}

/// The task types of the service.
pub struct TaskTypes {
    registry: Registry,
    entries: BTreeMap<String, Entry>,
    python: Option<String>,
    cwd: Option<PathBuf>,
    counters: Mutex<HashMap<String, Counter>>,
}

impl std::fmt::Debug for TaskTypes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskTypes")
            .field("types", &self.entries.keys().collect::<Vec<_>>())
            .field("python", &self.python)
            .finish_non_exhaustive()
    }
}

fn read_manifest(path: &Path) -> Result<(Manifest, Json), String> {
    let at = |m: &dyn std::fmt::Display| format!("{}: {m}", path.display());
    let text = std::fs::read_to_string(path).map_err(|e| at(&e))?;
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).map_err(|e| e.to_string());
    let format = if path.extension().is_some_and(|x| x == "toml") {
        Format::Toml
    } else {
        Format::Json
    };
    let manifest = Manifest::parse(&text, format, read).map_err(|e| at(&e))?;
    let mut source: Json = match format {
        Format::Json => serde_json::from_str(&text).map_err(|e| at(&e))?,
        Format::Toml => toml::from_str(&text).map_err(|e| at(&e))?,
    };
    if let Some(Json::String(file)) = source.get("settings").cloned() {
        let schema = read(&file).map_err(|e| at(&e))?;
        source["settings"] = serde_json::from_str(&schema).map_err(|e| at(&e))?;
    }
    Ok((manifest, source))
}

/// The directories of manifests: `SIMRUN_TASK_TYPES`, then `share/simrun/task-types`
/// of the prefixes (`VIRTUAL_ENV` and the prefix of the python).
pub fn manifest_dirs(
    task_types: Option<&str>,
    virtual_env: Option<&str>,
    python: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = task_types
        .map(|v| {
            std::env::split_paths(v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut prefixes: Vec<PathBuf> = Vec::new();
    if let Some(venv) = virtual_env {
        prefixes.push(PathBuf::from(venv));
    }
    if let Some(prefix) = python
        .map(PathBuf::from)
        .and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf))
        && !prefixes.contains(&prefix)
    {
        prefixes.push(prefix);
    }
    dirs.extend(prefixes.iter().map(|p| p.join(SHARE_DIR)));
    dirs
}

impl TaskTypes {
    /// The built-in types only.
    ///
    /// # Panics
    ///
    /// Never: the built-in manifests are valid.
    pub fn builtin() -> Self {
        let mut types = Self {
            registry: Registry::default(),
            entries: BTreeMap::new(),
            python: None,
            cwd: None,
            counters: Mutex::new(HashMap::new()),
        };
        for text in BUILTIN {
            let source: Json = serde_json::from_str(text).expect("a builtin manifest is JSON");
            let manifest =
                Manifest::from_json(source.clone()).expect("a builtin manifest is valid");
            types.add(manifest, source, None);
        }
        types
    }

    /// The built-in types, the manifests of the directories and the python
    /// plugins of `python` (none without).
    ///
    /// # Errors
    ///
    /// A manifest cannot be read, or `python -m simrun.manifest` failed.
    pub fn discover(
        dirs: &[PathBuf],
        python: Option<&str>,
        cwd: Option<&Path>,
    ) -> Result<Self, String> {
        let mut types = Self::builtin();
        types.python = python.map(str::to_owned);
        types.cwd = cwd.map(Path::to_path_buf);
        for dir in dirs.iter().filter(|d| d.is_dir()) {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json" || x == "toml"))
                .collect();
            files.sort();
            for file in files {
                let (manifest, source) = read_manifest(&file)?;
                types.add(manifest, source, Some(dir.clone()));
            }
        }
        if let Some(python) = python {
            types.add_python(python)?;
        }
        Ok(types)
    }

    fn add(&mut self, manifest: Manifest, source: Json, dir: Option<PathBuf>) {
        let name = manifest.name.clone();
        if self.registry.add(manifest).is_ok() {
            self.entries.insert(name, Entry { source, dir });
        }
    }

    /// Add a type unless its name is taken, e.g. of a test.
    pub fn add_manifest(&mut self, source: Json) -> Result<(), String> {
        let manifest = Manifest::from_json(source.clone()).map_err(|e| e.to_string())?;
        self.add(manifest, source, None);
        Ok(())
    }

    fn add_python(&mut self, python: &str) -> Result<(), String> {
        let mut command = Command::new(python);
        command.args(["-m", "simrun.manifest"]);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        let output = command
            .output()
            .map_err(|e| format!("{python} -m simrun.manifest: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "{python} -m simrun.manifest failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let manifests: Vec<Json> = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("{python} -m simrun.manifest: {e}"))?;
        for source in manifests {
            let manifest = Manifest::from_json(source.clone())
                .map_err(|e| format!("{python} -m simrun.manifest: {e}"))?;
            self.add(manifest, source, None);
        }
        Ok(())
    }

    /// The registry.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The type of a name.
    pub fn get(&self, name: &str) -> Option<&Manifest> {
        self.registry.get(name)
    }

    /// The manifests, sorted by name, as their sources wrote them.
    pub fn manifests(&self) -> Vec<&Json> {
        self.entries.values().map(|e| &e.source).collect()
    }

    /// The file of the WebAssembly module `file` of a `wasm` implementation of a
    /// type, which a browser fetches (`GET /task-types/{name}/modules/{file}`).
    ///
    /// Only a module the manifest names exactly as `file`, a relative path (no
    /// URL, no `..`, not absolute), in the directory of a manifest file which was
    /// read from a directory of manifests; None for anything else.
    pub fn module(&self, name: &str, file: &str) -> Option<PathBuf> {
        let dir = self.entries.get(name)?.dir.as_ref()?;
        let relative = !file.is_empty()
            && !file.contains("://")
            && !file.contains('\\')
            && file
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
        let named = self
            .get(name)?
            .implementations
            .iter()
            .any(|i| matches!(i, Implementation::Wasm { module, .. } if module == file));
        (relative && named).then(|| dir.join(file))
    }

    /// The views of the types for the Editor, sorted by name.
    pub fn views(&self) -> Vec<Json> {
        self.registry.iter().map(Manifest::view).collect()
    }

    /// The units of a task of a splittable type with valid settings, as
    /// `TaskType.units` counts them.
    ///
    /// # Errors
    ///
    /// [`UnitsError::Refused`] when the settings give no count, the message of
    /// `UnitsError`; [`UnitsError::Failed`] when the code of the type failed.
    pub fn units(&self, task: &TaskSpec) -> Result<i64, UnitsError> {
        let task_type = self.get(&task.task_type).ok_or_else(|| {
            UnitsError::Failed(format!("unknown task type {}", repr_str(&task.task_type)))
        })?;
        let settings = task_type
            .validate_settings(&task.settings_value())
            .map_err(|e| UnitsError::Failed(format!("{e:?}")))?;
        let counts = task_type.implementations.iter().find_map(|i| match i {
            Implementation::Python { count_units, .. }
            | Implementation::Command { count_units, .. } => count_units.as_ref(),
            _ => None,
        });
        if let Some(CountUnits::Setting { setting }) = counts {
            let value = settings.as_map().and_then(|m| m.get(setting)).cloned();
            return match value {
                Some(Value::Int(units)) => i64::try_from(units).map_err(|_| {
                    UnitsError::Refused(format!("{} counts too many units", task_type.name))
                }),
                value => Err(UnitsError::Refused(format!(
                    "the units of {} are counted by the setting {}, which is {}",
                    task_type.name,
                    repr_str(setting),
                    value.map_or_else(|| "None".to_owned(), |v| repr(&v))
                ))),
            };
        }
        let serve = task_type.implementations.iter().find_map(|i| match i {
            Implementation::Serve { argv, ops, .. } if ops.iter().any(|o| o == "count_units") => {
                Some(argv.clone())
            }
            Implementation::Python {
                count_units: Some(CountUnits::Reference(_)),
                ..
            } => self.python.as_ref().map(|p| {
                vec![
                    p.clone(),
                    "-m".into(),
                    "simrun.unit_serve".into(),
                    task_type.name.clone(),
                ]
            }),
            _ => None,
        });
        if let Some(argv) = serve {
            return self.count_served(&task_type.name, &argv, &settings);
        }
        if let Some(CountUnits::Argv(argv)) = counts {
            return count_by_command(argv, &settings);
        }
        // a type of Rust or WebAssembly only counts its units in an instance of its
        // carrier, as the harness does before its ledger
        if let Some(implementation) = task_type.implementations.iter().find(|i| {
            matches!(
                i,
                Implementation::Native { .. } | Implementation::Wasm { .. }
            ) && i.ops().contains(&"count_units")
        }) {
            let dir = self
                .entries
                .get(&task_type.name)
                .and_then(|e| e.dir.as_deref());
            return count_in_carrier(task_type, implementation, dir, &settings);
        }
        Err(UnitsError::Refused(format!(
            "{} counts no units",
            task_type.name
        )))
    }

    fn count_served(
        &self,
        name: &str,
        argv: &[String],
        settings: &Value,
    ) -> Result<i64, UnitsError> {
        let request = serde_json::json!({"op": "count_units", "settings": settings.to_json()});
        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // a process which ended (or broke) is started again once
        let mut answer = None;
        for _ in 0..2 {
            if !counters.contains_key(name) {
                let counter = Counter::start(argv, self.cwd.as_deref())
                    .map_err(|e| UnitsError::Failed(format!("{}: {e}", argv.join(" "))))?;
                counters.insert(name.to_owned(), counter);
            }
            let counter = counters.get_mut(name).expect("started above");
            match counter.call(&request) {
                Ok(value) => {
                    answer = Some(value);
                    break;
                }
                Err(_) => {
                    counters.remove(name);
                }
            }
        }
        let answer = answer
            .ok_or_else(|| UnitsError::Failed(format!("{}: the process ended", argv.join(" "))))?;
        if let Some(units) = answer.get("ok") {
            return units
                .as_i64()
                .ok_or_else(|| UnitsError::Failed(format!("count_units answered {units}")));
        }
        let message = answer
            .pointer("/error/message")
            .and_then(Json::as_str)
            .unwrap_or("no answer")
            .to_owned();
        match message.strip_prefix("UnitsError: ") {
            Some(refusal) => Err(UnitsError::Refused(refusal.to_owned())),
            None => Err(UnitsError::Failed(message)),
        }
    }
}

/// The units of a native or wasm implementation, counted by `count_units` in an
/// instance on directories of a temporary task.
fn count_in_carrier(
    manifest: &Manifest,
    implementation: &Implementation,
    manifest_dir: Option<&Path>,
    settings: &Value,
) -> Result<i64, UnitsError> {
    let failed = |m: &dyn std::fmt::Display| UnitsError::Failed(format!("count_units: {m}"));
    let task = tempfile::tempdir().map_err(|e| failed(&e))?;
    let dirs = Dirs {
        out: task.path().join("out"),
        inputs: BTreeMap::new(),
        scratch: task.path().join("scratch"),
        task: task.path().to_path_buf(),
    };
    for dir in [&dirs.out, &dirs.scratch] {
        std::fs::create_dir_all(dir).map_err(|e| failed(&e))?;
    }
    let host = Host {
        dirs,
        settings_file: task.path().join("settings.json"),
        progress: carrier::no_progress(),
        interrupter: Interrupter::new(),
        env: BTreeMap::new(),
        memory_limit: None,
        // a python type is planned and counted by `simrun.unit_serve` itself
        python: String::new(),
    };
    let carrier =
        harness::carrier(manifest, implementation, manifest_dir, host).map_err(|e| failed(&e.0))?;
    let mut instance = carrier.instance(0).map_err(|e| failed(&e))?;
    let request = Request::CountUnits {
        settings: settings.to_json(),
    };
    let answer = carrier::call(&mut *instance, &request, &Services::builtin())
        .and_then(|v| carrier::count(&v));
    match answer {
        Ok(units) => i64::try_from(units)
            .map_err(|_| UnitsError::Refused(format!("{} counts too many units", manifest.name))),
        Err(CallError::Unit(error)) if error.kind == ErrorKind::Settings => {
            Err(UnitsError::Refused(error.message))
        }
        Err(error) => Err(failed(&error)),
    }
}

fn count_by_command(argv: &[String], settings: &Value) -> Result<i64, UnitsError> {
    let failed = |m: &dyn std::fmt::Display| UnitsError::Failed(format!("count_units: {m}"));
    let file = tempfile_path();
    std::fs::write(&file, settings.to_json().to_string()).map_err(|e| failed(&e))?;
    let expanded: Vec<String> = argv
        .iter()
        .map(|a| a.replace("{settings}", &file.to_string_lossy()))
        .collect();
    let output = Command::new(&expanded[0]).args(&expanded[1..]).output();
    let _ = std::fs::remove_file(&file);
    let output = output.map_err(|e| failed(&e))?;
    if !output.status.success() {
        return Err(failed(&String::from_utf8_lossy(&output.stderr).trim()));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|e| failed(&e))
}

fn tempfile_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        ".simrun-settings-{}.json",
        crate::random::token_hex(8)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use simrun_core::workflow::Workflow;

    fn task(json: &Json) -> TaskSpec {
        let workflow =
            Workflow::from_json(&serde_json::json!({"name": "w", "tasks": [json]})).unwrap();
        workflow.tasks[0].clone()
    }

    #[test]
    fn the_builtin_manifests_are_served_as_written() {
        let types = TaskTypes::builtin();
        let names: Vec<&str> = types
            .manifests()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["command", "demo.squares"]);
        let golden: Json = serde_json::from_str(BUILTIN[1]).unwrap();
        assert_eq!(types.manifests()[1], &golden);
    }

    #[test]
    fn units_by_a_setting() {
        let types = TaskTypes::builtin();
        assert_eq!(
            types.units(&task(&serde_json::json!(
                {"id": "s", "type": "demo.squares", "settings": {"n": 7}}
            ))),
            Ok(7)
        );
    }

    #[test]
    fn units_of_a_native_type_in_its_carrier() {
        // demo.squares of Rust only: no setting names its units
        let mut source: Json = serde_json::from_str(BUILTIN[1]).unwrap();
        source["name"] = "test.native-squares".into();
        source["implementations"] = serde_json::json!([
            {"kind": "native", "entry": "demo.squares", "ops": ["count_units", "setup", "unit", "merge"]}
        ]);
        let mut types = TaskTypes::builtin();
        types.add_manifest(source).unwrap();
        assert_eq!(
            types.units(&task(&serde_json::json!(
                {"id": "s", "type": "test.native-squares", "settings": {"n": 9}}
            ))),
            Ok(9)
        );
    }

    #[test]
    fn units_by_a_served_process() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("serve.sh");
        std::fs::write(&script, "#!/bin/sh\nwhile read line; do echo '{\"progress\": {}}'; case \"$line\" in *'\"n\": 4'*|*'\"n\":4'*) echo '{\"error\": {\"kind\": \"failed\", \"message\": \"UnitsError: no units\"}}';; *) echo '{\"ok\": 5}';; esac; done\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut types = TaskTypes::builtin();
        let mut manifest: Json = serde_json::from_str(BUILTIN[1]).unwrap();
        manifest["name"] = "x.served".into();
        manifest["implementations"] = serde_json::json!([
            {"kind": "serve", "argv": [script.to_string_lossy()], "ops": ["count_units", "unit", "merge"]}
        ]);
        types.add_manifest(manifest).unwrap();
        let of = |n: i64| {
            types.units(&task(&serde_json::json!(
                {"id": "s", "type": "x.served", "settings": {"n": n}}
            )))
        };
        assert_eq!(of(3), Ok(5));
        assert_eq!(of(3), Ok(5));
        assert_eq!(of(4), Err(UnitsError::Refused("no units".to_owned())));
    }

    #[test]
    fn the_dirs_of_the_manifests() {
        let dirs = manifest_dirs(Some("/a:/b"), Some("/venv"), Some("/venv/bin/python"));
        assert_eq!(
            dirs,
            [
                PathBuf::from("/a"),
                PathBuf::from("/b"),
                PathBuf::from("/venv/share/simrun/task-types")
            ]
        );
    }
}
