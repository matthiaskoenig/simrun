//! The service of a cluster, `uvicorn --factory simrun.service.app:serve`: the
//! settings of `SIMRUN_CONFIG`, the HTTP API on a host and port, the controller in
//! a thread of its own, on the backend the caller makes (the Argo backend of
//! `simrun-backend-argo` on a cluster).
//!
//! Its end (SIGTERM, SIGINT, SIGHUP) stops the requests after a grace, the
//! controller and the watch of the backend; the runs of a cluster go on without
//! the service, and the next service takes them up from their records.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use simrun_core::backend::Backend;

use crate::api::{self, Service};
use crate::engine::Engine;
use crate::local::{GRACEFUL_SHUTDOWN_S, control, discover_types, shutdown_signal};
use crate::settings::ServiceSettings;
use crate::task_types::TaskTypes;
use crate::wiring::ControllerEngine;

/// The Argo backend of the setting `backend`, the default.
pub const ARGO_BACKEND: &str = "argo";
/// The local backend of the setting `backend`, the processes of this machine.
pub const LOCAL_BACKEND: &str = "local";
/// The backend in memory of the setting `backend`, which the test of the image of
/// the service uses: workflows which change only when a test says so.
pub const FAKE_BACKEND: &str = "fake";
/// The names of the three backends in the settings of simrun 0.5, the python
/// callables which made them, which the service still reads.
const PYTHON_BACKENDS: [(&str, &str); 3] = [
    ("simrun.service.argo_backend:backend", ARGO_BACKEND),
    ("simrun.service.local_backend:backend", LOCAL_BACKEND),
    ("simrun.testing:FakeBackend", FAKE_BACKEND),
];

/// Which backend the setting `backend` names: `argo` without it.
///
/// # Errors
///
/// Another name.
pub fn backend_of(settings: &ServiceSettings) -> Result<&'static str, String> {
    let named = settings.backend.as_deref().map(|name| {
        PYTHON_BACKENDS
            .iter()
            .find(|(python, _)| *python == name)
            .map_or(name, |(_, backend)| backend)
    });
    match named {
        None | Some(ARGO_BACKEND) => Ok(ARGO_BACKEND),
        Some(LOCAL_BACKEND) => Ok(LOCAL_BACKEND),
        Some(FAKE_BACKEND) => Ok(FAKE_BACKEND),
        Some(other) => Err(format!(
            "the backend {other} of the settings is not one of the service \
             ({ARGO_BACKEND}, {LOCAL_BACKEND}, {FAKE_BACKEND})"
        )),
    }
}

/// The task types of the service: the built-in ones, the manifests of
/// `SIMRUN_TASK_TYPES` and of `share/simrun/task-types/` and the python plugins of
/// `python`.
///
/// # Errors
///
/// A manifest or a plugin cannot be read.
pub fn types(python: Option<&str>) -> Result<TaskTypes, String> {
    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    discover_types(python, &root)
}

/// Run the service until a signal ends it.
///
/// `ready` is called with the address once the service listens.
///
/// # Errors
///
/// The engine cannot be made (the store, the index, the resources), or the
/// address cannot be bound.
pub async fn serve(
    settings: ServiceSettings,
    backend: Arc<dyn Backend>,
    types: TaskTypes,
    address: (&str, u16),
    ready: impl FnOnce(std::net::SocketAddr),
) -> Result<(), String> {
    let engine: Arc<dyn Engine> = ControllerEngine::new(&settings, backend, &types)?;
    let service = Arc::new(Service::new(
        settings.clone(),
        Arc::clone(&engine),
        Arc::new(types),
    )?);
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|e| format!("{}:{}: {e}", address.0, address.1))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let running = Arc::new(AtomicBool::new(true));
    let controller = {
        let (engine, running) = (Arc::clone(&engine), Arc::clone(&running));
        let poll_s = settings.poll_s;
        std::thread::Builder::new()
            .name("controller".to_owned())
            .spawn(move || control(&engine, poll_s, &running))
            .map_err(|e| e.to_string())?
    };
    ready(local);
    let (_stop, stop_receiver) = tokio::sync::watch::channel(false);
    let (graceful_sender, graceful_receiver) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, api::router(service)).with_graceful_shutdown(async move {
        let _ = graceful_receiver.await;
    });
    let mut server = std::pin::pin!(server.into_future());
    tokio::select! {
        result = &mut server => result.map_err(|e| e.to_string())?,
        () = shutdown_signal(stop_receiver) => {
            let _ = graceful_sender.send(());
            // the open event streams end with the grace, as uvicorn ends them
            let _ = tokio::time::timeout(
                Duration::from_secs_f64(GRACEFUL_SHUTDOWN_S),
                &mut server,
            )
            .await;
        }
    }
    running.store(false, Ordering::SeqCst);
    engine.wake();
    tokio::task::spawn_blocking(move || {
        let _ = controller.join();
        engine.close();
    })
    .await
    .map_err(|e| e.to_string())
}

/// The settings of the file `SIMRUN_CONFIG` names.
///
/// # Errors
///
/// The variable is not set, or the file cannot be read.
pub fn settings_of_env() -> Result<ServiceSettings, String> {
    let path = std::env::var_os(crate::settings::CONFIG_ENV)
        .ok_or_else(|| format!("{} is not set", crate::settings::CONFIG_ENV))?;
    ServiceSettings::load(Path::new(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_of_the_settings() {
        let mut settings = ServiceSettings::new(
            "/s".into(),
            "/d".into(),
            "/t".into(),
            "mk",
            simrun_core::config::ClusterConfig::with_registry("r:5000"),
        );
        assert_eq!(backend_of(&settings), Ok("argo"));
        settings.backend = Some(LOCAL_BACKEND.to_owned());
        assert_eq!(backend_of(&settings), Ok("local"));
        // the names of simrun 0.5
        settings.backend = Some("simrun.service.argo_backend:backend".to_owned());
        assert_eq!(backend_of(&settings), Ok("argo"));
        settings.backend = Some("simrun.testing:FakeBackend".to_owned());
        assert_eq!(backend_of(&settings), Ok("fake"));
        settings.backend = Some("my.module:backend".to_owned());
        assert!(
            backend_of(&settings)
                .unwrap_err()
                .contains("my.module:backend")
        );
    }
}
