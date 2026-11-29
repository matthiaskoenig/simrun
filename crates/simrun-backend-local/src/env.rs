//! The environment of a local run with snapshots: a venv of the run,
//! `simrun.service.local_env`.
//!
//! A run with snapshots must not install them into the environment of the
//! service. The backend creates a venv per run in `<envs>/<run>/venv` with the
//! python of the service, which sees the packages of the service through a
//! path file ([`BASE_PTH`]), installs the snapshots into it as editable packages
//! from shadow trees in `<envs>/<run>/sources/`, and starts the harness with its
//! python; a `command` task finds it first on `PATH`. The venv is removed at the
//! end of the run.
//!
//! The snapshots are installed without their dependencies, which the
//! environment of the service has, with `uv` (on `PATH` or the `uv` package of
//! the python), else with `pip`; their build backends come from the index or the
//! cache of the installer, as for any build.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nix::sys::signal::Signal;
use serde::Deserialize;

use crate::process::{signal_group, which};

/// The path file of the packages of the service in the venv of a run; named to
/// sort after the path files of the snapshots (`site` reads them in the order
/// of their names), so a snapshot comes before the same package of the service.
pub const BASE_PTH: &str = "~simrun-base.pth";
/// The venv below the directory of the environment of a run.
pub const VENV_DIR: &str = "venv";
/// The shadow trees of the snapshots below the directory of the environment.
pub const SOURCES_DIR: &str = "sources";
const POLL: Duration = Duration::from_millis(100);

/// The venv of a run cannot be created or the snapshots cannot be installed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RunEnvironmentError(pub String);

/// The part of `local_env.create` which needs the python of the service: the
/// venv with `venv.EnvBuilder(symlinks=True, with_pip=False)`, the path file of
/// the site directories of the service, and what it has of the installers.
const CREATE_VENV: &str = r#"import importlib.util, json, site, sys, sysconfig, venv
from pathlib import Path
target = Path(sys.argv[1])
try:
    venv.EnvBuilder(symlinks=True, with_pip=False).create(target)
    purelib = Path(sysconfig.get_path("purelib", "venv", {"base": str(target), "platbase": str(target)}))
    purelib.mkdir(parents=True, exist_ok=True)
    dirs = list(site.getsitepackages())
    if site.ENABLE_USER_SITE:
        dirs.append(site.getusersitepackages())
    dirs = [d for d in dict.fromkeys(dirs) if Path(d).is_dir()]
    (purelib / sys.argv[2]).write_text("".join(f"import site; site.addsitedir({d!r})\n" for d in dirs))
except OSError as error:
    print(json.dumps({"error": str(error)}))
    raise SystemExit(0)
uv = None
if importlib.util.find_spec("uv") is not None:
    try:
        from uv import find_uv_bin
        uv = find_uv_bin()
    except Exception:
        pass
print(json.dumps({"python": str(target / "bin" / "python"), "uv": uv, "pip": importlib.util.find_spec("pip") is not None}))
"#;

#[derive(Deserialize)]
struct Created {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    python: Option<PathBuf>,
    #[serde(default)]
    uv: Option<String>,
    #[serde(default)]
    pip: bool,
}

/// Create the venv of a run and install its snapshots into it.
///
/// `directory` is the directory of the environment of the run, replaced;
/// `python` the python of the service; `path` the `PATH` the installer `uv` is
/// searched on; the output of the installer goes to `log`; `cancelled` is
/// polled while the installer runs, and when it holds the installer is killed.
/// Returns the python of the venv.
///
/// # Errors
///
/// The venv cannot be created, there is no installer, or the installation
/// failed or was cancelled.
pub fn create(
    directory: &Path,
    python: &Path,
    path: Option<&OsStr>,
    snapshots: &[String],
    log: &mut File,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, RunEnvironmentError> {
    let cannot = |error: &dyn std::fmt::Display| {
        RunEnvironmentError(format!("the venv of the run cannot be created: {error}"))
    };
    if directory.exists() {
        std::fs::remove_dir_all(directory).map_err(|e| cannot(&e))?;
    }
    let target = directory.join(VENV_DIR);
    let output = Command::new(python)
        .arg("-c")
        .arg(CREATE_VENV)
        .arg(&target)
        .arg(BASE_PTH)
        .stdin(Stdio::null())
        .stderr(log.try_clone().map_err(|e| cannot(&e))?)
        .output()
        .map_err(|e| cannot(&e))?;
    let created: Created = serde_json::from_slice(&output.stdout).map_err(|_| {
        cannot(&format!(
            "{} exited {}",
            python.display(),
            exit_code(output.status)
        ))
    })?;
    if let Some(error) = created.error {
        return Err(cannot(&error));
    }
    let venv_python = created
        .python
        .ok_or_else(|| cannot(&"the venv has no python"))?;
    let mut command = installer(python, &venv_python, path, created.uv, created.pip)?;
    for (index, snapshot) in snapshots.iter().enumerate() {
        let source = Path::new(snapshot);
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let shadow = shadow_tree(
            source,
            &directory.join(SOURCES_DIR).join(format!("{index}-{name}")),
        )
        .map_err(|e| cannot(&e))?;
        command.push("-e".to_owned());
        command.push(shadow.to_string_lossy().into_owned());
    }
    let _ = writeln!(
        log,
        "installing {} into {}",
        snapshots.join(", "),
        target.display()
    );
    let _ = log.flush();
    let code = run(&command, log, cancelled)?;
    if code != 0 {
        return Err(RunEnvironmentError(format!(
            "installing the snapshots into {} failed with exit {code}",
            target.display()
        )));
    }
    Ok(venv_python)
}

/// The command which installs into the venv of `venv_python`, before its
/// arguments: `uv` on `path`, else the `uv` package of the service, else its
/// `pip`, which installs into the venv through the path file.
fn installer(
    python: &Path,
    venv_python: &Path,
    path: Option<&OsStr>,
    uv_package: Option<String>,
    pip: bool,
) -> Result<Vec<String>, RunEnvironmentError> {
    let uv = which("uv", path)
        .map(|p| p.to_string_lossy().into_owned())
        .or(uv_package);
    let venv_python = venv_python.to_string_lossy().into_owned();
    if let Some(uv) = uv {
        return Ok(vec![
            uv,
            "pip".to_owned(),
            "install".to_owned(),
            "--python".to_owned(),
            venv_python,
            "--no-deps".to_owned(),
        ]);
    }
    if pip {
        return Ok([
            venv_python.as_str(),
            "-m",
            "pip",
            "install",
            "--no-deps",
            "--no-input",
        ]
        .map(str::to_owned)
        .to_vec());
    }
    Err(RunEnvironmentError(format!(
        "the snapshots of a run cannot be installed: neither uv nor pip is installed for {}; install uv (https://docs.astral.sh/uv/)",
        python.display()
    )))
}

/// Run the installer in its own process group; killed when `cancelled` holds.
fn run(
    command: &[String],
    log: &File,
    cancelled: &dyn Fn() -> bool,
) -> Result<i32, RunEnvironmentError> {
    let cannot = |error: &dyn std::fmt::Display| {
        RunEnvironmentError(format!("the installer cannot start: {error}"))
    };
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| cannot(&e))?)
        .stderr(log.try_clone().map_err(|e| cannot(&e))?)
        .process_group(0)
        .spawn()
        .map_err(|e| cannot(&e))?;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Ok(exit_code(status));
        }
        if cancelled() {
            signal_group(child.id(), Signal::SIGKILL);
            let _ = child.wait();
            return Err(RunEnvironmentError(
                "the installation was cancelled".to_owned(),
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// The exit code as python's `returncode`: the code, or minus the signal.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// A writable tree of a read-only one: its directories, links to its files (a
/// link of the source is a link to it in the shadow); `target` is replaced
/// when it exists, `simrun.worker.shadow_tree`.
///
/// The harness has the same function (`simrun_exec::sources`); the backend
/// keeps its own copy so that it does not link the harness and its wasm host.
pub fn shadow_tree(source: &Path, target: &Path) -> std::io::Result<PathBuf> {
    fn walk(source: &Path, shadow: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(shadow)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                walk(&path, &shadow.join(entry.file_name()))?;
            } else {
                std::os::unix::fs::symlink(&path, shadow.join(entry.file_name()))?;
            }
        }
        Ok(())
    }
    if target.exists() {
        std::fs::remove_dir_all(target)?;
    }
    walk(source, target)?;
    Ok(target.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shadow_links_the_files_and_copies_the_directories() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(source.join("pkg")).unwrap();
        std::fs::write(source.join("pkg/a.py"), "a").unwrap();
        std::os::unix::fs::symlink(source.join("pkg"), source.join("link")).unwrap();
        let target = dir.path().join("shadow");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old"), "old").unwrap();
        shadow_tree(&source, &target).unwrap();
        assert!(!target.join("old").exists());
        assert!(target.join("pkg").is_dir() && !target.join("pkg").is_symlink());
        assert_eq!(
            std::fs::read_link(target.join("pkg/a.py")).unwrap(),
            source.join("pkg/a.py")
        );
        assert_eq!(
            std::fs::read_link(target.join("link")).unwrap(),
            source.join("link")
        );
    }
}
