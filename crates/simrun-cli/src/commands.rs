//! The commands and their options, as the typer app of `simrun.cli` has them.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::Value as Json;
use simrun_client::api::{DEFAULT_TAIL_LINES, RUN_STATES};
use simrun_client::local::{self, GRACE_S, HOST, Installation, LOCAL_DIR, START_TIMEOUT_S};
use simrun_client::{Client, Error, Options, Sources, WorkflowInput};

use crate::render;
use crate::rich::Console;

/// The exit of a refusal, and of a run which failed or was cancelled.
const EXIT_FAILED: i32 = 1;
/// The exit of `wait` when its timeout passed.
const EXIT_TIMEOUT: i32 = 2;

#[derive(Parser)]
#[command(
    name = "simrun",
    bin_name = "simrun",
    about = "Submit and follow simulation workflows.",
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Local {
    /// Use the local service of the current directory (.simrun/), started if none
    /// runs, instead of `SIMRUN_URL`.
    #[arg(long)]
    local: bool,
}

#[derive(Args)]
struct AsJson {
    /// Print JSON.
    #[arg(long = "json")]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Snapshot the sources and submit a workflow.
    Submit {
        /// The workflow YAML file.
        workflow: PathBuf,
        /// A source as NAME=PATH, the model first.
        #[arg(long)]
        source: Vec<String>,
        /// Group of the run, e.g. a study.
        #[arg(long)]
        group: Option<String>,
        /// Place the pieces on one server.
        #[arg(long)]
        single_server: bool,
        /// A node to reserve for the run.
        #[arg(long)]
        reserve: Option<String>,
        #[command(flatten)]
        local: Local,
        /// With --local: run a command task in its image with docker instead of
        /// directly.
        #[arg(long)]
        docker: bool,
        /// With --local: copy and install the sources as on the cluster, instead of
        /// recording their provenance only.
        #[arg(long)]
        snapshot: bool,
        /// Follow the run to its end: exit 0 if it succeeded, 1 if not, 2 on
        /// --timeout. The default with --local, else --no-wait.
        #[arg(long, overrides_with = "no_wait")]
        wait: bool,
        /// Do not follow the run.
        #[arg(long, overrides_with = "wait")]
        no_wait: bool,
        /// With --wait: seconds to wait.
        #[arg(long)]
        timeout: Option<f64>,
        #[command(flatten)]
        json: AsJson,
    },
    /// Wait for a run to end; exit 0 if it succeeded, 1 if not, 2 on timeout.
    Wait {
        /// The run id.
        run: String,
        /// Seconds to wait.
        #[arg(long)]
        timeout: Option<f64>,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// List the output files of a task, or extract them with --to.
    Outputs {
        /// The run id.
        run: String,
        /// The task id.
        task: String,
        /// Extract the files into this directory.
        #[arg(long)]
        to: Option<PathBuf>,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Show the state of a run and its tasks.
    Status {
        /// The run id.
        run: String,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// List runs.
    List {
        /// Group of the run, e.g. a study.
        #[arg(long)]
        group: Option<String>,
        /// Only runs of this agent.
        #[arg(long)]
        agent: Option<String>,
        /// Only this state.
        #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(RUN_STATES))]
        state: Option<String>,
        /// Only runs of this owner and their agents.
        #[arg(long)]
        owner: Option<String>,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Write the CWL workflow of a run (CWL v1.2, JSON), the same commands as its
    /// Argo workflow, for cwltool or Toil.
    Cwl {
        /// The run id.
        run: String,
        /// The file to write, else the standard output.
        #[arg(long)]
        out: Option<PathBuf>,
        /// The default of the workflow input `scratch`, the local scratch.
        #[arg(long, default_value = simrun_core::cwl::DEFAULT_SCRATCH)]
        scratch: String,
        /// Seconds a worker has to stop after SIGTERM.
        #[arg(long, default_value_t = 60)]
        grace_s: i64,
        #[command(flatten)]
        local: Local,
    },
    /// Compare the provenance and the summaries of runs.
    Compare {
        /// The run ids.
        #[arg(required = true)]
        runs: Vec<String>,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Cancel a run.
    Cancel {
        /// The run id.
        run: String,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Print the logs of the pods of a task.
    Logs {
        /// The run id.
        run: String,
        /// The task id.
        task: String,
        /// The last lines of every pod, 0 for all of them.
        #[arg(long, default_value_t = DEFAULT_TAIL_LINES)]
        tail: i64,
        #[command(flatten)]
        local: Local,
    },
    /// Show the plan and the expected duration of every task of a submission.
    Estimate {
        /// The workflow YAML file.
        workflow: PathBuf,
        /// A source as NAME=PATH, the model first.
        #[arg(long)]
        source: Vec<String>,
        /// Place the pieces on one server.
        #[arg(long)]
        single_server: bool,
        /// A node to reserve for the run.
        #[arg(long)]
        reserve: Option<String>,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Remove ended runs and the snapshots nothing refers to.
    Cleanup {
        /// Days since the run ended.
        #[arg(long, default_value_t = 30.0)]
        older_than: f64,
        /// Group of the run, e.g. a study.
        #[arg(long)]
        group: Option<String>,
        /// Only failed runs.
        #[arg(long, overrides_with = "no_failed")]
        failed: bool,
        /// Not only failed runs.
        #[arg(long, overrides_with = "failed")]
        no_failed: bool,
        /// Remove nothing.
        #[arg(long, overrides_with = "no_dry_run")]
        dry_run: bool,
        /// Remove.
        #[arg(long, overrides_with = "dry_run")]
        no_dry_run: bool,
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Serve the Editor of the web app for a workflow file until stopped.
    ///
    /// Saves of the browser are written into the file, a run snapshots the
    /// sources again. A missing file is a new workflow. Ctrl-C closes the session
    /// and exits, a second Ctrl-C exits without waiting for the close. With
    /// --local the session is on the local service of the current directory.
    Edit {
        /// The workflow YAML file.
        workflow: PathBuf,
        /// A source as NAME=PATH, the model first.
        #[arg(long)]
        source: Vec<String>,
        /// Group of the run, e.g. a study.
        #[arg(long)]
        group: Option<String>,
        #[command(flatten)]
        local: Local,
        /// With --local: copy and install the sources as on the cluster, instead of
        /// recording their provenance only.
        #[arg(long)]
        snapshot: bool,
    },
    /// Show the bytes of the store per group and run.
    Usage {
        #[command(flatten)]
        local: Local,
        #[command(flatten)]
        json: AsJson,
    },
    /// Run the service until stopped.
    ///
    /// With --local the service of the current directory with the local backend:
    /// the tasks run as processes on this machine, Ctrl-C cancels the runs; exit
    /// 3 when the service of the directory runs already. --stop stops it instead.
    /// Without, the service of the settings named by `SIMRUN_CONFIG`.
    Serve {
        /// Run the local service of the current directory, its store in .simrun/,
        /// on 127.0.0.1.
        #[arg(long)]
        local: bool,
        /// The port; a free one for --local, else 8000.
        #[arg(long)]
        port: Option<u16>,
        /// The address of the configured service.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// With --local: exit after this long without a request and without a live
        /// run.
        #[arg(long, value_name = "SECONDS")]
        idle_exit: Option<f64>,
        /// With --local: stop the service of the current directory, which cancels
        /// its runs, and wait for its end.
        #[arg(long)]
        stop: bool,
    },
}

/// Why a command ends early: the message for stderr and the exit code.
struct Exit {
    code: i32,
    message: Option<String>,
}

impl Exit {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            code: EXIT_FAILED,
            message: Some(message.into()),
        }
    }
}

impl From<Error> for Exit {
    fn from(error: Error) -> Self {
        match error {
            Error::Refused { detail, .. } => Self::fail(detail),
            Error::Invalid(message) => Self::fail(message),
            Error::Transport(message) => {
                Self::fail(format!("the service is not reachable: {message}"))
            }
        }
    }
}

/// The CWL workflow of the record of a run with the manifests of the service.
fn cwl_document(
    record: &Json,
    manifests: &Json,
    scratch: &str,
    grace_s: i64,
) -> Result<Json, Exit> {
    let failed = |e: &dyn std::fmt::Display| Exit::fail(e.to_string());
    let record =
        simrun_core::store::RunRecord::from_json(&record.to_string()).map_err(|e| failed(&e))?;
    let mut plans = indexmap::IndexMap::new();
    for (task, plan) in &record.plans {
        let plan: simrun_core::planner::TaskPlan =
            serde_json::from_value(plan.clone()).map_err(|e| failed(&e))?;
        plans.insert(task.clone(), plan);
    }
    let mut types = simrun_core::manifest::Registry::default();
    for manifest in manifests.as_array().into_iter().flatten() {
        let manifest =
            simrun_core::manifest::Manifest::from_json(manifest.clone()).map_err(|e| failed(&e))?;
        types.add(manifest).map_err(|e| failed(&e))?;
    }
    simrun_core::cwl::to_cwl(&record, &plans, &types, scratch, grace_s).map_err(|e| failed(&e))
}

/// The binary of the service of a cluster.
const CLUSTER_SERVICE: &str = "simrun-serve";

/// The context of a command: its installation and its output.
struct Context {
    python: Option<String>,
    version: String,
    bin: Option<PathBuf>,
    // found once a command needs it: a python started to ask costs a command
    // which does not, e.g. `list`, its start
    installation: std::cell::OnceCell<Installation>,
    console: Console,
}

impl Context {
    /// The installation, see `Installation::find`.
    fn installation(&self) -> &Installation {
        self.installation.get_or_init(|| {
            Installation::find(self.python.clone(), &self.version, self.bin.clone())
        })
    }

    fn client(&self, local: bool, snapshot: bool, docker: bool) -> Result<Client, Exit> {
        if snapshot && !local {
            return Err(Exit::fail("--snapshot needs --local"));
        }
        if docker && !local {
            return Err(Exit::fail("--docker needs --local"));
        }
        let python = self.python.clone();
        if !local {
            return Ok(Client::from_env(python)?);
        }
        let root = std::env::current_dir().map_err(|e| Exit::fail(e.to_string()))?;
        let warn = |message: &str| eprintln!("{message}");
        let service = local::ensure_local(&root, self.installation(), START_TIMEOUT_S, &warn)
            .map_err(Exit::fail)?;
        let sources = if snapshot {
            Sources::Store(root.join(LOCAL_DIR).join("store"))
        } else {
            Sources::Provenance
        };
        Ok(Client::new(&service.url, &service.token, sources, python))
    }

    fn print(text: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
}

fn sources(items: &[String]) -> Result<Vec<(String, PathBuf)>, Exit> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for item in items {
        let (name, path) = item.split_once('=').unwrap_or((item, ""));
        if !item.contains('=') || name.is_empty() || path.is_empty() {
            return Err(Exit::fail(format!(
                "--source must be NAME=PATH, got {}",
                simrun_core::pyfmt::repr_str(item)
            )));
        }
        if found.iter().any(|(n, _)| n == name) {
            return Err(Exit::fail(format!(
                "duplicate source {}",
                simrun_core::pyfmt::repr_str(name)
            )));
        }
        found.push((name.to_owned(), crate::expand_user(Path::new(path))));
    }
    Ok(found)
}

/// Exit 0 for a succeeded run, 1 for a failed or cancelled one, else 2.
fn exit_for(summary: &Json) -> i32 {
    match summary.get("state").and_then(Json::as_str) {
        Some("succeeded") => 0,
        Some("failed" | "cancelled") => EXIT_FAILED,
        _ => EXIT_TIMEOUT,
    }
}

/// Run the command line of `args` (the program first) of the binaries of
/// simrun `version`; the exit code.
pub fn main(args: Vec<OsString>, version: &str) -> i32 {
    crate::init_logging();
    // the version of the binaries of simrun, not the one of this crate
    let parsed = Cli::command()
        .version(version.to_owned())
        .try_get_matches_from(args)
        .and_then(|mut matches| Cli::from_arg_matches_mut(&mut matches));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return code;
        }
    };
    let bin = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    let python = local::find_python(bin.as_deref());
    let context = Context {
        python,
        version: version.to_owned(),
        bin,
        installation: std::cell::OnceCell::new(),
        console: Console::stdout(),
    };
    match run(&context, cli.command) {
        Ok(code) => code,
        Err(exit) => {
            if let Some(message) = exit.message {
                let _ = std::io::stdout().flush();
                eprintln!("{message}");
            }
            exit.code
        }
    }
}

fn run(context: &Context, command: Command) -> Result<i32, Exit> {
    let console = &context.console;
    match command {
        Command::Submit {
            workflow,
            source,
            group,
            single_server,
            reserve,
            local,
            docker,
            snapshot,
            wait,
            no_wait,
            timeout,
            json,
        } => {
            let follow = if wait || no_wait { wait } else { local.local };
            if timeout.is_some() && !follow {
                return Err(Exit::fail("--timeout needs --wait"));
            }
            let mut client = context.client(local.local, snapshot, docker)?;
            let options = Options {
                group: group.as_deref(),
                split: single_server.then_some("single-server"),
                reserve: reserve.as_deref(),
                local_commands: docker.then_some("docker"),
            };
            let summary =
                client.submit(WorkflowInput::File(&workflow), &sources(&source)?, &options)?;
            if !follow {
                Context::print(&if json.json {
                    render::json(&summary)
                } else {
                    render::submitted(console, &summary)
                });
                return Ok(0);
            }
            if !json.json {
                Context::print(&render::submitted_follow(console, &summary));
            }
            let run_id = summary
                .get("id")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned();
            let last = crate::live::follow(&client, &run_id, timeout, json.json, console)?;
            if json.json {
                // one line, the last
                Context::print(&format!(
                    "{}\n",
                    simrun_core::store::pydantic_json(&last, None)
                ));
            } else {
                Context::print(&render::message(console, &last));
            }
            Ok(exit_for(&last))
        }
        Command::Wait {
            run,
            timeout,
            local,
            json,
        } => {
            let summary = context
                .client(local.local, false, false)?
                .wait(&run, timeout)?;
            Context::print(&if json.json {
                render::json(&summary)
            } else {
                render::state_line(console, &summary, true)
            });
            Ok(exit_for(&summary))
        }
        Command::Outputs {
            run,
            task,
            to,
            local,
            json,
        } => {
            let client = context.client(local.local, false, false)?;
            if let Some(to) = to {
                let written = client.output_archive(&run, &task, &to)?;
                let to = render::pure_path(&to.to_string_lossy());
                if json.json {
                    let paths: Vec<Json> = written
                        .iter()
                        .map(|p| Json::from(render::pure_path(&p.to_string_lossy())))
                        .collect();
                    Context::print(&render::json(&Json::Array(paths)));
                } else {
                    Context::print(&render::extracted(console, written.len(), &to));
                }
                return Ok(0);
            }
            let files = render::output_files(&client.outputs(&run, &task)?, &run, &task);
            Context::print(&if json.json {
                render::outputs_json(&files)
            } else {
                render::outputs_table(console, &files)
            });
            Ok(0)
        }
        Command::Status { run, local, json } => {
            let client = context.client(local.local, false, false)?;
            let record = client.status(&run)?;
            let progress = client.progress(&run)?;
            if json.json {
                Context::print(&render::json(
                    &serde_json::json!({"run": record, "progress": progress}),
                ));
            } else {
                Context::print(&render::status(console, &record, &progress));
            }
            Ok(0)
        }
        Command::List {
            group,
            agent,
            state,
            owner,
            local,
            json,
        } => {
            let runs = context.client(local.local, false, false)?.list_runs(
                group.as_deref(),
                agent.as_deref(),
                state.as_deref(),
                owner.as_deref(),
            )?;
            if json.json {
                Context::print(&render::json(&runs));
            } else {
                let runs: Vec<Json> = runs.as_array().cloned().unwrap_or_default();
                Context::print(&render::runs_table(&runs).render(console));
            }
            Ok(0)
        }
        Command::Compare { runs, local, json } => {
            let result = context.client(local.local, false, false)?.compare(&runs)?;
            Context::print(&if json.json {
                render::json(&result)
            } else {
                render::compare(console, &result)
            });
            Ok(0)
        }
        Command::Cancel { run, local, json } => {
            let summary = context.client(local.local, false, false)?.cancel(&run)?;
            Context::print(&if json.json {
                render::json(&summary)
            } else {
                render::state_line(console, &summary, false)
            });
            Ok(0)
        }
        Command::Logs {
            run,
            task,
            tail,
            local,
        } => {
            let text = context
                .client(local.local, false, false)?
                .logs(&run, &task, tail)?;
            Context::print(&text);
            Ok(0)
        }
        Command::Estimate {
            workflow,
            source,
            single_server,
            reserve,
            local,
            json,
        } => {
            let mut client = context.client(local.local, false, false)?;
            let options = Options {
                group: None,
                split: single_server.then_some("single-server"),
                reserve: reserve.as_deref(),
                local_commands: None,
            };
            let plans =
                client.estimate(WorkflowInput::File(&workflow), &sources(&source)?, &options)?;
            Context::print(&if json.json {
                render::json(&plans)
            } else {
                render::estimate(console, &plans)
            });
            Ok(0)
        }
        Command::Cleanup {
            older_than,
            group,
            failed,
            dry_run,
            local,
            json,
            ..
        } => {
            let result = context.client(local.local, false, false)?.cleanup(
                older_than,
                group.as_deref(),
                failed,
                dry_run,
            )?;
            Context::print(&if json.json {
                render::json(&result)
            } else {
                render::cleanup(console, &result)
            });
            Ok(0)
        }
        Command::Edit {
            workflow,
            source,
            group,
            local,
            snapshot,
        } => {
            let mut client = context.client(local.local, snapshot, false)?;
            let sources = sources(&source)?;
            let stop = Arc::new(AtomicBool::new(false));
            let _signals = interrupt_handler(Arc::clone(&stop))?;
            crate::edit::run_edit(&mut client, &workflow, sources, group, &stop)?;
            Ok(0)
        }
        Command::Cwl {
            run,
            out,
            scratch,
            grace_s,
            local,
        } => {
            let client = context.client(local.local, false, false)?;
            let document = cwl_document(
                &client.status(&run)?,
                &client.task_type_manifests()?,
                &scratch,
                grace_s,
            )?;
            let text = simrun_core::pyjson::dumps_indent(&document, 2) + "\n";
            match out {
                Some(path) => std::fs::write(&path, text).map_err(|e| Exit::fail(e.to_string()))?,
                None => Context::print(&text),
            }
            Ok(0)
        }
        Command::Usage { local, json } => {
            let result = context.client(local.local, false, false)?.usage()?;
            Context::print(&if json.json {
                render::json(&result)
            } else {
                render::usage(console, &result)
            });
            Ok(0)
        }
        Command::Serve {
            local,
            port,
            host,
            idle_exit,
            stop,
        } => serve(context, local, port, &host, idle_exit, stop),
    }
}

/// Stop the edit at the first SIGINT or SIGTERM: the loop ends and closes the
/// session; a second one ends the command at once, without the close.
fn interrupt_handler(stop: Arc<AtomicBool>) -> Result<std::thread::JoinHandle<()>, Exit> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])
        .map_err(|e| Exit::fail(e.to_string()))?;
    Ok(std::thread::spawn(move || {
        for signal in signals.forever() {
            if !stop.swap(true, Ordering::SeqCst) {
                continue;
            }
            if signal == SIGINT {
                println!("Stopped, the session shows not connected within 30 s");
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
    }))
}

fn serve(
    context: &Context,
    local: bool,
    port: Option<u16>,
    host: &str,
    idle_exit: Option<f64>,
    stop: bool,
) -> Result<i32, Exit> {
    let installation = context.installation();
    if !local {
        if idle_exit.is_some() {
            return Err(Exit::fail("--idle-exit needs --local"));
        }
        if stop {
            return Err(Exit::fail("--stop needs --local"));
        }
        // the service of a cluster, `simrun-serve` beside this binary
        let binary = installation
            .bin
            .as_ref()
            .map(|d| d.join(CLUSTER_SERVICE))
            .filter(|b| b.is_file())
            .ok_or_else(|| Exit::fail(format!("there is no {CLUSTER_SERVICE} beside simrun")))?;
        let mut command = std::process::Command::new(binary);
        command
            .args(["--host", host, "--port"])
            .arg(port.unwrap_or(8000).to_string());
        if let Some(python) = &installation.python {
            command.args(["--python", python]);
        }
        return Err(Exit::fail(command.exec().to_string()));
    }
    if host != HOST {
        return Err(Exit::fail("the local service listens on 127.0.0.1 only"));
    }
    let root = std::env::current_dir().map_err(|e| Exit::fail(e.to_string()))?;
    if stop {
        let stopping = |service: &local::LocalService| {
            println!(
                "stopping the local service (pid {}); its runs are cancelled and get up to {GRACE_S:.0} s to end",
                service.pid
            );
        };
        let stopped = local::stop_local(
            &root,
            false,
            Some(&stopping),
            GRACE_S + local::STOP_MARGIN_S,
        )
        .map_err(|e| Exit::fail(e.to_string()))?;
        match stopped {
            None => println!("no local service runs in {}", root.display()),
            Some(_) => println!("stopped"),
        }
        return Ok(0);
    }
    let _ = std::io::stdout().flush();
    // the process becomes the local service: the same pid, signals and output
    let binary = local::service_binary(installation).map_err(Exit::fail)?;
    let argv = local::service_argv(&binary, &root, port.unwrap_or(0), idle_exit, installation);
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    Err(Exit::fail(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cwl_of_a_record_and_the_manifests_of_its_service() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../simrun-core/tests/data/parity/cwl.json");
        let file: Json = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let manifests: Vec<Json> = file["types"]
            .as_object()
            .unwrap()
            .values()
            .cloned()
            .collect();
        let mut written = 0;
        for case in file["cases"].as_array().unwrap() {
            // the record as the service answers it: with the plans of its tasks
            let mut record = case["record"].clone();
            record["plans"] = case["plans"].clone();
            let found = cwl_document(
                &record,
                &Json::Array(manifests.clone()),
                case["scratch"].as_str().unwrap(),
                case["grace_s"].as_i64().unwrap(),
            );
            match found {
                Ok(document) => {
                    assert_eq!(document, case["document"], "{}", case["name"]);
                    written += 1;
                }
                Err(exit) => assert_eq!(exit.message.as_deref(), case["error"].as_str()),
            }
        }
        assert!(written > 40);
    }
}
