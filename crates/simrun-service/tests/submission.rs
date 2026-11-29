//! The submission with environments and images, the tests of
//! `tests/service/test_api.py` which resolve, build and submit, on a fake backend
//! which runs images.
//!
//! The tests which resolve an environment run `uv` of the `PATH` (with the index,
//! or its cache); without it they say so and pass.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::{Service, Submit};
use serde_json::json;
use simrun_core::backend::BackendError;
use simrun_core::store::{RunRecord, RunState, SourceProvenance, TaskState};
use simrun_service::controller::Waits;
use simrun_service::submission::{ENVIRONMENT_LOCK, Images};
use simrun_service::testing::{Call, FakeBackend};

const HARNESS: &str = "localhost:5000/simrun-service:0.1.0";

fn has_uv() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let found = Command::new("uv")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            eprintln!("no uv on the PATH: the environments are not resolved");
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

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn wheel(dir: &Path) -> PathBuf {
    let path = dir.join("simrun-0.1.0-py3-none-any.whl");
    std::fs::write(&path, b"wheel").unwrap();
    path
}

fn bin_wheel(dir: &Path) -> PathBuf {
    let path = dir.join("simrun_bin-0.1.0-py3-none-manylinux_2_28_x86_64.whl");
    std::fs::write(&path, b"binaries").unwrap();
    path
}

/// The images of a service with both wheels and the harness image.
fn images(dir: &Path) -> Images {
    Images {
        simrun_wheel: Some(wheel(dir)),
        simrun_bin_wheel: Some(bin_wheel(dir)),
        harness_image: Some(HARNESS.to_owned()),
        ..Images::default()
    }
}

/// A backend which runs images.
fn backend() -> Arc<FakeBackend> {
    let backend = Arc::new(FakeBackend::default());
    backend.set_runs_images(true);
    backend
}

/// The service of a directory with its own wheels on a backend which runs images.
fn service(dir: &Path, backend: Arc<FakeBackend>, images: Images) -> Service {
    Service::with_images(dir, backend, images)
}

/// The snapshot of a model with a `pyproject.toml` (and its `uv.lock`) in the store.
fn model(store: &Path, lock: bool) -> SourceProvenance {
    let model = store.join("snapshots/model/a");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(
        model.join("pyproject.toml"),
        "[project]\nname = \"model\"\nversion = \"0.1\"\nrequires-python = \">=3.14\"\n\
         dependencies = []\n",
    )
    .unwrap();
    if lock {
        std::fs::write(
            model.join("uv.lock"),
            "version = 1\nrevision = 5\nrequires-python = \">=3.14\"\n",
        )
        .unwrap();
    }
    serde_json::from_value(json!({
        "name": "model", "branch": "develop", "commit": "0".repeat(40), "dirty": true,
        "changed_files": ["M a.py", "?? b.py"], "diff_sha256": "ab".repeat(32),
        "snapshot": "snapshots/model/a", "patch": null,
    }))
    .unwrap()
}

fn with_model(service: &Service, lock: bool) -> Submit {
    Submit {
        sources: vec![model(&service.root, lock)],
        ..Submit::default()
    }
}

fn message(record: &RunRecord) -> &str {
    record.message.as_deref().unwrap_or("")
}

fn builds(backend: &FakeBackend) -> Vec<(String, Vec<String>)> {
    backend
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::BuildImage(reference, files) => Some((reference, files)),
            _ => None,
        })
        .collect()
}

fn kinds(backend: &FakeBackend) -> Vec<&'static str> {
    backend.calls().iter().map(Call::kind).collect()
}

/// A build which waits until the test releases it.
#[derive(Default)]
struct SlowBuild {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl SlowBuild {
    fn install(self: &Arc<Self>, backend: &FakeBackend) {
        let slow = Arc::clone(self);
        backend.hooks(|h| {
            h.before_build = Some(Arc::new(move |_: &str| {
                let mut state = slow.state.lock().unwrap();
                state.0 = true;
                slow.changed.notify_all();
                let (state, timeout) = slow
                    .changed
                    .wait_timeout_while(state, Duration::from_secs(30), |s| !s.1)
                    .unwrap();
                assert!(
                    state.1 && !timeout.timed_out(),
                    "the build was not released"
                );
            }));
        });
    }

    fn wait_building(&self) {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(30), |s| !s.0)
            .unwrap();
        assert!(state.0, "no build started");
    }

    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// Releases a slow build when the test ends, also when it fails.
struct Release(Arc<SlowBuild>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[test]
fn an_image_needs_the_wheels_and_the_harness_image() {
    needs_uv!();
    let dir = tmp();
    for (missing, images) in [
        (
            "simrun_bin_wheel",
            Images {
                simrun_wheel: Some(wheel(dir.path())),
                ..Images::default()
            },
        ),
        (
            "harness_image",
            Images {
                simrun_wheel: Some(wheel(dir.path())),
                simrun_bin_wheel: Some(bin_wheel(dir.path())),
                ..Images::default()
            },
        ),
    ] {
        let run = tempfile::tempdir_in(dir.path()).unwrap();
        let service = service(run.path(), backend(), images);
        let record = service.submit(with_model(&service, true));
        assert_eq!(record.state, RunState::Failed);
        assert_eq!(
            message(&record),
            format!("the service has no {missing} to build with")
        );
        assert!(!kinds(&service.backend).contains(&"build_image"));
    }
}

#[test]
fn image_built_once() {
    needs_uv!();
    let dir = tmp();
    let service = service(dir.path(), backend(), images(dir.path()));
    let first = service.submit(with_model(&service, true));
    let second = service.submit(with_model(&service, true));
    assert_eq!(first.state, RunState::Queued, "{}", message(&first));
    let found = builds(&service.backend);
    assert_eq!(found.len(), 1);
    let (reference, files) = &found[0];
    assert!(reference.starts_with("localhost:5000/simrun-env:"));
    // the wheels come from the harness image: the context is the Dockerfile alone
    assert_eq!(files, &["Dockerfile"]);
    assert_eq!(first.image.as_ref(), Some(reference));
    assert_eq!(second.image.as_ref(), Some(reference));
    assert!(first.built.is_some());
    let lock = std::fs::read_to_string(service.run_dir(&first.id).join(ENVIRONMENT_LOCK)).unwrap();
    assert!(lock.contains("name = \"pydantic\""));
    assert_eq!(kinds(&service.backend), ["build_image", "submit", "submit"]);
}

#[test]
fn a_new_wheel_of_the_same_version_builds_a_new_image() {
    needs_uv!();
    // the local test system builds the wheel of a working tree under one version:
    // its images must not keep the harness of the wheel before
    let dir = tmp();
    let images = images(dir.path());
    let wheel = images.simrun_wheel.clone().unwrap();
    let service = service(dir.path(), backend(), images);
    let first = service.submit(with_model(&service, true));
    let mut bytes = std::fs::read(&wheel).unwrap();
    bytes.push(0);
    std::fs::write(&wheel, bytes).unwrap();
    let second = service.submit(with_model(&service, true));
    assert_eq!(builds(&service.backend).len(), 2);
    assert_ne!(first.image, second.image);
}

#[test]
fn submission_returns_before_the_build() {
    needs_uv!();
    let dir = tmp();
    let backend = backend();
    let slow = Arc::new(SlowBuild::default());
    slow.install(&backend);
    let release = Release(Arc::clone(&slow));
    let service = service(dir.path(), backend.clone(), images(dir.path()));
    let first = service.submit(Submit {
        wait: false,
        ..with_model(&service, true)
    });
    slow.wait_building();
    assert_eq!(service.state(&first.id), RunState::Submitting);
    // a build longer than the grace: the controller leaves the run alone
    service.controller.set_waits(Waits {
        submit_grace_s: 0.0,
        ..Waits::default()
    });
    service.reconcile();
    assert_eq!(service.state(&first.id), RunState::Submitting);
    service.controller.set_waits(Waits::default());
    // the same new environment again while it is built: built once
    let second = service.submit(Submit {
        wait: false,
        ..with_model(&service, true)
    });
    drop(release);
    for run_id in [&first.id, &second.id] {
        let record = service.submitted(run_id);
        assert_eq!(record.state, RunState::Queued, "{}", message(&record));
        assert!(record.built.is_some());
    }
    assert_eq!(builds(&backend).len(), 1);
}

#[test]
fn cancel_during_the_build() {
    needs_uv!();
    let dir = tmp();
    let backend = backend();
    let slow = Arc::new(SlowBuild::default());
    slow.install(&backend);
    let release = Release(Arc::clone(&slow));
    let service = service(dir.path(), backend.clone(), images(dir.path()));
    let run_id = service
        .submit(Submit {
            wait: false,
            ..with_model(&service, true)
        })
        .id;
    slow.wait_building();
    let cancelled = service.controller.cancel(&run_id).unwrap();
    assert_eq!(cancelled.state, RunState::Cancelled);
    // cancelled before it had a workflow: no logs to keep, none followed
    assert!(!service.read(&run_id).pending_logs);
    assert!(!service.task_dir(&run_id, "squares").join("logs").exists());
    drop(release);
    assert_eq!(service.submitted(&run_id).state, RunState::Cancelled);
    assert!(
        !backend
            .calls()
            .contains(&Call::Submit(service.name(&run_id)))
    );
}

#[test]
fn failed_environment_lands_in_the_record() {
    let dir = tmp();
    let service = service(dir.path(), backend(), images(dir.path()));
    let record = service.submit(Submit {
        reserve: Some("srv-02".to_owned()),
        ..with_model(&service, false)
    });
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        message(&record),
        "the environment cannot be resolved: The model 'model' has no uv.lock: run `uv lock` \
         and commit it"
    );
    assert_eq!(
        record.tasks.into_iter().collect::<Vec<_>>(),
        [("squares".to_owned(), TaskState::Skipped)]
    );
    assert!(
        !kinds(&service.backend)
            .iter()
            .any(|k| *k == "submit" || *k == "reserve")
    );
}

#[test]
fn failed_build_lands_in_the_record() {
    needs_uv!();
    let dir = tmp();
    let backend = backend();
    backend.hooks(|h| h.build_error = Some(BackendError::Failed("buildkit is down".into())));
    let service = service(dir.path(), backend, images(dir.path()));
    let record = service.submit(with_model(&service, true));
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).starts_with("building the image localhost:5000/simrun-env:"));
    assert!(message(&record).ends_with(" failed: buildkit is down"));
}

#[test]
fn registry_error_lands_in_the_record() {
    needs_uv!();
    // the registry is asked in the background: its error is the message of the run
    let dir = tmp();
    let backend = backend();
    backend.hooks(|h| {
        h.has_image_error = Some(BackendError::Failed(
            "the registry answered 401 for the image".into(),
        ));
    });
    let service = service(dir.path(), backend, images(dir.path()));
    let record = service.submit(with_model(&service, true));
    assert_eq!(record.state, RunState::Failed);
    assert!(
        message(&record).starts_with("the registry cannot tell whether it has "),
        "{}",
        message(&record)
    );
    assert!(message(&record).contains("answered 401"));
}

#[test]
fn no_logs_are_kept_for_a_run_without_a_workflow() {
    let dir = tmp();
    let service = service(dir.path(), backend(), images(dir.path()));
    let record = service.submit(with_model(&service, false));
    assert_eq!(record.state, RunState::Failed);
    assert!(!record.pending_logs);
    assert!(
        !service
            .task_dir(&record.id, "squares")
            .join("logs")
            .exists()
    );
}

#[test]
fn a_restart_resumes_a_submission_in_flight() {
    needs_uv!();
    let dir = tmp();
    let images = images(dir.path());
    let first_backend = backend();
    let slow = Arc::new(SlowBuild::default());
    slow.install(&first_backend);
    let release = Release(Arc::clone(&slow));
    let first = service(dir.path(), first_backend.clone(), images.clone());
    let run_id = first
        .submit(Submit {
            wait: false,
            ..with_model(&first, true)
        })
        .id;
    slow.wait_building();
    let first_controller = Arc::clone(&first.controller);
    let stopping = Instant::now();
    drop(first);
    // the service stops without waiting for the build
    assert!(stopping.elapsed() < Duration::from_secs(5));
    let second_backend = backend();
    let second = service(dir.path(), second_backend.clone(), images);
    let deadline = Instant::now() + Duration::from_secs(60);
    while second.state(&run_id) == RunState::Submitting {
        assert!(Instant::now() < deadline, "the submission was not resumed");
        std::thread::sleep(Duration::from_millis(20));
    }
    let record = second.read(&run_id);
    assert_eq!(record.state, RunState::Queued, "{}", message(&record));
    assert_eq!(kinds(&second_backend), ["build_image", "submit"]);
    assert!(
        second_backend
            .calls()
            .contains(&Call::Submit(second.name(&run_id)))
    );
    drop(release);
    // the job of the first service finds the run changed and submits nothing
    let deadline = Instant::now() + Duration::from_secs(30);
    while first_controller.in_flight(&run_id) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!kinds(&first_backend).contains(&"submit"));
}

#[test]
fn the_build_constraints_of_the_service() {
    needs_uv!();
    let dir = tmp();
    let constraints = dir.path().join("constraints.txt");
    std::fs::write(&constraints, "setuptools==999.0.0\n").unwrap();
    let images = Images {
        build_constraints: Some(constraints),
        ..images(dir.path())
    };
    let service = service(dir.path(), backend(), images);
    // the model has no build system: the legacy backend of setuptools, pinned
    let record = service.submit(with_model(&service, true));
    assert_eq!(record.state, RunState::Failed);
    assert!(
        message(&record).contains("setuptools==999.0.0"),
        "{}",
        message(&record)
    );
    assert!(message(&record).starts_with("the environment cannot be resolved: "));
}

#[test]
fn a_backend_without_images_does_not_build() {
    let dir = tmp();
    let backend = Arc::new(FakeBackend::default());
    let service = service(dir.path(), backend, images(dir.path()));
    let record = service.submit(with_model(&service, true));
    assert_eq!(record.state, RunState::Queued);
    assert_eq!(record.image, None);
    assert!(!kinds(&service.backend).contains(&"build_image"));
    assert!(!service.run_dir(&record.id).join(ENVIRONMENT_LOCK).exists());
}

#[test]
fn a_run_without_a_model_project_keeps_its_image() {
    // no pyproject.toml of the model: the default image the run was written with
    let dir = tmp();
    let service = service(dir.path(), backend(), Images::default());
    let record = service.submit(Submit::default());
    assert_eq!(record.state, RunState::Queued, "{}", message(&record));
    assert!(record.built.is_some());
    assert!(!kinds(&service.backend).contains(&"build_image"));
    assert!(!service.run_dir(&record.id).join(ENVIRONMENT_LOCK).exists());
}
