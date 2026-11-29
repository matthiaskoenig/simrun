//! The host services of the unit ABI: an operation answers an [`Ask`] for a
//! service `<name>/<version>`, the host routes it to the service and tells
//! the answers back.
//!
//! A service is a [`Service`] (native Rust) or a process which answers one
//! JSON line `{"service": ..., "requests": [...]}` with
//! `{"answers": [...]}` or `{"error": {"kind": ..., "message": ...}}`
//! ([`ProcessService`]), declared by a service manifest
//! `{"format": "simrun.service/1", "name": "<name>/<version>", "argv": [...]}`
//! in a directory of `SIMRUN_SERVICES` or in `<prefix>/share/simrun/services/`.
//! Every host provides `simrun.echo/1`, which answers every request with
//! itself (the tests and the conformance kit).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Value as Json, json};
use simrun_unit::{Ask, ErrorKind, UnitError};

use crate::env::{ConfigurationError, Env};

/// The service every host provides.
pub const ECHO: &str = "simrun.echo/1";
/// The format of a service manifest.
pub const SERVICE_FORMAT: &str = "simrun.service/1";

/// A host service.
pub trait Service: Send + Sync {
    /// Answer the requests of an ask, one answer per request in order.
    fn answer(&self, requests: Vec<Json>) -> Result<Vec<Json>, UnitError>;
}

/// `simrun.echo/1`: every request is its answer.
#[derive(Debug, Default, Clone, Copy)]
pub struct Echo;

impl Service for Echo {
    fn answer(&self, requests: Vec<Json>) -> Result<Vec<Json>, UnitError> {
        Ok(requests)
    }
}

/// The services of a host by name.
#[derive(Clone, Default)]
pub struct Services {
    map: BTreeMap<String, Arc<dyn Service>>,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.map.keys()).finish()
    }
}

impl Services {
    /// The services every host has: `simrun.echo/1`.
    pub fn builtin() -> Self {
        let mut services = Self::default();
        services.register(ECHO, Arc::new(Echo));
        services
    }

    /// The built-in services and those of the service manifests of
    /// `SIMRUN_SERVICES` (a path list) and of `share/simrun/services` of the
    /// prefixes; the first of a name wins.
    pub fn discover(env: &Env, prefixes: &[PathBuf]) -> Result<Self, ConfigurationError> {
        let mut services = Self::builtin();
        let mut dirs: Vec<PathBuf> =
            std::env::split_paths(env.get("SIMRUN_SERVICES").unwrap_or("")).collect();
        dirs.extend(prefixes.iter().map(|p| p.join("share/simrun/services")));
        for dir in dirs.iter().filter(|d| d.is_dir()) {
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
                .map_err(|e| ConfigurationError(format!("{}: {e}", dir.display())))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect();
            files.sort();
            for file in files {
                let manifest = read_manifest(&file)?;
                if !services.provides(&manifest.name) {
                    services.register(
                        &manifest.name,
                        Arc::new(ProcessService::new(
                            &manifest.name,
                            manifest.argv,
                            file.parent(),
                        )),
                    );
                }
            }
        }
        Ok(services)
    }

    /// Register a service.
    pub fn register(&mut self, name: &str, service: Arc<dyn Service>) {
        self.map.insert(name.to_owned(), service);
    }

    /// Whether a service is provided.
    pub fn provides(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// The names of the services.
    pub fn names(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    /// The answers to an ask: one per request, or the error the host tells.
    pub fn answer(&self, ask: &Ask) -> Result<Vec<Json>, UnitError> {
        let service = self.map.get(&ask.service).ok_or_else(|| {
            UnitError::new(
                ErrorKind::Unsupported,
                format!("the host provides no service {}", ask.service),
            )
        })?;
        let n = ask.requests.len();
        let answers = service.answer(ask.requests.clone())?;
        if answers.len() != n {
            return Err(UnitError::failed(format!(
                "the service {} answered {} of {n} requests",
                ask.service,
                answers.len()
            )));
        }
        Ok(answers)
    }
}

#[derive(Deserialize)]
struct ServiceManifest {
    format: String,
    name: String,
    argv: Vec<String>,
}

fn read_manifest(file: &Path) -> Result<ServiceManifest, ConfigurationError> {
    let at = |m: String| ConfigurationError(format!("{}: {m}", file.display()));
    let text = std::fs::read_to_string(file).map_err(|e| at(e.to_string()))?;
    let manifest: ServiceManifest = serde_json::from_str(&text).map_err(|e| at(e.to_string()))?;
    if manifest.format != SERVICE_FORMAT {
        return Err(at(format!(
            "the format is {SERVICE_FORMAT}, not {}",
            manifest.format
        )));
    }
    if !simrun_core::manifest::is_service_name(&manifest.name) || manifest.argv.is_empty() {
        return Err(at(
            "a service has a name <name>/<version> and an argv".to_owned()
        ));
    }
    Ok(manifest)
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// A service in a process, started at its first ask, one ask at a time.
pub struct ProcessService {
    name: String,
    argv: Vec<String>,
    dir: Option<PathBuf>,
    running: Mutex<Option<Running>>,
}

impl ProcessService {
    /// A service of an argv, run in `dir` (the directory of its manifest).
    pub fn new(name: &str, argv: Vec<String>, dir: Option<&Path>) -> Self {
        Self {
            name: name.to_owned(),
            argv,
            dir: dir.map(Path::to_path_buf),
            running: Mutex::new(None),
        }
    }

    fn start(&self) -> Result<Running, UnitError> {
        let mut command = Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        let mut child = command.spawn().map_err(|e| {
            UnitError::failed(format!("the service {} cannot start: {e}", self.name))
        })?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        Ok(Running {
            child,
            stdin,
            stdout,
        })
    }
}

impl Service for ProcessService {
    fn answer(&self, requests: Vec<Json>) -> Result<Vec<Json>, UnitError> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if running.is_none() {
            *running = Some(self.start()?);
        }
        let process = running.as_mut().expect("started");
        let failed = |m: String| UnitError::failed(format!("the service {}: {m}", self.name));
        let line = json!({"service": self.name, "requests": requests}).to_string();
        let mut answer = String::new();
        let exchanged = writeln!(process.stdin, "{line}")
            .and_then(|()| process.stdin.flush())
            .and_then(|()| process.stdout.read_line(&mut answer));
        if !matches!(exchanged, Ok(n) if n > 0) {
            let _ = process.child.kill();
            let _ = process.child.wait();
            *running = None;
            return Err(failed("the process ended".to_owned()));
        }
        let value: Json = serde_json::from_str(&answer).map_err(|e| failed(e.to_string()))?;
        if let Some(answers) = value.get("answers").and_then(Json::as_array) {
            return Ok(answers.clone());
        }
        if let Some(error) = value.get("error") {
            return Err(
                serde_json::from_value(error.clone()).unwrap_or_else(|_| failed(error.to_string()))
            );
        }
        Err(failed(format!("no answers: {answer}")))
    }
}

impl Drop for ProcessService {
    fn drop(&mut self) {
        if let Some(mut running) = self.running.lock().ok().and_then(|mut r| r.take()) {
            drop(running.stdin);
            let _ = running.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_and_unknown_services() {
        let services = Services::builtin();
        let ask = Ask {
            service: ECHO.to_owned(),
            requests: vec![json!(1), json!({"a": 2})],
        };
        assert_eq!(services.answer(&ask).unwrap(), ask.requests);
        let unknown = Ask {
            service: "x/1".to_owned(),
            requests: vec![],
        };
        let error = services.answer(&unknown).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported);
    }

    #[test]
    fn a_service_in_a_process() {
        let dir = tempfile::tempdir().unwrap();
        // answers every request with its double, by a shell and jq-free awk
        let script = r#"while read -r line; do echo '{"answers": [2, 4]}'; done"#;
        std::fs::write(
            dir.path().join("double.json"),
            json!({"format": SERVICE_FORMAT, "name": "test.double/1", "argv": ["sh", "-c", script]}).to_string(),
        )
        .unwrap();
        let env = Env::of([("SIMRUN_SERVICES", dir.path().to_str().unwrap())]);
        let services = Services::discover(&env, &[]).unwrap();
        assert_eq!(services.names(), [ECHO, "test.double/1"]);
        let ask = Ask {
            service: "test.double/1".to_owned(),
            requests: vec![json!(1), json!(2)],
        };
        assert_eq!(services.answer(&ask).unwrap(), [json!(2), json!(4)]);
        assert_eq!(services.answer(&ask).unwrap(), [json!(2), json!(4)]);
    }
}
