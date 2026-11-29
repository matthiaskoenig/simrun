//! `simrun-serve`: the service of a cluster in Rust, `uvicorn --factory
//! simrun.service.app:serve` of the python service, with the settings of the
//! file `SIMRUN_CONFIG` names and the backend of its setting `backend` (the Argo
//! backend by default, over the service account of the pod or the kubeconfig).

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use simrun_core::backend::Backend;
use simrun_service::cluster;

#[derive(Parser)]
#[command(name = "simrun-serve", about = "The service of simrun on a cluster")]
struct Cli {
    /// The address to listen on.
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    /// The port to listen on.
    #[arg(long, default_value_t = 8000)]
    port: u16,
    /// The python of the python task types (the plugins of the image).
    #[arg(long)]
    python: Option<String>,
}

fn main() -> ExitCode {
    simrun_service::log_lines::install();
    let cli = Cli::parse();
    match serve(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn serve(cli: &Cli) -> Result<(), String> {
    let mut settings = cluster::settings_of_env()?;
    if settings.web.as_ref().is_some_and(|web| !web.is_dir()) {
        settings.web = None;
    }
    let types = cluster::types(cli.python.as_deref())?;
    // made before the runtime of the service: the Argo backend has a runtime of its own
    let backend: Arc<dyn Backend> = match cluster::backend_of(&settings)? {
        "argo" => Arc::new(
            simrun_backend_argo::kube::ArgoBackend::new(settings.cluster.clone())
                .map_err(|e| e.to_string())?,
        ),
        "local" => {
            let scratch = settings
                .store
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join("scratch");
            let mut options = simrun_backend_local::Options::new(&settings.store, scratch);
            options.python = cli.python.as_ref().map(std::path::PathBuf::from);
            Arc::new(simrun_backend_local::LocalBackend::new(options))
        }
        _ => Arc::new(simrun_service::testing::FakeBackend::default()),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let ready = |address: std::net::SocketAddr| {
        println!("simrun at http://{address}/ (backend {})", backend.name());
        let _ = std::io::stdout().flush();
    };
    let outcome = runtime.block_on(cluster::serve(
        settings,
        Arc::clone(&backend),
        types,
        (&cli.host, cli.port),
        ready,
    ));
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    outcome
}
