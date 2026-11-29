//! `simrun-local`: the local service of a project directory, the Rust
//! implementation of `simrun serve --local`.
//!
//! `simrun-local serve --root <dir> [--port <port>] [--idle-exit <seconds>]
//! [--python <python>] [--environment <json>] [--web <dir>]` runs the service of
//! `<dir>/.simrun/` until it is stopped (SIGTERM, SIGINT, SIGHUP, `/local/stop`)
//! or, with `--idle-exit`, idle; it prints its address once it listens and exits
//! with 3 when the service of the directory runs already. The python command
//! starts it unless `SIMRUN_LOCAL_SERVICE=python` (`docs/local.md`): `--python` is
//! the interpreter of its python task types and tasks, `--environment` the
//! environment it records in `service.json` (`simrun.local.environment()`), and
//! `--web` the built web app.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use simrun_service::local::{
    self, EXIT_RUNNING, LOCAL_DIR, LocalError, LocalOptions, SERVICE_FILE,
};

#[derive(Parser)]
#[command(
    name = "simrun-local",
    about = "The local service of a project directory"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the local service of a project directory until stopped.
    Serve {
        /// The project directory, where `.simrun/` is.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// The port on 127.0.0.1, a free one by default.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Exit after this many seconds without a request and without a live run.
        #[arg(long = "idle-exit", value_name = "SECONDS")]
        idle_exit: Option<f64>,
        /// The python of the python task types and of the tasks.
        #[arg(long)]
        python: Option<String>,
        /// The environment `service.json` records, `{"python", "version", "types"}`.
        #[arg(long)]
        environment: Option<String>,
        /// The built web app, served at `/ui/`.
        #[arg(long)]
        web: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    simrun_service::log_lines::install();
    let Command::Serve {
        root,
        port,
        idle_exit,
        python,
        environment,
        web,
    } = Cli::parse().command;
    let environment = match environment.as_deref().map(local::parse_environment) {
        Some(Ok(environment)) => environment,
        Some(Err(error)) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
        None => local::Environment {
            python: python.clone().unwrap_or_default(),
            ..local::Environment::default()
        },
    };
    let options = LocalOptions {
        root,
        port,
        idle_exit_s: idle_exit,
        python: python.clone(),
        environment,
        web: web.clone(),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let make = |settings: &simrun_service::settings::ServiceSettings,
                directory: &std::path::Path,
                types: &simrun_service::task_types::TaskTypes| {
        simrun_service::wiring::local_engine(settings, directory, python.as_deref(), types)
    };
    let ready = |service: &local::LocalService| {
        println!(
            "simrun at {}/ui/ (token in {LOCAL_DIR}/{SERVICE_FILE})",
            service.url
        );
        let _ = std::io::stdout().flush();
        if web.is_none() {
            eprintln!("the web app is not built in this installation");
        }
    };
    let notify = |message: &str| eprintln!("{message}");
    let outcome = runtime.block_on(local::serve_local(options, make, ready, notify));
    // the threads of the blocking pool (a long poll, a stream) do not hold the end
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(LocalError::Running(message)) => {
            eprintln!("{message}");
            ExitCode::from(EXIT_RUNNING as u8)
        }
        Err(LocalError::Failed(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
