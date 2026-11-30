//! `simrun-abi`: the conformance kit of the unit ABI `simrun.unit/1`.
//!
//! ```bash
//! simrun-abi check module.wasm --settings '{"n": 5}'            # every check, exit 1 on a failure
//! simrun-abi check module.wasm --settings @settings.json --manifest type.json --input fit=data/fit
//! simrun-abi serve module.wasm                                   # the module as a process of the protocol
//! simrun-abi call module.wasm unit --settings s.json --index 3 --out out   # one operation
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use serde_json::{Value as Json, json};
use simrun_core::manifest::{Format, Manifest};
use simrun_exec::carrier::Dirs;
use simrun_exec::kit;
use simrun_exec::services::{ProcessService, Services};

#[derive(Parser)]
#[command(
    name = "simrun-abi",
    about = "The conformance kit of the unit ABI simrun.unit/1",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args)]
struct Host {
    #[arg(
        long,
        default_value = "{}",
        help = "The settings of a task: JSON, or @<file> of JSON."
    )]
    settings: String,
    #[arg(
        long = "input",
        value_name = "PORT=DIR",
        help = "An input port, <port>=<directory>; repeated."
    )]
    inputs: Vec<String>,
    #[arg(
        long = "service",
        value_name = "NAME=ARGV",
        help = "A host service, <name>/<version>=<argv> (split by white space) of a process which answers JSON lines; repeated. simrun.echo/1 is built in."
    )]
    services: Vec<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Check a module against the ABI; exit 1 when a check fails.
    Check {
        /// The module, a wasm32-wasip1 reactor.
        module: PathBuf,
        #[command(flatten)]
        host: Host,
        /// The manifest of the task type (JSON or TOML) to check the module
        /// and the settings against.
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// The instances of the split run.
        #[arg(long, default_value_t = 3)]
        workers: usize,
        /// Compute at most this many units (the merge is not checked then).
        #[arg(long)]
        max_units: Option<u64>,
        /// Do not interrupt units midway (the check of atomic writes).
        #[arg(long)]
        no_interrupts: bool,
        /// Keep the outputs of the runs in this directory.
        #[arg(long)]
        keep: Option<PathBuf>,
        /// The checks as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Host a module as a process of the protocol (JSON lines on stdio).
    Serve {
        /// The module.
        module: PathBuf,
    },
    /// Run one operation of a module, as a command implementation does.
    Call {
        /// The module.
        module: PathBuf,
        /// The operation: `plan`, `count_units`, `setup`, `unit`, `merge` or `run`.
        op: String,
        #[command(flatten)]
        host: Host,
        /// The index of a unit.
        #[arg(long)]
        index: Option<u64>,
        /// The output directory.
        #[arg(long)]
        out: PathBuf,
        /// The scratch directory, `<out>/../scratch` by default.
        #[arg(long)]
        scratch: Option<PathBuf>,
        /// The task directory, `<out>/..` by default.
        #[arg(long)]
        task: Option<PathBuf>,
    },
}

fn settings(text: &str) -> Result<Json, String> {
    let text = match text.strip_prefix('@') {
        Some(file) => std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?,
        None => text.to_owned(),
    };
    serde_json::from_str(&text).map_err(|e| format!("the settings: {e}"))
}

fn inputs(pairs: &[String]) -> Result<BTreeMap<String, PathBuf>, String> {
    pairs
        .iter()
        .map(|p| {
            p.split_once('=')
                .map(|(k, v)| (k.to_owned(), PathBuf::from(v)))
                .ok_or_else(|| format!("not <port>=<dir>: {p}"))
        })
        .collect()
}

fn services(pairs: &[String]) -> Result<Services, String> {
    let mut services = Services::builtin();
    for pair in pairs {
        let (name, argv) = pair
            .split_once('=')
            .ok_or_else(|| format!("not <name>=<argv>: {pair}"))?;
        let argv: Vec<String> = argv.split_whitespace().map(str::to_owned).collect();
        if argv.is_empty() {
            return Err(format!("the service {name} has no argv"));
        }
        services.register(name, Arc::new(ProcessService::new(name, argv, None)));
    }
    Ok(services)
}

fn manifest(path: &PathBuf) -> Result<Manifest, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let format = if path.extension().is_some_and(|x| x == "toml") {
        Format::Toml
    } else {
        Format::Json
    };
    let dir = path.parent().map(PathBuf::from).unwrap_or_default();
    Manifest::parse(&text, format, |file| {
        std::fs::read_to_string(dir.join(file)).map_err(|e| e.to_string())
    })
    .map_err(|e| format!("{}: {e}", path.display()))
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Check {
            module,
            host,
            manifest: manifest_path,
            workers,
            max_units,
            no_interrupts,
            keep,
            json: as_json,
        } => {
            let opts = kit::Options {
                module,
                settings: settings(&host.settings)?,
                inputs: inputs(&host.inputs)?,
                manifest: manifest_path.as_ref().map(manifest).transpose()?,
                services: services(&host.services)?,
                workers,
                max_units,
                interrupts: !no_interrupts,
                dir: keep,
            };
            let checks = kit::check(&opts);
            let passed = checks.iter().all(|c| c.passed);
            if as_json {
                let list: Vec<Json> = checks
                    .iter()
                    .map(|c| json!({"check": c.name, "passed": c.passed, "detail": c.detail}))
                    .collect();
                println!(
                    "{}",
                    json!({"module": opts.module, "passed": passed, "checks": list})
                );
            } else {
                for c in &checks {
                    println!(
                        "{} {}: {}",
                        if c.passed { "PASS" } else { "FAIL" },
                        c.name,
                        c.detail
                    );
                }
                let failed = checks.iter().filter(|c| !c.passed).count();
                println!(
                    "{}: {} checks, {failed} failed",
                    if passed {
                        "conformant to simrun.unit/1"
                    } else {
                        "not conformant to simrun.unit/1"
                    },
                    checks.len()
                );
            }
            Ok(if passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Serve { module } => {
            let stdin = std::io::stdin().lock();
            let stdout = std::io::stdout().lock();
            kit::serve(&module, stdin, stdout)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Call {
            module,
            op,
            host,
            index,
            out,
            scratch,
            task,
        } => {
            let parent = out.parent().map(PathBuf::from).unwrap_or_default();
            let dirs = Dirs {
                inputs: inputs(&host.inputs)?,
                scratch: scratch.unwrap_or_else(|| parent.join("scratch")),
                task: task.unwrap_or_else(|| parent.clone()),
                out,
            };
            let result = kit::call(
                &module,
                &op,
                &settings(&host.settings)?,
                index,
                &dirs,
                &services(&host.services)?,
            )?;
            if matches!(op.as_str(), "plan" | "count_units") {
                println!("{result}");
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("simrun-abi: {error}");
            ExitCode::from(2)
        }
    }
}
