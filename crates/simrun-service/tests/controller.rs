//! The tests of the controller, `tests/service/test_controller.py`, on the fake
//! backend.

mod common;

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use common::{Service, Submit, report, two_tasks, workflow};
use indexmap::IndexMap;
use serde_json::json;
use simrun_core::backend::{Backend, BackendError, BackendStatus};
use simrun_core::planner::{PodShape, TaskPlan};
use simrun_core::resources::ResourceKey;
use simrun_core::store::{RunRecord, RunState, TaskState};
use simrun_core::time::Timestamp;
use simrun_core::workflow::Workflow;
use simrun_exec::report::write_report;
use simrun_exec::worker::MERGED_MARKER;
use simrun_service::controller::{
    Controller, ControllerError, SUBMIT_GRACE_S, Waits, has_merge_marker, is_oom, task_states,
};
use simrun_service::testing::{Call, FakeBackend, test_types};

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn running(service: &Service) -> (String, String) {
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    service.backend.start(&name);
    (run_id, name)
}

fn has(service: &Service, call: &Call) -> bool {
    service.backend.calls().contains(call)
}

fn stop(name: &str) -> Call {
    Call::Stop(name.to_owned())
}

fn cancel(name: &str) -> Call {
    Call::Cancel(name.to_owned())
}

fn unreserve(node: &str, run_id: &str) -> Call {
    Call::Unreserve(node.to_owned(), run_id.to_owned())
}

fn message(record: &RunRecord) -> &str {
    record.message.as_deref().unwrap_or("")
}

fn touch_marker(service: &Service, run_id: &str, task_id: &str) {
    let out = service.task_dir(run_id, task_id).join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join(MERGED_MARKER), b"").unwrap();
}

fn no_grace(service: &Service) {
    service.controller.set_waits(Waits {
        merge_marker_grace_s: 0.0,
        ..Waits::default()
    });
}

#[test]
fn controller_records_resources() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    let task_dir = service.task_dir(&run_id, "squares");
    write_report(&report("squares-w0", 2.0, 8.0), &task_dir, 0).unwrap();
    write_report(&report("squares-w1", 2.5, 8.0), &task_dir, 0).unwrap();
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    assert_eq!(service.samples(), 2);
    service.reconcile();
    assert_eq!(service.samples(), 2);
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Succeeded);
    assert!(record.finished.is_some());
    assert!(!has(&service, &stop(&service.name(&run_id))));
}

#[test]
fn oom_reports() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    let task_dir = service.task_dir(&run_id, "squares");
    let name = service.name(&run_id);
    service.backend.start(&name);
    service.backend.oom_kill(&name, "squares-w1", 1); // attempt 0 killed without a report
    // 99 % of the limit, but no kill: a healthy worker, not out of memory
    write_report(&report("squares-w0", 7.9, 8.0), &task_dir, 0).unwrap();
    write_report(&report("squares-w1", 1.0, 8.0), &task_dir, 1).unwrap();
    service.reconcile();
    assert_eq!(service.samples(), 0); // the task runs: nothing recorded yet
    service
        .backend
        .set_node(&name, "squares-merge", "Succeeded");
    service.reconcile();
    service.reconcile();
    let types = test_types();
    let squares = types.get("demo.squares").unwrap();
    let key = simrun_core::resources::resource_key(
        squares,
        &IndexMap::from([("n".into(), simrun_core::Value::Int(4))]),
        "",
    );
    let resolved = service
        .resources
        .resolve(&key, &squares.hint, None)
        .unwrap();
    assert_eq!(resolved.samples, 3);
    // measured (7.9 - 0.5) / 2 = 3.7 and (1.0 - 0.5) / 2 = 0.25 GiB, p95 3.5275 times
    // 1.1; the kill of w1 at the pod shape of 3 GiB with 4 processes is smaller
    assert_eq!(resolved.memory_per_worker_gb, 3.9);
    let mut marks: Vec<String> = std::fs::read_dir(task_dir.join("recorded"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    marks.sort();
    assert_eq!(
        marks,
        ["squares-w0-0.json", "squares-w1-0.oom", "squares-w1-1.json"]
    );
}

#[test]
fn is_oom_only_from_kills() {
    let report = report("squares-w0", 8.0, 8.0); // at its limit
    let kills = |pairs: &[(&str, &[i64])]| -> IndexMap<String, Vec<i64>> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.to_vec()))
            .collect()
    };
    assert!(!is_oom(&report, 0, &kills(&[])));
    assert!(is_oom(&report, 0, &kills(&[("squares-w0", &[0])])));
    assert!(!is_oom(&report, 1, &kills(&[("squares-w0", &[0])])));
    assert!(is_oom(&report, 2, &kills(&[("squares-w0", &[0, 2])])));
    // the report of a worker whose pool lost a process to the out of memory killer
    let mut killed = common::report("squares-w0", 1.0, 8.0);
    killed.oom_kills = 1;
    assert!(is_oom(&killed, 0, &kills(&[])));
}

#[test]
fn a_kill_after_the_grace_period_is_no_kill_for_memory() {
    // exit 137 without OOMKilled and without a report of the out of memory killer:
    // the kubelet killed a pod which did not stop within its grace
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = running(&service);
    for _ in 0..3 {
        service
            .backend
            .fail_attempt(&name, "squares-w1", Some(137), false);
        service.reconcile();
    }
    assert_eq!(service.state(&run_id), RunState::Running);
    assert!(service.read(&run_id).oom_kills.is_empty());
}

#[test]
fn a_worker_reports_the_kill_of_a_process_of_its_pool() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = running(&service);
    let task_dir = service.task_dir(&run_id, "squares");
    let mut killed = report("squares-w1", 1.0, 8.0);
    killed.oom_kills = 1;
    write_report(&killed, &task_dir, 0).unwrap();
    service
        .backend
        .fail_attempt(&name, "squares-w1", Some(137), false);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Running);
    assert_eq!(
        record.oom_kills,
        IndexMap::from([("squares-w1".into(), vec![0])])
    );
    // the retry, with the retry memory, killed by the kernel: the second kill
    service.backend.oom_kill(&name, "squares-w1", 1);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).contains("squares-w1 was killed for memory 2 times"));
}

#[test]
fn a_kill_after_a_preempted_attempt_does_not_count() {
    // attempt 0 killed for memory, attempt 1 preempted (no exit code): attempt 2 has
    // the first memory again, so its kill is no kill with the retry memory; attempt
    // 3 has the retry memory after the exit 137 of attempt 2
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = running(&service);
    service.backend.oom_kill(&name, "squares-w1", 1);
    service
        .backend
        .fail_attempt(&name, "squares-w1", None, false);
    service.backend.oom_kill(&name, "squares-w1", 1);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Running);
    assert_eq!(
        record.oom_kills,
        IndexMap::from([("squares-w1".into(), vec![0, 2])])
    );
    service.backend.oom_kill(&name, "squares-w1", 1);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).contains("squares-w1 was killed for memory 3 times"));
}

#[test]
fn reservation_released() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service
        .submit(Submit {
            reserve: Some("srv-02".into()),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    assert!(has(
        &service,
        &Call::Reserve("srv-02".into(), run_id.clone())
    ));
    service.backend.start(&name);
    service.reconcile();
    assert!(!has(&service, &unreserve("srv-02", &run_id)));
    service
        .backend
        .set_node(&name, "squares-merge", "Succeeded");
    service.reconcile();
    assert!(has(&service, &unreserve("srv-02", &run_id)));
    // the extra workers were still running: the workflow is stopped
    assert!(has(&service, &stop(&name)));
    assert_eq!(service.state(&run_id), RunState::Succeeded);
}

#[test]
fn failed_task_names_the_exit_of_its_pod() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = running(&service);
    service
        .backend
        .fail_attempt(&name, "squares-w0", Some(4), false);
    service.backend.fail(&name, "squares");
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        message(&record),
        "task squares failed: squares-w0 exited 4, a configuration error (see its logs)"
    );
}

#[test]
fn failed_task_fails_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = running(&service);
    service.backend.fail(&name, "squares");
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        record.tasks,
        IndexMap::from([("squares".into(), TaskState::Failed)])
    );
    assert!(message(&record).contains("squares"));
    assert!(has(&service, &stop(&name)));
}

#[test]
fn extra_worker_failure_ignored() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service
        .submit(Submit {
            workflow: workflow(100),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    service.backend.start(&name);
    service
        .backend
        .set_node(&name, "squares-extra(0:1)", "Failed");
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Running);
    assert_eq!(
        record.tasks,
        IndexMap::from([("squares".into(), TaskState::Running)])
    );
}

#[test]
fn workflow_gone_fails_run() {
    let dir = tmp();
    let run_id = Service::new(dir.path()).submit_default().id;
    // a new backend which never saw the run
    let service = Service::new(dir.path());
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        record.tasks,
        IndexMap::from([("squares".into(), TaskState::Failed)])
    );
    assert!(message(&record).contains("gone"));
}

#[test]
fn finished_then_gone() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service
        .submit(Submit {
            workflow: two_tasks(),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    service.backend.set_merges(false);
    service.backend.start(&name);
    service.backend.set_node(&name, "cmd", "Succeeded");
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(
        record.tasks,
        IndexMap::from([
            ("squares".into(), TaskState::Running),
            ("cmd".into(), TaskState::Done)
        ])
    );
    // the workflow finishes and its time to live deletes it before the next poll
    touch_marker(&service, &run_id, "squares");
    service.backend.delete(&name);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Succeeded);
    assert_eq!(
        record.tasks,
        IndexMap::from([
            ("squares".into(), TaskState::Done),
            ("cmd".into(), TaskState::Done)
        ])
    );
}

#[test]
fn gone_with_merge_marker() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service
        .submit(Submit {
            workflow: two_tasks(),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    touch_marker(&service, &run_id, "squares");
    service.backend.delete(&name);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        record.tasks,
        IndexMap::from([
            ("squares".into(), TaskState::Done),
            ("cmd".into(), TaskState::Failed)
        ])
    );
    assert_eq!(
        message(&record),
        format!("the workflow {name} is gone: cmd unknown")
    );
}

fn broken_release(backend: &FakeBackend, broken: bool) {
    backend.hooks(|h| {
        h.unreserve_error = broken.then(|| BackendError::Failed("api down".into()));
    });
}

#[test]
fn failed_release_is_retried() {
    let dir = tmp();
    let service = Service::new(dir.path());
    broken_release(&service.backend, true);
    let run_id = service
        .submit(Submit {
            reserve: Some("srv-02".into()),
            ..Submit::default()
        })
        .id;
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Succeeded);
    assert_eq!(record.pending_release.as_deref(), Some("srv-02"));
    broken_release(&service.backend, false);
    service.reconcile();
    assert_eq!(service.read(&run_id).pending_release, None);
    assert!(has(&service, &unreserve("srv-02", &run_id)));
}

#[test]
fn unknown_node_counts_as_released() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    let mut record = service.read(&run_id);
    record.pending_release = Some("ghost".into());
    service.store.write(&record).unwrap();
    service.reconcile();
    assert_eq!(service.read(&run_id).pending_release, None);
}

#[test]
fn corrupt_record_does_not_stop_the_others() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let bad = service
        .submit(Submit {
            group: Some("g".into()),
            ..Submit::default()
        })
        .id;
    let good = service.submit_default().id;
    std::fs::write(service.run_dir(&bad).join("run.json"), "{not json").unwrap();
    service.backend.finish(&service.name(&good));
    service.reconcile();
    assert_eq!(service.state(&good), RunState::Succeeded);
    // the list comes from the index, which has the record as the service wrote it
    let mut expected = vec![bad.clone(), good.clone()];
    expected.sort();
    let listed: Vec<String> = service
        .store
        .index()
        .runs(&simrun_service::index::RunFilter::default())
        .unwrap()
        .into_iter()
        .map(|r| r.summary.id)
        .collect();
    assert_eq!(listed, expected);
    service.controller.recover().unwrap();
}

#[test]
fn recover_cancels_orphan() {
    let dir = tmp();
    let backend = Arc::new(FakeBackend::default());
    // creates the workflow, then fails; cancels fail while broken
    backend.hooks(|h| {
        h.submit_error = Some(BackendError::Failed("timeout".into()));
        h.cancel_error = Some(BackendError::Failed("api down".into()));
    });
    let run_id = {
        let service = Service::with_backend(dir.path(), Arc::clone(&backend));
        let run_id = service.submit_default().id;
        let record = service.read(&run_id);
        assert_eq!(record.state, RunState::Failed);
        assert_eq!(record.backend_name, Some(service.name(&run_id)));
        assert!(record.pending_cancel);
        assert_eq!(message(&record), "submitting failed: timeout");
        run_id
    };
    backend.hooks(|h| h.cancel_error = None);
    let service = Service::with_backend(dir.path(), Arc::clone(&backend));
    service.controller.recover().unwrap();
    assert!(has(&service, &cancel(&service.name(&run_id))));
    assert!(!service.read(&run_id).pending_cancel);
}

fn shape() -> PodShape {
    PodShape {
        cores: 1,
        memory_gb: 1,
        processes: 1,
        per_worker_gb: 0.5,
        retry_memory_gb: 2,
        retry_per_worker_gb: 1.0,
        scratch_gb: simrun_core::planner::gib(0.0),
        gpus: 0,
    }
}

fn states(merges: bool, after: TaskState, nodes: &[(&str, &str)]) -> IndexMap<String, TaskState> {
    let workflow = Workflow::from_json(&json!({
        "name": "w",
        "tasks": [
            {"id": "a", "type": "demo.squares", "settings": {"n": 4}},
            {"id": "b", "type": "command", "inputs": {"x": "a.out"}},
        ],
    }))
    .unwrap();
    let status = BackendStatus {
        phase: "Running".into(),
        tasks: nodes
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        failed: IndexMap::new(),
    };
    let plan = TaskPlan {
        task_id: "a".into(),
        pods: 1,
        shape: shape(),
        base_priority: "b".into(),
        extra_priority: "e".into(),
        units: Some(4),
        coordinator_merges: merges,
    };
    let plans = IndexMap::from([("a".to_owned(), plan)]);
    task_states(&workflow, &test_types(), &status, &plans, |_| after).unwrap()
}

fn state_of(merges: bool, nodes: &[(&str, &str)], task: &str) -> TaskState {
    states(merges, TaskState::Done, nodes)[task]
}

#[test]
fn a_split_task_whose_coordinator_merges_is_done_with_its_coordinator() {
    assert_eq!(
        state_of(true, &[("a-w0", "Succeeded")], "a"),
        TaskState::Done
    );
    assert_eq!(
        state_of(true, &[("a-w0", "Running")], "a"),
        TaskState::Running
    );
    assert_eq!(state_of(true, &[("a-w0", "Error")], "a"), TaskState::Failed);
    // a plan of a record from before: the merge node is still awaited
    assert_eq!(
        state_of(false, &[("a-w0", "Succeeded")], "a"),
        TaskState::Running
    );
}

#[test]
fn a_coordinator_which_succeeded_has_the_state_of_its_merge() {
    // the harness of simrun 0.1.0 ignores SIMRUN_MERGE: no marker of a merge
    let (failed, running) = (TaskState::Failed, TaskState::Running);
    assert_eq!(states(true, failed, &[("a-w0", "Succeeded")])["a"], failed);
    assert_eq!(states(true, failed, &[("a-w0", "Running")])["a"], running);
    // the marker is awaited
    assert_eq!(
        states(true, running, &[("a-w0", "Succeeded")])["a"],
        running
    );
}

#[test]
fn an_old_harness_fails_the_run_with_its_cause() {
    let dir = tmp();
    let service = Service::new(dir.path());
    no_grace(&service);
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    service.backend.set_merges(false); // the coordinator exits 0 without merging
    service.backend.finish(&name);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(record.tasks["squares"], TaskState::Failed);
    assert!(message(&record).contains("does not merge"));
    assert!(message(&record).contains("newer than 0.1.0"));
}

#[test]
fn task_states_of_the_nodes() {
    let all = |nodes: &[(&str, &str)]| states(false, TaskState::Done, nodes);
    assert_eq!(
        all(&[]),
        IndexMap::from([
            ("a".into(), TaskState::Waiting),
            ("b".into(), TaskState::Waiting)
        ])
    );
    assert_eq!(all(&[("a-w0", "Pending")])["a"], TaskState::Queued);
    assert_eq!(
        all(&[("a-w0", "Pending"), ("a-extra(0:1)", "Running")])["a"],
        TaskState::Running
    );
    assert_eq!(
        all(&[("a-w0", "Succeeded"), ("a-merge", "Pending")])["a"],
        TaskState::Running
    );
    assert_eq!(all(&[("a-w0", "Error")])["a"], TaskState::Failed);
    assert_eq!(all(&[("a-merge", "Failed")])["a"], TaskState::Failed);
    let done = all(&[
        ("a-merge", "Succeeded"),
        ("a-extra(0:1)", "Failed"),
        ("b", "Running"),
    ]);
    assert_eq!(
        done,
        IndexMap::from([
            ("a".into(), TaskState::Done),
            ("b".into(), TaskState::Running)
        ])
    );
    assert_eq!(all(&[("b", "Succeeded")])["b"], TaskState::Done);
    assert_eq!(all(&[("b", "Failed")])["b"], TaskState::Failed);
}

#[test]
fn preempted_task_states() {
    let all = |nodes: &[(&str, &str)]| states(false, TaskState::Done, nodes);
    assert_eq!(all(&[("a-w0", "Preempted")])["a"], TaskState::Preempted);
    assert_eq!(
        all(&[("a-w0", "Running"), ("a-extra(0:1)", "Preempted")])["a"],
        TaskState::Running
    );
    assert_eq!(all(&[("b", "Preempted")])["b"], TaskState::Preempted);
}

#[test]
fn retrying_task_states() {
    // a pod which failed of itself and waits for its retry
    let all = |nodes: &[(&str, &str)]| states(false, TaskState::Done, nodes);
    assert_eq!(all(&[("a-w0", "Retrying")])["a"], TaskState::Retrying);
    assert_eq!(all(&[("b", "Retrying")])["b"], TaskState::Retrying);
    assert_eq!(
        all(&[("a-w0", "Running"), ("a-extra(0:1)", "Retrying")])["a"],
        TaskState::Running
    );
}

#[test]
fn late_release_keeps_a_later_reservation() {
    let dir = tmp();
    let service = Service::new(dir.path());
    broken_release(&service.backend, true);
    let run_id = service
        .submit(Submit {
            reserve: Some("srv-02".into()),
            ..Submit::default()
        })
        .id;
    service.backend.finish(&service.name(&run_id));
    service.reconcile(); // the release fails, it is pending
    // meanwhile the node was freed by hand and reserved by a later run
    broken_release(&service.backend, false);
    service.backend.unreserve("srv-02", &run_id).unwrap();
    service.backend.reserve("srv-02", "later").unwrap();
    service.reconcile();
    assert_eq!(service.read(&run_id).pending_release, None);
    let node = service
        .backend
        .nodes()
        .into_iter()
        .find(|n| n.name == "srv-02")
        .unwrap();
    assert_eq!(node.reserved_by.as_deref(), Some("later"));
}

#[test]
fn fake_unreserve_only_own_reservation() {
    let backend = FakeBackend::default();
    let reserved = |b: &FakeBackend| {
        b.nodes()
            .into_iter()
            .find(|n| n.name == "srv-02")
            .unwrap()
            .reserved_by
    };
    backend.reserve("srv-02", "a").unwrap();
    backend.unreserve("srv-02", "b").unwrap();
    assert_eq!(reserved(&backend).as_deref(), Some("a"));
    backend.unreserve("srv-02", "a").unwrap();
    assert_eq!(reserved(&backend), None);
    assert!(matches!(
        backend.reserve("ghost", "a"),
        Err(BackendError::Unknown(_))
    ));
}

#[test]
fn settle_of_a_deleted_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    std::fs::remove_dir_all(service.run_dir(&run_id)).unwrap();
    service.controller.settle(&run_id); // nothing to settle, no failure
}

/// The controller of a service which a hook of its backend calls, without a cycle.
fn weak(service: &Service) -> Weak<Controller> {
    Arc::downgrade(&service.controller)
}

#[test]
fn poll_during_submit() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let controller = weak(&service);
    service.backend.hooks(|h| {
        // a poll lands while the submission is in flight
        h.before_submit = Some(Arc::new(move |_| {
            controller.upgrade().unwrap().reconcile().unwrap();
        }));
    });
    let record = service.submit(Submit {
        reserve: Some("srv-02".into()),
        ..Submit::default()
    });
    assert_eq!(record.state, RunState::Queued);
    assert_eq!(record.message, None);
    assert!(
        !service
            .backend
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Unreserve(..) | Call::Cancel(_)))
    );
}

#[test]
fn cancel_during_submit_cancels_the_workflow() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let controller = weak(&service);
    service.backend.hooks(|h| {
        h.before_submit = Some(Arc::new(move |record: &RunRecord| {
            controller.upgrade().unwrap().cancel(&record.id).unwrap();
        }));
    });
    let record = service.submit_default();
    assert_eq!(record.state, RunState::Cancelled);
    let name = service.name(&record.id);
    // the cancel during the submission found no workflow; the one after it did
    let calls = service.backend.changes();
    assert_eq!(
        calls[calls.len() - 2..],
        [Call::Submit(name.clone()), cancel(&name)]
    );
    assert_eq!(service.backend.status(&name).unwrap().phase, "Failed");
    assert!(!service.read(&record.id).pending_cancel);
}

/// A run submitting since `age_s` seconds before `since` (default now), its image
/// ready `built_age_s` seconds before, not yet without.
fn submitting(
    service: &Service,
    age_s: f64,
    since: Option<Timestamp>,
    built_age_s: Option<f64>,
    reserve: &str,
) -> String {
    let run_id = service
        .submit(Submit {
            reserve: Some(reserve.into()),
            ..Submit::default()
        })
        .id;
    let mut record = service.read(&run_id);
    let since = since.unwrap_or_else(Timestamp::now);
    record.state = RunState::Submitting;
    record.created = since.plus_secs_f64(-age_s);
    record.built = built_age_s.map(|age| since.plus_secs_f64(-age));
    service.store.write(&record).unwrap();
    run_id
}

#[test]
fn young_submission_is_left_alone() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = submitting(&service, 1.0, None, None, "srv-02");
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Submitting);
}

#[test]
fn recover_resumes_a_lost_submission() {
    for age_s in [0.001, SUBMIT_GRACE_S + 1.0] {
        // created before the controller started: no submission of it is in flight
        // in this process, so the controller resumes it from its record
        let dir = tmp();
        let service = Service::new(dir.path());
        let run_id = submitting(
            &service,
            age_s,
            Some(service.controller.started()),
            None,
            "srv-02",
        );
        service.controller.recover().unwrap();
        let record = service.submitted(&run_id);
        assert_eq!(record.state, RunState::Queued, "{:?}", record.message);
        let name = service.name(&run_id);
        assert!(!has(&service, &cancel(&name)));
        assert!(service.backend.workflows().contains_key(&name));
        let node = service
            .backend
            .nodes()
            .into_iter()
            .find(|n| n.name == "srv-02")
            .unwrap();
        assert_eq!(node.reserved_by, Some(run_id));
    }
}

#[test]
fn recover_fails_a_run_without_a_workflow_name() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = submitting(
        &service,
        1.0,
        Some(service.controller.started()),
        None,
        "srv-02",
    );
    let mut record = service.read(&run_id);
    record.backend_name = None;
    service.store.write(&record).unwrap();
    service.controller.recover().unwrap();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).contains("submission"));
    assert!(has(&service, &unreserve("srv-02", &run_id)));
}

#[test]
fn recover_keeps_submission_after_start() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = submitting(&service, 0.0, None, None, "srv-02"); // created after the start
    assert!(service.read(&run_id).created > service.controller.started());
    service.controller.recover().unwrap();
    assert_eq!(service.state(&run_id), RunState::Submitting);
    assert!(!has(&service, &cancel(&service.name(&run_id))));
}

#[test]
fn cancel_and_delete_during_submit() {
    let dir = tmp();
    let service = Arc::new(Service::new(dir.path()));
    let weak_service = Arc::downgrade(&service);
    service.backend.hooks(|h| {
        h.before_submit = Some(Arc::new(move |record: &RunRecord| {
            let service = weak_service.upgrade().unwrap();
            service.controller.cancel(&record.id).unwrap();
            service.delete(&record.id); // as DELETE does
        }));
    });
    let run_id = service
        .submit(Submit {
            wait: false,
            ..Submit::default()
        })
        .id;
    let deadline = Instant::now() + Duration::from_secs(60);
    while service.controller.in_flight(&run_id) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!service.run_dir(&run_id).exists());
    let workflows = service.backend.workflows();
    let name = workflows.keys().next().unwrap().clone();
    assert_eq!(workflows.len(), 1);
    let calls = service.backend.calls();
    assert_eq!(
        calls[calls.len() - 2..],
        [Call::Submit(name.clone()), cancel(&name)]
    );
    assert_eq!(service.backend.status(&name).unwrap().phase, "Failed");
}

#[test]
fn reconcile_fails_old_submission() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = submitting(&service, SUBMIT_GRACE_S + 1.0, None, None, "srv-02");
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Failed);
}

#[test]
fn second_memory_kill_of_a_worker_fails_the_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    // units for whole pods of 40 processes
    let run_id = service
        .submit(Submit {
            workflow: workflow(400),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    service.backend.start(&name);
    service.backend.oom_kill(&name, "squares-w1", 1);
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Running);
    service.backend.oom_kill(&name, "squares-w1", 1); // also with the retry memory
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(
        record.tasks,
        IndexMap::from([("squares".into(), TaskState::Failed)])
    );
    // the plan of the demo on the test nodes: 40 processes, a retry of 31 GiB
    assert_eq!(
        message(&record),
        "task squares: squares-w1 was killed for memory 2 times, also with the retry memory \
         of 31 GiB (0.75 GiB per process); give the task more memory"
    );
    assert!(has(&service, &stop(&name)));
}

#[test]
fn second_memory_kill_of_a_merge_or_unsplit_task_fails_the_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    for (key, retry) in [("squares-merge", "2 GiB (0.75"), ("cmd", "2 GiB (2.0")] {
        let run_id = service
            .submit(Submit {
                workflow: two_tasks(),
                ..Submit::default()
            })
            .id;
        if key.ends_with("-merge") {
            // a run recorded before the coordinator merged has a merge pod
            let mut record = service.read(&run_id);
            for plan in record.plans.values_mut() {
                plan["coordinator_merges"] = json!(false);
            }
            service.store.write(&record).unwrap();
        }
        let name = service.name(&run_id);
        service.backend.start(&name);
        service.backend.oom_kill(&name, key, 2);
        service.reconcile();
        let record = service.read(&run_id);
        assert_eq!(record.state, RunState::Failed);
        assert!(
            message(&record).contains(&format!("{key} was killed for memory 2 times")),
            "{}",
            message(&record)
        );
        assert!(
            message(&record).contains(&format!("retry memory of {retry} GiB per process)")),
            "{}",
            message(&record)
        );
    }
}

#[test]
fn unsplit_plugin_task_learns_its_memory() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let workflow = json!({"name": "r", "tasks": [{"id": "report", "type": "demo.report"}]});
    let run_id = service
        .submit(Submit {
            workflow,
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    let task_dir = service.task_dir(&run_id, "report");
    service.backend.start(&name);
    service.backend.oom_kill(&name, "report", 1); // attempt 0, by the task id
    let worker = simrun_exec::report::WorkerReport {
        worker: "report".into(),
        node: "srv-02".into(),
        processes: 1,
        peak_memory_bytes: Some(1 << 30),
        memory_limit_bytes: Some(3 << 30),
        ..Default::default()
    };
    write_report(&worker, &task_dir, 1).unwrap();
    service.backend.finish(&name);
    service.reconcile();
    let key = ResourceKey {
        task_type: "demo.report".into(),
        model: String::new(),
        variant: String::new(),
    };
    let types = test_types();
    let hint = &types.get("demo.report").unwrap().hint;
    let resolved = service.resources.resolve(&key, hint, None).unwrap();
    // measured (1 - 0.5) / 1 process; the kill of the pod of one process of 2 GiB,
    // 1.5 GiB per process times 1.5
    assert_eq!(resolved.samples, 2);
    assert_eq!(resolved.memory_per_worker_gb, 2.3);
    let mut marks: Vec<String> = std::fs::read_dir(task_dir.join("recorded"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    marks.sort();
    assert_eq!(marks, ["report-0.oom", "report-1.json"]);
}

#[test]
fn command_tasks_are_not_learned() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service
        .submit(Submit {
            workflow: two_tasks(),
            ..Submit::default()
        })
        .id;
    let name = service.name(&run_id);
    service.backend.start(&name);
    service.backend.oom_kill(&name, "cmd", 1);
    service.backend.finish(&name);
    service.reconcile();
    let key = ResourceKey {
        task_type: "command".into(),
        model: String::new(),
        variant: String::new(),
    };
    let types = test_types();
    let hint = &types.get("command").unwrap().hint;
    assert_eq!(
        service.resources.resolve(&key, hint, None).unwrap().samples,
        0
    );
    assert!(!service.task_dir(&run_id, "cmd").join("recorded").exists());
}

#[test]
fn grace_counts_from_the_build() {
    let dir = tmp();
    let service = Service::new(dir.path());
    // created long ago, its image was ready a second ago: in the grace
    let run_id = submitting(&service, SUBMIT_GRACE_S * 10.0, None, Some(1.0), "srv-02");
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Submitting);
    let old = submitting(
        &service,
        SUBMIT_GRACE_S * 10.0,
        None,
        Some(SUBMIT_GRACE_S + 1.0),
        "srv-03",
    );
    service.reconcile();
    assert_eq!(service.state(&old), RunState::Failed);
}

#[test]
fn cancel_before_the_reservation_releases_the_node() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let controller = weak(&service);
    service.backend.hooks(|h| {
        // the run is cancelled (and settled) before its job reserves the node
        h.before_reserve = Some(Arc::new(move |_, run_id: &str| {
            controller.upgrade().unwrap().cancel(run_id).unwrap();
        }));
    });
    let record = service.submit(Submit {
        reserve: Some("srv-02".into()),
        ..Submit::default()
    });
    assert_eq!(record.state, RunState::Cancelled);
    assert_eq!(record.pending_release, None);
    assert!(!record.pending_cancel);
    let node = service
        .backend
        .nodes()
        .into_iter()
        .find(|n| n.name == "srv-02")
        .unwrap();
    assert_eq!(node.reserved_by, None);
    assert!(has(&service, &cancel(&service.name(&record.id))));
}

#[test]
fn observations_are_kept_apart_by_the_cost_setting() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let workflow = json!({
        "name": "s",
        "tasks": [{"id": "fit", "type": "demo.subset", "settings": {"n": 4, "subset": "a"}}],
    });
    let run_id = service
        .submit(Submit {
            workflow,
            ..Submit::default()
        })
        .id;
    write_report(
        &report("fit-w0", 2.0, 8.0),
        &service.task_dir(&run_id, "fit"),
        0,
    )
    .unwrap();
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    let types = test_types();
    let hint = &types.get("demo.subset").unwrap().hint;
    let key = |variant: &str| ResourceKey {
        task_type: "demo.subset".into(),
        model: String::new(),
        variant: variant.into(),
    };
    let resolve = |variant| {
        service
            .resources
            .resolve(&key(variant), hint, None)
            .unwrap()
    };
    assert_eq!(resolve("a").samples, 1);
    assert_eq!(resolve("a").source, "learned from 1 runs");
    assert_eq!(resolve("b").source, "plugin hint");
}

#[test]
fn cancel_and_delete_before_the_reservation_releases_the_node() {
    let dir = tmp();
    let service = Arc::new(Service::new(dir.path()));
    let weak_service = Arc::downgrade(&service);
    service.backend.hooks(|h| {
        // cancelled and deleted before its job reserves the node: the job finds no
        // record after the submission and cancels the orphan workflow
        h.before_reserve = Some(Arc::new(move |_, run_id: &str| {
            let service = weak_service.upgrade().unwrap();
            service.controller.cancel(run_id).unwrap();
            service.delete(run_id);
        }));
    });
    let run_id = service
        .submit(Submit {
            reserve: Some("srv-02".into()),
            wait: false,
            ..Submit::default()
        })
        .id;
    service.submitted_gone(&run_id);
    let name = service.name(&run_id);
    assert!(has(&service, &cancel(&name)));
    let node = service
        .backend
        .nodes()
        .into_iter()
        .find(|n| n.name == "srv-02")
        .unwrap();
    assert_eq!(node.reserved_by, None);
}

trait Gone {
    fn submitted_gone(&self, run_id: &str);
}

impl Gone for Service {
    /// Wait for the submission of a run which was deleted meanwhile.
    fn submitted_gone(&self, run_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.controller.in_flight(run_id) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_woken_controller_reconciles_before_the_poll() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    // the loop of the app: reconcile, then wait for the next poll or a wake
    let controller = Arc::clone(&service.controller);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let looping = std::thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
            controller.reconcile().unwrap();
            controller.wait_for_wake(Duration::from_secs(30));
        }
    });
    std::thread::sleep(Duration::from_millis(300)); // the loop waits for its next poll
    service.backend.finish(&name);
    service.controller.wake();
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.state(&run_id) != RunState::Succeeded {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    service.controller.wake();
    looping.join().unwrap();
}

#[test]
fn wait_for_wake() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let controller = &service.controller;
    let start = Instant::now();
    controller.wait_for_wake(Duration::from_millis(100));
    assert!(start.elapsed() >= Duration::from_millis(100));
    controller.wake();
    let start = Instant::now();
    controller.wait_for_wake(Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(1));
    let start = Instant::now(); // the wake flag was cleared
    controller.wait_for_wake(Duration::from_millis(100));
    assert!(start.elapsed() >= Duration::from_millis(100));
}

#[test]
fn the_backend_wakes_the_subscribed_controller() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let controller = weak(&service);
    service.backend.subscribe(Box::new(move || {
        if let Some(c) = controller.upgrade() {
            c.wake();
        }
    }));
    assert_eq!(service.backend.subscribed(), 1);
    service.backend.notify();
    let start = Instant::now();
    service.controller.wait_for_wake(Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn has_merge_marker_of_a_listing() {
    let dir = tmp();
    assert!(!has_merge_marker(&dir.path().join("missing")));
    assert!(!has_merge_marker(dir.path())); // no out/
    std::fs::create_dir(dir.path().join("out")).unwrap();
    assert!(!has_merge_marker(dir.path()));
    std::fs::write(dir.path().join("out").join(MERGED_MARKER), b"").unwrap();
    assert!(has_merge_marker(dir.path()));
}

/// A run whose coordinator succeeded without the marker, its workflow ended.
fn unmerged(service: &Service) -> (String, String) {
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    service.backend.set_merges(false); // the marker is not there (yet)
    service.backend.finish(&name);
    service.reconcile();
    (run_id, name)
}

#[test]
fn a_coordinator_without_its_marker_waits_for_it() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = unmerged(&service);
    let record = service.read(&run_id);
    // the workflow ended Succeeded, yet the run waits for the marker of the merge
    assert_eq!(service.backend.status(&name).unwrap().phase, "Succeeded");
    assert_eq!(record.state, RunState::Running);
    assert_eq!(record.tasks["squares"], TaskState::Running);
    assert_eq!(record.merge_pending.keys().collect::<Vec<_>>(), ["squares"]);
    service.reconcile();
    assert_eq!(service.read(&run_id), record); // still waiting, nothing changed
    // the marker becomes visible within the grace
    touch_marker(&service, &run_id, "squares");
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Succeeded);
    assert_eq!(record.tasks["squares"], TaskState::Done);
    assert!(record.merge_pending.is_empty());
    assert!(!has(&service, &stop(&name)));
}

#[test]
fn a_coordinator_without_its_marker_fails_after_the_grace() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, _) = unmerged(&service);
    assert_eq!(service.state(&run_id), RunState::Running);
    no_grace(&service);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(record.tasks["squares"], TaskState::Failed);
    assert!(record.merge_pending.is_empty());
    assert!(message(&record).contains("does not merge"));
    assert!(!message(&record).contains("the workflow ended with phase"));
}

#[test]
fn the_wait_for_a_marker_survives_a_restart() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, _) = unmerged(&service);
    let since = service.read(&run_id).merge_pending["squares"];
    // a new controller over the store of the service, as after a restart
    let restarted = Controller::new(
        Arc::clone(&service.store),
        service.resources.clone(),
        service.backend.clone(),
        test_types(),
    );
    restarted.reconcile().unwrap();
    let mut record = service.read(&run_id);
    assert_eq!(record.state, RunState::Running);
    assert_eq!(
        record.merge_pending,
        IndexMap::from([("squares".into(), since)])
    ); // continued
    // the wait began before the grace: the restarted controller fails the run
    let old = since.plus_secs_f64(-(Waits::default().merge_marker_grace_s + 1.0));
    record.merge_pending.insert("squares".into(), old);
    service.store.write(&record).unwrap();
    restarted.reconcile().unwrap();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).contains("newer than 0.1.0"));
    restarted.close();
}

#[test]
fn a_gone_workflow_waits_for_the_marker() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = unmerged(&service);
    service.backend.delete(&name);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(
        (record.state, record.tasks["squares"]),
        (RunState::Running, TaskState::Running)
    );
    touch_marker(&service, &run_id, "squares");
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Succeeded);
}

#[test]
fn a_gone_workflow_fails_after_the_grace() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let (run_id, name) = unmerged(&service);
    service.backend.delete(&name);
    no_grace(&service);
    service.reconcile();
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert!(message(&record).contains("does not merge"));
}

#[test]
fn cancel_of_an_ended_or_unknown_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    service.backend.finish(&service.name(&run_id));
    service.reconcile();
    let error = service.controller.cancel(&run_id).unwrap_err();
    assert!(
        matches!(&error, ControllerError::Ended(m) if m == &format!("run {run_id} has ended: succeeded"))
    );
    assert!(
        service
            .controller
            .cancel("nope")
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn the_logs_of_an_ended_run_are_kept() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    service
        .backend
        .add_log(&name, "squares", "squares-w0", "a\nb\n", false);
    service.backend.finish(&name);
    service.reconcile();
    // a pod has not terminated: the logs are pending
    let record = service.read(&run_id);
    assert_eq!(record.state, RunState::Succeeded);
    assert!(record.pending_logs);
    assert!(service.store.index().live_ids().unwrap().contains(&run_id));
    // the logs are kept after the wait of the logs, whatever the pods are
    service.controller.set_waits(Waits {
        logs_wait_s: 0.0,
        ..Waits::default()
    });
    service.reconcile();
    assert!(!service.read(&run_id).pending_logs);
    let kept = simrun_service::logs::read_kept(&service.task_dir(&run_id, "squares"), None)
        .unwrap()
        .unwrap();
    assert_eq!(kept[0].text, "a\nb\n");
    assert_eq!(kept[0].pod, format!("{name}-squares-w0"));
    assert!(!service.store.index().live_ids().unwrap().contains(&run_id));
}

#[test]
fn a_closed_controller_takes_no_submissions() {
    let dir = tmp();
    let service = Service::new(dir.path());
    service.controller.close();
    let job: simrun_service::controller::Job = Arc::new(|_| Ok(()));
    assert!(matches!(
        service.controller.start_submission("r", job),
        Err(ControllerError::Closed)
    ));
    assert!(!service.controller.in_flight("r"));
}

#[test]
fn a_panicking_submission_fails_its_run() {
    let dir = tmp();
    let service = Service::new(dir.path());
    let run_id = submitting(&service, 0.0, None, None, "srv-02");
    let job: simrun_service::controller::Job = Arc::new(|_| panic!("boom"));
    service.controller.start_submission(&run_id, job).unwrap();
    let record = service.submitted(&run_id);
    assert_eq!(record.state, RunState::Failed);
    assert_eq!(message(&record), "the submission failed: boom");
}
