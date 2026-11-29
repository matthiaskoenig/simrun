//! The environment of a run: a lock from the model and its snapshotted libraries,
//! `simrun.environment`.
//!
//! The image of a run holds only the third party dependencies. The code of the
//! model repository and of the libraries comes from snapshots which the pod mounts
//! read-only and installs editable at start (`SIMRUN_EDITABLE`), so a change of the
//! code never rebuilds an image and a change of a dependency does.
//!
//! A pod installs the snapshots without build isolation and without an index, so
//! the image holds their build backends: the `[build-system].requires` of the model
//! and of every library (the legacy backend of setuptools without a
//! `[build-system]`, PEP 517) and what the backend asks for an editable build
//! (`get_requires_for_build_editable`, PEP 660, e.g. `editables` of hatchling),
//! which a hook asks at resolve time in an environment of `uv run` with the static
//! requirements, in a shadow tree of the snapshot. They are dependencies of the
//! temporary project, so the lock pins them with the third party dependencies and
//! the image installs them. Their versions are the pins of a constraints file of
//! the service ([`BUILD_CONSTRAINTS`], the file of simrun, or `build_constraints`
//! of the settings), for the packages the `uv.lock` of the model does not have, so
//! a release of a backend changes no lock.
//!
//! The lock is resolved in a temporary project, a writable shadow tree of the model
//! (its directories, links to its files) with its `pyproject.toml` changed and a
//! copy of its `uv.lock`, and a directory [`SHADOWS_DIR`] with a shadow tree of
//! every library at `.simrun-store/<snapshot>`. `uv lock` builds the metadata of a
//! source with dynamic metadata, which a backend writes next to the sources (e.g.
//! the `*.egg-info` of setuptools): into the shadows, never into the snapshots,
//! which are named by the hash of their content. The sources of the libraries are
//! the relative paths `.simrun-store/<snapshot>`, so the lock carries these paths
//! and not the place the store is mounted at: the same snapshots give the same lock
//! and hash anywhere. `uv` runs as a subprocess, the one of the `PATH`.
//!
//! The refusals are those of the python implementation with its messages:
//! [`EnvironmentError::Invalid`] where python raises `ValueError`,
//! [`EnvironmentError::Failed`] where it raises `RuntimeError` and
//! [`EnvironmentError::Io`] for a file which cannot be read or written (`OSError`).

use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use sha2::{Digest, Sha256};
use simrun_core::pyfmt::repr_str;
use simrun_core::store::SourceProvenance;
use simrun_exec::sources::shadow_tree;

/// The directory of the shadows of the libraries in the project which is locked, a
/// name which a model repository does not use.
pub const SHADOWS_DIR: &str = ".simrun-store";
/// The pinned versions of the build backends, the file `build_constraints.txt` of
/// simrun (written into `data/` by `scripts/rust_parity.py`).
pub const BUILD_CONSTRAINTS: &str = include_str!("../data/build_constraints.txt");
/// The name of the file of [`BUILD_CONSTRAINTS`] in its messages.
pub const BUILD_CONSTRAINTS_FILE: &str = "build_constraints.txt";
/// What the worker of simrun imports besides the standard library.
pub const WORKER_REQUIREMENTS: [&str; 2] = ["pydantic>=2.14", "pyyaml>=6.0.3"];
/// The keys of the source of a local package in a lock.
pub const LOCAL_SOURCES: [&str; 4] = ["directory", "editable", "path", "virtual"];
/// The build system of a project without `[build-system]` (PEP 517).
pub const DEFAULT_REQUIRES: [&str; 1] = ["setuptools>=40.8.0"];
/// The build backend of a project without `[build-system]`.
pub const DEFAULT_BACKEND: &str = "setuptools.build_meta:__legacy__";
/// Asks a build backend in the source tree what it needs for an editable build.
pub const EDITABLE_HOOK: &str = r#"
import importlib, json, os, sys
backend, source, out, *paths = sys.argv[1:]
os.chdir(source)
sys.path[:0] = [os.path.join(source, path) for path in paths]
module, _, attributes = backend.partition(":")
target = importlib.import_module(module)
for attribute in filter(None, attributes.split(".")):
    target = getattr(target, attribute)
hook = getattr(target, "get_requires_for_build_editable", None)
with open(out, "w") as handle:
    json.dump([] if hook is None else list(hook()), handle)
"#;
/// The cache of uv in a build: a cache of `BuildKit`, kept between the builds and
/// outside of the image, so a build downloads only the wheels an earlier one did
/// not.
pub const UV_CACHE: &str = "/root/.cache/uv";
/// The directory of the wheels of simrun and simrun-bin in the harness image, the
/// image of the service (`deploy/service/Dockerfile`).
pub const HARNESS_DIR: &str = "/opt/simrun";
/// A requirement locked from a git repository, e.g. `pkpdsim @ git+https://...`.
const GIT_REQUIREMENT: &str = "@ git+";
/// A requirement of an index beside the first one (`uv export --emit-index-url`).
const EXTRA_INDEX: &str = "--extra-index-url ";
/// The strategy of the install with an extra index: uv takes a package from the first
/// index which has it, the extra indexes first, so a package of `PyPI` which an extra
/// index also has would be refused at its pinned version; every requirement is pinned
/// with its hashes, so the version is looked for on every index without the risk of a
/// substitute.
const INDEX_STRATEGY: &str = "--index-strategy unsafe-best-match ";

/// Why an environment cannot be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvironmentError {
    /// The sources cannot give an environment, `ValueError` of python: a snapshot
    /// without `pyproject.toml`, a model without `uv.lock`, a local package which
    /// is not a snapshotted source, a constraints file with a line which is no pin.
    #[error("{0}")]
    Invalid(String),
    /// `uv` fails to lock, or a build backend cannot tell what an editable build
    /// needs, `RuntimeError` of python.
    #[error("{0}")]
    Failed(String),
    /// A file cannot be read or written, `OSError` of python.
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for EnvironmentError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Whether python's `str.isspace` holds for a character.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `text.rstrip()` of python.
fn rstrip(text: &str) -> &str {
    text.trim_end_matches(py_space)
}

/// `text.strip()` of python.
fn strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

/// Normalised name of a package (PEP 503), as `uv.lock` writes it.
pub fn normalise(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
            continue;
        }
        if separator {
            out.push('-');
            separator = false;
        }
        out.extend(c.to_lowercase());
    }
    if separator {
        out.push('-');
    }
    out
}

/// The name a requirement starts with, `^\s*([A-Za-z0-9][A-Za-z0-9._-]*)`.
fn requirement_name(requirement: &str) -> Option<&str> {
    let text = requirement.trim_start_matches(py_space);
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let end = chars
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .map_or(text.len(), |(i, _)| i);
    Some(&text[..end])
}

/// A pin `<name>==<version>`, `^([A-Za-z0-9][A-Za-z0-9._-]*)\s*==\s*([^\s;#]+)$`.
fn pin(text: &str) -> Option<(&str, &str)> {
    let name = requirement_name(text).filter(|n| text.starts_with(n))?;
    let rest = text[name.len()..].trim_start_matches(py_space);
    let version = rest.strip_prefix("==")?.trim_start_matches(py_space);
    let valid =
        !version.is_empty() && !version.chars().any(|c| py_space(c) || c == ';' || c == '#');
    valid.then_some((name, version))
}

/// The pins of the text of a constraints file by normalised name, e.g.
/// `hatchling==1.33.0`; `origin` names the file in a message.
///
/// # Errors
///
/// [`EnvironmentError::Invalid`]: a line is no exact pin `<name>==<version>`.
pub fn parse_constraints(
    text: &str,
    origin: &str,
) -> Result<IndexMap<String, String>, EnvironmentError> {
    let mut pins = IndexMap::new();
    for line in text.lines() {
        let text = strip(line.split('#').next().unwrap_or(""));
        if text.is_empty() {
            continue;
        }
        let Some((name, version)) = pin(text) else {
            return Err(EnvironmentError::Invalid(format!(
                "{origin}: {} is no pin <name>==<version>",
                repr_str(text)
            )));
        };
        pins.insert(normalise(name), format!("{name}=={version}"));
    }
    Ok(pins)
}

/// The pins of a constraints file by normalised name, `load_constraints`.
///
/// # Errors
///
/// The file cannot be read, or a line is no exact pin `<name>==<version>`.
pub fn load_constraints(path: &Path) -> Result<IndexMap<String, String>, EnvironmentError> {
    let text = std::fs::read_to_string(path)?;
    parse_constraints(&text, &path.display().to_string())
}

/// The pins of the file of simrun, [`BUILD_CONSTRAINTS`].
///
/// # Panics
///
/// Never: the file of simrun has only pins (a test checks it).
pub fn default_constraints() -> IndexMap<String, String> {
    parse_constraints(BUILD_CONSTRAINTS, BUILD_CONSTRAINTS_FILE)
        .expect("the build constraints of simrun are pins")
}

/// The pins of the packages of requirements, for `uv run --with`.
fn pinned(requirements: &[String], pins: &IndexMap<String, String>) -> Vec<String> {
    requirements
        .iter()
        .filter_map(|r| requirement_name(r))
        .filter_map(|n| pins.get(&normalise(n)).cloned())
        .collect()
}

/// The resolved environment of a run, `Environment`.
///
/// Two environments are equal when their lock, hash, python, simrun version and
/// editable snapshots are; the requirements are derived from the lock.
#[derive(Debug, Clone)]
pub struct Environment {
    /// Text of the `uv.lock`.
    pub lock: String,
    /// Hash of the lock and the python version, the identity of the image.
    pub lock_sha256: String,
    /// Python version of the image.
    pub python: String,
    /// Version of the simrun wheel the image installs, with the hash of the wheels
    /// when the service has them.
    pub simrun_version: String,
    /// Snapshot directories of the model and the libraries, relative to the store
    /// in the order of the sources, installed at pod start.
    pub editable: Vec<String>,
    /// The third party dependencies of the lock as pinned requirements, without
    /// the model and the snapshotted libraries.
    pub requirements: String,
    /// The requirements of the build backends of the sources, which the lock pins
    /// with the dependencies.
    pub build_requirements: Vec<String>,
}

impl PartialEq for Environment {
    fn eq(&self, other: &Self) -> bool {
        (
            &self.lock,
            &self.lock_sha256,
            &self.python,
            &self.simrun_version,
            &self.editable,
        ) == (
            &other.lock,
            &other.lock_sha256,
            &other.python,
            &other.simrun_version,
            &other.editable,
        )
    }
}

impl Eq for Environment {}

/// Run `uv` with arguments in a directory; its standard output.
fn uv(args: &[String], cwd: &Path) -> Result<String, EnvironmentError> {
    let output = Command::new("uv")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| EnvironmentError::Io(format!("uv cannot be run: {e}")))?;
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map_or_else(|| "a signal".to_owned(), |c| c.to_string());
        return Err(EnvironmentError::Failed(format!(
            "uv {} failed with exit code {code}: {}",
            args[0],
            strip(&String::from_utf8_lossy(&output.stderr))
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|&a| a.to_owned()).collect()
}

/// A TOML file as a table, as `tomllib.load` reads it.
fn read_toml(path: &Path) -> Result<toml::Table, EnvironmentError> {
    let text = std::fs::read_to_string(path)?;
    parse_toml(&text, path)
}

fn parse_toml(text: &str, path: &Path) -> Result<toml::Table, EnvironmentError> {
    text.parse::<toml::Table>().map_err(|e| {
        EnvironmentError::Invalid(format!("{}: {}", path.display(), strip(&e.to_string())))
    })
}

fn pyproject(store: &Path, source: &SourceProvenance) -> Result<PathBuf, EnvironmentError> {
    let path = store.join(&source.snapshot).join("pyproject.toml");
    if !path.is_file() {
        return Err(EnvironmentError::Invalid(format!(
            "The source {} has no pyproject.toml: {}",
            repr_str(&source.name),
            path.display()
        )));
    }
    Ok(path)
}

fn package_name(path: &Path) -> Result<String, EnvironmentError> {
    let table = read_toml(path)?;
    table
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            EnvironmentError::Invalid(format!("{} has no [project].name", path.display()))
        })
}

/// The packages of a lock, the tables of `[[package]]`.
fn packages(lock: &toml::Table) -> Vec<&toml::Table> {
    lock.get("package")
        .and_then(toml::Value::as_array)
        .map(|a| a.iter().filter_map(toml::Value::as_table).collect())
        .unwrap_or_default()
}

/// `str(value)` of python for the values of a TOML file.
fn py_str(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => s.clone(),
        toml::Value::Boolean(true) => "True".to_owned(),
        toml::Value::Boolean(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

/// Fail when the lock has a local package which is not a snapshotted source.
fn reject_host_paths(lock: &str, allowed: &[String]) -> Result<(), EnvironmentError> {
    let lock = parse_toml(lock, Path::new("uv.lock"))?;
    let allowed: Vec<String> = allowed.iter().map(|a| normalise(a)).collect();
    for package in packages(&lock) {
        let empty = toml::Table::new();
        let source = package
            .get("source")
            .and_then(toml::Value::as_table)
            .unwrap_or(&empty);
        let url = source.get("url").map(py_str).unwrap_or_default();
        let local =
            LOCAL_SOURCES.iter().any(|key| source.contains_key(*key)) || url.starts_with("file:");
        let name = package.get("name").map(py_str).unwrap_or_default();
        if local && !allowed.contains(&normalise(&name)) {
            return Err(EnvironmentError::Invalid(format!(
                "The model depends on the local package {}, which is not a snapshotted \
                 source: pass its working tree as a source",
                repr_str(&name)
            )));
        }
    }
    Ok(())
}

/// What building a source editable needs: its build system and its backend's hook,
/// `build_requirements`.
///
/// `directory` is the snapshot of the source with its `pyproject.toml`, `name` the
/// name of the source for messages, `python` the python version the hook runs
/// with and `pins` the pinned versions of build backends ([`load_constraints`]),
/// applied to the environment the hook runs in. The result is
/// `[build-system].requires` and the result of the backend's
/// `get_requires_for_build_editable`.
///
/// # Errors
///
/// [`EnvironmentError::Failed`]: the backend cannot be loaded or its hook fails.
pub fn build_requirements(
    directory: &Path,
    name: &str,
    python: &str,
    pins: &IndexMap<String, String>,
) -> Result<Vec<String>, EnvironmentError> {
    let project = read_toml(&directory.join("pyproject.toml"))?;
    let (requires, backend, paths) = match project.get("build-system") {
        None => (
            strings(&DEFAULT_REQUIRES),
            DEFAULT_BACKEND.to_owned(),
            Vec::new(),
        ),
        Some(system) => {
            let list = |key: &str| -> Vec<String> {
                system
                    .get(key)
                    .and_then(toml::Value::as_array)
                    .map(|a| a.iter().map(py_str).collect())
                    .unwrap_or_default()
            };
            let backend = system
                .get("build-backend")
                .map_or_else(|| DEFAULT_BACKEND.to_owned(), py_str);
            (list("requires"), backend, list("backend-path"))
        }
    };
    let work = tempfile::Builder::new().prefix("simrun-build-").tempdir()?;
    // the hook may write into the tree, never into the snapshot
    let shadow = shadow_tree(directory, &work.path().join("source"))?;
    let out = work.path().join("requires.json");
    let mut command = strings(&["run", "--no-project", "--isolated", "--python", python]);
    for requirement in requires.iter().chain(&pinned(&requires, pins)) {
        command.extend(["--with".to_owned(), requirement.clone()]);
    }
    command.extend(strings(&["--", "python", "-P", "-c", EDITABLE_HOOK]));
    command.extend([
        backend.clone(),
        shadow.display().to_string(),
        out.display().to_string(),
    ]);
    command.extend(paths);
    let dynamic = uv(&command, work.path())
        .and_then(|_| Ok(std::fs::read_to_string(&out)?))
        .and_then(|text| {
            serde_json::from_str::<Vec<serde_json::Value>>(&text)
                .map_err(|e| EnvironmentError::Invalid(e.to_string()))
        })
        .map_err(|error| {
            EnvironmentError::Failed(format!(
                "the build backend {} of the source {} cannot tell what an editable build \
                 needs: {error}",
                repr_str(&backend),
                repr_str(name)
            ))
        })?;
    let dynamic = dynamic.into_iter().map(|r| match r {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    });
    Ok(requires.into_iter().chain(dynamic).collect())
}

/// The table of a key of a table, created when it is missing.
fn table_of<'a>(
    table: &'a mut dyn toml_edit::TableLike,
    key: &str,
) -> Result<&'a mut dyn toml_edit::TableLike, EnvironmentError> {
    let item = table.entry(key).or_insert(toml_edit::table());
    item.as_table_like_mut()
        .ok_or_else(|| EnvironmentError::Invalid(format!("pyproject.toml: {key} is no table")))
}

/// The array of a key of a table, created when it is missing.
fn array_of<'a>(
    table: &'a mut dyn toml_edit::TableLike,
    key: &str,
) -> Result<&'a mut toml_edit::Array, EnvironmentError> {
    let item = table
        .entry(key)
        .or_insert(toml_edit::value(toml_edit::Array::new()));
    item.as_array_mut()
        .ok_or_else(|| EnvironmentError::Invalid(format!("pyproject.toml: {key} is no array")))
}

/// The `pyproject.toml` of the temporary project: the requirements of the worker,
/// the build requirements and the libraries as dependencies, the pins of the
/// backends the lock of the model does not have as constraints and the libraries
/// as sources at their shadows.
fn temporary_project(
    text: &str,
    path: &Path,
    requirements: &[String],
    constraints: &[&String],
    libraries: &[(String, &SourceProvenance)],
) -> Result<String, EnvironmentError> {
    let mut document = text.parse::<toml_edit::DocumentMut>().map_err(|e| {
        EnvironmentError::Invalid(format!("{}: {}", path.display(), strip(&e.to_string())))
    })?;
    let root = document.as_table_mut();
    let project = table_of(root, "project")?;
    let dependencies = array_of(project, "dependencies")?;
    for requirement in requirements {
        dependencies.push(requirement.as_str());
    }
    let tool = table_of(root, "tool")?;
    let uv = table_of(tool, "uv")?;
    let pins = array_of(uv, "constraint-dependencies")?;
    for pin in constraints {
        pins.push(pin.as_str());
    }
    let sources = table_of(uv, "sources")?;
    for (name, library) in libraries {
        let same: Vec<String> = sources
            .iter()
            .map(|(k, _)| k.to_owned())
            .filter(|k| normalise(k) == normalise(name))
            .collect();
        for key in same {
            sources.remove(&key); // the same package spelled otherwise
        }
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("path", format!("{SHADOWS_DIR}/{}", library.snapshot).into());
        sources.insert(name, toml_edit::value(entry));
    }
    Ok(document.to_string())
}

/// Lock the dependencies of the model with its libraries as snapshot paths,
/// `resolve_environment`.
///
/// `store` is the root of the run store, `model` the snapshot of the model
/// repository (which has the `pyproject.toml`), `libraries` the snapshots of the
/// libraries (each replaces the entry of `[tool.uv.sources]` of its package name,
/// the other entries are kept), `python` the python version of the image,
/// `simrun_version` the version of the simrun wheel of the image (part of the
/// hash; the service adds the hash of the wheels) and `build_constraints` the
/// pinned versions of the build backends ([`BUILD_CONSTRAINTS`] for None); a pin
/// of a package the `uv.lock` of the model does not have constrains the lock.
///
/// # Errors
///
/// [`EnvironmentError::Invalid`]: a snapshot has no `pyproject.toml`, the model
/// has no `uv.lock` (it would resolve against the live index and the hash would
/// drift), or the model depends on a local package which is not a snapshotted
/// source. [`EnvironmentError::Failed`]: `uv` fails to lock, or a build backend
/// cannot tell what an editable build needs.
pub fn resolve_environment(
    store: &Path,
    model: &SourceProvenance,
    libraries: &[SourceProvenance],
    python: &str,
    simrun_version: &str,
    build_constraints: Option<&Path>,
) -> Result<Environment, EnvironmentError> {
    let project = pyproject(store, model)?;
    let names = libraries
        .iter()
        .map(|library| package_name(&pyproject(store, library)?))
        .collect::<Result<Vec<_>, _>>()?;
    let model_lock = store.join(&model.snapshot).join("uv.lock");
    if !model_lock.is_file() {
        return Err(EnvironmentError::Invalid(format!(
            "The model {} has no uv.lock: run `uv lock` and commit it",
            repr_str(&model.name)
        )));
    }
    let pins = match build_constraints {
        Some(path) => load_constraints(path)?,
        None => default_constraints(),
    };
    let lock_bytes = std::fs::read(&model_lock)?;
    let locked: Vec<String> = packages(&parse_toml(
        &String::from_utf8_lossy(&lock_bytes),
        &model_lock,
    )?)
    .iter()
    .map(|p| normalise(&p.get("name").map(py_str).unwrap_or_default()))
    .collect();
    let mut builds: Vec<String> = Vec::new();
    for source in std::iter::once(model).chain(libraries) {
        let directory = store.join(&source.snapshot);
        for requirement in build_requirements(&directory, &source.name, python, &pins)? {
            if !builds.contains(&requirement) {
                builds.push(requirement);
            }
        }
    }
    // uv applies a source only to a dependency of the root, so the libraries are
    // dependencies of the temporary project, which locks their dependencies as
    // well; the worker requirements are always added: uv intersects the
    // requirements of a package, so the lock never resolves one below the floor of
    // the worker; the build requirements too, the pods build the sources in the
    // image
    let requirements: Vec<String> = strings(&WORKER_REQUIREMENTS)
        .into_iter()
        .chain(builds.iter().cloned())
        .chain(names.iter().cloned())
        .collect();
    // the backends at their pins, unless the lock of the model has them already
    let constraints: Vec<&String> = pins
        .iter()
        .filter(|(key, _)| !locked.contains(key))
        .map(|(_, pin)| pin)
        .collect();
    let sources: Vec<(String, &SourceProvenance)> =
        names.iter().cloned().zip(libraries.iter()).collect();
    let text = temporary_project(
        &std::fs::read_to_string(&project)?,
        &project,
        &requirements,
        &constraints,
        &sources,
    )?;
    let tmp = tempfile::Builder::new().prefix("simrun-env-").tempdir()?;
    // uv writes the metadata it builds into the shadows, never the snapshots
    let work = shadow_tree(&store.join(&model.snapshot), &tmp.path().join("project"))?;
    for name in ["pyproject.toml", "uv.lock"] {
        std::fs::remove_file(work.join(name))?;
    }
    std::fs::write(work.join("pyproject.toml"), text)?;
    std::fs::write(work.join("uv.lock"), &lock_bytes)?;
    for library in libraries {
        shadow_tree(
            &store.join(&library.snapshot),
            &work.join(SHADOWS_DIR).join(&library.snapshot),
        )?;
    }
    uv(&strings(&["lock", "--python", python]), &work).map_err(|error| match error {
        EnvironmentError::Failed(error) => EnvironmentError::Failed(format!(
            "The dependencies of the model cannot be locked with the requirements of the \
             worker {}, the build requirements {} and the libraries: {error}",
            WORKER_REQUIREMENTS.join(", "),
            builds.join(", ")
        )),
        other => other,
    })?;
    let lock = std::fs::read_to_string(work.join("uv.lock"))?;
    let mut allowed = vec![package_name(&project)?];
    allowed.extend(names.iter().cloned());
    reject_host_paths(&lock, &allowed)?;
    let mut export = strings(&[
        "export",
        "--frozen",
        "--no-emit-project",
        "--no-dev",
        "--no-default-groups",
        "--no-header",
        "--no-annotate",
        // the indexes of the lock, e.g. one of develop builds beside PyPI
        "--emit-index-url",
        "--python",
        python,
    ]);
    for name in &names {
        export.extend(["--no-emit-package".to_owned(), name.clone()]);
    }
    let requirements = uv(&export, &work)?;
    let digest = hex(&Sha256::digest(
        format!("{python}\n{simrun_version}\n{lock}").as_bytes(),
    ));
    Ok(Environment {
        lock,
        lock_sha256: digest,
        python: python.to_owned(),
        simrun_version: simrun_version.to_owned(),
        editable: std::iter::once(model)
            .chain(libraries)
            .map(|s| s.snapshot.clone())
            .collect(),
        requirements,
        build_requirements: builds,
    })
}

/// The bytes as lower case hexadecimal digits, `hexdigest()`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Reference of the image of an environment in the registry, `image_ref`: the
/// Dockerfile of the image ([`dockerfile`]) with the lock is the identity of the
/// image, so another base image or other system packages give another image
/// instead of the one built before.
pub fn image_ref(env: &Environment, registry: &str, dockerfile_text: &str) -> String {
    let digest = hex(&Sha256::digest(
        format!("{}\n{dockerfile_text}", env.lock_sha256).as_bytes(),
    ));
    format!("{registry}/simrun-env:{}", &digest[..16])
}

/// Dockerfile of the image: the dependencies, build backends and `simrun`, no
/// source, `dockerfile`.
///
/// The packages are installed with their bytecode compiled, so a pod does not
/// compile the modules it imports, and with the downloads of uv in a cache of
/// `BuildKit` ([`UV_CACHE`]), so a build after a change of a dependency downloads
/// only what changed. `simrun` and its binaries `simrun-bin` are the last layer: a
/// new harness rebuilds only it. The pinned requirements are written with a
/// heredoc, and the wheels are copied from the harness image ([`HARNESS_DIR`] of
/// the image of the service), so the build context is the Dockerfile alone. The
/// model and the libraries are installed at pod start.
///
/// `base_image` is the base image with uv and the python of the environment in the
/// registry of the cluster, `wheel` and `bin_wheel` the file names of the wheels of
/// simrun and `simrun-bin` in [`HARNESS_DIR`] of `harness_image`, and
/// `system_packages` the Debian packages installed before the requirements (`git`
/// as well when a requirement is locked from a git repository).
pub fn dockerfile(
    env: &Environment,
    base_image: &str,
    wheel: &str,
    system_packages: &[String],
    bin_wheel: &str,
    harness_image: &str,
) -> String {
    let mut packages: Vec<&str> = system_packages.iter().map(String::as_str).collect();
    if env.requirements.contains(GIT_REQUIREMENT) && !packages.contains(&"git") {
        packages.push("git"); // uv clones a dependency locked from git
    }
    let system = if packages.is_empty() {
        String::new()
    } else {
        format!(
            "RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf \
             /var/lib/apt/lists/*\n",
            packages.join(" ")
        )
    };
    let strategy = if env.requirements.lines().any(|l| l.starts_with(EXTRA_INDEX)) {
        INDEX_STRATEGY
    } else {
        ""
    };
    let uv_run =
        format!("RUN --mount=type=cache,id=simrun-uv,target={UV_CACHE} UV_CACHE_DIR={UV_CACHE}");
    format!(
        "FROM {base_image}\n\
         {system}\
         ENV UV_PYTHON_DOWNLOADS=never UV_LINK_MODE=copy VIRTUAL_ENV=/opt/venv \
         PATH=\"/opt/venv/bin:$PATH\"\n\
         RUN uv venv /opt/venv --python {python}\n\
         RUN cat > /tmp/requirements.txt <<'SIMRUN_REQUIREMENTS'\n\
         {requirements}\n\
         SIMRUN_REQUIREMENTS\n\
         {uv_run} uv pip install --no-deps --compile-bytecode {strategy}-r \
         /tmp/requirements.txt && rm /tmp/requirements.txt\n\
         COPY --from={harness_image} {HARNESS_DIR}/{wheel} {HARNESS_DIR}/{bin_wheel} /tmp/\n\
         {uv_run} uv pip install --no-deps --compile-bytecode /tmp/{wheel} /tmp/{bin_wheel} && \
         rm /tmp/{wheel} /tmp/{bin_wheel}\n",
        python = env.python,
        requirements = rstrip(&env.requirements),
    )
}
