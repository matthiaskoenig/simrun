//! The local service of a project directory as a client finds and starts it,
//! the client side of `simrun.local`: `.simrun/service.json` names the running
//! service, whose instance is checked before its token is sent; `ensure_local`
//! starts one in the background under a lock when none runs, and restarts one of
//! another environment when it is idle; `stop_local` stops it. The service
//! itself is `simrun-service::local` (or the python one, `simrun serve --local`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use simrun_core::pyfmt::repr_float;

use crate::random::token_hex;

/// The directory of the local service in a project directory.
pub const LOCAL_DIR: &str = ".simrun";
/// The file of the running service.
pub const SERVICE_FILE: &str = "service.json";
/// The log of a service in the background.
pub const LOG_FILE: &str = "service.log";
/// The lock of a start in the background.
pub const START_LOCK: &str = "start.lock";
/// The lock a service holds while it runs.
pub const SERVICE_LOCK: &str = "service.lock";
/// The address the service listens on.
pub const HOST: &str = "127.0.0.1";
/// Seconds without a request and without a live run after which a service in
/// the background exits.
pub const IDLE_EXIT_S: f64 = 1800.0;
/// The route which answers the instance of the local service, without a token.
pub const INSTANCE_PATH: &str = "/local/instance";
/// The route which stops the local service, with the token of the user.
pub const STOP_PATH: &str = "/local/stop";
/// The exit code of `serve` when the service of the directory runs already.
pub const EXIT_RUNNING: i32 = 3;
/// The grace of the processes of a run after SIGTERM, `simrun.worker.GRACE_S`.
pub const GRACE_S: f64 = 60.0;

/// A running local service, as its `service.json` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalService {
    /// A random value of this start of the service.
    pub instance: String,
    /// The process of the service.
    pub pid: u32,
    /// The port on `127.0.0.1`.
    pub port: u16,
    /// The bearer token of the user.
    pub token: String,
    /// The URL of the API, `http://127.0.0.1:<port>`.
    pub url: String,
    /// The interpreter of the service.
    #[serde(default)]
    pub python: String,
    /// The version of simrun of the service.
    #[serde(default)]
    pub version: String,
    /// The hash of the task types the service found.
    #[serde(default)]
    pub types: String,
    /// Whether it was started in the background, which exits when idle.
    #[serde(default)]
    pub background: bool,
}

/// The environment a service records in `service.json`: the python, the version
/// of simrun and the hash of the task types of the command which started it
/// (`simrun.local.environment()`), so a command of another environment restarts
/// a service in the background.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    /// The interpreter.
    #[serde(default)]
    pub python: String,
    /// The version of simrun.
    #[serde(default)]
    pub version: String,
    /// The hash of the task types.
    #[serde(default)]
    pub types: String,
}

/// The variable which picks the local service, `python` or `rust`.
pub const LOCAL_SERVICE_ENV: &str = "SIMRUN_LOCAL_SERVICE";
/// The variable of the directory of the Rust binaries.
pub const HARNESS_BIN_ENV: &str = "SIMRUN_HARNESS_BIN";
/// The binary of the Rust local service.
pub const RUST_SERVICE: &str = "simrun-local";
/// Seconds beyond the grace of the processes a stop waits for the end.
pub const STOP_MARGIN_S: f64 = 30.0;
/// Seconds a started service has to answer.
pub const START_TIMEOUT_S: f64 = 10.0;
/// The variable with what the python which started the command knows of its
/// installation, `{"environment": ..., "web": ...}` (`python -m simrun.entry
/// environment`), so the command does not start a python to ask.
pub const INSTALLATION_ENV: &str = "SIMRUN_INSTALLATION";

impl Environment {
    /// The text `json.dumps(environment())` writes, the argument of the service.
    pub fn to_python_json(&self) -> String {
        simrun_core::pyjson::dumps(&json!({
            "python": self.python,
            "version": self.version,
            "types": self.types,
        }))
    }
}

/// What a command knows of its installation: the python of its python plugins
/// and of a python service, the environment a service records, the built web
/// app and the directory of the Rust binaries.
#[derive(Debug, Clone, Default)]
pub struct Installation {
    /// The python, None without one.
    pub python: Option<String>,
    /// The environment of the command, `simrun.local.environment()`.
    pub environment: Environment,
    /// The built web app, `simrun.local.web_dir()`.
    pub web: Option<PathBuf>,
    /// The directory of the Rust binaries (`simrun-local`), from
    /// `SIMRUN_HARNESS_BIN`, else the one of the command.
    pub bin: Option<PathBuf>,
}

impl Installation {
    /// The installation of a command of the binaries in `bin` of the version
    /// `version`: `SIMRUN_INSTALLATION` when the python entry point set it, else
    /// what `python -m simrun.entry environment` answers, else the version and no
    /// python.
    pub fn find(python: Option<String>, version: &str, bin: Option<PathBuf>) -> Self {
        let bin = std::env::var_os(HARNESS_BIN_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or(bin);
        let from = |text: &str| -> Option<(Environment, Option<PathBuf>)> {
            let value: Json = serde_json::from_str(text).ok()?;
            let environment = serde_json::from_value(value.get("environment")?.clone()).ok()?;
            let web = value.get("web").and_then(Json::as_str).map(PathBuf::from);
            Some((environment, web))
        };
        let given = std::env::var(INSTALLATION_ENV).ok().and_then(|t| from(&t));
        let asked = || {
            let python = python.as_deref()?;
            let output = Command::new(python)
                .args(["-m", "simrun.entry", "environment"])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            output.status.success().then_some(())?;
            from(&String::from_utf8_lossy(&output.stdout))
        };
        let (environment, web) = given.or_else(asked).unwrap_or_else(|| {
            let environment = Environment {
                python: python.clone().unwrap_or_default(),
                version: version.to_owned(),
                types: String::new(),
            };
            (environment, None)
        });
        Self {
            python,
            environment,
            web,
            bin,
        }
    }
}

/// `.simrun/` of a project directory, created with a `.gitignore` of everything.
///
/// # Errors
///
/// The directory cannot be created.
pub fn local_dir(root: &Path) -> std::io::Result<PathBuf> {
    let directory = absolute(root).join(LOCAL_DIR);
    std::fs::create_dir_all(&directory)?;
    let ignore = directory.join(".gitignore");
    if !ignore.is_file() {
        write_private(&ignore, "*\n", 0o644)?;
    }
    Ok(directory)
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Write a file atomically with `mode`, replacing an older one.
fn write_private(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.{}", std::process::id(), token_hex(4)));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)?;
        file.write_all(text.as_bytes())?;
        std::fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The service `.simrun/service.json` names, None without a readable file or
/// with a URL which is not the one of its port on `127.0.0.1`.
pub fn read_service(root: &Path) -> Option<LocalService> {
    let text = std::fs::read_to_string(absolute(root).join(LOCAL_DIR).join(SERVICE_FILE)).ok()?;
    let service: LocalService = serde_json::from_str(&text).ok()?;
    (service.url == format!("http://{HOST}:{}", service.port)).then_some(service)
}

fn agent(timeout: f64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs_f64(timeout)))
        .proxy(None)
        .build()
        .new_agent()
}

/// Whether the service of the file runs and `GET /me` answers. The token goes
/// only to a server which answers the instance of the file: a pid reused by
/// another process or a port bound by another program never gets it.
pub fn answers(service: &LocalService) -> bool {
    let Ok(pid) = i32::try_from(service.pid) else {
        return false;
    };
    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
        return false; // gone, or a process of another user
    }
    let http = agent(2.0);
    let instance = http.get(format!("{}{INSTANCE_PATH}", service.url)).call();
    let Ok(mut instance) = instance else {
        return false;
    };
    if instance.status().as_u16() != 200 {
        return false;
    }
    let Ok(text) = instance.body_mut().read_to_vec() else {
        return false;
    };
    if !constant_time_eq(&text, service.instance.as_bytes()) {
        return false;
    }
    http.get(format!("{}/me", service.url))
        .header("Authorization", format!("Bearer {}", service.token))
        .call()
        .is_ok_and(|r| r.status().as_u16() == 200)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The service of a directory which runs and answers.
pub fn running(root: &Path) -> Option<LocalService> {
    read_service(root).filter(answers)
}

/// How the environment of a service differs from `own`.
pub fn differences(service: &LocalService, own: &Environment) -> Vec<String> {
    let or_unknown = |v: &str| {
        if v.is_empty() {
            "?".to_owned()
        } else {
            v.to_owned()
        }
    };
    let mut found = Vec::new();
    if service.python != own.python {
        found.push(format!(
            "python {} (not {})",
            or_unknown(&service.python),
            own.python
        ));
    }
    if service.version != own.version {
        found.push(format!(
            "simrun {} (not {})",
            or_unknown(&service.version),
            own.version
        ));
    }
    if service.types != own.types {
        found.push("other task types".to_owned());
    }
    found
}

/// The binary of the Rust local service, unless `SIMRUN_LOCAL_SERVICE=python`:
/// the default when it is installed, the python one without it.
///
/// # Errors
///
/// The variable is neither `python` nor `rust`, or the binary is missing
/// although `SIMRUN_LOCAL_SERVICE=rust` or `SIMRUN_HARNESS_BIN` asks for it.
pub fn rust_service(installation: &Installation) -> Result<Option<PathBuf>, String> {
    let which = std::env::var(LOCAL_SERVICE_ENV).unwrap_or_default();
    if which == "python" {
        return Ok(None);
    }
    if !which.is_empty() && which != "rust" {
        return Err(format!(
            "{LOCAL_SERVICE_ENV} is neither python nor rust: {}",
            simrun_core::pyfmt::repr_str(&which)
        ));
    }
    let binary = installation.bin.as_ref().map(|d| d.join(RUST_SERVICE));
    let executable = binary.as_ref().is_some_and(|b| {
        b.metadata()
            .is_ok_and(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0)
    });
    if !executable {
        let asked = std::env::var_os(HARNESS_BIN_ENV).is_some_and(|v| !v.is_empty());
        if which.is_empty() && !asked {
            return Ok(None);
        }
        return Err(format!(
            "the Rust local service has no {RUST_SERVICE} ({LOCAL_SERVICE_ENV}={which}, \
             {HARNESS_BIN_ENV}={}, the binaries: {}); {LOCAL_SERVICE_ENV}=python runs the \
             python service",
            std::env::var(HARNESS_BIN_ENV).unwrap_or_else(|_| "None".to_owned()),
            installation
                .bin
                .as_ref()
                .map_or_else(|| "None".to_owned(), |b| b.display().to_string())
        ));
    }
    Ok(binary)
}

/// The command line of the Rust local service of a project directory, with the
/// python of the installation, the environment `service.json` records and the
/// built web app.
pub fn rust_service_argv(
    binary: &Path,
    root: &Path,
    port: u16,
    idle_exit_s: Option<f64>,
    installation: &Installation,
) -> Vec<String> {
    let mut argv = vec![
        binary.display().to_string(),
        "serve".into(),
        "--root".into(),
        absolute(root).display().to_string(),
        "--port".into(),
        port.to_string(),
    ];
    if let Some(python) = &installation.python {
        argv.extend(["--python".into(), python.clone()]);
    }
    argv.extend([
        "--environment".into(),
        installation.environment.to_python_json(),
    ]);
    if let Some(idle) = idle_exit_s {
        argv.extend(["--idle-exit".into(), repr_float(idle)]);
    }
    if let Some(web) = &installation.web {
        argv.extend(["--web".into(), web.display().to_string()]);
    }
    argv
}

/// Start the service of `directory.parent` detached, its output to the log.
fn spawn(directory: &Path, installation: &Installation) -> Result<std::process::Child, String> {
    let root = directory.parent().unwrap_or(directory);
    let argv = match rust_service(installation)? {
        Some(binary) => rust_service_argv(&binary, root, 0, Some(IDLE_EXIT_S), installation),
        None => {
            let python = installation.python.clone().ok_or_else(|| {
                format!("the local service needs python or the binary {RUST_SERVICE}")
            })?;
            vec![
                python,
                "-m".into(),
                "simrun".into(),
                "serve".into(),
                "--local".into(),
                "--idle-exit".into(),
                repr_float(IDLE_EXIT_S),
            ]
        }
    };
    let failed = |e: std::io::Error| crate::py_os_error(&e, None);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(LOG_FILE))
        .map_err(failed)?;
    let err = log.try_clone().map_err(failed)?;
    Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        // a group of its own: a Ctrl-C of the command does not reach it
        .process_group(0)
        .spawn()
        .map_err(|e| crate::py_os_error(&e, Some(&argv[0])))
}

fn lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Whether a service holds the lock of the directory.
fn held(directory: &Path) -> bool {
    let Ok(file) = lock_file(&directory.join(SERVICE_LOCK)) else {
        return false;
    };
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => {
            drop(lock);
            false
        }
        Err(_) => true,
    }
}

fn log_tail(directory: &Path, lines: usize) -> String {
    let Ok(bytes) = std::fs::read(directory.join(LOG_FILE)) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.split_inclusive('\n').collect();
    all[all.len().saturating_sub(lines)..].concat()
}

/// Whether a process runs, a zombie not counted.
#[cfg(target_os = "macos")]
pub fn pid_alive(pid: u32) -> bool {
    simrun_exec::darwin::alive(pid)
}

/// Whether a process runs, a zombie not counted.
#[cfg(target_os = "linux")]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z")
}

/// Why a service was not stopped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopError {
    /// With `idle`, the service has a live run or an open request.
    #[error("{0}")]
    Busy(String),
    /// The service refused to stop or did not end in time.
    #[error("{0}")]
    Failed(String),
}

/// Stop the local service of a project directory and wait for its end, which
/// cancels its runs; the service which was stopped, None when none runs.
///
/// # Errors
///
/// See [`StopError`].
pub fn stop_local(
    root: &Path,
    idle: bool,
    stopping: Option<&dyn Fn(&LocalService)>,
    timeout_s: f64,
) -> Result<Option<LocalService>, StopError> {
    let Some(found) = running(root) else {
        return Ok(None);
    };
    let mut request = agent(10.0)
        .post(format!("{}{STOP_PATH}", found.url))
        .header("Authorization", format!("Bearer {}", found.token));
    if idle {
        request = request.query("idle", "1");
    }
    // an error: it ended meanwhile, or it is ending
    if let Ok(mut response) = request.send_empty() {
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().unwrap_or_default();
        if status == 409 {
            return Err(StopError::Busy(text));
        }
        if status != 200 {
            return Err(StopError::Failed(format!(
                "the local service of {} did not stop: {status} {text}",
                root.display()
            )));
        }
    }
    if let Some(stopping) = stopping {
        stopping(&found);
    }
    let directory = local_dir(root).map_err(|e| StopError::Failed(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s);
    while held(&directory) || pid_alive(found.pid) {
        if Instant::now() >= deadline {
            return Err(StopError::Failed(format!(
                "the local service of {} (pid {}) did not end within {timeout_s:.0} s",
                root.display(),
                found.pid
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(found))
}

/// The local service of a project directory, started in the background if none
/// runs, `ensure_local`. The start runs under an exclusive lock of
/// `.simrun/start.lock`, so concurrent calls start one service; a start refused
/// while an old service still ends is repeated once it has ended. A service
/// whose environment differs from the one of this command and which runs in
/// the background without a live run and an open request is restarted; else it
/// is used with a warning.
///
/// # Errors
///
/// The service did not start in time or exited; the message has the end of
/// `.simrun/service.log`.
pub fn ensure_local(
    root: &Path,
    installation: &Installation,
    timeout_s: f64,
    warn: &dyn Fn(&str),
) -> Result<LocalService, String> {
    if let Some(found) = running(root) {
        let differences = differences(&found, &installation.environment);
        if differences.is_empty() {
            return Ok(found);
        }
        let what = differences.join(", ");
        if !found.background {
            warn(&format!(
                "the local service of {} (pid {}) runs in the foreground with {what}: restart \
                 it to use this environment",
                root.display(),
                found.pid
            ));
            return Ok(found);
        }
        match stop_local(root, true, None, GRACE_S + STOP_MARGIN_S) {
            Err(StopError::Busy(_)) => {
                warn(&format!(
                    "the local service of {} (pid {}) runs with {what} and is busy, so it keeps \
                     running; `simrun serve --local --stop` stops it",
                    root.display(),
                    found.pid
                ));
                return Ok(found);
            }
            Err(StopError::Failed(message)) => return Err(message),
            Ok(_) => log::info!(
                "the local service of {} ran with {what}: restarted",
                root.display()
            ),
        }
    }
    let directory = local_dir(root).map_err(|e| e.to_string())?;
    let lock = lock_file(&directory.join(START_LOCK)).map_err(|e| e.to_string())?;
    let _lock = Flock::lock(lock, FlockArg::LockExclusive).map_err(|(_, e)| e.to_string())?;
    if let Some(found) = running(root) {
        return Ok(found);
    }
    let mut process = spawn(&directory, installation)?;
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s);
    while Instant::now() < deadline {
        if let Some(found) = running(root) {
            reap(process);
            return Ok(found);
        }
        // while a service holds the lock it starts or ends: wait for either
        if let Ok(Some(status)) = process.try_wait()
            && !held(&directory)
        {
            let code = status.code().unwrap_or(-1);
            if code != EXIT_RUNNING {
                return Err(format!(
                    "the local service of {} exited with {code}:\n{}",
                    root.display(),
                    log_tail(&directory, 20)
                ));
            }
            // refused by a service which has ended
            process = spawn(&directory, installation)?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if matches!(process.try_wait(), Ok(None)) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(process.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
    reap(process);
    Err(format!(
        "the local service of {} did not start within {} s:\n{}",
        root.display(),
        repr_float(timeout_s),
        log_tail(&directory, 20)
    ))
}

/// Reap a started service when it ends, so no zombie of a long-lived command
/// passes for alive.
fn reap(mut process: std::process::Child) {
    std::thread::spawn(move || {
        let _ = process.wait();
    });
}
