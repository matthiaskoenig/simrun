//! The local service of a project: the service with the local backend in
//! `.simrun/`, `simrun.local` of the python implementation.
//!
//! `.simrun/` of a project directory holds the store, the index, the token of the
//! user and, while the service runs, `service.json` (instance, pid, port, token,
//! url, the environment it runs with and whether it runs in the background). The
//! service listens on `127.0.0.1` only; `/local/instance` answers the instance of
//! this start without a token (a client checks it before it sends the token),
//! `/local/stop` stops it with the token of the user (with `?idle=1` only when no
//! run is live and no other request is open). A request counts as activity from
//! its start to its end (an open event stream is activity), the files of the web
//! app do not; a service started with an idle exit exits after that long without
//! a request and without a live run. Its end (SIGTERM, SIGINT, SIGHUP, a stop or
//! the idle exit) gives the open requests [`GRACEFUL_SHUTDOWN_S`], then cancels
//! the runs of the backend, waits for their processes and records them; a
//! service which starts kills the processes one which died left behind.
//!
//! The files are the ones the python local service writes, so the python client
//! (`simrun.local.ensure_local`, `read_service`, `stop_local`) finds, checks,
//! uses and stops either service.

use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use simrun_core::config::ClusterConfig;
use simrun_core::value::{Map, Value};

use crate::api::{self, Service, plain};
use crate::auth::{IdentityKind, constant_time_eq, load_tokens};
use crate::engine::Engine;
use crate::random::{token_hex, token_urlsafe};
use crate::settings::ServiceSettings;
use crate::task_types::TaskTypes;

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
/// Seconds the open requests, e.g. event streams, have at the end of the service.
pub const GRACEFUL_SHUTDOWN_S: f64 = 5.0;
/// The route which answers the instance of the local service, without a token.
pub const INSTANCE_PATH: &str = "/local/instance";
/// The route which stops the local service, with the token of the user.
pub const STOP_PATH: &str = "/local/stop";
/// The exit code of `serve` when the service of the directory runs already.
pub const EXIT_RUNNING: i32 = 3;
/// The grace of the processes of a run after SIGTERM, `simrun.worker.GRACE_S`.
pub const GRACE_S: f64 = 60.0;
const CHECK_S: f64 = 0.25;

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

/// Why a local service does not run.
#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    /// The local service of the directory runs already.
    #[error("{0}")]
    Running(String),
    /// Anything else, e.g. a port which cannot be bound.
    #[error("{0}")]
    Failed(String),
}

impl From<std::io::Error> for LocalError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// The user, as `getpass.getuser()` finds them: `LOGNAME`, `USER`, `LNAME`,
/// `USERNAME`, then the password database.
///
/// # Panics
///
/// Without `/proc/self`, which Linux has.
pub fn user() -> String {
    for name in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(value) = std::env::var(name)
            && !value.is_empty()
        {
            return value;
        }
    }
    // the password database without libc: the entry of the uid of this process
    let uid = std::os::unix::fs::MetadataExt::uid(
        &std::fs::metadata("/proc/self").expect("/proc/self exists"),
    );
    std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                (fields.len() > 2 && fields[2] == uid.to_string()).then(|| fields[0].to_owned())
            })
        })
        .unwrap_or_else(|| uid.to_string())
}

/// Write a file atomically with `mode`, replacing an older one.
pub fn write_private(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.{}", std::process::id(), token_hex(4)));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Create a private file unless it exists; of two concurrent calls one wins.
fn create_once(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.{}", std::process::id(), token_hex(4)));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        match std::fs::hard_link(&tmp, path) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// `.simrun/` of a project directory, created with a `.gitignore` of everything.
pub fn local_dir(root: &Path) -> std::io::Result<PathBuf> {
    let directory = std::path::absolute(root)?.join(LOCAL_DIR);
    std::fs::create_dir_all(&directory)?;
    let ignore = directory.join(".gitignore");
    if !ignore.is_file() {
        write_private(&ignore, "*\n", 0o644)?;
    }
    Ok(directory)
}

/// The tokens file of a new local service: a random token of the user, a person,
/// as `yaml.safe_dump` writes it.
fn tokens_text(user: &str) -> String {
    let mut identity = Map::new();
    identity.insert_str("kind", Value::Str("person".to_owned()));
    identity.insert_str("name", Value::Str(user.to_owned()));
    let mut tokens = Map::new();
    tokens.insert_str(&token_urlsafe(32), Value::Map(identity));
    simrun_core::yaml::dump(&Value::Map(tokens))
}

/// The settings of the local service of a project directory: the store, the
/// index and the tokens in `.simrun/`, the tokens generated once.
pub fn local_settings(root: &Path) -> std::io::Result<ServiceSettings> {
    let directory = local_dir(root)?;
    let tokens = directory.join("tokens.yaml");
    let user = user();
    if !tokens.is_file() {
        create_once(&tokens, &tokens_text(&user))?;
    }
    // the token runs commands as the user
    std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o600))?;
    let mut settings = ServiceSettings::new(
        directory.join("store"),
        directory.join("simrun.sqlite"),
        tokens,
        &user,
        ClusterConfig::with_registry("local"),
    );
    settings.poll_s = 0.5;
    Ok(settings)
}

/// The token of the owner, the person of the user, in the tokens of the settings.
pub fn user_token(settings: &ServiceSettings) -> Result<String, LocalError> {
    let tokens = load_tokens(&settings.tokens).map_err(|e| LocalError::Failed(e.0))?;
    tokens
        .into_iter()
        .find(|(_, i)| i.kind == IdentityKind::Person && i.name == settings.owner)
        .map(|(t, _)| t)
        .ok_or_else(|| {
            LocalError::Failed(format!(
                "{} has no token of {}",
                settings.tokens.display(),
                settings.owner
            ))
        })
}

/// The service `.simrun/service.json` names; None without a readable file or
/// with a URL which is not the one of its port on `127.0.0.1`.
pub fn read_service(root: &Path) -> Option<LocalService> {
    let path = std::path::absolute(root)
        .ok()?
        .join(LOCAL_DIR)
        .join(SERVICE_FILE);
    let service: LocalService = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (service.url == format!("http://{HOST}:{}", service.port)).then_some(service)
}

/// The text of `service.json` as `json.dumps(dataclasses.asdict(service))`
/// writes it.
///
/// # Panics
///
/// Never: a service is JSON.
pub fn service_text(service: &LocalService) -> String {
    simrun_exec::pyjson::dumps(&serde_json::to_value(service).expect("a service serializes"))
}

/// The activity of the service: the open requests and the end of the last one.
pub struct Activity {
    state: Mutex<(usize, Instant)>,
    instance: String,
    token: String,
    live: Box<dyn Fn() -> bool + Send + Sync>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl std::fmt::Debug for Activity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Activity")
            .field("open", &self.open())
            .finish_non_exhaustive()
    }
}

struct Open(Arc<Activity>);

impl Drop for Open {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 -= 1;
        state.1 = Instant::now();
    }
}

impl Activity {
    /// The activity of a service of an instance and the token of the user;
    /// `live` says whether a run is live.
    pub fn new(
        instance: &str,
        token: &str,
        live: Box<dyn Fn() -> bool + Send + Sync>,
        stop: tokio::sync::watch::Sender<bool>,
    ) -> Self {
        Self {
            state: Mutex::new((0, Instant::now())),
            instance: instance.to_owned(),
            token: token.to_owned(),
            live,
            stop,
        }
    }

    /// The open requests.
    pub fn open(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    /// Seconds since the end of the last request, 0 while one is open.
    pub fn idle_s(&self) -> f64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.0 > 0 {
            0.0
        } else {
            state.1.elapsed().as_secs_f64()
        }
    }

    fn begin(self: &Arc<Self>) -> Open {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 += 1;
        state.1 = Instant::now();
        Open(Arc::clone(self))
    }

    /// Answer `STOP_PATH`: 401 without the token, 405 but for POST, 409 busy.
    async fn stop_route(
        self: &Arc<Self>,
        given: Vec<u8>,
        method: Method,
        query: String,
    ) -> Response {
        let expected = format!("Bearer {}", self.token);
        if self.token.is_empty() || !constant_time_eq(&given, expected.as_bytes()) {
            return plain(StatusCode::UNAUTHORIZED, "a valid bearer token is required");
        }
        if method != Method::POST {
            return plain(StatusCode::METHOD_NOT_ALLOWED, "POST stops the service");
        }
        let idle = query.split('&').any(|p| p == "idle=1");
        if idle {
            let busy = self.open() > 0 || {
                let activity = Arc::clone(self);
                tokio::task::spawn_blocking(move || (activity.live)())
                    .await
                    .unwrap_or(true)
            };
            if busy {
                return plain(
                    StatusCode::CONFLICT,
                    "the service has a live run or an open request",
                );
            }
        }
        let _ = self.stop.send(true);
        plain(StatusCode::OK, "stopping")
    }
}

/// The middleware of the activity: it answers `INSTANCE_PATH` and `STOP_PATH`
/// itself and counts every other request but the web app's from its start to
/// the end of its body.
pub async fn activity_layer(
    State(activity): State<Arc<Activity>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    if path == INSTANCE_PATH {
        return plain(StatusCode::OK, &activity.instance);
    }
    if path == STOP_PATH {
        let given = request
            .headers()
            .get(header::AUTHORIZATION)
            .map(|v| v.as_bytes().to_vec())
            .unwrap_or_default();
        let query = request.uri().query().unwrap_or_default().to_owned();
        let method = request.method().clone();
        return activity.stop_route(given, method, query).await;
    }
    if path == "/ui" || path.starts_with("/ui/") {
        return next.run(request).await;
    }
    let open = activity.begin();
    let response = next.run(request).await;
    let (parts, body) = response.into_parts();
    let stream = body.into_data_stream().map(move |chunk| {
        let _ = &open;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(stream)).into_response()
}

/// How a local service runs.
#[derive(Debug, Clone)]
pub struct LocalOptions {
    /// The project directory.
    pub root: PathBuf,
    /// The port on `127.0.0.1`, 0 for a free one.
    pub port: u16,
    /// Exit after this many seconds without a request and without a live run;
    /// None runs until stopped.
    pub idle_exit_s: Option<f64>,
    /// The interpreter of the python task types and of the tasks.
    pub python: Option<String>,
    /// The environment `service.json` records.
    pub environment: Environment,
    /// The built web app, served at `/ui/`.
    pub web: Option<PathBuf>,
}

/// What a local service runs on: its engine, made once the service holds the
/// lock of the directory, and the processes of runs it killed at the start.
pub struct Started {
    /// The engine.
    pub engine: Arc<dyn Engine>,
    /// The processes of the runs of a service before which were killed.
    pub killed: usize,
}

/// Hold `service.lock` while the service runs; [`LocalError::Running`] if one
/// runs.
fn service_lock(directory: &Path) -> Result<Flock<File>, LocalError> {
    let file = File::options()
        .create(true)
        .append(true)
        .open(directory.join(SERVICE_LOCK))?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|_| {
        let root = directory.parent().unwrap_or(directory);
        let running = read_service(root)
            .map(|s| format!(" (pid {}, {})", s.pid, s.url))
            .unwrap_or_default();
        LocalError::Running(format!(
            "the local service of {} runs already{running}",
            root.display()
        ))
    })
}

pub(crate) async fn shutdown_signal(mut stop: tokio::sync::watch::Receiver<bool>) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM can be handled");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT can be handled");
    let mut hup = signal(SignalKind::hangup()).expect("SIGHUP can be handled");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = hup.recv() => {}
        _ = stop.wait_for(|stopped| *stopped) => {}
    }
}

/// Run the controller: recover, then reconcile every `poll_s` seconds or when
/// the backend wakes it, until `running` is false.
pub(crate) fn control(
    engine: &Arc<dyn Engine>,
    poll_s: f64,
    running: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;
    let mut recovered = false;
    while running.load(Ordering::SeqCst) {
        if !recovered {
            match engine.recover() {
                Ok(()) => recovered = true,
                Err(error) => crate::service_log::error(&format!(
                    "the recovery of the controller failed: {error}"
                )),
            }
        }
        if let Err(error) = engine.reconcile() {
            crate::service_log::error(&format!("the reconciliation failed: {error}"));
        }
        if !running.load(Ordering::SeqCst) {
            break;
        }
        engine.wait_for_wake(poll_s);
    }
}

/// Run the local service of a project directory until stopped.
///
/// Writes `.simrun/service.json` once the service listens and removes it at the
/// end; the end cancels every run of the backend and waits for its processes.
/// `make` makes the engine of the task types once the service holds the lock
/// of the directory;
/// `ready` is called once the service listens, `notify` with what the end of the
/// service waits for.
///
/// # Errors
///
/// [`LocalError::Running`] when the service of the directory runs already, else
/// a failure of the start.
pub async fn serve_local(
    options: LocalOptions,
    make: impl FnOnce(&ServiceSettings, &Path, &TaskTypes) -> Result<Started, String>,
    ready: impl FnOnce(&LocalService),
    notify: impl Fn(&str) + Send + Sync + 'static,
) -> Result<(), LocalError> {
    let directory = local_dir(&options.root)?;
    let _lock = service_lock(&directory)?;
    let mut settings = local_settings(&options.root)?;
    settings.web.clone_from(&options.web);
    let token = user_token(&settings)?;
    let types =
        discover_types(options.python.as_deref(), &options.root).map_err(LocalError::Failed)?;
    let started = make(&settings, &directory, &types).map_err(LocalError::Failed)?;
    if started.killed > 0 {
        crate::service_log::warning(&format!(
            "killed {} processes of runs of a service before",
            started.killed
        ));
    }
    let engine = started.engine;
    let service = Arc::new(
        Service::new(settings.clone(), Arc::clone(&engine), Arc::new(types))
            .map_err(LocalError::Failed)?,
    );
    let instance = token_urlsafe(16);
    let (stop_sender, stop_receiver) = tokio::sync::watch::channel(false);
    let live_engine = Arc::clone(&engine);
    let activity = Arc::new(Activity::new(
        &instance,
        &token,
        Box::new(move || live_engine.any_unended().unwrap_or(true)),
        stop_sender.clone(),
    ));
    let listener = std::net::TcpListener::bind((HOST, options.port))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let local = LocalService {
        instance,
        pid: std::process::id(),
        port,
        token,
        url: format!("http://{HOST}:{port}"),
        python: options.environment.python.clone(),
        version: options.environment.version.clone(),
        types: options.environment.types.clone(),
        background: options.idle_exit_s.is_some(),
    };
    let app = api::router(service).layer(axum::middleware::from_fn_with_state(
        Arc::clone(&activity),
        activity_layer,
    ));
    let listener = tokio::net::TcpListener::from_std(listener)?;

    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let controller = {
        let (engine, running) = (Arc::clone(&engine), Arc::clone(&running));
        let poll_s = settings.poll_s;
        std::thread::Builder::new()
            .name("controller".to_owned())
            .spawn(move || control(&engine, poll_s, &running))?
    };

    let path = directory.join(SERVICE_FILE);
    write_private(&path, &service_text(&local), 0o600)?;
    ready(&local);

    let idle = {
        let (activity, engine, stop) = (
            Arc::clone(&activity),
            Arc::clone(&engine),
            stop_sender.clone(),
        );
        let idle_exit_s = options.idle_exit_s;
        tokio::spawn(async move {
            let Some(limit) = idle_exit_s else {
                return;
            };
            loop {
                tokio::time::sleep(Duration::from_secs_f64(CHECK_S)).await;
                if activity.idle_s() < limit {
                    continue;
                }
                let engine = Arc::clone(&engine);
                let unended = tokio::task::spawn_blocking(move || engine.any_unended())
                    .await
                    .unwrap_or(Ok(true));
                match unended {
                    Ok(false) => {
                        crate::service_log::warning(&format!(
                            "idle for {limit} s, the service exits"
                        ));
                        let _ = stop.send(true);
                        return;
                    }
                    Ok(true) => {}
                    Err(error) => {
                        crate::service_log::error(&format!(
                            "reading the live runs failed: {error}"
                        ));
                    }
                }
            }
        })
    };

    let (graceful_sender, graceful_receiver) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = graceful_receiver.await;
    });
    let mut server = std::pin::pin!(server.into_future());
    let notify = Arc::new(notify);
    tokio::select! {
        result = &mut server => {
            result?;
        }
        () = shutdown_signal(stop_receiver) => {
            let open = activity.open();
            if open > 0 {
                notify(&format!(
                    "waiting up to {GRACEFUL_SHUTDOWN_S:.0} s for {open} open requests, e.g. event streams"
                ));
            }
            let _ = graceful_sender.send(());
            // the open event streams end with the grace, as uvicorn ends them
            let _ = tokio::time::timeout(Duration::from_secs_f64(GRACEFUL_SHUTDOWN_S), &mut server).await;
        }
    }
    idle.abort();
    running.store(false, std::sync::atomic::Ordering::SeqCst);
    engine.wake();
    let cleanup = {
        let (engine, notify) = (Arc::clone(&engine), Arc::clone(&notify));
        let (root, local) = (options.root.clone(), local.clone());
        tokio::task::spawn_blocking(move || {
            if read_service(&root).as_ref() == Some(&local) {
                let _ = std::fs::remove_file(&path);
            }
            let running = engine.backend().placements();
            if !running.is_empty() {
                let runs: std::collections::HashSet<&str> =
                    running.iter().map(|p| p.workflow.as_str()).collect();
                notify(&format!(
                    "cancelling {} runs: waiting up to {GRACE_S:.0} s for their {} processes to end",
                    runs.len(),
                    running.len()
                ));
            }
            let _ = controller.join();
            engine.close();
            // the cancelled runs are recorded before the service ends
            if let Err(error) = engine.reconcile() {
                crate::service_log::error(&format!(
                    "recording the runs at the end of the service failed: {error}"
                ));
            }
        })
    };
    cleanup
        .await
        .map_err(|e| LocalError::Failed(e.to_string()))?;
    Ok(())
}

/// The task types of the local service: the built-in types, the manifests of
/// `SIMRUN_TASK_TYPES` and of `share/simrun/task-types/` of the prefixes, and
/// the python plugins of its python.
pub fn discover_types(python: Option<&str>, root: &Path) -> Result<TaskTypes, String> {
    let dirs = crate::task_types::manifest_dirs(
        std::env::var(crate::task_types::TASK_TYPES_ENV)
            .ok()
            .as_deref(),
        std::env::var("VIRTUAL_ENV").ok().as_deref(),
        python,
    );
    TaskTypes::discover(&dirs, python, Some(root))
}

/// The environment of `--environment`, a JSON object.
///
/// # Errors
///
/// The text is no JSON object of strings.
pub fn parse_environment(text: &str) -> Result<Environment, String> {
    let value: Json = serde_json::from_str(text).map_err(|e| format!("--environment: {e}"))?;
    serde_json::from_value(value).map_err(|e| format!("--environment: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_and_tokens_of_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let settings = local_settings(dir.path()).unwrap();
        let directory = dir.path().join(LOCAL_DIR);
        assert_eq!(settings.store, directory.join("store"));
        assert_eq!(settings.db, directory.join("simrun.sqlite"));
        assert_eq!(settings.poll_s, 0.5);
        assert_eq!(settings.cluster.registry, "local");
        assert_eq!(
            std::fs::read_to_string(directory.join(".gitignore")).unwrap(),
            "*\n"
        );
        let text = std::fs::read_to_string(&settings.tokens).unwrap();
        let tokens = load_tokens(&settings.tokens).unwrap();
        assert_eq!(tokens.len(), 1);
        let (token, identity) = tokens.first().unwrap();
        assert_eq!(token.len(), 43);
        assert_eq!(identity.name, user());
        assert!(
            text.ends_with(&format!(":\n  kind: person\n  name: {}\n", user())),
            "{text}"
        );
        std::fs::set_permissions(&settings.tokens, std::fs::Permissions::from_mode(0o644)).unwrap();
        let again = local_settings(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&again.tokens).unwrap(), text);
        assert_eq!(
            std::fs::metadata(&again.tokens)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(user_token(&again).unwrap(), *token);
    }

    #[test]
    fn the_service_file_is_written_as_python_writes_it() {
        let service = LocalService {
            instance: "i".into(),
            pid: 7,
            port: 9,
            token: "t".into(),
            url: "http://127.0.0.1:9".into(),
            python: "/p".into(),
            version: "0.1".into(),
            types: "h".into(),
            background: true,
        };
        assert_eq!(
            service_text(&service),
            r#"{"instance": "i", "pid": 7, "port": 9, "token": "t", "url": "http://127.0.0.1:9", "python": "/p", "version": "0.1", "types": "h", "background": true}"#
        );
        let dir = tempfile::tempdir().unwrap();
        let directory = local_dir(dir.path()).unwrap();
        write_private(
            &directory.join(SERVICE_FILE),
            &service_text(&service),
            0o600,
        )
        .unwrap();
        assert_eq!(read_service(dir.path()), Some(service.clone()));
        let other = LocalService {
            url: "http://127.0.0.1:1".into(),
            ..service
        };
        write_private(&directory.join(SERVICE_FILE), &service_text(&other), 0o600).unwrap();
        assert_eq!(read_service(dir.path()), None);
    }

    #[test]
    fn a_second_service_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let directory = local_dir(dir.path()).unwrap();
        let _held = service_lock(&directory).unwrap();
        let refused = service_lock(&directory).unwrap_err();
        assert!(
            matches!(refused, LocalError::Running(ref m) if m.contains("runs already")),
            "{refused}"
        );
    }
}
