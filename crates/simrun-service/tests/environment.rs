//! The environment of a run, the tests of `tests/test_environment.py`, the goldens
//! of `scripts/rust_parity.py` (`environment.json`: the Dockerfiles and the image
//! references, the base images, the names and the constraints files) and the
//! python and the Rust implementation on the same snapshots.
//!
//! The tests which lock run `uv` of the `PATH` (with the index, or its cache);
//! without it they say so and pass. The comparison with python takes the python of
//! the virtual environment of the checkout (`.venv`) or `SIMRUN_PYTHON`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use indexmap::IndexMap;
use serde_json::{Value as Json, json};
use simrun_core::config::ClusterConfig;
use simrun_core::store::SourceProvenance;
use simrun_service::environment::{
    BUILD_CONSTRAINTS, Environment, EnvironmentError, UV_CACHE, default_constraints, dockerfile,
    image_ref, load_constraints, normalise, parse_constraints, resolve_environment,
};

const BIN: &str = "simrun_bin-0.1.0-py3-none-manylinux_2_28_x86_64.whl";
const HARNESS: &str = "reg:5000/simrun-service:0.1.0";
const LOCK: &str = "version = 1\nrevision = 5\nrequires-python = \">=3.14\"\n";

/// Whether `uv` runs; the tests which lock pass without it.
fn has_uv() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let found = Command::new("uv")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            eprintln!("no uv on the PATH: the environments are not locked");
        }
        found
    })
}

macro_rules! needs_uv {
    () => {
        if !has_uv() {
            return;
        }
    };
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn append(path: &Path, text: &str) {
    let mut old = std::fs::read_to_string(path).unwrap();
    old.push_str(text);
    std::fs::write(path, old).unwrap();
}

fn provenance(name: &str, snapshot: &str) -> SourceProvenance {
    serde_json::from_value(json!({
        "name": name, "branch": null, "commit": "0".repeat(40), "dirty": false,
        "changed_files": [], "diff_sha256": "0".repeat(64), "snapshot": snapshot, "patch": null,
    }))
    .unwrap()
}

fn project(root: &Path, name: &str, deps: &[&str], sources: &str) {
    let dependencies: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
    write(
        &root.join("pyproject.toml"),
        &format!(
            "[project]\nname = \"{name}\"\nversion = \"0.1\"\nrequires-python = \">=3.14\"\n\
             dependencies = [{}]\n{sources}",
            dependencies.join(", ")
        ),
    );
}

struct Made {
    store: PathBuf,
    model: SourceProvenance,
    libs: Vec<SourceProvenance>,
}

fn make(tmp: &Path, lib_deps: &[&str], name: &str) -> Made {
    let store = tmp.join(name);
    project(&store.join("snap/extra"), "extra", &[], "");
    write(&store.join("snap/model/uv.lock"), LOCK);
    project(&store.join("snap/model"), "model", &["lib"], "");
    project(&store.join("snap/lib"), "lib", lib_deps, "");
    Made {
        store,
        model: provenance("model", "snap/model"),
        libs: vec![
            provenance("lib", "snap/lib"),
            provenance("extra", "snap/extra"),
        ],
    }
}

fn resolve(made: &Made) -> Result<Environment, EnvironmentError> {
    resolve_environment(&made.store, &made.model, &made.libs, "3.14", "0.1.0", None)
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn plain(requirements: &str) -> Environment {
    Environment {
        lock: "l".into(),
        lock_sha256: "ab".repeat(32),
        python: "3.14".into(),
        simrun_version: "1".into(),
        editable: Vec::new(),
        requirements: requirements.into(),
        build_requirements: Vec::new(),
    }
}

fn docker(env: &Environment, wheel: &str, packages: &[&str]) -> String {
    let packages: Vec<String> = packages.iter().map(|&p| p.to_owned()).collect();
    dockerfile(env, "reg:5000/uv:1", wheel, &packages, BIN, HARNESS)
}

/// The names of pinned requirements, `_lines`.
fn names(requirements: &str) -> Vec<&str> {
    requirements
        .lines()
        .map(|l| l.split("==").next().unwrap_or(""))
        .collect()
}

/// The versions of the packages of a lock.
fn versions(lock: &str) -> IndexMap<String, String> {
    let lock: toml::Table = lock.parse().unwrap();
    lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let version = p.get("version").and_then(|v| v.as_str()).unwrap_or("");
            (p["name"].as_str().unwrap().to_owned(), version.to_owned())
        })
        .collect()
}

#[test]
fn snapshot_dependency_in_lock() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &["extra"], "store");
    let env = resolve(&made).unwrap();
    assert!(env.lock.contains("name = \"extra\""));
    assert!(!env.lock.contains("name = \"pydantic\"") || env.requirements.contains("pydantic"));
    assert_eq!(env.editable, ["snap/model", "snap/lib", "snap/extra"]);
    assert_eq!(env.python, "3.14");
}

#[test]
fn lock_independent_of_store_location() {
    needs_uv!();
    let dir = tmp();
    let a = resolve(&make(&dir.path().join("a"), &["extra"], "store")).unwrap();
    let b = resolve(&make(&dir.path().join("b"), &["extra"], "mnt")).unwrap();
    assert_eq!(a.lock_sha256, b.lock_sha256);
}

#[test]
fn hash_stable() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &["extra"], "store");
    assert_eq!(
        resolve(&made).unwrap().lock_sha256,
        resolve(&made).unwrap().lock_sha256
    );
}

#[test]
fn hash_changes_with_dependencies() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    let before = resolve(&made).unwrap();
    project(&made.store.join("snap/lib"), "lib", &["extra"], "");
    assert_ne!(resolve(&made).unwrap().lock_sha256, before.lock_sha256);
}

#[test]
fn hash_changes_with_simrun_version() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    let a = resolve(&made).unwrap();
    let b =
        resolve_environment(&made.store, &made.model, &made.libs, "3.14", "0.2.0", None).unwrap();
    assert_ne!(a.lock_sha256, b.lock_sha256);
}

#[test]
fn existing_sources_overridden_by_name() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    project(
        &made.store.join("snap/model"),
        "model",
        &["lib"],
        "[tool.uv.sources]\nlib = { path = \"/does/not/exist\" }\n",
    );
    let env = resolve(&made).unwrap();
    assert!(!env.lock.contains("/does/not/exist"));
}

#[test]
fn unsnapshotted_path_dependency_rejected() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    let other = dir.path().join("other");
    project(&other, "other", &[], "");
    project(
        &made.store.join("snap/model"),
        "model",
        &["lib", "other"],
        &format!(
            "[tool.uv.sources]\nother = {{ path = \"{}\" }}\n",
            other.display()
        ),
    );
    let error = resolve(&made).unwrap_err();
    assert!(matches!(error, EnvironmentError::Invalid(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("'other'"), "{message}");
    assert!(
        message.contains("which is not a snapshotted source"),
        "{message}"
    );
}

#[test]
fn dev_group_not_in_requirements() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    append(
        &made.store.join("snap/model/pyproject.toml"),
        "[dependency-groups]\ndev = [\"pytest\"]\n",
    );
    let env = resolve(&made).unwrap();
    assert!(env.lock.contains("name = \"pytest\""));
    assert!(!env.requirements.contains("pytest==") && !env.requirements.contains("\npytest"));
    assert!(env.requirements.contains("pydantic"));
}

#[test]
fn missing_lock() {
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    std::fs::remove_file(made.store.join("snap/model/uv.lock")).unwrap();
    let error = resolve(&made).unwrap_err();
    assert_eq!(
        error,
        EnvironmentError::Invalid(
            "The model 'model' has no uv.lock: run `uv lock` and commit it".into()
        )
    );
}

#[test]
fn image_ref_of_the_lock_and_the_dockerfile() {
    let env = plain("");
    let reference = image_ref(&env, "reg:5000", "FROM a\n");
    assert!(reference.starts_with("reg:5000/simrun-env:"));
    assert_eq!(reference.rsplit(':').next().unwrap().len(), 16);
    assert_eq!(reference, image_ref(&env, "reg:5000", "FROM a\n"));
    // the image of another Dockerfile, e.g. another base image or other system
    // packages, is another image, not the one built before
    assert_ne!(reference, image_ref(&env, "reg:5000", "FROM b\n"));
    let other = Environment {
        lock_sha256: "cd".repeat(32),
        ..plain("")
    };
    assert_ne!(reference, image_ref(&other, "reg:5000", "FROM a\n"));
}

#[test]
fn dockerfile_installs_the_system_packages() {
    let env = plain("pydantic==2.14.1\n");
    let text = docker(&env, "simrun-0.1.0.whl", &["libexpat1", "zlib1g"]);
    let install = text.lines().find(|l| l.contains("apt-get")).unwrap();
    assert!(install.contains("apt-get install -y --no-install-recommends libexpat1 zlib1g"));
    assert!(install.contains("rm -rf /var/lib/apt/lists/*"));
    // before the requirements, whose wheels link the libraries
    assert!(text.find("apt-get").unwrap() < text.find("uv pip install").unwrap());
    assert!(!docker(&env, "simrun-0.1.0.whl", &[]).contains("apt-get"));
}

#[test]
fn dockerfile_has_no_source() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &["extra"], "store");
    let base = "reg:5000/astral-sh/uv:0.13.7-python3.14-trixie-slim@sha256:00";
    let env = resolve(&made).unwrap();
    let text = dockerfile(&env, base, "simrun-0.1.0.whl", &[], BIN, HARNESS);
    assert!(text.starts_with(&format!("FROM {base}\n")));
    // the wheels come from the harness image, the context is the Dockerfile alone
    assert_eq!(text.matches("COPY").count(), 1);
    assert!(text.contains(&format!(
        "COPY --from={HARNESS} /opt/simrun/simrun-0.1.0.whl /opt/simrun/{BIN} /tmp/"
    )));
    assert!(text.contains(&format!(
        "--no-deps --compile-bytecode /tmp/simrun-0.1.0.whl /tmp/{BIN}"
    )));
    assert!(!text.contains("uv pip install simrun"));
    assert!(!text.contains("snap/"));
    assert!(!text.contains("file://"));
    assert!(text.contains("pydantic") && !text.contains("extra=="));
}

#[test]
fn missing_pyproject() {
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    std::fs::remove_file(made.store.join("snap/lib/pyproject.toml")).unwrap();
    let error = resolve(&made).unwrap_err();
    assert_eq!(
        error,
        EnvironmentError::Invalid(format!(
            "The source 'lib' has no pyproject.toml: {}",
            made.store.join("snap/lib/pyproject.toml").display()
        ))
    );
}

#[test]
fn normalised_names() {
    needs_uv!();
    let dir = tmp();
    let store = dir.path().join("store");
    write(&store.join("snap/model/uv.lock"), LOCK);
    project(
        &store.join("snap/model"),
        "My_Model",
        &["my.lib", "pydantic[email]>=2.5"],
        "",
    );
    project(&store.join("snap/lib"), "my_lib", &[], "");
    let made = Made {
        store,
        model: provenance("model", "snap/model"),
        libs: vec![provenance("lib", "snap/lib")],
    };
    let env = resolve(&made).unwrap();
    assert!(env.lock.contains("name = \"my-lib\""));
    assert!(
        env.lock
            .contains("{ name = \"pydantic\", specifier = \">=2.14\" }")
    );
}

fn build_system(path: &Path, requires: &[&str], backend: &str) {
    let requires: Vec<String> = requires.iter().map(|r| format!("'{r}'")).collect();
    append(
        path,
        &format!(
            "[build-system]\nrequires = [{}]\nbuild-backend = '{backend}'\n",
            requires.join(", ")
        ),
    );
}

#[test]
fn build_requirements_in_the_image() {
    needs_uv!();
    // the snapshots are installed without build isolation and without an index at
    // pod start: their build backends, also the requirements of an editable build of
    // the backend (`editables` of hatchling), must be in the image
    let dir = tmp();
    let made = make(dir.path(), &["extra"], "store");
    build_system(
        &made.store.join("snap/model/pyproject.toml"),
        &["hatchling"],
        "hatchling.build",
    );
    build_system(
        &made.store.join("snap/lib/pyproject.toml"),
        &["setuptools>=61"],
        "setuptools.build_meta",
    );
    let env = resolve(&made).unwrap();
    assert!(env.build_requirements.contains(&"hatchling".to_owned()));
    assert!(
        env.build_requirements
            .contains(&"setuptools>=61".to_owned())
    );
    assert!(
        env.build_requirements
            .iter()
            .any(|r| r.starts_with("editables"))
    );
    let lines = names(&env.requirements);
    for name in ["hatchling", "editables", "setuptools"] {
        assert!(lines.contains(&name), "{name}: {lines:?}");
    }
    let text = docker(&env, "simrun-0.1.0.whl", &[]);
    assert!(text.contains("hatchling==") && text.contains("editables=="));
}

#[test]
fn default_build_system() {
    needs_uv!();
    // without [build-system] a project is built with the legacy backend of setuptools
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    let env = resolve(&made).unwrap();
    assert!(
        env.build_requirements
            .contains(&"setuptools>=40.8.0".to_owned())
    );
    assert!(names(&env.requirements).contains(&"setuptools"));
}

#[test]
fn failing_build_backend() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    build_system(
        &made.store.join("snap/lib/pyproject.toml"),
        &[],
        "no_such_backend",
    );
    let error = resolve(&made).unwrap_err();
    assert!(matches!(error, EnvironmentError::Failed(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.starts_with(
            "the build backend 'no_such_backend' of the source 'lib' cannot tell what an \
             editable build needs: uv run failed with exit code 1: "
        ),
        "{message}"
    );
    assert!(message.contains("no_such_backend"), "{message}");
}

/// Every entry below `root` with its mode and its content or link target.
fn tree(root: &Path) -> Vec<(String, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let content = if meta.file_type().is_symlink() {
                std::fs::read_link(&path)
                    .unwrap()
                    .display()
                    .to_string()
                    .into_bytes()
            } else if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                stack.push(path.clone());
                Vec::new()
            };
            let name = path.strip_prefix(root).unwrap().display().to_string();
            found.push((name, meta.mode(), content));
        }
    }
    found.sort();
    found
}

#[test]
fn resolve_never_writes_a_snapshot() {
    needs_uv!();
    // a library of setuptools with dynamic metadata: locking builds its metadata,
    // which setuptools writes next to its sources (`*.egg-info`)
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    let lib = made.store.join("snap/lib");
    write(
        &lib.join("pyproject.toml"),
        "[build-system]\nrequires = [\"setuptools>=61\"]\n\
         build-backend = \"setuptools.build_meta\"\n\
         [project]\nname = \"lib\"\ndynamic = [\"version\", \"readme\"]\n\
         requires-python = \">=3.14\"\ndependencies = []\n\
         [tool.setuptools.dynamic]\n\
         version = {attr = \"lib.__version__\"}\nreadme = {file = \"README.txt\"}\n",
    );
    write(&lib.join("src/lib/__init__.py"), "__version__ = \"0.3\"\n");
    write(&lib.join("README.txt"), "lib\n");
    write(&made.store.join("snap/model/main.py"), "print(1)\n");
    let snap = made.store.join("snap");
    let trees = || -> Vec<_> {
        ["model", "lib", "extra"]
            .map(|d| tree(&snap.join(d)))
            .into()
    };
    let before = trees();
    let env = resolve(&made).unwrap();
    assert!(env.lock.contains("name = \"lib\""));
    assert_eq!(trees(), before);
}

#[test]
fn build_backends_are_pinned_by_the_constraints_of_the_service() {
    needs_uv!();
    let dir = tmp();
    let made = make(dir.path(), &[], "store");
    build_system(
        &made.store.join("snap/model/pyproject.toml"),
        &["hatchling"],
        "hatchling.build",
    );
    let env = resolve(&made).unwrap();
    let pins = default_constraints();
    let locked = versions(&env.lock);
    // the backend and what it asks for are the versions of the constraints, not
    // the newest of the index, so a release of a backend changes no lock
    for name in ["hatchling", "editables"] {
        assert_eq!(pins[name], format!("{name}=={}", locked[name]));
    }
    // a constraints file of the service with another pin wins
    let other = dir.path().join("constraints.txt");
    std::fs::write(
        &other,
        "# raised by hand\nhatchling==1.33.0\neditables == 0.6\n",
    )
    .unwrap();
    assert_eq!(
        load_constraints(&other).unwrap(),
        IndexMap::from([
            ("hatchling".to_owned(), "hatchling==1.33.0".to_owned()),
            ("editables".to_owned(), "editables==0.6".to_owned()),
        ])
    );
    let pinned = resolve_environment(
        &made.store,
        &made.model,
        &made.libs,
        "3.14",
        "0.1.0",
        Some(&other),
    )
    .unwrap();
    assert_eq!(versions(&pinned.lock)["hatchling"], "1.33.0");
    // a pin is applied: a version which is not available fails the resolve
    std::fs::write(&other, "hatchling==999.0.0\n").unwrap();
    let error = resolve_environment(
        &made.store,
        &made.model,
        &made.libs,
        "3.14",
        "0.1.0",
        Some(&other),
    )
    .unwrap_err();
    assert!(error.to_string().contains("hatchling==999.0.0"), "{error}");
}

#[test]
fn the_constraints_file_names_exact_versions() {
    let dir = tmp();
    let bad = dir.path().join("constraints.txt");
    std::fs::write(&bad, "hatchling>=1\n").unwrap();
    assert_eq!(
        load_constraints(&bad).unwrap_err(),
        EnvironmentError::Invalid(format!(
            "{}: 'hatchling>=1' is no pin <name>==<version>",
            bad.display()
        ))
    );
}

#[test]
fn dockerfile_installs_git_for_a_git_dependency() {
    // uv needs git to install a dependency locked from a git repository, e.g.
    // `pkpdsim @ git+https://...` of a branch of a model; the slim base has none
    let env = plain("pydantic==2.14.1\n");
    assert!(!docker(&env, "w.whl", &["libexpat1"]).contains("git"));
    let pinned = "pkpdsim @ git+https://github.com/matthiaskoenig/pkpdsim@9065f38\n";
    let with_git = plain(&format!("{}{pinned}", env.requirements));
    let text = docker(&with_git, "w.whl", &["libexpat1"]);
    let install = text.lines().find(|l| l.contains("apt-get")).unwrap();
    assert!(install.contains("--no-install-recommends libexpat1 git "));
    assert_eq!(
        docker(&with_git, "w.whl", &[])
            .matches("apt-get install")
            .count(),
        1
    );
}

#[test]
fn an_extra_index_is_searched_for_every_package() {
    // a lock with a package of another index, e.g. the develop builds of
    // libroadrunner which sbmlsim takes from its own index, installs from it
    let install = |requirements: &str| {
        let text = docker(&plain(requirements), "w.whl", &[]);
        text.lines()
            .find(|l| l.contains("/tmp/requirements.txt &&"))
            .unwrap()
            .to_owned()
    };
    let pypi = "--index-url https://pypi.org/simple\npydantic==2.14.1\n";
    assert!(!install(pypi).contains("--index-strategy"));
    let extra = "--index-url https://pypi.org/simple\n--extra-index-url https://example.org/simple/\n\
                 libroadrunner==2.12.0.dev714\n";
    assert!(install(extra).contains("--index-strategy unsafe-best-match -r /tmp/requirements.txt"));
}

#[test]
fn dockerfile_compiles_bytecode_and_caches_the_downloads() {
    // a pod imports from bytecode compiled in the image, not compiled anew in every
    // pod (about 20 s for the scientific stack); the wheels uv downloads stay in a
    // cache of BuildKit, outside of the image, for the next build
    let text = docker(&plain("pydantic==2.14.1\n"), "w.whl", &[]);
    let installs: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("uv pip install"))
        .collect();
    assert_eq!(installs.len(), 2);
    for line in installs {
        assert!(line.contains("--compile-bytecode"));
        assert!(line.starts_with(&format!(
            "RUN --mount=type=cache,id=simrun-uv,target={UV_CACHE}"
        )));
    }
    assert!(text.contains(&format!("UV_CACHE_DIR={UV_CACHE}")));
}

fn golden() -> Json {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../simrun-core/tests/data/parity/environment.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn text(value: &Json) -> String {
    value.as_str().unwrap().to_owned()
}

#[test]
fn the_dockerfiles_and_image_refs_of_python() {
    let golden = golden();
    let cases = golden["dockerfiles"].as_array().unwrap();
    assert!(cases.len() >= 80);
    for case in cases {
        let env = Environment {
            lock_sha256: text(&case["lock_sha256"]),
            python: text(&case["python"]),
            requirements: text(&case["requirements"]),
            ..plain("")
        };
        let packages: Vec<String> = case["system_packages"]
            .as_array()
            .unwrap()
            .iter()
            .map(text)
            .collect();
        let found = dockerfile(
            &env,
            &text(&case["base_image"]),
            &text(&case["wheel"]),
            &packages,
            &text(&case["bin_wheel"]),
            &text(&case["harness_image"]),
        );
        assert_eq!(found, text(&case["dockerfile"]), "{case}");
        assert_eq!(
            image_ref(&env, &text(&case["registry"]), &found),
            text(&case["image_ref"])
        );
    }
}

#[test]
fn the_base_images_of_python() {
    for case in golden()["bases"].as_array().unwrap() {
        let mut cluster = ClusterConfig::with_registry(case["registry"].as_str().unwrap());
        cluster.base_image = text(&case["base_image"]);
        assert_eq!(cluster.base_image_ref(), text(&case["base_image_ref"]));
    }
}

#[test]
fn the_names_and_constraints_of_python() {
    let golden = golden();
    for (name, normalised) in golden["names"].as_object().unwrap() {
        assert_eq!(normalise(name), text(normalised), "{name}");
    }
    for case in golden["constraints"].as_array().unwrap() {
        let found = match parse_constraints(case["text"].as_str().unwrap(), "<path>") {
            Ok(pins) => json!({"pins": pins}),
            Err(error) => json!({"error": error.to_string()}),
        };
        let mut expected = case.clone();
        expected.as_object_mut().unwrap().remove("text");
        assert_eq!(found, expected, "{case}");
    }
    let pins: IndexMap<String, String> =
        serde_json::from_value(golden["build_constraints"].clone()).unwrap();
    assert_eq!(default_constraints(), pins);
    assert_eq!(
        parse_constraints(BUILD_CONSTRAINTS, "b").unwrap(),
        default_constraints()
    );
}

fn python() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SIMRUN_PYTHON") {
        return Some(PathBuf::from(path));
    }
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    if venv.is_file() {
        Some(venv)
    } else {
        eprintln!("no python of the checkout (.venv): the python side is not run");
        None
    }
}

const PYTHON_RESOLVE: &str = r#"
import json, sys
from pathlib import Path
from simrun.environment import dockerfile, image_ref, resolve_environment
from simrun.snapshot import SourceProvenance

store, sources = Path(sys.argv[1]), json.loads(sys.argv[2])
model, *libraries = [SourceProvenance.model_validate(s) for s in sources]
try:
    env = resolve_environment(store, model, libraries, simrun_version="0.4.0+00")
except (ValueError, RuntimeError) as error:
    print(json.dumps({"error": type(error).__name__, "message": str(error)}))
    sys.exit(0)
text = dockerfile(
    env, "reg:5000/uv:1", "w.whl", ["libexpat1"], bin_wheel="b.whl", harness_image="h:1"
)
print(json.dumps({
    "lock": env.lock, "lock_sha256": env.lock_sha256, "requirements": env.requirements,
    "build_requirements": list(env.build_requirements), "editable": env.editable,
    "dockerfile": text, "image_ref": image_ref(env, "reg:5000", text),
}))
"#;

/// The answer of the Rust implementation in the form of `PYTHON_RESOLVE`.
fn rust_resolve(made: &Made) -> Json {
    match resolve_environment(
        &made.store,
        &made.model,
        &made.libs,
        "3.14",
        "0.4.0+00",
        None,
    ) {
        Ok(env) => {
            let packages = ["libexpat1".to_owned()];
            let text = dockerfile(&env, "reg:5000/uv:1", "w.whl", &packages, "b.whl", "h:1");
            json!({
                "lock": env.lock, "lock_sha256": env.lock_sha256,
                "requirements": env.requirements, "build_requirements": env.build_requirements,
                "editable": env.editable, "image_ref": image_ref(&env, "reg:5000", &text),
                "dockerfile": text,
            })
        }
        Err(error) => {
            let kind = match error {
                EnvironmentError::Invalid(_) => "ValueError",
                _ => "RuntimeError",
            };
            json!({"error": kind, "message": error.to_string()})
        }
    }
}

fn python_resolve(python: &Path, made: &Made) -> Json {
    let sources: Vec<&SourceProvenance> = std::iter::once(&made.model).chain(&made.libs).collect();
    let output = Command::new(python)
        .arg("-c")
        .arg(PYTHON_RESOLVE)
        .arg(&made.store)
        .arg(serde_json::to_string(&sources).unwrap())
        .output()
        .expect("python runs");
    assert!(
        output.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("python answers JSON")
}

#[test]
fn python_and_rust_resolve_the_same_environments() {
    needs_uv!();
    let Some(python) = python() else { return };
    let dir = tmp();
    let mut scenarios: Vec<(&str, Made)> = Vec::new();
    // the libraries as sources, a dependency between them
    scenarios.push((
        "plain",
        make(&dir.path().join("plain"), &["extra"], "store"),
    ));
    // build systems with an editable hook, a source overridden by name
    let made = make(&dir.path().join("builds"), &[], "store");
    project(
        &made.store.join("snap/model"),
        "My_Model",
        &["lib", "pydantic[email]>=2.5"],
        "# a comment\n[tool.uv]\nconstraint-dependencies = [\"pyyaml>=6\"]\n\
         [tool.uv.sources]\nLib = { path = \"/does/not/exist\" }\n",
    );
    build_system(
        &made.store.join("snap/model/pyproject.toml"),
        &["hatchling"],
        "hatchling.build",
    );
    build_system(
        &made.store.join("snap/lib/pyproject.toml"),
        &["setuptools>=61"],
        "setuptools.build_meta",
    );
    append(
        &made.store.join("snap/model/pyproject.toml"),
        "[dependency-groups]\ndev = [\"pytest\"]\n",
    );
    scenarios.push(("builds", made));
    // refusals: a local package which is no source, a model without lock
    let made = make(&dir.path().join("host"), &[], "store");
    let other = dir.path().join("host/other");
    project(&other, "other", &[], "");
    project(
        &made.store.join("snap/model"),
        "model",
        &["lib", "other"],
        &format!(
            "[tool.uv.sources]\nother = {{ path = \"{}\" }}\n",
            other.display()
        ),
    );
    scenarios.push(("host path", made));
    let made = make(&dir.path().join("nolock"), &[], "store");
    std::fs::remove_file(made.store.join("snap/model/uv.lock")).unwrap();
    scenarios.push(("no lock", made));
    for (name, made) in &scenarios {
        let expected = python_resolve(&python, made);
        assert_eq!(rust_resolve(made), expected, "{name}");
    }
}
